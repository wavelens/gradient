/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::attr_spec;
use crate::commands::poll_evaluation_until_finished::poll_evaluation_until_terminal;
use crate::commands::source_upload::start_via_nar;
use crate::error::CliError;
use crate::input::{client_from_config, selected_project};
use crate::output::{ExitKind, Output};
use connector::ConnectorError;
#[cfg(not(feature = "nix"))]
use connector::api::ArtefactTree;
use connector::api::{
    BaseCommitRequest, DispatchResponse, EvaluationStatus, InputOverrideBody, RunOptions,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(crate) struct BuildParams {
    pub target: Option<String>,
    pub system: Option<String>,
    pub overrides: Vec<(String, String)>,
    pub run: Option<RunOptions>,
}

pub async fn handle_build(
    params: BuildParams,
    background: bool,
    quiet: bool,
    no_link: bool,
    out: Output,
) {
    let (client, started) = submit_build_request(params, quiet, out).await;
    let evaluation = started.evaluation.to_string();

    out.ok(&started);
    if background || quiet {
        out.human(evaluation.clone());
    } else {
        out.human(format!("Evaluation: {}", evaluation));
        out.human(format!("Task:    {}", started.task));
        out.human(format!("Commit:     {}", started.commit));
        out.human("Streaming evaluation logs...");
    }
    if background {
        return;
    }

    if let Err(e) = crate::commands::logstream::stream_eval_logs(&client, &evaluation, out).await {
        out.fail(e);
    }

    let eval = poll_evaluation_until_terminal(&client, &evaluation, None, |_| {})
        .await
        .unwrap_or_else(|e| out.fail(e));
    if let Some(failure) = failure_message(eval.status, eval.error.as_deref()) {
        out.err(ExitKind::Api, failure);
    }

    if no_link {
        return;
    }

    let tree = client
        .evals()
        .artefacts(&evaluation)
        .await
        .unwrap_or_else(|e| out.err(ExitKind::Api, format!("Could not fetch artefacts: {e}")));

    #[cfg(feature = "nix")]
    crate::commands::build_nix::link_results(&client, &started, &tree, out).await;
    #[cfg(not(feature = "nix"))]
    download_result_dirs(&client, &tree, out).await;
}

pub(crate) async fn submit_build_request(
    mut params: BuildParams,
    quiet: bool,
    out: Output,
) -> (connector::Client, DispatchResponse) {
    // A missing server or session must surface before the project check. An unconfigured first
    // invocation then points at `gradient login` (#498).
    let client = client_from_config(out);
    if let Err(ConnectorError::Unauthorized(_)) = client.user().get().await {
        out.fail(CliError::NotLoggedIn);
    }

    let project = selected_project(out);

    let cwd = std::env::current_dir().unwrap_or_else(|e| {
        out.err(
            ExitKind::Api,
            format!("Failed to read current directory: {}", e),
        );
    });

    let repo = git2::Repository::discover(&cwd).unwrap_or_else(|e| {
        out.err(ExitKind::Api, format!("Not in a git repository: {}", e));
    });

    let workdir = repo.workdir().map(Path::to_path_buf).unwrap_or_else(|| {
        out.err(ExitKind::Api, "Bare repositories are not supported.");
    });

    if params.run.is_some() && !attr_spec::has_flake_nix(&workdir) {
        out.err(
            ExitKind::Usage,
            "This repository has no flake.nix, so it has no apps to run. Run gradient build to build legacyPackages.<system>.<name> from default.nix or hydraJobs.<system>.<name> from release.nix.",
        );
    }

    params.target = params.target.take().map(|raw| {
        let system = params
            .system
            .clone()
            .unwrap_or_else(attr_spec::default_nix_system);
        let category = match params.run {
            Some(_) => "apps",
            None => attr_spec::flake_output_category(&workdir),
        };
        let normalized = normalize_target(&raw, &system, category);
        if !quiet && normalized != raw {
            out.progress(format!("Building '{}' (from '{}')", normalized, raw));
        }
        normalized
    });

    let index = repo.index().unwrap_or_else(|e| {
        out.err(ExitKind::Api, format!("Failed to read git index: {}", e));
    });

    let repo_root = workdir.canonicalize().unwrap_or_else(|e| {
        out.err(
            ExitKind::Api,
            format!("Failed to resolve repository directory: {e}"),
        );
    });

    let tracked: HashSet<PathBuf> = index
        .iter()
        .map(|entry| PathBuf::from(String::from_utf8_lossy(&entry.path).into_owned()))
        .collect();
    let mut entries: Vec<TrackedFile> = Vec::new();
    for entry in index.iter() {
        let path = match String::from_utf8(entry.path.clone()) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let abs = workdir.join(&path);
        match check_tracked_path_within_repo_root(&repo_root, &tracked, &abs) {
            GitIndexPathUploadCheckResult::UploadFile => entries.push(TrackedFile { path, abs }),
            GitIndexPathUploadCheckResult::GitIndexPathDoesNotExistInWorkingTree => {
                out.progress(format!("Skip {path}: deleted in the working tree."))
            }
            GitIndexPathUploadCheckResult::SymlinkTargetNotTracked(target) => out.progress(format!(
                "Skip {path}: it points to {target} through a symlink and git does not track that file.",
                target = target.display()
            )),
            GitIndexPathUploadCheckResult::PathNotUploadableFile => out.progress(format!(
                "Skip {path}: not a regular file (directory symlink, git submodule, or broken symlink)."
            )),
            GitIndexPathUploadCheckResult::SymlinkTargetOutsideRepository(target) => out.err(
                ExitKind::Usage,
                format!(
                    "Refuse to upload {path}: it points to {target} through a symlink, outside the repository.",
                    target = target.display()
                ),
            ),
        }
    }

    entries.dedup_by(|entry, previous| entry.path == previous.path);
    if entries.is_empty() {
        out.err(ExitKind::Api, "No tracked files to upload.");
    }
    if let Some(warning) = warn_filtered_files(&repo, &entries) {
        out.progress(warning);
    }

    let source = find_remote_commit_and_url(&repo);
    let started = start_via_nar(&client, &project, &entries, &params, source, quiet, out).await;
    (client, started)
}

fn warn_filtered_files(repo: &git2::Repository, entries: &[TrackedFile]) -> Option<String> {
    const NAMED_PATHS: usize = 10;
    let filtered: Vec<&str> = entries
        .iter()
        .map(|entry| entry.path.as_str())
        .filter(|path| {
            let filter = repo.get_attr(
                Path::new(path),
                "filter",
                git2::AttrCheckFlags::FILE_THEN_INDEX,
            );
            matches!(
                filter.map(git2::AttrValue::from_string),
                Ok(git2::AttrValue::String(_))
            )
        })
        .collect();
    let count = filtered.len();
    if count == 0 {
        return None;
    }

    let mut paths = filtered[..count.min(NAMED_PATHS)].join(", ");
    if count > NAMED_PATHS {
        paths.push_str(&format!(", +{}", count - NAMED_PATHS));
    }
    Some(format!(
        "Warning: git filters from .gitattributes affect {count} files. The upload includes decrypted or expanded content from the working tree: {paths}"
    ))
}

pub(crate) fn failure_message(status: EvaluationStatus, error: Option<&str>) -> Option<String> {
    if status == EvaluationStatus::Completed {
        return None;
    }

    let status = format!("Build did not complete (status: {status}).");
    Some(match error.filter(|s| !s.is_empty()) {
        Some(error) => format!("Evaluation error: {error}\n{status}"),
        None => status,
    })
}

fn find_remote_commit_and_url(repo: &git2::Repository) -> Option<BaseCommitRequest> {
    let head = repo.head().ok()?;
    let local = head.peel_to_commit().ok()?.id();
    let upstream = head.name().ok().and_then(|branch| {
        let remote = repo.branch_upstream_remote(branch).ok()?;
        let tracking = repo.branch_upstream_name(branch).ok()?;
        Some((
            remote.as_str().ok()?.to_owned(),
            tracking.as_str().ok()?.to_owned(),
        ))
    });
    let (remote, tracking) =
        upstream.unwrap_or_else(|| ("origin".to_owned(), "refs/remotes/origin/HEAD".to_owned()));
    let remote_commit = repo.refname_to_id(&tracking).ok()?;
    let commit = repo.merge_base(local, remote_commit).ok()?;
    let remote = repo.find_remote(&remote).ok()?;
    let url = remote
        .url()
        .ok()
        .filter(|url| is_accepted_remote_url(url))?;
    Some(BaseCommitRequest {
        repository: strip_url_credentials(url),
        commit: commit.to_string(),
    })
}

fn is_accepted_remote_url(url: &str) -> bool {
    match url.split_once("://") {
        Some((scheme, _)) => matches!(scheme, "https" | "http" | "ssh" | "git"),
        None => url.split_once(':').is_some_and(|(user_and_host, _)| {
            user_and_host.contains('@') && !user_and_host.contains('/')
        }),
    }
}

fn strip_url_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    if !matches!(scheme, "http" | "https") {
        return url.to_owned();
    }
    let authority = &rest[..rest.find('/').unwrap_or(rest.len())];
    match authority.rfind('@') {
        Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
        None => url.to_owned(),
    }
}

pub(crate) fn input_overrides_to_body(overrides: &[(String, String)]) -> Vec<InputOverrideBody> {
    overrides
        .iter()
        .map(|(input_name, url)| InputOverrideBody {
            input_name: input_name.clone(),
            url: url.clone(),
        })
        .collect()
}

pub(crate) fn result_link_name(index: usize) -> String {
    match index {
        0 => "result".to_owned(),
        n => format!("result-{n}"),
    }
}

/// The flake ref is always the uploaded repo. A leading local ref before `#` is dropped, and a bare
/// attr is qualified like `nix build`.
fn normalize_target(raw: &str, system: &str, category: &str) -> String {
    raw.split(',')
        .map(|pat| normalize_installable(pat.trim(), system, category))
        .collect::<Vec<_>>()
        .join(",")
}

fn normalize_installable(pat: &str, system: &str, category: &str) -> String {
    let (excl, body) = pat.strip_prefix('!').map(|r| ("!", r)).unwrap_or(("", pat));

    match body.split_once('#') {
        Some(("" | "." | "./", attr)) => {
            attr_spec::qualify_attr(&format!("{excl}{attr}"), system, category)
        }
        _ => pat.to_string(),
    }
}

const REMOTE_OVERRIDE_SCHEMES: &[&str] = &[
    "github:",
    "gitlab:",
    "sourcehut:",
    "git+ssh://",
    "git+https://",
    "git+http://",
    "git://",
    "https://",
    "http://",
    "flake:",
];

pub(crate) fn parse_overrides(raw: &[String]) -> Result<Vec<(String, String)>, String> {
    let (pairs, []) = raw.as_chunks::<2>() else {
        return Err("--override-input needs INPUT and FLAKE".into());
    };
    let mut out = Vec::with_capacity(pairs.len());
    for [name, ref_] in pairs {
        let (name, ref_) = (name.clone(), ref_.clone());
        let mut name_chars = name.chars();
        let name_ok = matches!(name_chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
            && name_chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !name_ok {
            return Err(format!(
                "override-input '{name}': input name must match ^[A-Za-z_][A-Za-z0-9_-]*$"
            ));
        }

        let ok = REMOTE_OVERRIDE_SCHEMES.iter().any(|s| ref_.starts_with(s))
            || ref_.starts_with("path:/nix/store/");
        if !ok {
            return Err(format!(
                "override-input '{name}': '{ref_}' is not a remote flake ref. \
                 gradient build evaluates on the server, so local paths are not \
                 supported; use github:/gitlab:/git+ssh://flake:/path:/nix/store/... ."
            ));
        }
        out.push((name, ref_));
    }
    Ok(out)
}

#[cfg(not(feature = "nix"))]
async fn download_result_dirs(client: &connector::Client, tree: &ArtefactTree, out: Output) {
    if tree.entry_points.is_empty() {
        out.human("No outputs to download.");
        return;
    }

    let mut failed = 0;
    for (index, ep) in tree.entry_points.iter().enumerate() {
        failed += download_result_dir(client, ep, Path::new(&result_link_name(index)), out).await;
    }
    if failed > 0 {
        out.err(
            ExitKind::Api,
            format!("Failed to download {failed} build results."),
        );
    }
}

#[cfg(not(feature = "nix"))]
async fn download_result_dir(
    client: &connector::Client,
    ep: &connector::api::EntryPointArtefacts,
    dir: &Path,
    out: Output,
) -> usize {
    use crate::commands::download::product_filename;
    use crate::download_file_path_and_write::{
        DownloadDestination, checked_file_path_in_directory_from_server_file_name,
        create_download_directory_or_verify_existing_directory,
        write_downloaded_byte_chunks_to_destination,
    };

    let dir_name = dir.display();
    if let Err(e) = create_download_directory_or_verify_existing_directory(dir) {
        out.progress(e.to_string());
        return 1;
    }
    let mut wrote = 0usize;
    let mut failed = 0usize;
    for output in &ep.outputs {
        for product in &output.products {
            let name = product_filename(product);
            let dest = match checked_file_path_in_directory_from_server_file_name(dir, &name) {
                Ok(dest) => dest,
                Err(e) => {
                    out.progress(e.to_string());
                    failed += 1;
                    continue;
                }
            };
            let chunks = match client
                .builds()
                .download_file(&ep.build_id.to_string(), &name)
                .await
            {
                Ok(chunks) => chunks,
                Err(e) => {
                    out.progress(format!("Failed to download {}: {}", name, e));
                    failed += 1;
                    continue;
                }
            };
            let destination = DownloadDestination::FileInServerNamedDirectory {
                path: dest,
                replace_existing: true,
            };
            if let Err(e) = write_downloaded_byte_chunks_to_destination(chunks, &destination).await
            {
                out.progress(format!("Failed to download {}: {}", name, e));
                failed += 1;
                continue;
            }
            wrote += 1;
        }
    }

    if wrote == 0 && failed == 0 {
        out.human(format!(
            "No build products of {} to place in {dir_name}/.",
            ep.attr
        ));
    } else if wrote > 0 {
        out.human(format!(
            "Wrote {wrote} product(s) of {} to {dir_name}/",
            ep.attr
        ));
    }
    failed
}

pub(crate) struct TrackedFile {
    pub(crate) path: String,
    pub(crate) abs: PathBuf,
}

#[derive(Debug, PartialEq)]
enum GitIndexPathUploadCheckResult {
    UploadFile,
    GitIndexPathDoesNotExistInWorkingTree,
    PathNotUploadableFile,
    SymlinkTargetOutsideRepository(PathBuf),
    SymlinkTargetNotTracked(PathBuf),
}

fn check_tracked_path_within_repo_root(
    repo_root: &Path,
    tracked: &HashSet<PathBuf>,
    abs: &Path,
) -> GitIndexPathUploadCheckResult {
    let Ok(metadata) = abs.symlink_metadata() else {
        return GitIndexPathUploadCheckResult::GitIndexPathDoesNotExistInWorkingTree;
    };
    if !metadata.is_file() && !metadata.is_symlink() {
        return GitIndexPathUploadCheckResult::PathNotUploadableFile;
    }
    let Ok(target) = abs.canonicalize() else {
        return GitIndexPathUploadCheckResult::PathNotUploadableFile;
    };
    match target.strip_prefix(repo_root) {
        Err(_) => GitIndexPathUploadCheckResult::SymlinkTargetOutsideRepository(target),
        Ok(_) if !target.is_file() => GitIndexPathUploadCheckResult::PathNotUploadableFile,
        Ok(path) if tracked.contains(path) => GitIndexPathUploadCheckResult::UploadFile,
        Ok(_) => GitIndexPathUploadCheckResult::SymlinkTargetNotTracked(target),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GitIndexPathUploadCheckResult, TrackedFile, check_tracked_path_within_repo_root,
        failure_message, find_remote_commit_and_url, is_accepted_remote_url, normalize_installable,
        normalize_target, result_link_name, strip_url_credentials, warn_filtered_files,
    };
    use connector::api::EvaluationStatus;
    use std::collections::HashSet;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    fn commit_file(repo: &git2::Repository, name: &str) -> git2::Oid {
        std::fs::write(repo.workdir().unwrap().join(name), name).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new(name)).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = git2::Signature::now("test", "test@example.com").unwrap();
        let parents: Vec<_> = repo
            .head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .into_iter()
            .collect();
        let parents: Vec<_> = parents.iter().collect();
        repo.commit(Some("HEAD"), &signature, &signature, name, &tree, &parents)
            .unwrap()
    }

    #[test]
    fn the_base_commit_is_the_last_commit_shared_with_the_remote() {
        let origin_dir = tempfile::tempdir().unwrap();
        let origin = git2::Repository::init(origin_dir.path()).unwrap();
        let pushed = commit_file(&origin, "pushed");
        let clone_dir = tempfile::tempdir().unwrap();
        let origin_url = origin_dir.path().to_str().unwrap();
        let clone = git2::Repository::clone(origin_url, clone_dir.path()).unwrap();
        commit_file(&clone, "local");
        assert!(find_remote_commit_and_url(&clone).is_none());

        clone
            .remote_set_url("origin", "https://user:token@example.com/o/r.git")
            .unwrap();
        let base = find_remote_commit_and_url(&clone).unwrap();

        assert_eq!(base.commit, pushed.to_string());
        assert_eq!(base.repository, "https://example.com/o/r.git");
    }

    #[test]
    fn only_remote_urls_the_server_accepts_are_sent() {
        for url in [
            "https://example.com/o/r.git",
            "ssh://git@example.com/o/r.git",
            "git://example.com/o/r.git",
            "git@example.com:o/r.git",
        ] {
            assert!(is_accepted_remote_url(url), "{url}");
        }
        for url in [
            "/srv/repo",
            "../upstream",
            "file:///srv/repo",
            "example.com:o/r.git",
            "./a@b:c",
        ] {
            assert!(!is_accepted_remote_url(url), "{url}");
        }
    }

    #[test]
    fn a_repository_without_remote_has_no_base_commit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        assert!(find_remote_commit_and_url(&repo).is_none());
        commit_file(&repo, "local");
        assert!(find_remote_commit_and_url(&repo).is_none());
    }

    #[test]
    fn credentials_are_removed_from_http_remote_urls_only() {
        assert_eq!(
            strip_url_credentials("https://user:token@example.com/o/r.git"),
            "https://example.com/o/r.git"
        );
        assert_eq!(
            strip_url_credentials("https://example.com/a@b/r.git"),
            "https://example.com/a@b/r.git"
        );
        assert_eq!(
            strip_url_credentials("ssh://git@example.com/o/r.git"),
            "ssh://git@example.com/o/r.git"
        );
        assert_eq!(
            strip_url_credentials("git@example.com:o/r.git"),
            "git@example.com:o/r.git"
        );
    }

    #[test]
    fn tracked_paths_upload_only_files_inside_the_repository() {
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("id_ed25519");
        std::fs::write(&secret, "key").unwrap();

        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().canonicalize().unwrap();
        std::fs::write(root.join("flake.nix"), "{}").unwrap();
        std::fs::create_dir(root.join("lib")).unwrap();
        symlink("flake.nix", root.join("in-repo-link")).unwrap();
        symlink(&secret, root.join("leaking-link")).unwrap();
        symlink("lib", root.join("directory-link")).unwrap();
        symlink("gone", root.join("broken-link")).unwrap();
        std::fs::write(root.join(".env"), "secret").unwrap();
        symlink("../.env", root.join("lib/untracked-link")).unwrap();

        let tracked = HashSet::from([PathBuf::from("flake.nix")]);
        let check =
            |name: &str| check_tracked_path_within_repo_root(&root, &tracked, &root.join(name));
        assert_eq!(
            check("lib/untracked-link"),
            GitIndexPathUploadCheckResult::SymlinkTargetNotTracked(root.join(".env"))
        );
        assert_eq!(
            check("flake.nix"),
            GitIndexPathUploadCheckResult::UploadFile
        );
        assert_eq!(
            check("in-repo-link"),
            GitIndexPathUploadCheckResult::UploadFile
        );
        assert_eq!(
            check("leaking-link"),
            GitIndexPathUploadCheckResult::SymlinkTargetOutsideRepository(
                secret.canonicalize().unwrap()
            )
        );
        assert_eq!(
            check("directory-link"),
            GitIndexPathUploadCheckResult::PathNotUploadableFile
        );
        assert_eq!(
            check("lib"),
            GitIndexPathUploadCheckResult::PathNotUploadableFile
        );
        assert_eq!(
            check("broken-link"),
            GitIndexPathUploadCheckResult::PathNotUploadableFile
        );
        assert_eq!(
            check("deleted.nix"),
            GitIndexPathUploadCheckResult::GitIndexPathDoesNotExistInWorkingTree
        );
    }

    #[test]
    fn files_with_a_git_filter_are_named_before_the_upload() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        std::fs::write(
            dir.path().join(".gitattributes"),
            "secrets/* filter=git-crypt\nsecrets/plain -filter\n",
        )
        .unwrap();
        let entries = ["flake.nix", "secrets/key", "secrets/plain"].map(|path| TrackedFile {
            path: path.to_owned(),
            abs: dir.path().join(path),
        });

        assert_eq!(warn_filtered_files(&repo, &entries[..1]), None);
        let warning = warn_filtered_files(&repo, &entries).unwrap();
        assert!(warning.ends_with(": secrets/key"), "{warning}");
    }

    #[test]
    fn only_a_completed_evaluation_succeeds() {
        assert_eq!(failure_message(EvaluationStatus::Completed, None), None);
        for status in [EvaluationStatus::Failed, EvaluationStatus::Aborted] {
            assert!(failure_message(status, None).is_some(), "{status}");
        }
    }

    #[test]
    fn failure_message_carries_the_evaluation_error() {
        let message = failure_message(EvaluationStatus::Failed, Some("attr missing")).unwrap();
        assert!(message.contains("attr missing"), "{message}");
        assert!(message.contains("Failed"), "{message}");
    }

    #[cfg(not(feature = "nix"))]
    #[tokio::test]
    async fn test_build_does_not_write_downloaded_products_through_symlinked_result_directory() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/api/v1/builds/4c1f7a2e-8d3b-4e5a-b6c7-1f2e3d4c5b6a/download/git",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"payload".to_vec()))
            .mount(&server)
            .await;
        let client = connector::Client::builder()
            .base_url(server.uri())
            .token("test-token")
            .build()
            .unwrap();
        let entry_point: connector::api::EntryPointArtefacts =
            serde_json::from_value(serde_json::json!({
                "attr": "packages.x86_64-linux.cli",
                "derivation": "/nix/store/a.drv",
                "build_id": "4c1f7a2e-8d3b-4e5a-b6c7-1f2e3d4c5b6a",
                "outputs": [{
                    "name": "out",
                    "store_path": "/nix/store/a",
                    "products": [{
                        "id": "2c4e2b89-7b79-4a5a-b24f-0609f2f2f44a",
                        "type": "file",
                        "subtype": "",
                        "name": "default",
                        "path": "/p/git",
                        "size": 7
                    }]
                }]
            }))
            .unwrap();
        let checkout = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let result = checkout.path().join("result");
        symlink(outside.path(), &result).unwrap();

        let failed = super::download_result_dir(
            &client,
            &entry_point,
            &result,
            crate::output::Output::new(true),
        )
        .await;

        assert_eq!(failed, 1);
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn result_links_follow_nix_build_numbering() {
        let names: Vec<_> = (0..3).map(result_link_name).collect();
        assert_eq!(names, ["result", "result-1", "result-2"]);
    }

    #[test]
    fn parse_overrides_accepts_remote_refs() {
        let raw = vec![
            "nixpkgs".into(),
            "github:NixOS/nixpkgs/nixos-unstable".into(),
            "priv".into(),
            "git+ssh://git@h/x.git".into(),
        ];
        let out = super::parse_overrides(&raw).unwrap();
        assert_eq!(
            out,
            vec![
                (
                    "nixpkgs".into(),
                    "github:NixOS/nixpkgs/nixos-unstable".into()
                ),
                ("priv".into(), "git+ssh://git@h/x.git".into())
            ]
        );
    }

    #[test]
    fn parse_overrides_rejects_local_paths() {
        for bad in ["/home/u/np", "./np", "~/np", "np", "path:/home/u/np"] {
            let raw = vec!["nixpkgs".into(), bad.to_string()];
            assert!(
                super::parse_overrides(&raw).is_err(),
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn parse_overrides_accepts_store_path() {
        let raw = vec![
            "a".into(),
            "path:/nix/store/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-src".into(),
        ];
        assert!(super::parse_overrides(&raw).is_ok());
    }

    #[test]
    fn parse_overrides_rejects_bad_input_name() {
        for bad in ["1bad", "has space", "has.dot", ""] {
            let raw = vec![bad.to_string(), "github:x/y".into()];
            assert!(
                super::parse_overrides(&raw).is_err(),
                "name '{bad}' must be rejected"
            );
        }
    }

    #[test]
    fn bare_installable_qualifies_to_packages() {
        assert_eq!(
            normalize_installable(".#uxc", "x86_64-linux", "packages"),
            "packages.x86_64-linux.uxc"
        );
        assert_eq!(
            normalize_installable("#uxc", "aarch64-darwin", "packages"),
            "packages.aarch64-darwin.uxc"
        );
        assert_eq!(
            normalize_installable(".#", "x86_64-linux", "packages"),
            "packages.x86_64-linux.*"
        );
    }

    #[test]
    fn qualified_and_wildcard_targets_pass_through() {
        assert_eq!(
            normalize_installable("packages.x86_64-linux.*", "x86_64-linux", "packages"),
            "packages.x86_64-linux.*"
        );
        assert_eq!(
            normalize_installable("checks.x86_64-linux.*", "x86_64-linux", "packages"),
            "checks.x86_64-linux.*"
        );
        assert_eq!(normalize_installable("*", "x86_64-linux", "packages"), "*");
        assert_eq!(
            normalize_installable(".#packages.aarch64-linux.uxc", "x86_64-linux", "packages"),
            "packages.aarch64-linux.uxc"
        );
        assert_eq!(
            normalize_installable(".#nixosConfigurations.foo", "x86_64-linux", "packages"),
            "nixosConfigurations.foo"
        );
    }

    #[test]
    fn exclusions_and_comma_lists_preserved() {
        assert_eq!(
            normalize_installable("!.#uxc", "x86_64-linux", "packages"),
            "!packages.x86_64-linux.uxc"
        );
        assert_eq!(
            normalize_installable("!nixosConfigurations.foo", "x86_64-linux", "packages"),
            "!nixosConfigurations.foo"
        );
        assert_eq!(
            normalize_target(".#uxc,.#cli", "x86_64-linux", "packages"),
            "packages.x86_64-linux.uxc,packages.x86_64-linux.cli"
        );
    }

    #[test]
    fn run_targets_qualify_to_apps() {
        assert_eq!(
            normalize_target(".#default,.#frontend", "x86_64-linux", "apps"),
            "apps.x86_64-linux.default,apps.x86_64-linux.frontend"
        );
    }
}
