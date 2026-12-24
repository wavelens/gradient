/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::git_credentials::{GitOperationCredentials, HttpsGitCredential};
use super::github_read_token::add_server_read_credential;
use super::ssh::SshGitPrivateKeyKnownHostsAndObservations;
use crate::SourceError;
use crate::flake_lock::lock::GITHUB_HOST;
use gradient_db::DbContext;
use gradient_db::project_git_https_credentials::{list, one_for_project_and_host};
use gradient_db::project_ssh_host_keys::{
    apply_project_ssh_host_key_observations, list_project_ssh_host_keys_for_git_connections,
};
use gradient_types::https_git_url_host::https_host_from_repository_url;
use gradient_types::input::check_repository_url_is_ssh;
use gradient_types::*;
use gradient_wire::types::CredentialScope;
use sea_orm::{ConnectionTrait, EntityTrait};

pub(super) struct TaskGitContext<'a> {
    pub(super) ctx: &'a DbContext,
    pub(super) task: &'a MTask,
    pub(super) repository: RepositoryUrl,
    pub(super) credentials: GitOperationCredentials,
}

impl<'a> TaskGitContext<'a> {
    pub(super) async fn new(ctx: &'a DbContext, task: &'a MTask) -> Result<Self, SourceError> {
        let repository = task
            .repository
            .parse::<RepositoryUrl>()
            .map_err(|_| SourceError::InvalidUrl)?;
        let credentials = if repository_url_may_need_stored_credentials(&repository) {
            let project = EProject::find_by_id(task.project)
                .one(&ctx.worker_db)
                .await
                .map_err(database_error)?
                .ok_or(SourceError::ProjectNotFound { id: task.project })?;
            load_project_git_credentials_for_repository_url(
                ctx,
                &project,
                Some(task),
                &repository,
                None,
            )
            .await?
        } else {
            GitOperationCredentials::default()
        };
        Ok(Self {
            ctx,
            task,
            repository,
            credentials,
        })
    }
}

pub fn repository_url_may_need_stored_credentials(url: &RepositoryUrl) -> bool {
    check_repository_url_is_ssh(url.git_connection_url())
        || https_host_from_repository_url(url.git_connection_url()).is_some()
}

pub async fn load_project_git_credentials_for_repository_url(
    ctx: &DbContext,
    project: &MProject,
    task: Option<&MTask>,
    url: &RepositoryUrl,
    scope: Option<&CredentialScope>,
) -> Result<GitOperationCredentials, SourceError> {
    let can_use_project_credentials =
        scope.is_none_or(|scope| repository_url_is_allowed(scope, url.git_connection_url()));
    let (ssh, mut https_credentials) = if can_use_project_credentials {
        (
            load_ssh_private_key_and_known_hosts(ctx, project, url).await?,
            load_decrypted_project_https_credentials_for_repository_url_host(ctx, project, url)
                .await?,
        )
    } else {
        (None, Vec::new())
    };
    if https_host_from_repository_url(url.git_connection_url()).as_deref() == Some(GITHUB_HOST) {
        let task = task.filter(|_| can_use_project_credentials);
        add_server_read_credential(ctx, task, url, &mut https_credentials).await;
    }
    Ok(
        GitOperationCredentials::from_ssh_key_known_hosts_and_https_credentials(
            ssh,
            https_credentials,
        ),
    )
}

async fn load_ssh_private_key_and_known_hosts(
    ctx: &DbContext,
    project: &MProject,
    url: &RepositoryUrl,
) -> Result<Option<SshGitPrivateKeyKnownHostsAndObservations>, SourceError> {
    if !check_repository_url_is_ssh(url.git_connection_url()) {
        return Ok(None);
    }
    let (private_key, _) = crate::ssh_key::decrypt_ssh_private_key(
        &ctx.config.secrets.crypt_file,
        project.clone(),
        &ctx.config.server.serve_url,
    )?;
    let host_keys = list_project_ssh_host_keys_for_git_connections(&ctx.worker_db, project.id)
        .await
        .map_err(database_error)?;
    Ok(Some(SshGitPrivateKeyKnownHostsAndObservations::new(
        private_key,
        host_keys,
    )))
}

async fn load_decrypted_project_https_credentials_for_repository_url_host(
    ctx: &DbContext,
    project: &MProject,
    url: &RepositoryUrl,
) -> Result<Vec<HttpsGitCredential>, SourceError> {
    let Some(host) = https_host_from_repository_url(url.git_connection_url()) else {
        return Ok(Vec::new());
    };
    Ok(
        load_decrypted_project_git_https_credential(ctx, project.id, &host)
            .await?
            .into_iter()
            .collect(),
    )
}

pub async fn load_decrypted_project_git_https_credential(
    ctx: &DbContext,
    project: ProjectId,
    host: &str,
) -> Result<Option<HttpsGitCredential>, SourceError> {
    one_for_project_and_host(&ctx.worker_db, project, host)
        .await
        .map_err(database_error)?
        .map(|stored| decrypt_project_git_https_credential_row(ctx, stored))
        .transpose()
}

pub async fn load_project_https_git_credentials(
    ctx: &DbContext,
    project: ProjectId,
) -> Result<Vec<HttpsGitCredential>, SourceError> {
    list(&ctx.worker_db, project)
        .await
        .map_err(database_error)?
        .into_iter()
        .map(|stored| decrypt_project_git_https_credential_row(ctx, stored))
        .collect()
}

fn decrypt_project_git_https_credential_row(
    ctx: &DbContext,
    stored: MProjectGitHttpsCredential,
) -> Result<HttpsGitCredential, SourceError> {
    let password = crate::secret::decrypt_secret(&ctx.config.secrets.crypt_file, &stored.password)?;
    Ok(HttpsGitCredential {
        host: stored.host,
        username: stored.username,
        password,
    })
}

pub async fn save_observed_project_ssh_host_keys<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    ssh: Option<&SshGitPrivateKeyKnownHostsAndObservations>,
) {
    let Some(observations) = ssh.map(SshGitPrivateKeyKnownHostsAndObservations::observations)
    else {
        return;
    };
    if observations.is_empty() {
        return;
    }
    if let Err(error) = apply_project_ssh_host_key_observations(db, project, &observations).await {
        tracing::warn!(%error, %project, "Failed to save the observed host keys for SSH.");
    }
}

fn database_error(e: sea_orm::DbErr) -> SourceError {
    SourceError::Database {
        reason: e.to_string(),
    }
}
