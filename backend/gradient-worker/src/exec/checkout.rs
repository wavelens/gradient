/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use git2::ErrorClass;
use gradient_sources::SubmoduleFetch;
use gradient_types::input::redact_credentials;
use gradient_types::{RepositoryLocation, RepositoryUrl};
use gradient_util::http_base_url::remove_user_name_and_password_from_urls_in_error_text;
use gradient_wire::types::JobContext;
use tokio_util::sync::CancellationToken;

use super::job::{STORE_DIR, StoreAccess};
use crate::executor::failure::BuildError;
use crate::executor::fetch::send_ssh_host_key_observations_or_log_warning;
use crate::proto::credentials::JobCredentials;
use crate::proto::job::JobUpdater;
use crate::proto::prefetch::{MissingInputs, SubstituteNotOnUpstream, ensure_path};

#[derive(Debug, PartialEq, Eq)]
pub enum WorkSource<'a> {
    StorePath {
        store_path: &'a str,
        base: Option<(RepositoryUrl, &'a str)>,
    },
    Git {
        url: RepositoryUrl,
        commit: &'a str,
        submodules: SubmoduleFetch,
    },
}

impl<'a> WorkSource<'a> {
    pub fn of(context: &'a JobContext) -> Result<Self, BuildError> {
        let location = RepositoryLocation::of(&context.repository);
        let clone_url = location.clone_url;
        if clone_url.starts_with(STORE_DIR) {
            let base = context
                .source_repository_commit
                .as_ref()
                .map(|base| Ok((parse_repository(&base.url)?, base.commit.as_str())))
                .transpose()?;
            return Ok(Self::StorePath {
                store_path: clone_url,
                base,
            });
        }
        Ok(Self::Git {
            url: parse_repository(&context.repository)?,
            commit: &context.commit,
            submodules: SubmoduleFetch::from_fetch_submodules(location.fetch_submodules),
        })
    }
}

fn parse_repository(repository: &str) -> Result<RepositoryUrl, BuildError> {
    repository
        .parse()
        .with_context(|| format!("job repository `{}`", redact_credentials(repository)))
        .map_err(BuildError::permanent)
}

pub async fn checkout_work(
    work: &Path,
    source: WorkSource<'_>,
    nix: &StoreAccess<'_>,
    credentials: &JobCredentials,
    updater: &mut JobUpdater,
) -> Result<String, BuildError> {
    match source {
        WorkSource::StorePath { store_path, base } => {
            let _root = nix.gcroots.add(store_path).await;
            ensure_path(nix.store, store_path, updater)
                .await
                .map_err(store_path_failure)?;
            checkout_uploaded_tree(work, store_path, base, credentials, updater)
                .await
                .map_err(checkout_failure)
        }
        WorkSource::Git {
            url,
            commit,
            submodules,
        } => clone_commit(work, url, commit, submodules, credentials, updater)
            .await
            .map(|()| commit.to_owned())
            .map_err(git_failure),
    }
}

async fn checkout_uploaded_tree(
    work: &Path,
    store_path: &str,
    base: Option<(RepositoryUrl, &str)>,
    credentials: &JobCredentials,
    updater: &mut JobUpdater,
) -> Result<String> {
    if let Some((url, commit)) = base {
        let shown_url = url.git_connection_url_for_log_without_username_password_and_query();
        if let Err(error) = clone_commit(
            work,
            url,
            commit,
            SubmoduleFetch::Skip,
            credentials,
            updater,
        )
        .await
        {
            let error =
                remove_user_name_and_password_from_urls_in_error_text(&format!("{error:#}"));
            updater
                .send_log_note(&format!(
                    "cannot clone commit {commit} from {shown_url}, so /work has the uploaded files without the history of that repository: {error}"
                ))
                .await;
            std::fs::remove_dir_all(work)
                .and_then(|()| std::fs::create_dir_all(work))
                .with_context(|| format!("empty {}", work.display()))?;
        }
    }
    let (from, to) = (PathBuf::from(store_path), work.to_path_buf());
    let stopped = CancellationToken::new();
    let _stop_when_dropped = stopped.clone().drop_guard();
    tokio::task::spawn_blocking(move || checkout_uploaded_tree_blocking(&from, &to, &stopped))
        .await
        .context("checkout task panicked")?
        .with_context(|| format!("check out {store_path} into the work directory"))
}

#[derive(Debug, thiserror::Error)]
#[error("The uploaded source has an entry `{0}` at its top level. Remove it from the upload.")]
struct GitEntryInSourceError(String);

fn checkout_uploaded_tree_blocking(
    from: &Path,
    to: &Path,
    stopped: &CancellationToken,
) -> Result<String> {
    reject_top_level_git_entry(from)?;
    let repo = gradient_sources::open_or_init_repo(to)?;
    remove_entries_except_git(to)?;
    copy_writable_tree(from, to, stopped)?;
    gradient_sources::commit_working_tree(&repo, "Files uploaded by gradient run")
}

fn reject_top_level_git_entry(uploaded: &Path) -> Result<()> {
    for entry in std::fs::read_dir(uploaded)? {
        let name = entry?.file_name();
        if name.eq_ignore_ascii_case(".git") {
            return Err(GitEntryInSourceError(name.to_string_lossy().into_owned()).into());
        }
    }
    Ok(())
}

fn remove_entries_except_git(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        match entry.file_type()?.is_dir() {
            true => std::fs::remove_dir_all(entry.path())?,
            false => std::fs::remove_file(entry.path())?,
        }
    }
    Ok(())
}

async fn clone_commit(
    work: &Path,
    url: RepositoryUrl,
    commit: &str,
    submodules: SubmoduleFetch,
    credentials: &JobCredentials,
    updater: &mut JobUpdater,
) -> Result<()> {
    let git_credentials = credentials.git_credentials_for_clone_and_fetch();
    let ssh = git_credentials.ssh_git_private_key_and_known_hosts.clone();
    let (dir, commit) = (work.to_path_buf(), commit.to_owned());
    let cloned = gradient_sources::run_cancellable_git_operation(move || {
        gradient_sources::checkout_commit_into(&dir, &url, &commit, submodules, &git_credentials)
    })
    .await
    .context("checkout task panicked")?;
    if let Some(ssh) = &ssh {
        send_ssh_host_key_observations_or_log_warning(updater, ssh).await;
    }
    cloned
}

fn copy_writable_tree(from: &Path, to: &Path, stopped: &CancellationToken) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        if stopped.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Job stopped during copy to work directory",
            ));
        }
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            std::fs::create_dir(&target)?;
            copy_writable_tree(&source, &target, stopped)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&source)?, &target)?;
        } else {
            std::fs::copy(&source, &target)?;
            let mut permissions = std::fs::metadata(&target)?.permissions();
            permissions.set_mode(permissions.mode() | 0o200);
            std::fs::set_permissions(&target, permissions)?;
        }
    }
    Ok(())
}

fn store_path_failure(error: anyhow::Error) -> BuildError {
    let missing_everywhere = error
        .chain()
        .any(|cause| cause.is::<MissingInputs>() || cause.is::<SubstituteNotOnUpstream>());
    match missing_everywhere {
        true => BuildError::permanent(error),
        false => BuildError::transient(error),
    }
}

fn checkout_failure(error: anyhow::Error) -> BuildError {
    match error.is::<GitEntryInSourceError>() {
        true => BuildError::permanent(error),
        false => BuildError::transient(error),
    }
}

fn git_failure(error: anyhow::Error) -> BuildError {
    let checkout_error_has_git_server_address_refused_by_admin_allowlist =
        error.chain().any(|cause| {
            matches!(
                cause.downcast_ref::<gradient_sources::SourceError>(),
                Some(gradient_sources::SourceError::GitServerAddressRefusedByAdminAllowlist { .. })
            )
        });
    let fails_on_every_worker = checkout_error_has_git_server_address_refused_by_admin_allowlist
        || error
            .chain()
            .any(|cause| cause.is::<gradient_sources::RepositoryLimitExceeded>())
        || error
            .chain()
            .find_map(|cause| cause.downcast_ref::<git2::Error>())
            .is_some_and(|git| {
                matches!(
                    git.class(),
                    ErrorClass::Invalid
                        | ErrorClass::Repository
                        | ErrorClass::Reference
                        | ErrorClass::Object
                        | ErrorClass::Odb
                )
            });
    match fails_on_every_worker {
        true => BuildError::permanent(error),
        false => BuildError::transient(error),
    }
}

#[cfg(test)]
mod tests {
    use gradient_sources::GitOperationCredentials;
    use gradient_util::http_validation::{
        UserUrlDestinationAllowlist, parse_and_check_allowed_outbound_url,
    };
    use gradient_wire::messages::BuildFailureKind;

    use super::*;

    const NO_COMMIT: &str = "0000000000000000000000000000000000000000";

    fn context(repository: &str, commit: &str) -> JobContext {
        JobContext {
            repository: repository.into(),
            commit: commit.into(),
            ..Default::default()
        }
    }

    #[test]
    fn an_uploaded_source_is_copied_from_the_store_and_a_repository_is_cloned() {
        let uploaded = context("/nix/store/aaaa-source", NO_COMMIT);
        assert_eq!(
            WorkSource::of(&uploaded).unwrap(),
            WorkSource::StorePath {
                store_path: "/nix/store/aaaa-source",
                base: None
            }
        );
        let based = JobContext {
            source_repository_commit: Some(gradient_wire::types::RepositoryCommit {
                url: "https://h/o/r".into(),
                commit: "abc123".into(),
            }),
            ..uploaded
        };
        assert_eq!(
            WorkSource::of(&based).unwrap(),
            WorkSource::StorePath {
                store_path: "/nix/store/aaaa-source",
                base: Some(("https://h/o/r".parse().unwrap(), "abc123"))
            }
        );
        let repository = context("https://h/o/r?dir=nix", "abc123");
        assert_eq!(
            WorkSource::of(&repository).unwrap(),
            WorkSource::Git {
                url: "https://h/o/r?dir=nix".parse().unwrap(),
                commit: "abc123",
                submodules: SubmoduleFetch::Skip,
            }
        );
        let with_submodules = context("https://h/o/r?submodules=1", "abc123");
        assert_eq!(
            WorkSource::of(&with_submodules).unwrap(),
            WorkSource::Git {
                url: "https://h/o/r?submodules=1".parse().unwrap(),
                commit: "abc123",
                submodules: SubmoduleFetch::Include,
            }
        );
    }

    #[test]
    fn exec_job_with_local_repository_directory_fails_permanently_without_checkout() {
        for repository in ["/srv/repo", "file:///srv/repo", "path:/srv/repo"] {
            let error = WorkSource::of(&context(repository, NO_COMMIT)).unwrap_err();
            assert_eq!(error.kind, BuildFailureKind::Permanent, "{repository}");
        }
    }

    #[test]
    fn cloning_a_directory_that_is_no_repository_fails_the_job() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("flake.nix"), "{}").unwrap();
        let work = tempfile::tempdir().unwrap();
        let error = gradient_sources::checkout_commit_into(
            work.path(),
            &RepositoryUrl::local_test_repository(source.path()),
            NO_COMMIT,
            SubmoduleFetch::Skip,
            &GitOperationCredentials::default(),
        )
        .unwrap_err();
        assert_eq!(git_failure(error).kind, BuildFailureKind::Permanent);
    }

    #[test]
    fn an_unreachable_remote_moves_the_job_to_another_worker() {
        let unreachable = git2::Error::new(
            git2::ErrorCode::GenericError,
            ErrorClass::Net,
            "failed to resolve address for gitea.example",
        );
        let error = anyhow::Error::new(unreachable).context("fetch commit abc from gitea.example");
        assert_eq!(git_failure(error).kind, BuildFailureKind::Transient);
    }

    #[test]
    fn a_repository_above_a_size_limit_fails_the_job() {
        let error = anyhow::Error::new(gradient_sources::RepositoryLimitExceeded(
            "too many submodules".into(),
        ))
        .context("check out submodule a");
        assert_eq!(git_failure(error).kind, BuildFailureKind::Permanent);
    }

    #[test]
    fn checkout_refused_by_git_server_address_allowlist_is_permanent_failure_with_refusal_text() {
        let public_only = gradient_util::http::HttpClientForUserSuppliedUrls::new(
            UserUrlDestinationAllowlist::default(),
        )
        .unwrap();
        let work = tempfile::tempdir().unwrap();
        let error = gradient_sources::checkout_commit_into(
            work.path(),
            &"git://127.0.0.1:9/repo".parse().unwrap(),
            NO_COMMIT,
            SubmoduleFetch::Skip,
            &GitOperationCredentials::default().with_guarded_http_client(public_only),
        )
        .unwrap_err();
        let refusal_text = parse_and_check_allowed_outbound_url(
            "http://127.0.0.1:9/repo",
            &UserUrlDestinationAllowlist::default(),
        )
        .unwrap_err()
        .to_string();

        let failure = git_failure(error);

        assert_eq!(
            (failure.kind, failure.source.to_string()),
            (BuildFailureKind::Permanent, refusal_text)
        );
    }

    #[test]
    fn a_source_missing_from_every_cache_fails_the_job() {
        let missing = anyhow::Error::new(MissingInputs(vec!["/nix/store/aaaa-source".into()]));
        assert_eq!(
            store_path_failure(missing).kind,
            BuildFailureKind::Permanent
        );
        let dropped = anyhow::anyhow!("connection reset by peer");
        assert_eq!(
            store_path_failure(dropped).kind,
            BuildFailureKind::Transient
        );
    }

    #[test]
    fn the_copied_store_tree_is_writable_and_keeps_its_links() {
        let store = tempfile::tempdir().unwrap();
        std::fs::create_dir(store.path().join("src")).unwrap();
        let file = store.path().join("src/main.rs");
        std::fs::write(&file, "fn main() {}").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::os::unix::fs::symlink("src/main.rs", store.path().join("link")).unwrap();
        let work = tempfile::tempdir().unwrap();

        copy_writable_tree(store.path(), work.path(), &CancellationToken::new()).unwrap();

        std::fs::write(work.path().join("src/main.rs"), "changed").unwrap();
        assert_eq!(
            std::fs::read_link(work.path().join("link")).unwrap(),
            PathBuf::from("src/main.rs")
        );
    }

    #[test]
    fn uploaded_files_replace_the_cloned_files_in_a_commit_on_top_of_the_base() {
        let work = tempfile::tempdir().unwrap();
        std::fs::write(work.path().join("flake.nix"), "{ }").unwrap();
        std::fs::write(work.path().join("removed-locally"), "x").unwrap();
        let base = gradient_sources::commit_working_tree(
            &gradient_sources::open_or_init_repo(work.path()).unwrap(),
            "base",
        )
        .unwrap();
        let store = tempfile::tempdir().unwrap();
        let edited = store.path().join("flake.nix");
        std::fs::write(&edited, "{ edited = true; }").unwrap();
        std::fs::set_permissions(&edited, std::fs::Permissions::from_mode(0o444)).unwrap();

        let start =
            checkout_uploaded_tree_blocking(store.path(), work.path(), &CancellationToken::new())
                .unwrap();

        let repo = git2::Repository::open(work.path()).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(head.id().to_string(), start);
        assert_eq!(head.parent_id(0).unwrap().to_string(), base);
        assert!(!work.path().join("removed-locally").exists());
        assert!(repo.statuses(None).unwrap().is_empty());
        std::fs::write(work.path().join("flake.nix"), "changed by the job").unwrap();
    }

    #[test]
    fn uploaded_files_without_base_become_a_repository_of_their_own() {
        let work = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        std::fs::write(store.path().join("flake.nix"), "{ }").unwrap();

        let start =
            checkout_uploaded_tree_blocking(store.path(), work.path(), &CancellationToken::new())
                .unwrap();

        let repo = git2::Repository::open(work.path()).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!((head.id().to_string(), head.parent_count()), (start, 0));
    }

    #[test]
    fn uploaded_git_directory_fails_the_job_and_reads_no_file_of_the_worker() {
        let worker_files = tempfile::tempdir().unwrap();
        std::fs::write(worker_files.path().join("token"), "worker file").unwrap();
        for name in [".git", ".Git"] {
            let store = tempfile::tempdir().unwrap();
            let uploaded = git2::Repository::init(store.path()).unwrap();
            uploaded
                .config()
                .unwrap()
                .set_str("core.worktree", worker_files.path().to_str().unwrap())
                .unwrap();
            if name != ".git" {
                std::fs::rename(store.path().join(".git"), store.path().join(name)).unwrap();
            }
            let work = tempfile::tempdir().unwrap();

            let error = checkout_uploaded_tree_blocking(
                store.path(),
                work.path(),
                &CancellationToken::new(),
            )
            .context("check out")
            .unwrap_err();

            assert_eq!(checkout_failure(error).kind, BuildFailureKind::Permanent);
            assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn a_stopped_job_copies_nothing_more() {
        let store = tempfile::tempdir().unwrap();
        std::fs::write(store.path().join("big.bin"), "x").unwrap();
        let work = tempfile::tempdir().unwrap();
        let stopped = CancellationToken::new();
        stopped.cancel();

        let error = copy_writable_tree(store.path(), work.path(), &stopped).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert!(!work.path().join("big.bin").exists());
    }
}
