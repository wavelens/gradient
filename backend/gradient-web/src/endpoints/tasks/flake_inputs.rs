/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::DeletedResponse;
use super::refusal::TaskRefusal;
use crate::api_spec::TaskPath;
use crate::audit::Audit;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::{OptionExt, ok_json};
use crate::refusal::SharedRefusal;
use crate::resource::Resource;
use crate::scope::{Member, RequiresUnmanaged, TaskScope, can};
use axum::Json;
use chrono::Utc;
use gradient_api_types::repository_login_removal::redact_credentials;
pub use gradient_api_types::{
    CreateFlakeInputOverrideRequest, FlakeInputOverrideOut, UpdateFlakeInputOverrideRequest,
};
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_db::upload_reference_check::project_allowed_hashes;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::input::check_flake_input_override;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use std::sync::Arc;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

pub fn router() -> OpenApiRouter<Arc<ServerState>> {
    OpenApiRouter::new()
        .routes(routes!(list, create))
        .routes(routes!(read, update, delete_one))
}

fn validate_input_name(name: &str) -> WebResult<()> {
    if name.is_empty() {
        return Err(SharedRefusal::EmptyField("input_name").into());
    }
    let ok = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '*' | '?' | '[' | ']'));
    if !ok {
        return Err(TaskRefusal::InvalidInputNameCharacters.into());
    }
    if !gradient_util::glob::is_pattern(name)
        && let Some(first) = name.chars().next()
        && !first.is_ascii_alphabetic()
        && first != '_'
    {
        return Err(TaskRefusal::InvalidInputNameStart.into());
    }
    Ok(())
}

fn validate_url(input_name: &str, url: Option<&str>) -> WebResult<()> {
    let Some(url) = url else {
        return Ok(());
    };
    if url.trim().is_empty() {
        return Err(SharedRefusal::EmptyField("url").into());
    }
    check_flake_input_override(input_name, url)?;
    Ok(())
}

pub(crate) async fn reject_unavailable_store_override(
    db: &DbContext,
    project: ProjectId,
    overrides: impl IntoIterator<Item = (&str, &str)>,
) -> WebResult<()> {
    let store_paths: Vec<(&str, OriginalStorePath)> = overrides
        .into_iter()
        .filter_map(|(input_name, url)| {
            let path = OriginalStorePath::parse(url.strip_prefix("path:")?).ok()?;
            Some((input_name, path))
        })
        .collect();
    if !db.config.trust.isolate_projects || store_paths.is_empty() {
        return Ok(());
    }

    let mapper = db.project_mapper(project).await?;
    let stored_hash =
        |path: &OriginalStorePath| mapper.inbound_hash(path.hash().clone()).to_string();
    let allowed = project_allowed_hashes(
        &db.web_db,
        project,
        store_paths
            .iter()
            .map(|(_, path)| stored_hash(path))
            .collect(),
    )
    .await?;
    match store_paths
        .iter()
        .find(|(_, path)| !allowed.contains(&stored_hash(path)))
    {
        Some((input_name, path)) => Err(SharedRefusal::UnavailableStorePath {
            input_name: (*input_name).to_owned(),
            store_path: path.to_string(),
        }
        .into()),
        None => Ok(()),
    }
}

fn build_flake_input_override_audit_log_entry_metadata_json(
    input_override: &MTaskFlakeInputOverride,
) -> serde_json::Value {
    serde_json::json!({
        "flake_input_override_id": input_override.id.to_string(),
        "input_name": input_override.input_name,
        "url": input_override.url.as_deref().map(redact_credentials),
    })
}

#[utoipa::path(
    get,
    path = "/",
    operation_id = "listFlakeInputOverrides",
    tag = "flake-inputs",
    summary = "List flake input overrides",
    params(TaskPath),
    responses((status = OK, description = "List of flake input overrides", body = Vec<FlakeInputOverrideOut>), WebError)
)]
pub async fn list(
    TaskScope { task: proj, db, .. }: TaskScope<Member>,
) -> WebResult<Json<BaseResponse<Vec<FlakeInputOverrideOut>>>> {
    let rows = gradient_db::flake_input_overrides::of_task(&db.web_db, proj.id).await?;

    Ok(ok_json(rows.into_iter().map(Into::into).collect()))
}

#[utoipa::path(
    post,
    path = "/",
    operation_id = "createFlakeInputOverride",
    tag = "flake-inputs",
    summary = "Create a flake input override",
    params(TaskPath),
    request_body = CreateFlakeInputOverrideRequest,
    responses((status = OK, description = "Flake input override created", body = FlakeInputOverrideOut), WebError)
)]
pub async fn create(
    TaskScope { task: proj, db, .. }: TaskScope<RequiresUnmanaged<can::EditTask>>,
    audit: Audit,
    JsonBody(body): JsonBody<CreateFlakeInputOverrideRequest>,
) -> WebResult<Json<BaseResponse<FlakeInputOverrideOut>>> {
    validate_input_name(&body.input_name)?;
    validate_url(&body.input_name, body.url.as_deref())?;
    if let Some(url) = &body.url {
        reject_unavailable_store_override(&db, proj.project, [(&*body.input_name, &**url)]).await?;
    }

    let existing =
        gradient_db::flake_input_overrides::by_input_name(&db.web_db, proj.id, &body.input_name)
            .await?;
    if existing.is_some() {
        return Err(TaskRefusal::OverrideExists {
            input_name: body.input_name.clone(),
        }
        .into());
    }

    let now = Utc::now().naive_utc();
    let input_name = body.input_name.clone();
    let input_override = MTaskFlakeInputOverride {
        id: FlakeInputOverrideId::now_v7(),
        task: proj.id,
        input_name: body.input_name,
        url: body.url,
        created_at: now,
        updated_at: now,
    };
    let row = gradient_db::flake_input_overrides::insert(&db.web_db, input_override)
        .await
        .map_err(|e| {
            WebError::from_unique_violation(e, TaskRefusal::OverrideExists { input_name })
        })?;

    audit
        .write(
            Action::TaskFlakeInputOverrideAdded,
            EventOwner::task(proj.project, proj.id),
            build_flake_input_override_audit_log_entry_metadata_json(&row),
        )
        .await;
    Ok(ok_json(row.into()))
}

#[utoipa::path(
    get,
    path = "/{id}",
    operation_id = "getFlakeInputOverride",
    tag = "flake-inputs",
    summary = "Get a flake input override",
    params(TaskPath, ("id" = FlakeInputOverrideId, Path)),
    responses((status = OK, description = "Flake input override", body = FlakeInputOverrideOut), WebError)
)]
pub async fn read(
    TaskScope {
        task: proj,
        db,
        params,
        ..
    }: TaskScope<Member>,
) -> WebResult<Json<BaseResponse<FlakeInputOverrideOut>>> {
    let id: FlakeInputOverrideId = params.param("id")?;

    let row = gradient_db::flake_input_overrides::by_id_in_task(&db.web_db, proj.id, id)
        .await?
        .or_not_found(Resource::FlakeInputOverride)?;

    Ok(ok_json(row.into()))
}

#[utoipa::path(
    patch,
    path = "/{id}",
    operation_id = "updateFlakeInputOverride",
    tag = "flake-inputs",
    summary = "Update a flake input override",
    params(TaskPath, ("id" = FlakeInputOverrideId, Path)),
    request_body = UpdateFlakeInputOverrideRequest,
    responses((status = OK, description = "Flake input override updated", body = FlakeInputOverrideOut), WebError)
)]
pub async fn update(
    TaskScope {
        task: proj,
        db,
        params,
        ..
    }: TaskScope<RequiresUnmanaged<can::EditTask>>,
    audit: Audit,
    JsonBody(body): JsonBody<UpdateFlakeInputOverrideRequest>,
) -> WebResult<Json<BaseResponse<FlakeInputOverrideOut>>> {
    let id: FlakeInputOverrideId = params.param("id")?;

    if let Some(n) = &body.input_name {
        validate_input_name(n)?;
    }

    let row = gradient_db::flake_input_overrides::by_id_in_task(&db.web_db, proj.id, id)
        .await?
        .or_not_found(Resource::FlakeInputOverride)?;

    let url = body.url.filter(|sent| {
        let shown = row.url.as_deref().map(redact_credentials);
        sent.as_deref() != shown.as_deref()
    });
    if let Some(url) = &url {
        let input_name = body.input_name.as_deref().unwrap_or(&row.input_name);
        validate_url(input_name, url.as_deref())?;
        if let Some(url) = url {
            reject_unavailable_store_override(&db, proj.project, [(input_name, &**url)]).await?;
        }
    }

    if let Some(new_name) = &body.input_name
        && new_name != &row.input_name
    {
        let dup = gradient_db::flake_input_overrides::by_input_name(&db.web_db, proj.id, new_name)
            .await?;
        if dup.is_some() {
            return Err(TaskRefusal::OverrideExists {
                input_name: new_name.to_string(),
            }
            .into());
        }
    }

    let renamed = body.input_name.clone().unwrap_or_default();
    let mut active: ATaskFlakeInputOverride = row.into();
    if let Some(n) = body.input_name {
        active.input_name = Set(n);
    }
    if let Some(u) = url {
        active.url = Set(u);
    }
    active.updated_at = Set(Utc::now().naive_utc());

    let updated = gradient_db::flake_input_overrides::update(&db.web_db, active)
        .await
        .map_err(|e| {
            WebError::from_unique_violation(
                e,
                TaskRefusal::OverrideExists {
                    input_name: renamed,
                },
            )
        })?;
    audit
        .write(
            Action::TaskFlakeInputOverrideChanged,
            EventOwner::task(proj.project, proj.id),
            build_flake_input_override_audit_log_entry_metadata_json(&updated),
        )
        .await;
    Ok(ok_json(updated.into()))
}

#[utoipa::path(
    delete,
    path = "/{id}",
    operation_id = "deleteFlakeInputOverride",
    tag = "flake-inputs",
    summary = "Delete a flake input override",
    params(TaskPath, ("id" = FlakeInputOverrideId, Path)),
    responses((status = OK, description = "Flake input override deleted", body = DeletedResponse), WebError)
)]
pub async fn delete_one(
    TaskScope {
        task: proj,
        db,
        params,
        ..
    }: TaskScope<RequiresUnmanaged<can::EditTask>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<DeletedResponse>>> {
    let id: FlakeInputOverrideId = params.param("id")?;

    let row = gradient_db::flake_input_overrides::by_id_in_task(&db.web_db, proj.id, id)
        .await?
        .or_not_found(Resource::FlakeInputOverride)?;

    let metadata = build_flake_input_override_audit_log_entry_metadata_json(&row);
    gradient_db::flake_input_overrides::delete(&db.web_db, row).await?;
    audit
        .write(
            Action::TaskFlakeInputOverrideDeleted,
            EventOwner::task(proj.project, proj.id),
            metadata,
        )
        .await;

    Ok(ok_json(DeletedResponse::deleted()))
}
