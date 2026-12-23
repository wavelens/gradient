/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::build::result_link_name;
use crate::config::saved_login_for_invocation;
use crate::input::server_base;
use crate::output::{ExitKind, Output};
use connector::api::{ArtefactTree, DispatchResponse, OutputArtefacts};

/// The API is returning the prefix-free base form. An already-prefixed value is tolerated
/// during the transition.
fn full_store_path(output: &OutputArtefacts) -> String {
    if output.store_path.starts_with("/nix/store/") {
        output.store_path.clone()
    } else {
        format!("/nix/store/{}", output.store_path)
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

    #[test]
    fn an_untrusted_signature_names_the_key_to_trust() {
        let stderr = "error: cannot add path '/nix/store/x-ollama' because it lacks a signature by a trusted key";
        let message =
            untrusted_copy_message(&["/nix/store/x-ollama".into()], stderr, Some("cache:abc="));
        assert!(message.contains("`cache:abc=`"), "{message}");
        assert!(message.contains("trusted-public-keys"), "{message}");
    }
}
