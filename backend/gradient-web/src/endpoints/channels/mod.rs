/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod refusal;

pub(crate) use self::refusal::ChannelDownloadRefusal;
use crate::access::{Caller, TaskAccess, load_task};
use crate::api_spec::{Binary, TaskPath};
use crate::authorization::try_authenticate_basic;
use crate::client_ip::{OptionalPeer, resolve_client_ip};
use crate::error::{WebError, WebResult};
use crate::extractors::Path;
use crate::helpers::OptionExt;
use crate::resource::Resource;
use anyhow::Context;
use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use gradient_api_types::{
    BuildStatusCounts, ChannelBranchEvaluation, ChannelUpdate, TaskCommitUpdateResponse,
};
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_db::channel_updates::{get_channel_update_by_id, latest_channel_update};
use gradient_db::lookup::get_any_task_by_name;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::*;
use gradient_util::debounce::Debounce;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use uuid::Uuid;

pub(crate) fn task_channel_url(serve_url: &str, project: &str, task: &str) -> String {
    format!(
        "{}/channel/{project}/{task}",
        serve_url.trim_end_matches('/')
    )
}

pub(crate) fn channel_update_tarball_url(channel_url: &str, update: ChannelUpdateId) -> String {
    format!("{channel_url}/updates/{update}/nixexprs.tar.zst")
}

pub(crate) fn channel_branch_evaluation_from_parts(
    id: EvaluationId,
    commit_hash: &[u8],
    status: EvaluationStatus,
    created_at: chrono::NaiveDateTime,
    status_counts: &gradient_db::task_board::BuildStatusCounts,
) -> ChannelBranchEvaluation {
    let mut counts = BuildStatusCounts::default();
    for (&build_status, &count) in status_counts {
        counts.add(build_status, count);
    }
    ChannelBranchEvaluation {
        id,
        commit: hex::encode(commit_hash),
        status,
        created_at,
        total_builds: counts.total(),
        failed_builds: counts.failed + counts.dependency_failed,
    }
}

pub(crate) fn channel_update_from_row(channel_url: &str, update: MChannelUpdate) -> ChannelUpdate {
    ChannelUpdate {
        id: update.id,
        evaluation: update.evaluation,
        commit: hex::encode(&update.commit_hash),
        advanced_at: update.advanced_at,
        has_default_nix: update.has_default_nix,
        tarball_url: update
            .tarball
            .map(|_| channel_update_tarball_url(channel_url, update.id)),
    }
}

/// Public projects skip the credential check. Requests from Nix carry the netrc entry for that
/// host on every call. Keys pinned to a cache or another project reject a channel that is
/// otherwise public. A private project and a nonexistent project both return 401 without valid
/// credentials. Both return 404 with valid credentials when the caller can't read the task. The
/// response doesn't reveal which projects exist.
async fn authenticate_channel_task(
    db: &DbContext,
    jwt_secret: &SecretString,
    last_used_stamps: &Debounce<Uuid>,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    project: String,
    task: String,
) -> WebResult<(MProject, MTask)> {
    if let Some(project_task) = get_any_task_by_name(db, project.clone(), task.clone()).await?
        && project_task.0.public
    {
        return Ok(project_task);
    }
    let peer_ip = peer.map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |peer| peer.ip());
    let client_ip = resolve_client_ip(headers, peer_ip, &db.config.network.trusted_proxies);
    let credentials =
        try_authenticate_basic(&db.web_db, jwt_secret, last_used_stamps, headers, client_ip)
            .await?;
    let Some((user, decoded)) = credentials else {
        return Err(ChannelDownloadRefusal::AuthenticationRequired.into());
    };
    let caller = Caller::from_user_and_api_key(&user, decoded.api_key_context());
    if matches!(caller, Caller::Anon) {
        return Err(ChannelDownloadRefusal::AuthenticationRequired.into());
    }
    load_task(
        db,
        caller,
        decoded.api_key_context(),
        project,
        task,
        TaskAccess::Readable,
    )
    .await
}

async fn get_latest_channel_update(
    db: &DbContext,
    project: &MProject,
    task: &MTask,
) -> WebResult<(String, MChannelUpdate)> {
    if task.kind != TaskKind::BuildAndPublishChannel {
        return Err(ChannelDownloadRefusal::NotAChannelTask.into());
    }
    let update = latest_channel_update(&db.web_db, task.id)
        .await?
        .ok_or(ChannelDownloadRefusal::NoUpdateYet)?;
    let channel_url = task_channel_url(&db.config.server.serve_url, &project.name, &task.name);
    Ok((channel_url, update))
}

pub(crate) async fn add_basic_auth_challenge(mut response: Response) -> Response {
    if response.status() == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"Gradient\""),
        );
    }
    response
}

#[utoipa::path(
    get,
    path = "/channel/{project}/{task}",
    operation_id = "getChannel",
    tag = "nix-channel",
    summary = "Channel",
    description = "Current commit and updates for a channel. The first step for `nix-channel` is a read of this URL. Public projects need no credentials. Private projects require a client to authenticate with HTTP Basic. Use an API key or a session token as the password, for example from netrc. Tasks that don't publish their channel get 404. Channels with no updates get 404.",
    params(TaskPath),
    responses((status = OK, description = "Current channel update", body = TaskCommitUpdateResponse), WebError)
)]
pub async fn get_channel_task_state(
    state: State<Arc<ServerState>>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    Path((project, task)): Path<(String, String)>,
) -> WebResult<Json<TaskCommitUpdateResponse>> {
    let db = state.db();
    let (project, task) = authenticate_channel_task(
        &db,
        &state.jwt_secret,
        &state.memory.last_used_stamps,
        peer,
        &headers,
        project,
        task,
    )
    .await?;
    let (_, update) = get_latest_channel_update(&db, &project, &task).await?;
    Ok(Json(TaskCommitUpdateResponse {
        commit: hex::encode(&update.commit_hash),
        update: update.id,
        advanced_at: update.advanced_at,
    }))
}

#[utoipa::path(
    get,
    path = "/channel/{project}/{task}/nixexprs.tar.xz",
    operation_id = "getChannelTarball",
    tag = "nix-channel",
    summary = "Channel tarball",
    description = "The response is a 302 redirect to the tarball URL of the current update. That URL never changes. A flake can lock that URL in the tarball input through the `Link: <url>; rel=\"immutable\"` header.",
    params(TaskPath),
    responses((status = FOUND, description = "Redirect to `/channel/{project}/{task}/updates/{update}/nixexprs.tar.zst`"), WebError)
)]
pub async fn redirect_to_current_tarball(
    state: State<Arc<ServerState>>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    Path((project, task)): Path<(String, String)>,
) -> WebResult<Response> {
    let db = state.db();
    let (project, task) = authenticate_channel_task(
        &db,
        &state.jwt_secret,
        &state.memory.last_used_stamps,
        peer,
        &headers,
        project,
        task,
    )
    .await?;
    let (channel_url, update) = get_latest_channel_update(&db, &project, &task).await?;
    let tarball_url = channel_update_tarball_url(&channel_url, update.id);
    Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LINK, format!("<{tarball_url}>; rel=\"immutable\""))
        .header(header::LOCATION, tarball_url)
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))
        .body(Body::empty())
        .context("build response")
        .map_err(Into::into)
}

#[utoipa::path(
    get,
    path = "/channel/{project}/{task}/git-revision",
    operation_id = "getChannelGitRevision",
    tag = "nix-channel",
    summary = "Channel git revision",
    description = "Git commit hash of the current update as plain text.",
    params(TaskPath),
    responses((status = OK, description = "Commit hash", body = String, content_type = "text/plain"), WebError)
)]
pub async fn get_channel_git_revision(
    state: State<Arc<ServerState>>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    Path((project, task)): Path<(String, String)>,
) -> WebResult<Response> {
    let db = state.db();
    let (project, task) = authenticate_channel_task(
        &db,
        &state.jwt_secret,
        &state.memory.last_used_stamps,
        peer,
        &headers,
        project,
        task,
    )
    .await?;
    let (_, update) = get_latest_channel_update(&db, &project, &task).await?;
    Response::builder()
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )
        .body(Body::from(hex::encode(&update.commit_hash)))
        .context("build response")
        .map_err(Into::into)
}

#[utoipa::path(
    get,
    path = "/channel/{project}/{task}/updates/{update}/nixexprs.tar.zst",
    operation_id = "getChannelUpdateTarball",
    tag = "nix-channel",
    summary = "Channel update tarball",
    description = "URLs of this form return the stored tarball of one channel update. The bytes at this URL never change. Retention policies store tarballs for the latest 20 updates. Older updates return 410.",
    params(("project" = String, Path), ("task" = String, Path), ("update" = ChannelUpdateId, Path)),
    responses(
        (status = OK, description = "Tarball stream", body = Binary, content_type = "application/zstd"),
        (status = NOT_MODIFIED, description = "`If-None-Match` names this update"),
        WebError
    )
)]
pub async fn stream_channel_update_tarball(
    state: State<Arc<ServerState>>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    Path((project, task, update)): Path<(String, String, ChannelUpdateId)>,
) -> WebResult<Response> {
    let (_, task) = authenticate_channel_task(
        &state.db(),
        &state.jwt_secret,
        &state.memory.last_used_stamps,
        peer,
        &headers,
        project,
        task,
    )
    .await?;
    let update = get_channel_update_by_id(&state.web_db, update)
        .await?
        .filter(|update| update.task == task.id)
        .or_not_found(Resource::ChannelUpdate)?;
    let etag = format!("\"{}\"", update.id);
    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|tag| tag.trim() == etag));
    if unchanged {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .body(Body::empty())
            .context("build response")
            .map_err(Into::into);
    }
    let Some(key) = update.tarball else {
        return Err(ChannelDownloadRefusal::TarballRemoved.into());
    };
    let (size, stream) = state
        .nar_storage
        .open_channel_tarball_stream(&key)
        .await
        .context("read channel tarball")?
        .ok_or(ChannelDownloadRefusal::TarballRemoved)?;
    Response::builder()
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/zstd"),
        )
        .header(header::CONTENT_LENGTH, size)
        .header(header::ETAG, etag)
        .body(Body::from_stream(stream))
        .context("build response")
        .map_err(Into::into)
}
