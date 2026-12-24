/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{Caller, ProjectItemAccessRequirement};
use crate::authorization::{
    MaybeApiKey, MaybeUser, StreamingResponseCredentialRecheckRequestExtractor,
};
use crate::endpoints::accept_header_parsing::request_accepts_media_type;
use crate::endpoints::log_stream::{chunks_until_access_lost, keepalive_chunks};
use crate::error::{WebError, WebResult};
use crate::extractors::{Path, Query};
use crate::helpers::ok_json;
use crate::live_log_readers::LiveLogReaders;
use axum::Extension;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, header};
use axum::response::{IntoResponse, Response};
use axum_streams::StreamBodyAs;
use gradient_core::ServerState;
use gradient_types::*;
use gradient_util::net::rate_limit_key_for_client_ip;
use serde::Deserialize;
use std::sync::Arc;

use super::BuildAccessContext;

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
    description = "Open a streaming NDJSON response: emit the full existing log first, then\nstream new chunks as they arrive. Close the stream once the build has left\nthe `Building` state. Chunks hold no more than 256 KiB each, split at a\nline end. Empty strings arrive as keepalives at stream start and after\n15 seconds without output. Ignore them.\n\nServers that can't read the log or the database abort the response instead of\nending it. Connect again to get the log from the start. The response also\naborts when callers lose access to the log.",
    params(("build" = BuildJobId, Path)),
    responses((status = OK, description = "NDJSON log stream", body = String, content_type = "application/x-ndjson"), WebError)
)]
pub(crate) async fn post_build_log(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    credentials: StreamingResponseCredentialRecheckRequestExtractor,
    Extension(live_log_readers): Extension<Arc<LiveLogReaders>>,
    Path(build_id): Path<BuildJobId>,
) -> Result<Response, WebError> {
    let ctx = BuildAccessContext::load(
        &state.web_db,
        build_id,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let log = live_log_readers.build_log_stream(&state, ctx.shared_build.id);
    let db = state.web_db.clone();
    let access =
        credentials.watch_caller_access_with_recheck(Method::POST, move |user, api_key| {
            let db = db.clone();
            async move {
                BuildAccessContext::load(
                    &db,
                    build_id,
                    Caller::from_user_and_api_key(&user, api_key.as_ref()),
                    api_key.as_ref(),
                    ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
                )
                .await
                .map(drop)
            }
        });
    let stream = keepalive_chunks(chunks_until_access_lost(log, access));

    let mut response = StreamBodyAs::json_nl_with_errors(stream).into_response();

    response
        .headers_mut()
        .insert("X-Accel-Buffering", HeaderValue::from_static("no"));

    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));

    Ok(response)
}
