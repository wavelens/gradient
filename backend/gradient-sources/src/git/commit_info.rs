/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::context::{TaskGitContext, save_observed_project_ssh_host_keys};
use super::git_blocking_thread::run_limited_git_network;
use super::git_credentials::{
    GitOperationCredentials, run_blocking_libgit2_operation_with_git_credentials,
};
use super::git_network_limits::{
    BlockingGitFetchOperationLimits,
    build_fetch_options_with_time_and_size_limits_and_optional_shallow,
};
use crate::SourceError;
use gradient_types::RepositoryUrl;
use gradient_types::input::vec_to_hex;
use tracing::{debug, instrument};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadCommit {
    pub hash: Vec<u8>,
    pub message: String,
    pub author_email: Option<String>,
    pub author_name: String,
}

pub(crate) fn fetch_commit(
    url: &RepositoryUrl,
    credentials: &GitOperationCredentials,
    refspec: &str,
) -> Result<HeadCommit, SourceError> {
    run_blocking_libgit2_operation_with_git_credentials(
        credentials,
        BlockingGitFetchOperationLimits::server_operation_limits(),
        || fetch_commit_into_temp_repo(url.git_connection_url(), refspec, read_head_commit),
    )
}

pub(super) fn git_error(error: git2::Error) -> SourceError {
    SourceError::GitCommandFailed {
        stderr: error.message().to_string(),
    }
}

pub(super) fn fetch_commit_into_temp_repo<T>(
    url: &str,
    refspec: &str,
    read: impl FnOnce(&git2::Repository, &git2::Commit<'_>) -> Result<T, SourceError>,
) -> Result<T, SourceError> {
    let temp_dir = tempfile::TempDir::new().map_err(|e| SourceError::FileRead {
        reason: e.to_string(),
    })?;
    let repo = git2::Repository::init_bare(temp_dir.path()).map_err(git_error)?;

    let mut fo = build_fetch_options_with_time_and_size_limits_and_optional_shallow(url, true);

    repo.remote_anonymous(url)
        .map_err(git_error)?
        .fetch(&[refspec], Some(&mut fo), None)
        .map_err(git_error)?;

    let commit = repo
        .revparse_single("FETCH_HEAD")
        .and_then(|o| o.peel_to_commit())
        .map_err(git_error)?;
    read(&repo, &commit)
}

fn read_head_commit(
    _repository: &git2::Repository,
    commit: &git2::Commit<'_>,
) -> Result<HeadCommit, SourceError> {
    Ok(HeadCommit {
        hash: commit.id().as_bytes().to_vec(),
        message: commit.message().unwrap_or("").trim().to_string(),
        author_email: commit.author().email().ok().map(|s| s.to_string()),
        author_name: commit.author().name().unwrap_or("").to_string(),
    })
}

pub(crate) fn head_refspec(branch: Option<&str>) -> String {
    branch.map_or_else(|| "HEAD".to_owned(), |b| format!("refs/heads/{b}"))
}

impl TaskGitContext<'_> {
    pub(super) async fn head_commit(
        &self,
        branch: Option<&str>,
    ) -> Result<(String, HeadCommit), SourceError> {
        let head = self.remote_head(branch).await?;
        let commit = self.fetch_commit(head_refspec(branch)).await?;
        Ok((head.branch, commit))
    }

    #[instrument(skip_all, fields(task_id = %self.task.id, task_name = %self.task.name, commit_hash = %vec_to_hex(commit_hash)))]
    pub(super) async fn commit_info(&self, commit_hash: &[u8]) -> Result<HeadCommit, SourceError> {
        debug!("Fetching commit info");
        self.fetch_commit(vec_to_hex(commit_hash)).await
    }

    async fn fetch_commit(&self, refspec: String) -> Result<HeadCommit, SourceError> {
        let url = self.repository.clone();
        let credentials = self.credentials.clone();

        let fetched = run_limited_git_network(self.task.project, move || {
            fetch_commit(&url, &credentials, &refspec)
        })
        .await;
        save_observed_project_ssh_host_keys(
            &self.ctx.worker_db,
            self.task.project,
            self.credentials
                .ssh_git_private_key_and_known_hosts
                .as_ref(),
        )
        .await;
        fetched
    }
}
