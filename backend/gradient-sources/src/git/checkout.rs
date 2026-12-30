/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::commit_pack_fetch::{CommitObjectsToSend, FetchRequest, fetch_commit_v2};
use super::git_credentials::{
    CURRENT_THREAD_GIT_TRANSPORT_ERROR, GitOperationCredentials, is_host_rate_limit_refused,
    run_blocking_libgit2_operation_with_git_credentials,
};
use super::git_network_limits::{
    BlockingGitFetchOperationLimits, blocking_git_fetch_limit_exceeded_reason_before_connect,
    build_fetch_options_with_time_and_size_limits_and_optional_shallow,
};
use super::git_repository_limits::{RepositoryLimitExceeded, UnpackedRepositoryTotals};
use super::repository_cache::FetchCache;
use super::submodules::{fetch_submodules_into_repository, list_submodules_in_tree};
use anyhow::{Context, Result};
use git2::{Commit, Direction, ObjectType, Oid, Remote, Repository, Tree};
use gradient_types::RepositoryUrl;
use gradient_types::input::redact_credentials;
use gradient_types::input::redact_credentials_in_text;
use gradient_util::http_base_url::upstream_cache_url_for_display_without_username_password_query_and_fragment;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use tempfile::TempDir;
use tracing::{debug, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmoduleFetch {
    Include,
    Skip,
}

impl SubmoduleFetch {
    pub fn from_fetch_submodules(fetch_submodules: bool) -> Self {
        match fetch_submodules {
            true => Self::Include,
            false => Self::Skip,
        }
    }
}

pub fn checkout_commit(
    url: &RepositoryUrl,
    commit: &str,
    submodules: SubmoduleFetch,
    credentials: &GitOperationCredentials,
) -> Result<TempDir> {
    let checkout = tempfile::Builder::new()
        .prefix("gradient-fetch-")
        .tempdir()
        .context("create the checkout directory")?;
    checkout_commit_into(checkout.path(), url, commit, submodules, credentials)?;
    Ok(checkout)
}

pub fn checkout_commit_into(
    dir: &Path,
    url: &RepositoryUrl,
    commit: &str,
    submodules: SubmoduleFetch,
    credentials: &GitOperationCredentials,
) -> Result<()> {
    run_blocking_libgit2_operation_with_git_credentials(
        credentials,
        BlockingGitFetchOperationLimits::ordinary_fetch_operation_limits(),
        || {
            check_out_into(
                dir,
                url,
                parse_commit(commit)?,
                submodules,
                1,
                &mut UnpackedRepositoryTotals::default(),
            )
        },
    )
}

pub struct FetchedCommitInTemporaryBareRepository {
    repository: Repository,
    commit: Oid,
    submodule_commits_by_path: BTreeMap<PathBuf, Oid>,
    _directory: TempDir,
}

impl FetchedCommitInTemporaryBareRepository {
    pub fn repository(&self) -> &Repository {
        &self.repository
    }

    pub fn fetched_commit_tree(&self) -> Result<Tree<'_>> {
        self.repository
            .find_commit(self.commit)
            .and_then(|commit| commit.tree())
            .context("read the tree of the fetched commit")
    }

    pub fn fetch_commit_tree(
        &self,
        url: &RepositoryUrl,
        commit: &str,
        credentials: &GitOperationCredentials,
    ) -> Result<Tree<'_>> {
        run_blocking_libgit2_operation_with_git_credentials(
            credentials,
            BlockingGitFetchOperationLimits::ordinary_fetch_operation_limits(),
            || {
                fetch_commit_by_object_id_from_url_into_repository(
                    &self.repository,
                    url.git_connection_url(),
                    parse_commit(commit)?,
                    None,
                )?
                .tree()
                .context("read the tree of the fetched commit")
            },
        )
    }

    pub fn submodule_commits_by_path(&self) -> &BTreeMap<PathBuf, Oid> {
        &self.submodule_commits_by_path
    }

    pub fn directory_tree_at_path(&self, directory: &Path) -> Result<Option<Tree<'_>>> {
        let mut tree = self.fetched_commit_tree()?;
        let mut walked = PathBuf::new();
        for component in directory.components() {
            let Component::Normal(name) = component else {
                return Ok(None);
            };
            walked.push(name);
            let Some((id, kind)) = name
                .to_str()
                .and_then(|name| tree.get_name(name))
                .map(|entry| (entry.id(), entry.kind()))
            else {
                return Ok(None);
            };
            tree = match (self.submodule_commits_by_path.get(&walked), kind) {
                (Some(commit), _) => self.repository.find_commit(*commit)?.tree()?,
                (None, Some(ObjectType::Tree)) => self.repository.find_tree(id)?,
                (None, _) => return Ok(None),
            };
        }
        Ok(Some(tree))
    }
}

pub fn fetch_commit_into_new_bare_temporary_repository(
    url: &RepositoryUrl,
    commit: &str,
    submodules: SubmoduleFetch,
    credentials: &GitOperationCredentials,
) -> Result<FetchedCommitInTemporaryBareRepository> {
    run_blocking_libgit2_operation_with_git_credentials(
        credentials,
        BlockingGitFetchOperationLimits::ordinary_fetch_operation_limits(),
        || {
            let parent = tempfile::env::temp_dir();
            fetch_commit_with_submodules_once(url, commit, submodules, &parent, None)
        },
    )
}

impl FetchCache {
    pub fn fetch_commit(
        &self,
        url: &RepositoryUrl,
        commit: &str,
        submodules: SubmoduleFetch,
        credentials: &GitOperationCredentials,
    ) -> Result<FetchedCommitInTemporaryBareRepository> {
        run_blocking_libgit2_operation_with_git_credentials(
            credentials,
            BlockingGitFetchOperationLimits::ordinary_fetch_operation_limits(),
            || {
                let fetch = |cache| {
                    let parent = self.root_directory();
                    fetch_commit_with_submodules_once(url, commit, submodules, parent, cache)
                };
                match fetch(Some(self)) {
                    Err(error)
                        if self.kept_repo_packs_linked()
                            && !error.is::<RepositoryLimitExceeded>()
                            && !is_host_rate_limit_refused()
                            && blocking_git_fetch_limit_exceeded_reason_before_connect()
                                .is_none() =>
                    {
                        CURRENT_THREAD_GIT_TRANSPORT_ERROR.take();
                        warn!(
                            %commit,
                            error = %redact_credentials_in_text(&format!("{error:#}")),
                            "A fetch that used kept repositories failed. The worker can repeat the fetch of the commit without the kept repositories."
                        );
                        let fetched = fetch(None)?;
                        self.remove_used_kept();
                        Ok(fetched)
                    }
                    result => result,
                }
            },
        )
    }
}

fn fetch_commit_with_submodules_once(
    url: &RepositoryUrl,
    commit: &str,
    submodules: SubmoduleFetch,
    parent: &Path,
    cache: Option<&FetchCache>,
) -> Result<FetchedCommitInTemporaryBareRepository> {
    let directory = tempfile::Builder::new()
        .prefix("gradient-fetch-bare-")
        .tempdir_in(parent)
        .context("create the bare repository directory")?;
    let oid = parse_commit(commit)?;
    let repository = Repository::init_bare(directory.path()).context("init the bare repository")?;
    let tree = fetch_commit_by_object_id_from_url_into_repository(
        &repository,
        url.git_connection_url(),
        oid,
        cache,
    )?
    .tree_id();
    let tree = repository
        .find_tree(tree)
        .context("read the tree of the fetched commit")?;
    let mut totals = UnpackedRepositoryTotals::default();
    let mut submodule_commits_by_path = BTreeMap::new();
    if submodules == SubmoduleFetch::Include {
        fetch_submodules_into_repository(
            &repository,
            &tree,
            url,
            cache,
            &mut totals,
            &mut submodule_commits_by_path,
        )?;
    }
    totals.add_tree_usage(&repository, &tree, &submodule_commits_by_path)?;
    drop(tree);
    Ok(FetchedCommitInTemporaryBareRepository {
        repository,
        commit: oid,
        submodule_commits_by_path,
        _directory: directory,
    })
}

fn parse_commit(commit: &str) -> Result<Oid> {
    Oid::from_str(commit).with_context(|| format!("invalid commit SHA: {commit}"))
}

pub(super) fn fetch_commit_by_object_id_from_url_into_repository<'repo>(
    repo: &'repo Repository,
    url: &str,
    oid: Oid,
    cache: Option<&FetchCache>,
) -> Result<Commit<'repo>> {
    let shown_url = redact_credentials(url);
    let request = FetchRequest {
        commit: oid,
        objects: CommitObjectsToSend::CommitAndFiles,
        cache,
    };
    let fetched = fetch_commit_v2(repo, url, &request)
        .with_context(|| format!("fetch commit {oid} from {shown_url}"))?;
    if !fetched {
        Origin::new(repo, url)
            .with_context(|| format!("invalid repository URL {shown_url}"))?
            .fetch_commit(oid)
            .with_context(|| format!("fetch commit {oid} from {shown_url}"))?;
    }
    repo.find_commit(oid)
        .with_context(|| format!("commit {oid} not in the fetch from {shown_url}"))
}

fn check_out_into(
    dir: &Path,
    url: &RepositoryUrl,
    oid: Oid,
    submodules: SubmoduleFetch,
    submodule_depth: usize,
    totals: &mut UnpackedRepositoryTotals,
) -> Result<()> {
    let repo = Repository::init(dir).context("init the checkout")?;
    let pinned = fetch_commit_by_object_id_from_url_into_repository(
        &repo,
        url.git_connection_url(),
        oid,
        None,
    )?;
    let tree = pinned.tree().context("read the tree of the commit")?;
    totals.add_tree_usage(&repo, &tree, &BTreeMap::new())?;
    let mut options = git2::build::CheckoutBuilder::new();
    options.force();
    repo.checkout_tree(pinned.as_object(), Some(&mut options))
        .context("check out the tree")?;
    repo.set_head_detached(oid)
        .context("point HEAD at the commit")?;
    if submodules == SubmoduleFetch::Skip {
        return Ok(());
    }
    for submodule in list_submodules_in_tree(&repo, &tree, url)? {
        totals.add_submodule(submodule_depth)?;
        check_out_into(
            &dir.join(&submodule.path),
            &submodule.url,
            submodule.commit,
            SubmoduleFetch::Include,
            submodule_depth + 1,
            totals,
        )
        .with_context(|| format!("check out submodule {}", submodule.path.display()))?;
    }

    Ok(())
}

pub fn open_or_init_repo(dir: &Path) -> Result<Repository> {
    match Repository::open(dir) {
        Ok(repo) => Ok(repo),
        Err(_) => Repository::init(dir).context("init the repository"),
    }
}

pub fn commit_working_tree(repo: &Repository, message: &str) -> Result<String> {
    let parent = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
    let mut index = repo.index().context("open the index")?;
    index.clear().context("clear the index")?;
    index
        .add_all(["*"], git2::IndexAddOption::FORCE, None)
        .context("stage the working tree")?;
    index.write().context("write the index")?;
    let tree = repo
        .find_tree(index.write_tree().context("write the tree")?)
        .context("read the written tree")?;
    if let Some(parent) = &parent
        && parent.tree_id() == tree.id()
    {
        return Ok(parent.id().to_string());
    }
    let time = git2::Time::new(parent.as_ref().map_or(0, |p| p.time().seconds()), 0);
    let author = git2::Signature::new("gradient", "gradient@localhost", &time)
        .context("create the commit author")?;
    let commit = repo
        .commit(
            None,
            &author,
            &author,
            message,
            &tree,
            &parent.iter().collect::<Vec<_>>(),
        )
        .context("commit the working tree")?;
    repo.set_head_detached(commit)
        .context("point HEAD at the commit")?;
    Ok(commit.to_string())
}

fn log_debug_fetch_by_commit_hash_refused_fetch_branches_instead_without_username_and_password(
    error: &git2::Error,
    url: &str,
) {
    let remote_url_without_user_password_and_query =
        upstream_cache_url_for_display_without_username_password_query_and_fragment(url)
            .map(|shown| shown.url);
    debug!(
        error = %redact_credentials_in_text(&error.to_string()),
        url = remote_url_without_user_password_and_query.as_deref(),
        "fetch by commit hash refused, fetching the branches"
    );
}

pub(super) struct Origin<'a> {
    remote: Remote<'a>,
    url: &'a str,
}

impl<'a> Origin<'a> {
    pub(super) fn new(repo: &'a Repository, url: &'a str) -> Result<Self, git2::Error> {
        let remote = repo.remote_anonymous(url)?;
        Ok(Self { remote, url })
    }

    pub(super) fn fetch_commit(&mut self, oid: Oid) -> Result<(), git2::Error> {
        if let Some(tip) = self.ref_pointing_at(oid)? {
            return self.fetch(&tip, true);
        }
        let Err(e) = self.fetch(&oid.to_string(), true) else {
            return Ok(());
        };
        log_debug_fetch_by_commit_hash_refused_fetch_branches_instead_without_username_and_password(
            &e, self.url,
        );
        self.fetch("+refs/heads/*:refs/remotes/origin/*", false)
    }

    fn ref_pointing_at(&mut self, oid: Oid) -> Result<Option<String>, git2::Error> {
        return_error_if_git_operation_limits_exceeded()?;
        self.remote.connect(Direction::Fetch)?;
        Ok(self
            .remote
            .list()?
            .iter()
            .find(|head| head.oid() == oid && !head.name().ends_with("^{}"))
            .map(|head| head.name().to_owned()))
    }

    pub(super) fn fetch(&mut self, refspec: &str, shallow: bool) -> Result<(), git2::Error> {
        return_error_if_git_operation_limits_exceeded()?;
        let mut options =
            build_fetch_options_with_time_and_size_limits_and_optional_shallow(self.url, shallow);
        self.remote.fetch(&[refspec], Some(&mut options), None)
    }
}

fn return_error_if_git_operation_limits_exceeded() -> Result<(), git2::Error> {
    match blocking_git_fetch_limit_exceeded_reason_before_connect() {
        Some(reason) => Err(git2::Error::from_str(reason)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn refused_fetch_by_commit_hash_debug_log_hides_user_name_and_password_from_url_and_error_text()
    {
        let log_output_temp_file = tempfile::NamedTempFile::new().unwrap();
        let captured_log_format_subscriber = tracing_subscriber::fmt()
            .with_writer(Arc::new(log_output_temp_file.reopen().unwrap()))
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .finish();
        let git_error_with_user_name_and_password_in_repository_url = git2::Error::from_str(
            "failed to fetch 'https://alice:s3cret@git.example.com/o/r': 401",
        );

        tracing::subscriber::with_default(captured_log_format_subscriber, || {
            log_debug_fetch_by_commit_hash_refused_fetch_branches_instead_without_username_and_password(
                &git_error_with_user_name_and_password_in_repository_url,
                "https://alice:s3cret@git.example.com/o/r",
            )
        });

        let captured_log_output_text =
            std::fs::read_to_string(log_output_temp_file.path()).unwrap();
        assert!(
            captured_log_output_text.contains("fetch by commit hash refused")
                && !captured_log_output_text.contains("alice")
                && !captured_log_output_text.contains("s3cret"),
            "Debug log lines for a refused fetch by commit hash show a username or password.: {captured_log_output_text}"
        );
    }
}
