/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::git_credentials::HttpsGitCredential;
use crate::flake_lock::lock::GITHUB_HOST;
use gradient_db::DbContext;
use gradient_db::git_host_connection_repository_grants::load_task_git_host_connection_project_and_grants_and_check_repository_access;
use gradient_types::{MTask, RepositoryUrl, SecretString};

pub(super) async fn add_server_read_credential(
    ctx: &DbContext,
    task: Option<&MTask>,
    url: &RepositoryUrl,
    credentials: &mut Vec<HttpsGitCredential>,
) {
    if has_github_credential(credentials) {
        return;
    }
    let login = match read_token_for_task(ctx, task).await {
        Some(token) => Some(github_token_to_credential(token)),
        None => public_repo_https_login(ctx, url).await,
    };
    credentials.extend(login);
}

async fn public_repo_https_login(
    ctx: &DbContext,
    url: &RepositoryUrl,
) -> Option<HttpsGitCredential> {
    let token = read_github_access_token(ctx).await?;
    gradient_git_host::repository_is_public(
        &ctx.user_supplied_url_http_client,
        &token,
        url.git_connection_url(),
    )
    .await
    .then(|| github_token_to_credential(token))
}

pub async fn add_worker_read_credential(
    ctx: &DbContext,
    task: Option<&MTask>,
    credentials: &mut Vec<HttpsGitCredential>,
) {
    if has_github_credential(credentials) {
        return;
    }
    credentials.extend(
        read_token_for_task(ctx, task)
            .await
            .map(github_token_to_credential),
    );
}

fn has_github_credential(credentials: &[HttpsGitCredential]) -> bool {
    credentials
        .iter()
        .any(|credential| credential.host == GITHUB_HOST)
}

fn github_token_to_credential(password: SecretString) -> HttpsGitCredential {
    HttpsGitCredential {
        host: GITHUB_HOST.to_owned(),
        username: "x-access-token".to_owned(),
        password,
    }
}

async fn read_token_for_task(ctx: &DbContext, task: Option<&MTask>) -> Option<SecretString> {
    let github_app = ctx.config.github_app.as_ref()?;
    let (installation_id, repository_name) =
        load_task_installation_and_repository(ctx, task?).await?;
    gradient_git_host::github_app::get_repository_read_token(
        &ctx.user_supplied_url_http_client,
        github_app.app_id,
        &github_app.private_key_file,
        installation_id,
        &repository_name,
    )
    .await
    .inspect_err(|error| {
        tracing::warn!(
            error = %format!("{error:#}"),
            installation_id,
            "Gradient can't get a read token from the installation of the GitHub App for the task repository."
        );
    })
    .ok()
}

async fn load_task_installation_and_repository(
    ctx: &DbContext,
    task: &MTask,
) -> Option<(i64, String)> {
    task.git_host_connection.as_ref()?;
    match load_task_git_host_connection_project_and_grants_and_check_repository_access(
        &ctx.worker_db,
        task,
    )
    .await
    {
        Ok(Ok(proof)) => proof
            .connection()
            .github_installation_id
            .map(|installation_id| (installation_id, proof.repository().name.clone())),
        Ok(Err(error)) => {
            tracing::debug!(%error, task = %task.id, "no GitHub App installation grant for the task repository");
            None
        }
        Err(error) => {
            tracing::debug!(%error, task = %task.id, "loading the GitHub App installation of the task failed");
            None
        }
    }
}

async fn read_github_access_token(ctx: &DbContext) -> Option<SecretString> {
    let path = ctx.config.github.access_token_file.as_ref()?;
    match tokio::fs::read_to_string(path).await {
        Ok(token) if !token.trim().is_empty() => Some(token.trim().into()),
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(
                %error,
                "Gradient can't read the file with the server-wide GitHub token. Read requests to github.com run without this token."
            );
            None
        }
    }
}
