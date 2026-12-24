/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{Caller, ProjectItemAccessRequirement};
use crate::authorization::{
    AnonymousWebSocketOpenLimitByIpAddress, AnonymousWebsocketConnectionLimitReachedRefusal,
    MaybeApiKey, MaybeUser,
};
use crate::client_ip::ClientIp;
use crate::endpoints::accept_header_parsing::request_accepts_media_type;
use crate::endpoints::log_stream::{LogBodyFormat, stream_filtered_log};
use crate::error::{WebError, WebResult};
use crate::extractors::{Path, Query};
use async_stream::stream;
use axum::Extension;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum_streams::StreamBodyAs;
use gradient_core::ServerState;
use gradient_db::lookup::by_id;
use gradient_db::scheduling::build_attempt::latest_attempt_id;
use gradient_db::status::log_tail::LogTail;
use gradient_types::*;
use gradient_util::net::rate_limit_key_for_client_ip;
use serde::Deserialize;
use std::sync::Arc;
use tokio::time::Duration;

use super::BuildAccessContext;

const POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum BuildLogOutputFormat {
    Ansi,
    Plain,
}

#[derive(Deserialize, Debug, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct BuildLogQuery {
    #[param(inline)]
    format: Option<BuildLogOutputFormat>,
}

#[utoipa::path(
    get,
    path = "/builds/{build}/log",
    operation_id = "getBuildLog",
    tag = "builds",
    summary = "Get build log",
    description = "Return the entire build log. Return an empty string when no log is present. Pick `plain` (drop color codes) or `ansi` (keep color codes) with the `format` query parameter. Requests that specify `Accept: text/plain` return the raw text of the log. The default value is `plain`. Other requests return the log as a JSON string. The default value is `ansi`. Failed build logs leave out Nix's hint to run `nix log …` for the full log. That command can only run on the server.\n\nA `Substituted` build (its outputs came from a cache) has no log of its\nown, so the log of the most recent prior build of the same derivation is\nreturned instead. The chunk/lines endpoints fall back the same way.\n\nThis endpoint can return the log of the latest attempt, unless the request can set `attempt` to an earlier attempt (see `GET /builds/{build}/attempts`). Retries create a new attempt. The log of the first attempt is still readable.\n\n**Access:** Accessible to members of any project whose evaluation references this derivation (a derivation is built once and shared across projects via cache reachability). See `docs/src/concepts/overview.md#shared-builds`.",
    params(("build" = BuildJobId, Path), BuildLogQuery, super::BuildLogAttemptQuery),
    responses(
        (status = OK, description = "Build log", content(
            (String = "application/json"),
            (String = "text/plain"),
        )),
        WebError
    )
)]
pub async fn get_build_log(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(build_id): Path<BuildJobId>,
    Query(query): Query<BuildLogQuery>,
    Query(attempt): Query<super::BuildLogAttemptQuery>,
    headers: HeaderMap,
) -> WebResult<Response> {
    let ctx = BuildAccessContext::load(
        &state.web_db,
        build_id,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let log_attempt = super::effective_log_id(&state.web_db, &ctx.shared_build, &attempt).await?;
    let wants_text = request_accepts_media_type(&headers, "text/plain");
    let format = query.format.unwrap_or(if wants_text {
        BuildLogOutputFormat::Plain
    } else {
        BuildLogOutputFormat::Ansi
    });
    let failed = ctx.shared_build.status.is_failure();
    let filter = move |mut part: String| {
        if failed {
            part = gradient_sources::strip_nix_log_pointer_from_build_log(&part);
        }
        if format == BuildLogOutputFormat::Plain {
            part = gradient_sources::strip_ansi_escape_sequences(&part);
        }
        part
    };
    let (body_format, content_type) = if wants_text {
        (LogBodyFormat::Text, "text/plain; charset=utf-8")
    } else {
        (LogBodyFormat::JsonAnswer, "application/json")
    };
    let body = stream_filtered_log(Arc::clone(&state), log_attempt, body_format, filter).await?;
    Ok(([(header::CONTENT_TYPE, content_type)], body).into_response())
}

#[utoipa::path(
    post,
    path = "/builds/{build}/log",
    operation_id = "streamBuildLog",
    tag = "builds",
    summary = "Stream build log",
    description = "Open a streaming NDJSON response: emit the full existing log first, then\nstream new chunks as they arrive. Close the stream once the build has left\nthe `Building` state. Chunks hold no more than 256 KiB each, split at a\nline end. Empty strings arrive as keepalives at stream start and after\n15 seconds without output. Ignore them.\n\nServers that can't read the log or the database abort the response instead of\nending it. Connect again to get the log from the start.",
    params(("build" = BuildJobId, Path)),
    responses((status = OK, description = "NDJSON log stream", body = String, content_type = "application/x-ndjson"), WebError)
)]
pub(crate) async fn post_build_log(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(ClientIp(client_ip)): Extension<ClientIp>,
    Extension(anonymous_open_limit): Extension<Arc<AnonymousWebSocketOpenLimitByIpAddress>>,
    Path(build_id): Path<BuildJobId>,
) -> Result<Response, WebError> {
    let anonymous_log_stream_permit = if maybe_user.is_none() && api_key.0.is_none() {
        Some(
            anonymous_open_limit
                .try_acquire_open_slot_for_key(rate_limit_key_for_client_ip(client_ip))
                .ok_or(AnonymousWebsocketConnectionLimitReachedRefusal::ClientAddressAtAnonymousWebSocketLimit)?,
        )
    } else {
        None
    };
    let ctx = BuildAccessContext::load(
        &state.web_db,
        build_id,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let shared_build_id = ctx.shared_build.id;

    let stream = stream! {
        let _anonymous_log_stream_permit = anonymous_log_stream_permit;
        use gradient_entity::build::BuildStatus;

        let mut tail = LogTail::default();
        let mut poll = tokio::time::interval(POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        'follow: loop {
            poll.tick().await;

            let shared_build = match by_id::<EDerivationBuild, _>(&state.web_db, shared_build_id).await {
                Ok(Some(shared_build)) => shared_build,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(%shared_build_id, error = %e, "build log stream could not load the build");
                    yield Err(axum::Error::new(e));
                    break;
                }
            };

            if matches!(shared_build.status, BuildStatus::Created | BuildStatus::Queued) {
                continue;
            }

            let attempt = match latest_attempt_id(&state.web_db, shared_build_id).await {
                Ok(Some(attempt)) => attempt,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(%shared_build_id, error = %e, "The stream of the build log failed to load the build attempt");
                    yield Err(axum::Error::new(e));
                    break;
                }
            };

            loop {
                match tail.read_next_part(&state.web_db, state.log_storage.as_ref(), attempt).await {
                    Ok(text) if text.is_empty() => break,
                    Ok(text) => yield Ok(text),
                    Err(e) => {
                        tracing::warn!(%shared_build_id, error = %e, "build log stream could not read the log");
                        yield Err(axum::Error::new(e));
                        break 'follow;
                    }
                }
            }

            if shared_build.status != BuildStatus::Building {
                break;
            }
        }
    };

    let mut response =
        StreamBodyAs::json_nl_with_errors(crate::endpoints::log_stream::keepalive_chunks(stream))
            .into_response();

    response
        .headers_mut()
        .insert("X-Accel-Buffering", HeaderValue::from_static("no"));

    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));

    Ok(response)
}
