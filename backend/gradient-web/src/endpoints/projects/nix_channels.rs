/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::ProjectRefusal;
use crate::api_spec::{NixChannelPath, ProjectPath};
use crate::audit::Audit;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::ok_json;
use crate::resource::Resource;
use crate::scope::{Member, ProjectScope, RequiresUnmanaged, can};
use axum::Json;
use axum::extract::State;
pub use gradient_api_types::{
    AddNixChannelRequest, PatchProjectNixChannelRequest, ProjectNixChannelSummary,
};
use gradient_core::ServerState;
use gradient_db::project_nix_channels::MAX_CHANNELS_PER_PROJECT;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::nix_channel::{
    nix_channel_tarball_url, validate_nix_channel_name, validate_nix_channel_url,
};
use gradient_types::*;
use gradient_util::http_validation::UserUrlDestinationAllowlist;
use std::collections::BTreeMap;
use std::sync::Arc;

fn channel_summary_from_row(
    channel: MProjectNixChannel,
    usernames: &BTreeMap<UserId, String>,
) -> ProjectNixChannelSummary {
    ProjectNixChannelSummary {
        tarball_url: nix_channel_tarball_url(&channel.url),
        created_by: channel
            .created_by
            .and_then(|user| usernames.get(&user).cloned()),
        name: channel.name,
        url: channel.url,
        managed: channel.managed,
        created_at: channel.created_at,
    }
}

async fn load_creator_usernames(
    db: &impl sea_orm::ConnectionTrait,
    channels: &[MProjectNixChannel],
) -> Result<BTreeMap<UserId, String>, WebError> {
    let mut ids: Vec<UserId> = channels.iter().filter_map(|c| c.created_by).collect();
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }

    Ok(gradient_db::users::with_ids(db, &ids)
        .await?
        .into_iter()
        .map(|user| (user.id, user.username))
        .collect())
}

fn refuse_if_nix_channels_disabled(project: &MProject) -> WebResult<()> {
    if !project.enable_nix_channels {
        return Err(ProjectRefusal::NixChannelsDisabled.into());
    }

    Ok(())
}

fn refuse_managed(channel: &MProjectNixChannel) -> WebResult<()> {
    if channel.managed {
        return Err(ProjectRefusal::ChannelSetByStateFile {
            name: channel.name.clone(),
        }
        .into());
    }

    Ok(())
}

fn validate_channel_url(url: &str, allowlist: &UserUrlDestinationAllowlist) -> WebResult<String> {
    validate_nix_channel_url(url, allowlist)
        .map(str::to_owned)
        .map_err(|e| {
            ProjectRefusal::InvalidChannelUrl {
                reason: e.to_string(),
            }
            .into()
        })
}

async fn load_project_nix_channel(
    db: &impl sea_orm::ConnectionTrait,
    project: ProjectId,
    name: &str,
) -> WebResult<MProjectNixChannel> {
    gradient_db::project_nix_channels::one(db, project, name)
        .await?
        .ok_or_else(|| WebError::not_found(Resource::ProjectNixChannel))
}

#[utoipa::path(
    get,
    path = "/projects/{project}/nix-channels",
    operation_id = "listProjectNixChannels",
    tag = "projects",
    summary = "List project Nix channels",
    description = "List the Nix channels for this project. Response entries include a channel URL and the tarball URL that Nix downloads for that channel.",
    params(ProjectPath),
    responses((status = OK, description = "Nix channels by name", body = Vec<ProjectNixChannelSummary>), WebError)
)]
pub async fn list_project_nix_channels(
    ProjectScope { project, db, .. }: ProjectScope<Member>,
) -> WebResult<Json<BaseResponse<Vec<ProjectNixChannelSummary>>>> {
    let channels = gradient_db::project_nix_channels::list(&db.web_db, project.id).await?;
    let names = load_creator_usernames(&db.web_db, &channels).await?;

    Ok(ok_json(
        channels
            .into_iter()
            .map(|c| channel_summary_from_row(c, &names))
            .collect(),
    ))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/nix-channels",
    operation_id = "addProjectNixChannel",
    tag = "projects",
    summary = "Add a project Nix channel",
    description = "Add a Nix channel to a project. Start the name with a letter or an underscore. Use only letters, digits, underscores and dashes in the name. Treat the name `self` as reserved. Use http or https in the URL. Keep credentials out of the URL. Point the URL at a host with server approval. Requests for this endpoint need the project setting `enable_nix_channels` and the `manageProjectSettings` permission. Projects in declarative state reject this request.",
    params(ProjectPath),
    request_body = AddNixChannelRequest,
    responses((status = OK, description = "Nix channel added", body = ProjectNixChannelSummary), WebError)
)]
pub async fn add_project_nix_channel(
    ProjectScope {
        project, user, db, ..
    }: ProjectScope<RequiresUnmanaged<can::ManageProjectSettings>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    JsonBody(body): JsonBody<AddNixChannelRequest>,
) -> WebResult<Json<BaseResponse<ProjectNixChannelSummary>>> {
    refuse_if_nix_channels_disabled(&project)?;
    validate_nix_channel_name(&body.name).map_err(|e| ProjectRefusal::InvalidChannelName {
        reason: e.to_string(),
    })?;
    let url = validate_channel_url(&body.url, state.user_supplied_url_http_client.allowlist())?;
    let stored = gradient_db::project_nix_channels::list(&db.web_db, project.id).await?;
    if stored.len() >= MAX_CHANNELS_PER_PROJECT {
        return Err(ProjectRefusal::NixChannelLimitReached {
            maximum: MAX_CHANNELS_PER_PROJECT,
        }
        .into());
    }
    let channel = gradient_db::project_nix_channels::insert(
        &db.web_db,
        project.id,
        &body.name,
        &url,
        Some(user.id),
    )
    .await
    .map_err(|e| WebError::from_db_err(e, Resource::ProjectNixChannel))?;

    audit
        .write(
            Action::ProjectNixChannelCreated,
            EventOwner::project(project.id),
            serde_json::json!({ "name": channel.name, "url": channel.url }),
        )
        .await;
    Ok(ok_json(channel_summary_from_row(
        channel,
        &BTreeMap::from([(user.id, user.username)]),
    )))
}

#[utoipa::path(
    patch,
    path = "/projects/{project}/nix-channels/{name}",
    operation_id = "updateProjectNixChannelUrl",
    tag = "projects",
    summary = "Change a project Nix channel URL",
    description = "Change the URL of a Nix channel. The same URL rules apply as when adding a channel. Channels set in declarative state can't change here.",
    params(NixChannelPath),
    request_body = PatchProjectNixChannelRequest,
    responses((status = OK, description = "Nix channel changed", body = ProjectNixChannelSummary), WebError)
)]
pub async fn update_project_nix_channel_url(
    ProjectScope {
        project,
        db,
        params,
        ..
    }: ProjectScope<RequiresUnmanaged<can::ManageProjectSettings>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    JsonBody(body): JsonBody<PatchProjectNixChannelRequest>,
) -> WebResult<Json<BaseResponse<ProjectNixChannelSummary>>> {
    refuse_if_nix_channels_disabled(&project)?;
    let name: String = params.param("name")?;
    let channel = load_project_nix_channel(&db.web_db, project.id, &name).await?;
    refuse_managed(&channel)?;
    let url = validate_channel_url(&body.url, state.user_supplied_url_http_client.allowlist())?;
    let previous_url = channel.url.clone();
    let channel = gradient_db::project_nix_channels::update_url(&db.web_db, channel, &url).await?;
    let names = load_creator_usernames(&db.web_db, std::slice::from_ref(&channel)).await?;

    audit
        .write(
            Action::ProjectNixChannelUpdate,
            EventOwner::project(project.id),
            serde_json::json!({ "name": channel.name, "from": previous_url, "to": channel.url }),
        )
        .await;
    Ok(ok_json(channel_summary_from_row(channel, &names)))
}

#[utoipa::path(
    delete,
    path = "/projects/{project}/nix-channels/{name}",
    operation_id = "deleteProjectNixChannel",
    tag = "projects",
    summary = "Delete a project Nix channel",
    description = "Delete a Nix channel from a project. Declarative state can set a channel and this operation can't remove that channel here.",
    params(NixChannelPath),
    responses((status = OK, description = "Nix channel deleted", body = bool, content_type = "application/json"), WebError)
)]
pub async fn delete_project_nix_channel(
    ProjectScope {
        project,
        db,
        params,
        ..
    }: ProjectScope<RequiresUnmanaged<can::ManageProjectSettings>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<bool>>> {
    refuse_if_nix_channels_disabled(&project)?;
    let name: String = params.param("name")?;
    let channel = load_project_nix_channel(&db.web_db, project.id, &name).await?;
    refuse_managed(&channel)?;
    let deleted = gradient_db::project_nix_channels::delete(&db.web_db, project.id, &name).await?;

    audit
        .write(
            Action::ProjectNixChannelDelete,
            EventOwner::project(project.id),
            serde_json::json!({ "name": channel.name, "url": channel.url }),
        )
        .await;
    Ok(ok_json(deleted))
}
