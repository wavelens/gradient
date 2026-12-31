/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::dispatch::{
    BuildRequestOptions, DispatchResponse, check_build_request_before_archive,
    finalize_build_request,
};
use super::refusal::BuildRequestRefusal;
use crate::access::{ProjectAccess, load_project};
use crate::api_spec::Binary;
use crate::authorization::MaybeApiKey;
use crate::endpoints::ChunkReceived;
use crate::endpoints::caches::admit::admit;
use crate::endpoints::upload_chunk::{
    delete_chunks_or_restore_upload, delete_stored_chunks, spawn_detached, write_chunk_at_offset,
};
use crate::error::{WebError, WebResult};
use crate::extractors::{JsonBody, Path, Query};
use crate::helpers::ok_json;
use crate::permissions::Permission;
use crate::scope::{RequestUser as _, WorkCaller};
use crate::upload_body::{UploadBody, into_async_read, upload_error_to_http, wait_for_first_bytes};
use axum::Extension;
use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, State};
pub use gradient_api_types::SourceFinalize;
use gradient_core::ServerState;
use gradient_db::chunked_upload_queries::{
    ChunkedUploadKey, UploadKind, delete_chunked_upload_if_try_id_matches, find_chunked_upload,
    sum_received_bytes,
};
use gradient_storage::NarStore;
use gradient_types::BaseResponse;
use serde::Deserialize;
use std::sync::Arc;
use uuid::Uuid;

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
    sender: WorkCaller,
    Extension(api_key): Extension<MaybeApiKey>,
    Query(query): Query<SourceQuery>,
    UploadBody {
        content: multipart, ..
    }: UploadBody<Multipart>,
) -> WebResult<Json<BaseResponse<DispatchResponse>>> {
    let db = state.db();
    let project = load_project(
        &db,
        sender.caller(api_key.as_ref()),
        api_key.as_ref(),
        query.project,
        ProjectAccess::Require {
            permission: Permission::TriggerEvaluation,
            reject_managed: false,
        },
    )
    .await?;

    let upload_try_id = Uuid::now_v7();
    let response = async {
        let (nar_chunk, nar_size, target) =
            read_source_upload(&state.nar_storage, upload_try_id, multipart).await?;
        let options = check_build_request_before_archive(
            &db,
            &project,
            BuildRequestOptions {
                target,
                input_overrides: Vec::new(),
                run: None,
                source: None,
                session: None,
            },
        )
        .await?;
        let permit = admit(
            &state.config,
            &state.memory.upload_admission,
            &sender,
            nar_size,
        )
        .await?;
        finalize_build_request(
            &db,
            &state.graph,
            &project,
            &sender,
            options,
            state
                .nar_storage
                .stream_chunks(upload_try_id, vec![(nar_chunk, nar_size)]),
            permit,
        )
        .await
    }
    .await;
    delete_stored_chunks(&state.nar_storage, upload_try_id).await;

    Ok(ok_json(response?))
}

async fn read_source_upload(
    nar_storage: &NarStore,
    upload_try_id: Uuid,
    mut multipart: Multipart,
) -> WebResult<(Uuid, u64, Option<String>)> {
    let mut nar = None;
    let mut target = None;
    while let Some(field) =
        multipart
            .next_field()
            .await
            .map_err(upload_error_to_http(|reason| {
                BuildRequestRefusal::InvalidMultipartPayload { reason }
            }))?
    {
        match field.name() {
            Some("nar") => {
                nar = Some(
                    nar_storage
                        .write_upload_chunk(upload_try_id, into_async_read(field))
                        .await?,
                );
            }
            Some("target") => target = field.text().await.ok(),
            _ => {}
        }
    }
    let (chunk, size) = nar.ok_or(BuildRequestRefusal::MissingNarField)?;
    if size == 0 {
        return Err(BuildRequestRefusal::EmptyNarField.into());
    }
    Ok((chunk, size, target))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SourceChunkQuery {
    offset: u64,
    project: String,
}

fn source_upload_key<'a>(sender: &WorkCaller, upload: &'a str) -> ChunkedUploadKey<'a> {
    ChunkedUploadKey {
        kind: UploadKind::Source,
        owner: match sender {
            WorkCaller::User(user) => user.id.into_inner(),
            WorkCaller::ApiKey(key) => key.into_inner(),
            WorkCaller::Job(job) => job.job.into_inner(),
        },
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
    sender: WorkCaller,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(upload): Path<String>,
    Query(SourceChunkQuery { offset, project }): Query<SourceChunkQuery>,
    UploadBody {
        content: body,
        stated_size,
    }: UploadBody<Body>,
) -> WebResult<Json<BaseResponse<ChunkReceived>>> {
    require_safe_upload_id(&upload)?;

    let max = u64::try_from(state.config.http.max_source_upload_size.get()).unwrap_or(u64::MAX);
    let stated_end = offset.saturating_add(stated_size.unwrap_or_default());
    if stated_end > max {
        return Err(BuildRequestRefusal::SourceUploadTooLarge { max }.into());
    }

    load_project(
        &state.0.db(),
        sender.caller(api_key.as_ref()),
        api_key.as_ref(),
        project,
        ProjectAccess::Require {
            permission: Permission::TriggerEvaluation,
            reject_managed: false,
        },
    )
    .await?;

    let body = wait_for_first_bytes(body).await;
    let key = source_upload_key(&sender, &upload);
    let staged = find_chunked_upload(&state.web_db, key)
        .await?
        .map_or(0, |staged| staged.received_bytes);
    let staged_by_owner = sum_received_bytes(&state.web_db, UploadKind::Source, key.owner).await?;
    let max_end = max.saturating_sub(staged_by_owner.saturating_sub(staged));
    if stated_end > max_end {
        return Err(BuildRequestRefusal::StagedSourceUploadsTooLarge { max }.into());
    }
    let received = write_chunk_at_offset(
        &state.web_db,
        &state.nar_storage,
        key,
        offset,
        body,
        max_end,
    )
    .await?;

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
    sender: WorkCaller,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(upload): Path<String>,
    Query(query): Query<SourceQuery>,
    JsonBody(body): JsonBody<SourceFinalize>,
) -> WebResult<Json<BaseResponse<DispatchResponse>>> {
    require_safe_upload_id(&upload)?;

    let db = state.db();
    let project = load_project(
        &db,
        sender.caller(api_key.as_ref()),
        api_key.as_ref(),
        query.project,
        ProjectAccess::Require {
            permission: Permission::TriggerEvaluation,
            reject_managed: false,
        },
    )
    .await?;

    let key = source_upload_key(&sender, &upload);
    let not_staged = || BuildRequestRefusal::NoStagedSourceUpload {
        reason: "no chunks arrived for this upload".into(),
    };
    let staged = find_chunked_upload(&state.web_db, key)
        .await?
        .ok_or_else(not_staged)?;
    if staged.received_bytes == 0 {
        return Err(BuildRequestRefusal::EmptySourceUpload.into());
    }

    let input_overrides = body
        .input_overrides
        .into_iter()
        .map(|o| (o.input_name, o.url))
        .collect();

    let options = check_build_request_before_archive(
        &db,
        &project,
        BuildRequestOptions {
            target: body.target,
            input_overrides,
            run: body.run,
            source: body.source,
            session: None,
        },
    )
    .await?;
    let permit = admit(
        &state.config,
        &state.memory.upload_admission,
        &sender,
        staged.received_bytes,
    )
    .await?;
    let response = spawn_detached(&state.shutdown.clone(), async move {
        let key = source_upload_key(&sender, &upload);
        if !delete_chunked_upload_if_try_id_matches(&state.web_db, key, staged.upload_try_id)
            .await?
        {
            return Err(not_staged().into());
        }
        let response = finalize_build_request(
            &db,
            &state.graph,
            &project,
            &sender,
            options,
            state
                .nar_storage
                .stream_chunks(staged.upload_try_id, staged.ordered_chunks_with_sizes()),
            permit,
        )
        .await;
        delete_chunks_or_restore_upload(
            &state.web_db,
            &state.nar_storage,
            &state.shutdown,
            key,
            &staged,
            &response,
        )
        .await;
        response
    })
    .await?;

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
