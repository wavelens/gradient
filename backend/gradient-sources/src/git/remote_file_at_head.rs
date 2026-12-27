/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::commit_info::{fetch_commit_into_temp_repo, git_error, head_refspec};
use super::context::{TaskGitContext, save_observed_project_ssh_host_keys};
use super::git_blocking_thread::run_limited_git_network;
use super::git_credentials::{
    GitOperationCredentials, run_blocking_libgit2_operation_with_git_credentials,
};
use super::git_network_limits::BlockingGitFetchOperationLimits;
use crate::SourceError;
use git2::{FileMode, ObjectType};
use gradient_types::RepositoryUrl;

#[derive(Debug)]
pub struct FileAtHead {
    pub branch: String,
    pub commit: Vec<u8>,
    pub contents: Result<Option<Vec<u8>>, SourceError>,
}

pub(super) fn read_remote_head_file_blocking(
    url: &RepositoryUrl,
    credentials: &GitOperationCredentials,
    branch: String,
    file_name: &str,
    max_bytes: usize,
) -> Result<FileAtHead, SourceError> {
    run_blocking_libgit2_operation_with_git_credentials(
        credentials,
        BlockingGitFetchOperationLimits::server_operation_limits(),
        || {
            fetch_commit_into_temp_repo(
                url.git_connection_url(),
                &head_refspec(Some(&branch)),
                None,
                |repository, commit| {
                    Ok(FileAtHead {
                        branch: branch.clone(),
                        commit: commit.id().as_bytes().to_vec(),
                        contents: read_top_level_file(repository, commit, file_name, max_bytes),
                    })
                },
            )
        },
    )
}

fn read_top_level_file(
    repository: &git2::Repository,
    commit: &git2::Commit<'_>,
    file_name: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, SourceError> {
    let tree = commit.tree().map_err(git_error)?;
    let Some(entry) = tree.get_name(file_name) else {
        return Ok(None);
    };
    let is_regular_file =
        entry.kind() == Some(ObjectType::Blob) && entry.filemode() != i32::from(FileMode::Link);
    if !is_regular_file {
        return Err(SourceError::NotRegularFile {
            path: file_name.to_owned(),
        });
    }
    let (size, _) = repository
        .odb()
        .and_then(|objects| objects.read_header(entry.id()))
        .map_err(git_error)?;
    if size > max_bytes {
        return Err(SourceError::FileTooLarge {
            path: file_name.to_owned(),
            max_bytes,
        });
    }
    let blob = repository.find_blob(entry.id()).map_err(git_error)?;
    Ok(Some(blob.content().to_vec()))
}

impl TaskGitContext<'_> {
    pub(super) async fn read_remote_file_at_head(
        &self,
        file_name: &str,
        max_bytes: usize,
    ) -> Result<FileAtHead, SourceError> {
        let head = self.remote_head(None).await?.branch;
        let branch = head.strip_prefix("refs/heads/").unwrap_or(&head).to_owned();
        let url = self.repository.clone();
        let credentials = self.credentials.clone();
        let file_name = file_name.to_owned();

        let file = run_limited_git_network(self.task.project, move || {
            read_remote_head_file_blocking(&url, &credentials, branch, &file_name, max_bytes)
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
        file
    }
}
