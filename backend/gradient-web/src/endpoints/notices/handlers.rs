/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::NoticeRefusal;
use super::scope::{AuthorizedNoticeScope, Verb};
use crate::api_spec::{CachePath, ProjectPath};
use crate::audit::Audit;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::{OptionExt, ok_json};
use crate::resource::Resource;
use crate::scope::{CacheScope, ProjectScope, Readable};
use axum::Json;
use axum::extract::State;
use chrono::NaiveDateTime;
pub use gradient_api_types::{CreateNoticeRequest, NoticePatch, NoticeResponse};
use gradient_core::ServerState;
use gradient_db::notices::NoticeOwner;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::{ConnectionTrait, IntoActiveModel};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

const MAX_TITLE_CHARACTERS: usize = 80;
const MAX_MESSAGE_CHARACTERS: usize = 500;

type ApiState = State<Arc<ServerState>>;
type NoticeList = WebResult<Json<BaseResponse<Vec<NoticeResponse>>>>;

fn validate_notice_input(
    title: &str,
    message: &str,
    show_from: NaiveDateTime,
    show_until: Option<NaiveDateTime>,
) -> WebResult<(String, String)> {
    let title = title.trim();
    if title.is_empty() {
        return Err(NoticeRefusal::EmptyTitle.into());
    }
    if title.chars().count() > MAX_TITLE_CHARACTERS {
        return Err(NoticeRefusal::TitleTooLong {
            max: MAX_TITLE_CHARACTERS,
        }
        .into());
    }
    let message = message.trim();
    if message.chars().count() > MAX_MESSAGE_CHARACTERS {
        return Err(NoticeRefusal::MessageTooLong {
            max: MAX_MESSAGE_CHARACTERS,
        }
        .into());
    }
    if show_until.is_some_and(|until| until <= show_from) {
        return Err(NoticeRefusal::EndNotAfterStart.into());
    }

    Ok((title.to_owned(), message.to_owned()))
}

async fn notice_rows_to_responses(
    db: &impl ConnectionTrait,
    rows: Vec<MNotice>,
) -> WebResult<Vec<NoticeResponse>> {
    let mut ids: Vec<UserId> = rows.iter().filter_map(|row| row.created_by).collect();
    ids.sort();
    ids.dedup();
    let usernames: BTreeMap<UserId, String> = if ids.is_empty() {
        BTreeMap::new()
    } else {
        gradient_db::users::with_ids(db, &ids)
            .await?
            .into_iter()
            .map(|user| (user.id, user.username))
            .collect()
    };

    Ok(rows
        .into_iter()
        .map(|row| NoticeResponse {
            id: row.id,
            scope: row.scope(),
            level: row.level,
            created_by: row.created_by.and_then(|id| usernames.get(&id).cloned()),
            title: row.title,
            message: row.message,
            show_from: row.show_from,
            show_until: row.show_until,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
        .collect())
}

async fn notice_row_to_response(
    db: &impl ConnectionTrait,
    row: MNotice,
) -> WebResult<Json<BaseResponse<NoticeResponse>>> {
    let response = notice_rows_to_responses(db, vec![row])
        .await?
        .pop()
        .or_not_found(Resource::Notice)?;
    Ok(ok_json(response))
}

async fn owned_notice(
    db: &impl ConnectionTrait,
    owner: &AuthorizedNoticeScope,
) -> WebResult<MNotice> {
    let id: NoticeId = owner.params.param("notice")?;
    gradient_db::notices::one(db, owner.filter, id)
        .await?
        .or_not_found(Resource::Notice)
}

async fn visible(db: &impl ConnectionTrait, filter: NoticeOwner) -> NoticeList {
    let rows = gradient_db::notices::visible_notices(db, filter, gradient_types::now()).await?;
    let without_authors = rows
        .into_iter()
        .map(|row| MNotice {
            created_by: None,
            ..row
        })
        .collect();
    Ok(ok_json(
        notice_rows_to_responses(db, without_authors).await?,
    ))
}

#[utoipa::path(
    get,
    path = "/",
    operation_id = "list{Owner}Notices",
    tag = "notices",
    summary = "List {owner} notices",
    description = "List all notices for {owner}, newest first. Include notices that are not yet shown and notices that are no longer shown. Requires {requires}.",
    responses((status = OK, description = "Notices", body = Vec<NoticeResponse>), WebError)
)]
pub async fn list_notices(State(state): ApiState, owner: AuthorizedNoticeScope) -> NoticeList {
    let rows = gradient_db::notices::list(&state.web_db, owner.filter).await?;
    Ok(ok_json(
        notice_rows_to_responses(&state.web_db, rows).await?,
    ))
}

#[utoipa::path(
    post,
    path = "/",
    operation_id = "create{Owner}Notice",
    tag = "notices",
    summary = "Post a {owner} notice",
    description = "Post a notice. The default for `show_from` is the current time. Without `show_until`, a notice remains until people delete it. A notice with `show_until` needs `show_until` to be a future time after `show_from`. Title length is 1 to 80 characters. The message is plain text with a maximum of 500 characters. Requests need {requires}.",
    request_body = CreateNoticeRequest,
    responses((status = OK, description = "Posted notice", body = NoticeResponse), WebError)
)]
pub async fn create_notice(
    State(state): ApiState,
    audit: Audit,
    owner: AuthorizedNoticeScope,
    JsonBody(body): JsonBody<CreateNoticeRequest>,
) -> WebResult<Json<BaseResponse<NoticeResponse>>> {
    let now = gradient_types::now();
    let show_from = body.show_from.unwrap_or(now);
    let (title, message) =
        validate_notice_input(&body.title, &body.message, show_from, body.show_until)?;
    if body.show_until.is_some_and(|until| until <= now) {
        return Err(NoticeRefusal::EndInThePast.into());
    }

    let row = gradient_db::notices::insert(
        &state.web_db,
        MNotice {
            id: NoticeId::now_v7(),
            project: owner.project(),
            cache: owner.cache(),
            level: body.level,
            title,
            message,
            show_from,
            show_until: body.show_until,
            created_by: Some(owner.user.id),
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .map_err(|e| WebError::from_db_err(e, Resource::Notice))?;

    audit
        .write(
            owner.action(Verb::Create),
            owner.event_owner(),
            json!({ "notice_id": row.id, "title": row.title, "level": row.level }),
        )
        .await;
    notice_row_to_response(&state.web_db, row).await
}

#[utoipa::path(
    patch,
    path = "/{notice}",
    operation_id = "update{Owner}Notice",
    tag = "notices",
    summary = "Edit a {owner} notice",
    description = "Change some fields of a notice. Omitted fields keep their values. Use `show_until: null` to remove the end time. The same restrictions as creation apply. The end time can be in the past. Requests need {requires}.",
    params(("notice" = NoticeId, Path)),
    request_body = NoticePatch,
    responses((status = OK, description = "Edited notice", body = NoticeResponse), WebError)
)]
pub async fn update_notice(
    State(state): ApiState,
    audit: Audit,
    owner: AuthorizedNoticeScope,
    JsonBody(body): JsonBody<NoticePatch>,
) -> WebResult<Json<BaseResponse<NoticeResponse>>> {
    let row = owned_notice(&state.web_db, &owner).await?;
    let show_from = body.show_from.unwrap_or(row.show_from);
    let show_until = body.show_until.unwrap_or(row.show_until);
    let (title, message) = validate_notice_input(
        body.title.as_deref().unwrap_or(&row.title),
        body.message.as_deref().unwrap_or(&row.message),
        show_from,
        show_until,
    )?;
    let level = body.level.unwrap_or(row.level);

    let mut active = row.into_active_model();
    active.level = Set(level);
    active.title = Set(title);
    active.message = Set(message);
    active.show_from = Set(show_from);
    active.show_until = Set(show_until);
    active.updated_at = Set(gradient_types::now());
    let row = gradient_db::notices::update(&state.web_db, active)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::Notice))?;

    audit
        .write(
            owner.action(Verb::Update),
            owner.event_owner(),
            json!({ "notice_id": row.id, "title": row.title, "level": row.level }),
        )
        .await;
    notice_row_to_response(&state.web_db, row).await
}

#[utoipa::path(
    delete,
    path = "/{notice}",
    operation_id = "delete{Owner}Notice",
    tag = "notices",
    summary = "Delete a {owner} notice",
    description = "Delete a notice. Requests need {requires}.",
    params(("notice" = NoticeId, Path)),
    responses((status = OK, description = "Notice deleted", body = bool, content_type = "application/json"), WebError)
)]
pub async fn delete_notice(
    State(state): ApiState,
    audit: Audit,
    owner: AuthorizedNoticeScope,
) -> WebResult<Json<BaseResponse<bool>>> {
    let row = owned_notice(&state.web_db, &owner).await?;
    let deleted = gradient_db::notices::delete(&state.web_db, owner.filter, row.id).await?;

    audit
        .write(
            owner.action(Verb::Delete),
            owner.event_owner(),
            json!({ "notice_id": row.id, "title": row.title, "level": row.level }),
        )
        .await;
    Ok(ok_json(deleted))
}

#[utoipa::path(
    get,
    path = "/notices",
    operation_id = "listVisibleServerNotices",
    tag = "notices",
    summary = "List shown server notices",
    description = "This endpoint can list the server notices that are currently displayed on the dashboard and the overview pages. Urgent notices come first. Warnings follow, then info. Put the newest start time first inside one level. Any signed-in user can read them.",
    responses((status = OK, description = "Shown server notices", body = Vec<NoticeResponse>), WebError)
)]
pub async fn list_visible_server_notices(State(state): ApiState) -> NoticeList {
    visible(&state.web_db, NoticeOwner::Server).await
}

#[utoipa::path(
    get,
    path = "/projects/{project}/notices/active",
    operation_id = "listVisibleProjectNotices",
    tag = "notices",
    summary = "List shown project notices",
    description = "Active notices appear at the top of the project page. Project notices and all server notices make up the list. Anyone who can view a project can read the notices. Public projects don't require sign-in. Urgent notices come first. Warning notices follow. Info notices come last. Sort notices in one severity level by start time, latest first.",
    params(ProjectPath),
    responses((status = OK, description = "Shown project notices", body = Vec<NoticeResponse>), WebError)
)]
pub async fn list_visible_project_notices(
    State(state): ApiState,
    ProjectScope { project, .. }: ProjectScope<Readable>,
) -> NoticeList {
    visible(&state.web_db, NoticeOwner::Project(project.id)).await
}

#[utoipa::path(
    get,
    path = "/caches/{cache}/notices/active",
    operation_id = "listVisibleCacheNotices",
    tag = "notices",
    summary = "List shown cache notices",
    description = "Display active notices at the top of the cache page. Cache notices and all server notices appear in the list. Anyone with view access to the cache can read them. Public caches require no sign-in. Urgent notices come first. Warning notices follow. Info notices come last. Notices at the same level order by latest start time.",
    params(CachePath),
    responses((status = OK, description = "Shown cache notices", body = Vec<NoticeResponse>), WebError)
)]
pub async fn list_visible_cache_notices(
    State(state): ApiState,
    CacheScope { cache, .. }: CacheScope<Readable>,
) -> NoticeList {
    visible(&state.web_db, NoticeOwner::Cache(cache.id)).await
}
