/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{Caller, load_caller_project_permissions_and_require_can_grant};
use crate::api_spec::{ProjectPath, ProjectSshKeyPathParameters};
use crate::audit::Audit;
use crate::endpoints::user_ssh_keys::{fingerprint, require_ssh};
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::{OptionExt, ok_json};
use crate::permissions::{
    parse_permission_list_for_project_role, project_permission_mask_to_wire_names,
};
use crate::refusal::{Refusal, RefusalStatus, SharedRefusal};
use crate::resource::Resource;
use crate::scope::{ProjectScope, Requires, can};
use axum::Json;
use axum::extract::State;
use gradient_api_types::projects::{CreateProjectSshKeyRequest, ProjectSshKey};
use gradient_core::ServerState;
use gradient_db::lookup::by_id;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::permissions::{
    Permission, mask_from, mask_to_vec, mask_with_view_project_permission,
};
use gradient_types::*;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
enum ProjectSshKeyRefusal {
    #[error("Project SSH keys need at least one permission.")]
    NoPermissionsSelected,
    #[error(
        "A project SSH key cannot hold the {permission} permission. SSH sessions only check {allowed}."
    )]
    PermissionNotChecked {
        permission: &'static str,
        allowed: String,
    },
}

impl Refusal for ProjectSshKeyRefusal {
    fn status(&self) -> RefusalStatus {
        RefusalStatus::BadRequest
    }
}

fn project_ssh_key(key: MSshKey) -> ProjectSshKey {
    ProjectSshKey {
        id: key.id,
        name: key.name,
        fingerprint: key.fingerprint,
        permissions: project_permission_mask_to_wire_names(key.permission.unwrap_or_default())
            .into_iter()
            .map(str::to_owned)
            .collect(),
        created_at: key.created_at,
        last_used_at: key.last_used_at,
    }
}

#[utoipa::path(
    get,
    path = "/projects/{project}/ssh-keys",
    operation_id = "getProjectSshKeys",
    tag = "projects",
    summary = "List project SSH keys",
    description = "Return the SSH keys of a project. Each key logs in to the Nix daemon over SSH (`ssh-ng://<project>@<host>`) without a user. It has its own permissions and works only for this project. The caller needs `manageProjectApiAndLoginKeys` permission on the project. The response is `404` if SSH is disabled.",
    params(ProjectPath),
    responses((status = OK, description = "List of project SSH keys", body = Vec<ProjectSshKey>), WebError)
)]
pub async fn get_project_ssh_keys(
    ProjectScope { project, db, .. }: ProjectScope<Requires<can::ManageProjectApiAndLoginKeys>>,
    state: State<Arc<ServerState>>,
) -> WebResult<Json<BaseResponse<Vec<ProjectSshKey>>>> {
    require_ssh(&state.config)?;
    let keys = gradient_db::ssh_keys::of_project(&db.web_db, project.id).await?;

    Ok(ok_json(keys.into_iter().map(project_ssh_key).collect()))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/ssh-keys",
    operation_id = "createProjectSshKey",
    tag = "projects",
    summary = "Add project SSH key",
    description = "Add an OpenSSH public key to a project. Put the wire name of the project permission in `permissions`. Only `viewProject`, `triggerEvaluation`, and `openJobTerminal` can appear. SSH sessions don't check other permissions. These names can only refer to the caller's permissions on the project. A fingerprint can belong to only one user key or one project key. Otherwise, the response is `409`. Call this endpoint from a browser session with `manageProjectApiAndLoginKeys` permission.",
    params(ProjectPath),
    request_body = CreateProjectSshKeyRequest,
    responses((status = OK, description = "Key added", body = ProjectSshKey), WebError)
)]
pub async fn add_project_ssh_key(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        ..
    }: ProjectScope<Requires<can::ManageProjectApiAndLoginKeys>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    JsonBody(body): JsonBody<CreateProjectSshKeyRequest>,
) -> WebResult<Json<BaseResponse<ProjectSshKey>>> {
    require_ssh(&state.config)?;
    let name = body.name.trim();
    if name.is_empty() {
        return Err(SharedRefusal::EmptyField("name").into());
    }
    let fingerprint = fingerprint(&body.public_key)?;

    let requested =
        parse_permission_list_for_project_role(&body.permissions, "GET /projects/{project}/roles")?;
    if requested == 0 {
        return Err(ProjectSshKeyRefusal::NoPermissionsSelected.into());
    }
    if let Some(unchecked) =
        mask_to_vec(requested & !mask_from(Permission::SSH_KEY_PERMISSIONS)).first()
    {
        return Err(ProjectSshKeyRefusal::PermissionNotChecked {
            permission: unchecked.as_wire_name(),
            allowed: Permission::SSH_KEY_PERMISSIONS
                .iter()
                .map(|permission| permission.as_wire_name())
                .collect::<Vec<_>>()
                .join(", "),
        }
        .into());
    }
    let permission = mask_with_view_project_permission(requested);
    load_caller_project_permissions_and_require_can_grant(
        &db.web_db,
        Caller::User(&user),
        project.id,
        api_key.as_ref(),
        permission,
    )
    .await?;

    let inserted = gradient_db::rows::insert::<ESshKey, _>(
        &db.web_db,
        MSshKey {
            id: SshKeyId::now_v7(),
            owned_by: None,
            owned_by_project: Some(project.id),
            name: name.to_owned(),
            public_key: body.public_key.trim().to_owned(),
            fingerprint,
            permission: Some(permission),
            created_at: now(),
            last_used_at: None,
        },
    )
    .await
    .map_err(|e| WebError::from_db_err(e, Resource::SshKey))?;

    audit
        .write(
            Action::ProjectSshAccessKeyCreate,
            EventOwner::project(project.id),
            serde_json::json!({
                "ssh_key_id": inserted.id.to_string(),
                "fingerprint": inserted.fingerprint,
            }),
        )
        .await;

    Ok(ok_json(project_ssh_key(inserted)))
}

#[utoipa::path(
    delete,
    path = "/projects/{project}/ssh-keys/{ssh_key}",
    operation_id = "deleteProjectSshKey",
    tag = "projects",
    summary = "Delete project SSH key",
    description = "Delete a project SSH key. Open SSH sessions for that key disconnect. A browser session and `manageProjectApiAndLoginKeys` permission allow the request.",
    params(ProjectSshKeyPathParameters),
    responses((status = OK, description = "Key deleted", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_project_ssh_key(
    ProjectScope {
        project,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::ManageProjectApiAndLoginKeys>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    require_ssh(&state.config)?;
    let id: SshKeyId = params.param("ssh_key")?;
    let key = by_id::<ESshKey, _>(&db.web_db, id)
        .await?
        .filter(|key| key.owned_by_project == Some(project.id))
        .or_not_found(Resource::SshKey)?;

    gradient_db::rows::delete::<ESshKey, _>(&db.web_db, key).await?;
    audit
        .write(
            Action::ProjectSshAccessKeyDelete,
            EventOwner::project(project.id),
            serde_json::json!({ "ssh_key_id": id.to_string() }),
        )
        .await;

    Ok(ok_json("SSH key deleted".to_owned()))
}
