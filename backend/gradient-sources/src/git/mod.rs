/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod allowlisted_git_smart_http_subtransport;
mod changed_paths;
mod checkout;
mod commit_info;
mod commit_pack_fetch;
mod context;
mod git_blocking_thread;
mod git_credentials;
mod git_network_limits;
mod git_repository_limits;
mod git_transport_registration;
mod github_read_token;
mod guarded_git_network_connections;
mod packet_line;
mod recheck_write_grant_creator_push_access;
mod remote;
mod remote_file_at_head;
mod repository_cache;
mod ssh;
mod submodules;
mod update_check;
mod url;

use crate::SourceError;
use context::TaskGitContext;
use gradient_db::DbContext;
use gradient_types::input::vec_to_hex;
use gradient_types::*;
use gradient_wire::types::CredentialScope;
use sea_orm::ConnectionTrait;
use tracing::instrument;

pub use allowlisted_git_smart_http_subtransport::decode_percent_encoded_url_user_or_password;
pub use changed_paths::ComparisonBaseCommit;
pub use checkout::{
    FetchedCommitInTemporaryBareRepository, SubmoduleFetch, checkout_commit, checkout_commit_into,
    commit_working_tree, fetch_commit_into_new_bare_temporary_repository, open_or_init_repo,
};
pub use commit_info::HeadCommit;
pub use context::{
    load_decrypted_project_git_https_credential, load_project_git_credentials_for_repository_url,
    load_project_https_git_credentials, repository_url_may_need_stored_credentials,
    save_observed_project_ssh_host_keys,
};
use git_blocking_thread::run_limited_git_network;
pub use git_blocking_thread::{check_caller_waiting, run_cancellable_git_operation};
pub use git_credentials::{GitOperationCredentials, HttpsGitCredential};
pub use git_repository_limits::RepositoryLimitExceeded;
pub(crate) use git_repository_limits::{MAX_DIRECTORY_DEPTH, UnpackedRepositoryTotals};
pub use git_transport_registration::initialize_libgit2_once;
pub use github_read_token::add_worker_read_credential;
pub use guarded_git_network_connections::set_default_git_http_client;
pub use recheck_write_grant_creator_push_access::recheck_task_write_access;
pub use remote::BranchHead;
pub use remote_file_at_head::FileAtHead;
pub use repository_cache::{FetchCache, RepositoryCache};

pub fn is_valid_branch_name(name: &str) -> bool {
    git2::Reference::is_valid_name(&format!("refs/heads/{name}"))
}
pub use ssh::{SshGitPrivateKeyKnownHostsAndObservations, fetch_ssh_host_key};
pub use update_check::{BranchCheckOutcome, TaskUpdateCheck};

#[instrument(skip_all, fields(task_id = %task.id, task_name = %task.name))]
pub async fn check_task_updates(
    ctx: &DbContext,
    task: &MTask,
    branch: Option<&str>,
) -> Result<TaskUpdateCheck, SourceError> {
    TaskGitContext::new(ctx, task)
        .await?
        .check_for_updates(branch)
        .await
}

#[instrument(skip_all, fields(task_id = %task.id, task_name = %task.name))]
pub async fn remote_branch_head(
    ctx: &DbContext,
    task: &MTask,
    branch: Option<&str>,
) -> Result<BranchHead, SourceError> {
    TaskGitContext::new(ctx, task)
        .await?
        .remote_head(branch)
        .await
}

pub async fn remote_default_branch(ctx: &DbContext, task: &MTask) -> Result<String, SourceError> {
    remote_branch_head(ctx, task, None)
        .await
        .map(|head| head.branch)
}

#[instrument(skip_all, fields(task_id = %task.id, task_name = %task.name))]
pub async fn remote_tag_commit(
    ctx: &DbContext,
    task: &MTask,
    tag: &str,
) -> Result<Vec<u8>, SourceError> {
    TaskGitContext::new(ctx, task)
        .await?
        .remote_tag_commit(tag)
        .await
}

#[instrument(skip_all, fields(task_id = %task.id, task_name = %task.name, commit_hash = %vec_to_hex(commit_hash)))]
pub async fn get_commit_info(
    ctx: &DbContext,
    task: &MTask,
    commit_hash: &[u8],
) -> Result<HeadCommit, SourceError> {
    TaskGitContext::new(ctx, task)
        .await?
        .commit_info(commit_hash)
        .await
}

#[instrument(skip_all, fields(task_id = %task.id, task_name = %task.name, head = %vec_to_hex(head)))]
pub async fn get_changed_file_path_pairs_between_commits(
    ctx: &DbContext,
    task: &MTask,
    base: ComparisonBaseCommit,
    head: &[u8],
    head_repository: Option<&str>,
) -> Result<Vec<String>, SourceError> {
    let head_repository_url = head_repository
        .map(str::parse::<RepositoryUrl>)
        .transpose()
        .map_err(SourceError::InvalidUrl)?;
    TaskGitContext::new(ctx, task)
        .await?
        .changed_paths(base, head.to_vec(), head_repository_url.as_ref())
        .await
}

#[instrument(skip_all, fields(task_id = %task.id, task_name = %task.name))]
pub async fn head_commit(
    ctx: &DbContext,
    task: &MTask,
    branch: Option<&str>,
) -> Result<(String, HeadCommit), SourceError> {
    TaskGitContext::new(ctx, task)
        .await?
        .head_commit(branch)
        .await
}

#[instrument(skip_all, fields(project_id = %task.project, file_name))]
pub async fn read_remote_file_at_head(
    ctx: &DbContext,
    task: &MTask,
    file_name: &str,
    max_bytes: usize,
) -> Result<FileAtHead, SourceError> {
    TaskGitContext::new(ctx, task)
        .await?
        .read_remote_file_at_head(file_name, max_bytes)
        .await
}

#[instrument(skip_all, fields(project_id = %project.id))]
pub async fn resolve_remote_ref(
    ctx: &DbContext,
    project: &MProject,
    url: &RepositoryUrl,
    ref_: Option<&str>,
    scope: Option<&CredentialScope>,
) -> Result<Vec<u8>, SourceError> {
    let credentials =
        load_project_git_credentials_for_repository_url(ctx, project, None, url, scope).await?;
    query_remote_ref_commit_and_save_host_keys(&ctx.worker_db, project.id, url, credentials, ref_)
        .await
}

async fn query_remote_ref_commit_and_save_host_keys<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    url: &RepositoryUrl,
    credentials: GitOperationCredentials,
    ref_: Option<&str>,
) -> Result<Vec<u8>, SourceError> {
    let (url, ref_, blocking_credentials) =
        (url.clone(), ref_.map(str::to_owned), credentials.clone());
    let commit = run_limited_git_network(project, move || {
        remote_ref_commit(&url, ref_.as_deref(), &blocking_credentials)
    })
    .await;
    save_observed_project_ssh_host_keys(
        db,
        project,
        credentials.ssh_git_private_key_and_known_hosts.as_ref(),
    )
    .await;
    commit
}

pub(crate) fn remote_ref_commit(
    url: &RepositoryUrl,
    ref_: Option<&str>,
    credentials: &GitOperationCredentials,
) -> Result<Vec<u8>, SourceError> {
    remote::fetch_ref_commit(url, credentials, ref_)
}

#[cfg(test)]
pub(crate) mod tests;
