/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{Caller, caller_project_mask};
use crate::api_spec::{ProjectPath, ProjectSshKeyPathParameters};
use crate::audit::Audit;
use crate::endpoints::user_ssh_keys::{fingerprint, require_ssh};
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::{OptionExt, ok_json};
use crate::permissions::project_permission_mask_to_wire_names;
use crate::refusal::SharedRefusal;
use crate::resource::Resource;
use crate::scope::{ProjectScope, Requires, can};
use axum::Json;
use axum::extract::State;
use gradient_api_types::projects::{CreateProjectSshKeyRequest, ProjectSshKey};
use gradient_core::ServerState;
use gradient_db::lookup::by_id;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::permissions::{Permission, mask_from, mask_with_view_project_permission};
use gradient_types::*;
use std::sync::Arc;

fn project_ssh_key(key: MSshKey, created_by: Option<String>) -> ProjectSshKey {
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
        created_by,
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

    let creators =
        gradient_db::users::usernames_by_id(&db.web_db, keys.iter().map(|key| key.created_by))
            .await?;

    Ok(ok_json(
        keys.into_iter()
            .map(|key| {
                let created_by = key.created_by.and_then(|id| creators.get(&id).cloned());
                project_ssh_key(key, created_by)
            })
            .collect(),
    ))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/ssh-keys",
    operation_id = "createProjectSshKey",
    tag = "projects",
    summary = "Add project SSH key",
    description = "Add an OpenSSH public key to a project. Assign the key the permissions that SSH sessions check (`viewProject`, `triggerEvaluation`, `openJobTerminal`, `useSecrets`). These permissions never exceed the permissions of the caller on the project. A fingerprint can belong to one user key or one project key only. Other cases produce the response `409`. Call this endpoint from a browser session with `manageProjectApiAndLoginKeys` permission.",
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

    let permission = mask_with_view_project_permission(
        mask_from(Permission::SSH_KEY_PERMISSIONS)
            & caller_project_mask(
                &db.web_db,
                Caller::User(&user),
                project.id,
                api_key.as_ref(),
            )
            .await?,
    );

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
            created_by: Some(user.id),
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

    Ok(ok_json(project_ssh_key(inserted, Some(user.username))))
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
