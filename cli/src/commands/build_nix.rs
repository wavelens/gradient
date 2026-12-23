/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::build::{BuildParams, TrackedFile, input_overrides_to_body, result_link_name};
use crate::config::saved_login_for_invocation;
use crate::error::{CliError, FileAction};
use crate::input::server_base;
use crate::output::{ExitKind, Output};
use connector::ConnectorError;
use connector::api::{
    ArtefactTree, BaseCommitRequest, DispatchResponse, OutputArtefacts, SourceFinalize,
};
use futures::StreamExt as _;
use harmonia_file_nar::NarByteStream;

const SOURCE_UPLOAD_CHUNK_SIZE: usize = 32 * 1024 * 1024;

/// The NAR is packed with the same serialiser the server is using. The store path then matches the
/// server's.
pub async fn start_via_nar(
    client: &connector::Client,
    project: &str,
    entries: &[TrackedFile],
    params: &BuildParams,
    source: Option<BaseCommitRequest>,
    quiet: bool,
    out: Output,
) -> DispatchResponse {
    let staging = tempfile::tempdir()
        .unwrap_or_else(|e| out.err(ExitKind::Api, format!("Failed to create temp dir: {}", e)));

    for entry in entries {
        let dest = staging.path().join(&entry.path);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .unwrap_or_else(|e| out.fail(CliError::file(FileAction::Stage, &entry.path, e)));
        }
        std::fs::copy(&entry.abs, &dest)
            .unwrap_or_else(|e| out.fail(CliError::file(FileAction::Stage, &entry.path, e)));
    }

    let mut stream = NarByteStream::new(staging.path().to_path_buf());
    let mut nar = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.unwrap_or_else(|e| out.err(ExitKind::Api, format!("Failed to pack NAR: {}", e)));
        nar.extend_from_slice(&chunk);
    }

    let nar_len = nar.len();
    let file_count = entries.len();

    if !quiet {
        out.human(format!(
            "Packed source NAR ({nar_len} bytes) from {file_count} tracked files, uploading..."
        ));
    }

    let upload = blake3::hash(&nar).to_hex().to_string();
    let nar = bytes::Bytes::from(nar);
    let requests = client.build_requests();
    let total = nar.len() as u64;
    let mut offset = 0u64;
    while offset < total {
        let end = (offset as usize + SOURCE_UPLOAD_CHUNK_SIZE).min(nar.len());
        let chunk = nar.slice(offset as usize..end);
        match requests
            .upload_source_chunk(&upload, project, offset, chunk)
            .await
        {
            Ok(received) if received > offset => offset = received,
            Ok(received) => out.err(
                ExitKind::Api,
                format!("Source upload stalled: server stayed at {received} of {total} bytes"),
            ),
            Err(e) => out.err(
                ExitKind::from(&e),
                upload_error_message(&e, nar_len, file_count, project),
            ),
        }
    }

    let body = SourceFinalize {
        target: params.target.clone(),
        system: params.system.clone(),
        input_overrides: input_overrides_to_body(&params.overrides),
        run: params.run.clone(),
        source,
    };
    match requests.finalize_source(&upload, project, body).await {
        Ok(d) => d,
        Err(e) => out.err(
            ExitKind::from(&e),
            upload_error_message(&e, nar_len, file_count, project),
        ),
    }
}

/// The API is returning the prefix-free base form. An already-prefixed value is tolerated
/// during the transition.
fn full_store_path(output: &OutputArtefacts) -> String {
    if output.store_path.starts_with("/nix/store/") {
        output.store_path.clone()
    } else {
        format!("/nix/store/{}", output.store_path)
    }
}

fn human_bytes(n: usize) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} bytes")
    } else {
        format!("{value:.1} {} ({n} bytes)", UNITS[unit])
    }
}

fn upload_error_message(
    err: &ConnectorError,
    nar_len: usize,
    file_count: usize,
    project: &str,
) -> String {
    let what = format!(
        "source NAR {} from {file_count} files to project '{project}'",
        human_bytes(nar_len)
    );
    match err {
        ConnectorError::Api { status, .. } if status.as_u16() == 413 => format!(
            "Failed to upload {what}: the server rejected it as too large (HTTP 413). \
             Raise the source upload limit on the server (GRADIENT_HTTP_MAX_SOURCE_UPLOAD_SIZE, \
             or services.gradient.http.maxSourceUploadSize on NixOS; the built-in \
             reverse proxy's client_max_body_size tracks it)."
        ),
        ConnectorError::Api { status, message } if status.as_u16() == 400 => format!(
            "Failed to upload {what}: the server could not read the upload (HTTP 400): {message}. \
             A reverse proxy may have truncated or rewritten the request body."
        ),
        ConnectorError::Api { status, .. } if matches!(status.as_u16(), 502..=504) => format!(
            "Failed to upload {what}: the server closed the connection mid-upload (HTTP {}). \
             The source most likely exceeds the server's upload limit, which drops the \
             connection instead of returning a clean error - raise it \
             (GRADIENT_HTTP_MAX_SOURCE_UPLOAD_SIZE, or services.gradient.http.maxSourceUploadSize \
             on NixOS); otherwise the server may be down.",
            status.as_u16()
        ),
        ConnectorError::Unauthorized(_) => format!(
            "Failed to upload {what}: not authenticated. Run `gradient login` and try again."
        ),
        other => format!("Failed to upload {what}: {other}"),
    }
}

pub async fn link_results(
    client: &connector::Client,
    started: &DispatchResponse,
    tree: &ArtefactTree,
    out: Output,
) {
    let paths: Vec<String> = tree
        .entry_points
        .iter()
        .filter_map(|ep| {
            ep.outputs
                .iter()
                .find(|o| o.name == "out")
                .or_else(|| ep.outputs.first())
        })
        .map(full_store_path)
        .collect();

    if paths.is_empty() {
        out.human("No outputs to link.");
        return;
    }

    if let Some(cache) = cache_source(client, started, out).await
        && let Err(stderr) = copy_from_cache(&cache, &paths).await
    {
        out.err(
            ExitKind::Api,
            untrusted_copy_message(&paths, &stderr, cache.public_key.as_deref()),
        );
    }

    for (index, path) in paths.iter().enumerate() {
        add_result_link(path, &result_link_name(index), out).await;
    }
}

async fn add_result_link(realise_path: &str, link: &str, out: Output) {
    let mut cmd = tokio::process::Command::new("nix-store");
    cmd.args(["--realise", realise_path, "--add-root", link, "--indirect"]);
    match cmd.output().await {
        Ok(o) if o.status.success() => out.human(format!("{link} -> {realise_path}")),
        Ok(o) => out.err(
            ExitKind::Api,
            format!(
                "Could not materialise {realise_path}: neither the gradient cache nor your \
                 configured substituters can provide it.\n{}",
                String::from_utf8_lossy(&o.stderr).trim_end()
            ),
        ),
        Err(e) => out.err(ExitKind::Api, format!("Failed to run nix-store: {e}")),
    }
}

struct CacheSource {
    url: String,
    public_key: Option<String>,
    netrc: Option<tempfile::NamedTempFile>,
}

async fn cache_source(
    client: &connector::Client,
    started: &DispatchResponse,
    out: Output,
) -> Option<CacheSource> {
    let Some(cache) = started.cache.as_deref() else {
        out.human("Project has no cache; using local substituters only.");
        return None;
    };

    let base = server_base(out);
    Some(CacheSource {
        url: format!("{}/cache/{}", base.trim_end_matches('/'), cache),
        public_key: client.caches().public_key(cache).await.ok(),
        netrc: private_cache_netrc(client, cache, &base, out).await,
    })
}

/// The Nix client is downloading the closure itself. A daemon is ignoring the substituters and the
/// netrc of a user it is not trusting, but it is accepting paths signed by a key it trusts.
async fn copy_from_cache(cache: &CacheSource, paths: &[String]) -> Result<(), String> {
    let mut cmd = tokio::process::Command::new("nix");
    cmd.args([
        "--extra-experimental-features",
        "nix-command",
        "copy",
        "--from",
        &cache.url,
    ]);
    cmd.args(paths);
    if let Some(netrc) = &cache.netrc {
        cmd.args(["--option", "netrc-file"]).arg(netrc.path());
    }

    match cmd.output().await {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim_end().to_owned()),
        Err(e) => Err(format!("Failed to run nix: {e}")),
    }
}

fn untrusted_copy_message(paths: &[String], stderr: &str, public_key: Option<&str>) -> String {
    let path = paths.join(", ");
    match public_key {
        Some(key) if stderr.contains("lacks a signature by a trusted key") => format!(
            "Could not copy {path} from the gradient cache: the local Nix daemon does not trust \
             its signing key. Add `{key}` to `trusted-public-keys` in nix.conf, or add this \
             user to `trusted-users`."
        ),
        _ => format!("Could not copy {path} from the gradient cache.\n{stderr}"),
    }
}

async fn private_cache_netrc(
    client: &connector::Client,
    cache: &str,
    server: &str,
    out: Output,
) -> Option<tempfile::NamedTempFile> {
    if client.caches().get(cache).await.is_ok_and(|c| c.public) {
        return None;
    }
    let token = saved_login_for_invocation().token()?;
    let host = crate::netrc::machine_host(server);
    let file = crate::netrc::temp_file(&host, &token)
        .unwrap_or_else(|e| out.err(ExitKind::Api, format!("Failed to write netrc: {e}")));
    Some(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;

    #[test]
    fn an_untrusted_signature_names_the_key_to_trust() {
        let stderr = "error: cannot add path '/nix/store/x-ollama' because it lacks a signature by a trusted key";
        let message =
            untrusted_copy_message(&["/nix/store/x-ollama".into()], stderr, Some("cache:abc="));
        assert!(message.contains("`cache:abc=`"), "{message}");
        assert!(message.contains("trusted-public-keys"), "{message}");
    }

    #[test]
    fn human_bytes_scales() {
        assert_eq!(human_bytes(512), "512 bytes");
        assert_eq!(human_bytes(208_685_264), "199.0 MiB (208685264 bytes)");
    }

    #[test]
    fn upload_error_413_is_actionable_and_hides_proxy_html() {
        let err = ConnectorError::Api {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            message: "<html><body>413 Request Entity Too Large</body></html>".to_string(),
        };
        let msg = upload_error_message(&err, 208_685_264, 53318, "acme");
        assert!(msg.contains("199.0 MiB"), "{msg}");
        assert!(msg.contains("53318 files"), "{msg}");
        assert!(
            msg.contains("GRADIENT_HTTP_MAX_SOURCE_UPLOAD_SIZE"),
            "{msg}"
        );
        assert!(
            !msg.contains("<html>"),
            "raw proxy HTML must be suppressed: {msg}"
        );
    }

    #[test]
    fn upload_error_400_includes_server_message() {
        let err = ConnectorError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "Failed to read nar: Error parsing `multipart/form-data` request".to_string(),
        };
        let msg = upload_error_message(&err, 1024, 3, "acme");
        assert!(msg.contains("HTTP 400"), "{msg}");
        assert!(msg.contains("multipart/form-data"), "{msg}");
    }

    #[test]
    fn upload_error_unauthorized_suggests_login() {
        let msg = upload_error_message(&ConnectorError::Unauthorized(None), 1024, 3, "acme");
        assert!(msg.contains("gradient login"), "{msg}");
    }
}
