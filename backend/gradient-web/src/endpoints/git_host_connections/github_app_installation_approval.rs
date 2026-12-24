/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::{
    GitHostConnectionRefusal, PendingInstallation, link_fitting_tasks_without_connection,
    write_audit,
};
use crate::access::load_membership_with_permissions;
use crate::api_spec::ProjectPath;
use crate::audit::Audit;
use crate::error::{WebError, WebResult};
use crate::helpers::{OptionExt, ok_json};
use crate::permissions::{Permission, mask_grants};
use crate::resource::Resource;
use crate::scope::{Member, ProjectScope, Requires, can};
use axum::Json;
use axum::extract::Query;
use gradient_db::git_host_connections::{
    approve_waiting_installation_connection, by_github_installation_id,
    pending_approval_of_github_app,
};
use gradient_db::user_identities::linked_github_user_id;
use gradient_types::events::audit::Action;
use gradient_types::*;
use sea_orm::TransactionTrait;
use serde::Deserialize;

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct GitHubAppInstallationApprovalQuery {
    /// Only accept the caller whose linked GitHub account installed the App. The rights of project admins and superusers don't count.
    #[serde(default)]
    pub require_installer: bool,
}

pub(crate) fn is_installer_github_user(
    connection: &MGitHostConnection,
    github_user_id: Option<u64>,
) -> bool {
    connection
        .installer_github_user_id
        .zip(github_user_id)
        .is_some_and(|(installer, user)| u64::try_from(installer) == Ok(user))
}

#[utoipa::path(
    get,
    path = "/projects/{project}/github-app-installations",
    operation_id = "listGitHubAppInstallationsAwaitingApproval",
    tag = "git-host-connections",
    summary = "List GitHub App installations that await approval",
    description = "List GitHub App installations that no one has approved yet, newest first. An installation with no Gradient user linked to the installing GitHub account is pending approval. Only superusers and the user who installed the app can see the account name. Only callers with permission to manage project settings can use this endpoint.",
    params(ProjectPath),
    responses((status = OK, description = "Installations pending approval", body = Vec<PendingInstallation>), WebError)
)]
pub async fn list_installations_awaiting_approval(
    ProjectScope { user, db, .. }: ProjectScope<Requires<can::ManageProjectSettings>>,
) -> WebResult<Json<BaseResponse<Vec<PendingInstallation>>>> {
    let github_user_id = linked_github_user_id(&db.web_db, user.id).await?;
    let pending = pending_approval_of_github_app(&db.web_db)
        .await?
        .into_iter()
        .filter_map(|connection| {
            let sees_account =
                user.superuser || is_installer_github_user(&connection, github_user_id);
            Some(PendingInstallation {
                github_installation_id: connection.github_installation_id?,
                account_login: connection.account_login.filter(|_| sees_account),
                created_at: connection.created_at,
            })
        })
        .collect();
    Ok(ok_json(pending))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/github-app-installations/{installation_id}/approve",
    operation_id = "approveGitHubAppInstallation",
    tag = "git-host-connections",
    summary = "Approve an installation of the GitHub App",
    description = "Enable a pending installation of the GitHub App. Project administrators can approve every pending installation. Other members can approve an installation when the linked GitHub account installed the App. Approval does not grant repository access. A repository grant is still necessary for the project. Approval is permanent for an installation. The response is 404 until the arrival of an installation event from GitHub.",
    params(ProjectPath, ("installation_id" = i64, Path), GitHubAppInstallationApprovalQuery),
    responses((status = OK, description = "Approved", body = bool, content_type = "application/json"), WebError)
)]
pub async fn approve_installation(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        params,
        ..
    }: ProjectScope<Member>,
    Query(query): Query<GitHubAppInstallationApprovalQuery>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<bool>>> {
    let installation_id: i64 = params.param("installation_id")?;
    let is_project_admin =
        load_membership_with_permissions(&db.web_db, user.id, project.id, api_key.as_ref())
            .await?
            .is_some_and(|mask| mask_grants(mask, Permission::ManageProjectSettings));
    let github_user_id = linked_github_user_id(&db.web_db, user.id).await?;
    let txn = db.web_db.begin().await?;
    let connection = by_github_installation_id(&txn, installation_id)
        .await?
        .or_not_found(Resource::GitHostConnection)?;
    if !connection.pending_approval {
        return Ok(ok_json(true));
    }
    let approves_as_admin = !query.require_installer && (is_project_admin || user.superuser);
    if !approves_as_admin && !is_installer_github_user(&connection, github_user_id) {
        return Err(GitHostConnectionRefusal::NotInstallerOrProjectAdmin.into());
    }
    let approved = approve_waiting_installation_connection(&txn, connection).await?;
    link_fitting_tasks_without_connection(&txn, &approved).await?;
    txn.commit().await?;
    write_audit(
        &audit,
        Action::GitHostConnectionInstallationApproval,
        &approved,
    )
    .await;
    Ok(ok_json(true))
}
