/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::dispatch::{BuildRequestOptions, DispatchResponse, finalize_build_request, parent_job};
use super::refusal::BuildRequestRefusal;
use crate::access::{Caller, ProjectAccess, load_project};
use crate::api_spec::Binary;
use crate::authorization::{MaybeApiKey, Principal};
use crate::endpoints::ChunkReceived;
use crate::endpoints::upload_chunk::{delete_upload_after_finalize, write_chunk_at_offset};
use crate::error::{WebError, WebResult};
use crate::extractors::{JsonBody, Path, Query};
use crate::helpers::ok_json;
use crate::permissions::Permission;
use anyhow::Context;
use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Multipart, State};
pub use gradient_api_types::SourceFinalize;
use gradient_core::ServerState;
use gradient_db::chunked_upload_queries::{
    ChunkedUploadKey, UploadKind, find_chunked_upload, sum_received_bytes,
};
use gradient_storage::source_nar::source_nar_from_bytes;
use gradient_types::{BaseResponse, MUser};
use serde::Deserialize;
use std::sync::Arc;
use tokio::io::AsyncReadExt as _;

#[derive(utoipa::ToSchema)]
pub struct SourceUploadForm {
    #[schema(value_type = String, format = Binary)]
    pub nar: Vec<u8>,
    pub target: Option<String>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SourceQuery {
    pub project: String,
}

#[utoipa::path(
    post,
    path = "/build-requests/source",
    operation_id = "postBuildRequestSource",
    tag = "build-requests",
    summary = "Upload a pre-packed source NAR and queue an evaluation (single-shot)",
    description = "One-shot alternative to the manifest/blob flow for clients built with\nthe `nix` feature. The client NAR-packs the git-tracked source itself\nand uploads it here; the server computes the `/nix/store/<hash>-source`\npath, signs it, lazily creates the per-project `build-request` task, and\nqueues an evaluation. The whole NAR is one request, bounded by\n`max_source_upload_size`; large sources should use the chunked\n`POST /build-requests/source/{upload}/chunk` + `finalize` flow instead.",
    params(SourceQuery),
    request_body(content = SourceUploadForm, content_type = "multipart/form-data"),
    responses((status = OK, description = "Evaluation queued", body = DispatchResponse), WebError)
)]
pub async fn post_source(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    principal: Option<Extension<Principal>>,
    Query(query): Query<SourceQuery>,
    mut multipart: Multipart,
) -> WebResult<Json<BaseResponse<DispatchResponse>>> {
    let project = load_project(
        &state.0.db(),
        Caller::User(&user),
        api_key.as_ref(),
        query.project,
        ProjectAccess::Require {
            permission: Permission::TriggerEvaluation,
            reject_managed: false,
        },
    )
    .await?;

    let mut nar_bytes: Option<Vec<u8>> = None;
    let mut target: Option<String> = None;

    while let Some(field) =
        multipart
            .next_field()
            .await
            .map_err(|e| BuildRequestRefusal::InvalidMultipartPayload {
                reason: e.to_string(),
            })?
    {
        match field.name() {
            Some("nar") => {
                let data = field
                    .bytes()
                    .await
                    .map_err(|e| BuildRequestRefusal::UnreadableNar {
                        reason: e.to_string(),
                    })?;
                nar_bytes = Some(data.to_vec());
            }
            Some("target") => target = field.text().await.ok(),
            _ => {}
        }
    }

    let nar_bytes = nar_bytes.ok_or(BuildRequestRefusal::MissingNarField)?;
    if nar_bytes.is_empty() {
        return Err(BuildRequestRefusal::EmptyNarField.into());
    }

    let nar = source_nar_from_bytes(nar_bytes)
        .await
        .context("read source NAR")?;

    let response = finalize_build_request(
        &state.db(),
        &state.graph,
        project.id,
        &user,
        &nar,
        BuildRequestOptions {
            target,
            input_overrides: Vec::new(),
            run: None,
            source: None,
            session: None,
            parent_job: parent_job(principal),
        },
    )
    .await?;

    Ok(ok_json(response))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SourceChunkQuery {
    offset: u64,
    project: String,
}

fn source_upload_key<'a>(user: &MUser, upload: &'a str) -> ChunkedUploadKey<'a> {
    ChunkedUploadKey {
        kind: UploadKind::Source,
        owner: user.id.into_inner(),
        name: upload,
    }
}

fn require_safe_upload_id(upload: &str) -> WebResult<()> {
    if upload.is_empty() || upload.contains('/') || upload.contains("..") {
        return Err(BuildRequestRefusal::InvalidUploadId.into());
    }
    Ok(())
}

#[utoipa::path(
    put,
    path = "/build-requests/source/{upload}/chunk",
    operation_id = "putBuildRequestSourceChunk",
    tag = "build-requests",
    summary = "Append a chunk of a source NAR to a staged upload",
    description = "Large source NARs stream to the server in slices, so requests never hit the limit on body size.\nThe client can choose `upload`.\nThe CLI can use the content hash of the NAR as that ID, so retries can resume.\nMatch `offset` to the number of bytes already received.\nUse `0` to start a new upload.\nMismatches add no bytes.\nThe server can return the authoritative `received`, so the client can resume.\nUse `triggerEvaluation` on `project`.\nAll incomplete uploads for one user share one `max_source_upload_size` limit.\nUse `POST /build-requests/source/{upload}/finalize` to finalize the upload.",
    params(("upload" = String, Path), SourceChunkQuery),
    request_body(content = Binary, content_type = "application/octet-stream"),
    responses((status = OK, description = "Chunk staged; returns total bytes received so far.", body = ChunkReceived), WebError)
)]
pub async fn source_chunk(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(upload): Path<String>,
    Query(SourceChunkQuery { offset, project }): Query<SourceChunkQuery>,
    body: Bytes,
) -> WebResult<Json<BaseResponse<ChunkReceived>>> {
    require_safe_upload_id(&upload)?;

    let max = u64::try_from(state.config.http.max_source_upload_size.get()).unwrap_or(u64::MAX);
    let end = offset.saturating_add(body.len() as u64);
    if end > max {
        return Err(BuildRequestRefusal::SourceUploadTooLarge { max }.into());
    }

    load_project(
        &state.0.db(),
        Caller::User(&user),
        api_key.as_ref(),
        project,
        ProjectAccess::Require {
            permission: Permission::TriggerEvaluation,
            reject_managed: false,
        },
    )
    .await?;

    let key = source_upload_key(&user, &upload);
    let staged = find_chunked_upload(&state.web_db, key)
        .await?
        .map_or(0, |staged| staged.received_bytes);
    let staged_by_user =
        sum_received_bytes(&state.web_db, UploadKind::Source, user.id.into_inner()).await?;
    if staged_by_user.saturating_sub(staged).saturating_add(end) > max {
        return Err(BuildRequestRefusal::StagedSourceUploadsTooLarge { max }.into());
    }
    let received =
        write_chunk_at_offset(&state.web_db, &state.nar_storage, key, offset, body).await?;

    Ok(ok_json(ChunkReceived { received }))
}

#[utoipa::path(
    post,
    path = "/build-requests/source/{upload}/finalize",
    operation_id = "postBuildRequestSourceFinalize",
    tag = "build-requests",
    summary = "Finalise a chunked source upload and queue an evaluation",
    description = "Rebuild the staged source NAR for `upload`.\nCompute and sign the `/nix/store/<hash>-source` path of that NAR.\nCreate a `build-request` task for each project on demand.\nEnqueue the evaluation.\nDrop the staged upload.",
    params(("upload" = String, Path), SourceQuery),
    request_body = SourceFinalize,
    responses((status = OK, description = "Evaluation queued", body = DispatchResponse), WebError)
)]
pub async fn source_finalize(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    principal: Option<Extension<Principal>>,
    Path(upload): Path<String>,
    Query(query): Query<SourceQuery>,
    JsonBody(body): JsonBody<SourceFinalize>,
) -> WebResult<Json<BaseResponse<DispatchResponse>>> {
    require_safe_upload_id(&upload)?;

    let project = load_project(
        &state.0.db(),
        Caller::User(&user),
        api_key.as_ref(),
        query.project,
        ProjectAccess::Require {
            permission: Permission::TriggerEvaluation,
            reject_managed: false,
        },
    )
    .await?;

    let key = source_upload_key(&user, &upload);
    let staged = find_chunked_upload(&state.web_db, key).await?.ok_or(
        BuildRequestRefusal::NoStagedSourceUpload {
            reason: "no chunks arrived for this upload".into(),
        },
    )?;
    if staged.received_bytes == 0 {
        delete_upload_after_finalize(&state.web_db, &state.nar_storage, key, staged.upload_try_id)
            .await;
        return Err(BuildRequestRefusal::EmptySourceUpload.into());
    }
    let mut nar_bytes = Vec::new();
    state
        .nar_storage
        .stream_chunks(staged.upload_try_id, staged.chunk_ids)
        .read_to_end(&mut nar_bytes)
        .await
        .map_err(|e| BuildRequestRefusal::NoStagedSourceUpload {
            reason: e.to_string(),
        })?;

    let nar = source_nar_from_bytes(nar_bytes)
        .await
        .context("read source NAR")?;

    let input_overrides = body
        .input_overrides
        .into_iter()
        .map(|o| (o.input_name, o.url))
        .collect();

    let response = finalize_build_request(
        &state.db(),
        &state.graph,
        project.id,
        &user,
        &nar,
        BuildRequestOptions {
            target: body.target,
            input_overrides,
            run: body.run,
            source: body.source,
            session: None,
            parent_job: parent_job(principal),
        },
    )
    .await?;

    delete_upload_after_finalize(&state.web_db, &state.nar_storage, key, staged.upload_try_id)
        .await;

    Ok(ok_json(response))
}

#[cfg(test)]
mod tests {
    use super::require_safe_upload_id;

    #[test]
    fn upload_id_rejects_path_traversal() {
        assert!(require_safe_upload_id("a1b2c3deadbeef").is_ok());
        assert!(require_safe_upload_id("").is_err());
        assert!(require_safe_upload_id("a/b").is_err());
        assert!(require_safe_upload_id("..").is_err());
        assert!(require_safe_upload_id("../../etc/passwd").is_err());
    }
}
