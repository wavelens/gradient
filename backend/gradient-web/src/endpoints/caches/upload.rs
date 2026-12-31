/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::admit::admit_nar;
use super::refusal::{CacheRefusal, ensure_cache_enabled, try_reserve_upload_bytes};
use crate::api_spec::{Binary, CachePath};
use crate::audit::Audit;
use crate::authorization::RateLimitBucketOwner;
use crate::endpoints::ChunkReceived;
use crate::endpoints::upload_chunk::{
    delete_chunks_or_restore_upload, spawn_detached, write_chunk_at_any_offset,
    write_chunk_at_offset,
};
use crate::error::{WebError, WebResult};
use crate::extractors::{JsonBody, Query};
use crate::helpers::ok_json;
use crate::scope::{CacheScope, RequiresOrJobToken, WorkCaller, can};
use crate::upload_body::{UploadBody, into_async_read, upload_error_to_http};
use anyhow::Context;
use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::extract::multipart::{Field, Multipart};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use bytes::BytesMut;
pub use gradient_api_types::NarinfoPart;
use gradient_core::ServerState;
use gradient_db::caches::capacity::admission_bytes;
use gradient_db::chunked_upload_queries::{
    ChunkedUploadKey, ChunkedUploadRow, UploadKind, delete_chunked_upload_if_try_id_matches,
    find_chunked_upload, save_verification_result_if_try_matches_and_no_new_chunk,
};
use gradient_db::upload_reference_check::{
    UploadDestination, first_unreadable_reference_for_uploader,
};
use gradient_db::{DbContext, WebDb};
use gradient_entity::store_path_content_producer::CacheUploadChannel;
use gradient_graph::Graph;
use gradient_proto::import::{ImportInput, StoredContentProducer};
use gradient_storage::{
    MAX_IN_MEMORY_COMPRESSED_NAR_BYTES, NarStore, ServerComputedNarAndCompressedFileHashesAndSizes,
    ServerWrittenTemporaryNarKey, VerifyError,
};
use gradient_types::checked_uploader_stated_store_path_metadata::CheckedUploadedStorePathReferencesDeriverAndContentAddress;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::events::cache::NarSigned;
use gradient_types::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;

const UNPACKED_SIZE_FACTOR: u64 = 128;

#[derive(Serialize, utoipa::ToSchema)]
pub struct StoredNar {
    pub store_path: String,
    pub created: bool,
    pub signed: bool,
}

struct NarStoreOutcome {
    created: bool,
    signed: bool,
}

#[derive(utoipa::ToSchema)]
pub struct NarUploadForm {
    pub narinfo: NarinfoPart,
    #[schema(value_type = String, format = Binary)]
    pub nar: Vec<u8>,
}

#[utoipa::path(
    post,
    path = "/caches/{cache}/nars",
    operation_id = "uploadCacheNar",
    tag = "caches",
    summary = "Upload a NAR to a cache",
    description = "Upload a single NAR (its bytes and narinfo metadata) to this cache.\nSend the `narinfo` part before the `nar` part. The server can then check NARs up to 8 MiB in memory without a temporary copy in storage.\nRequires `writeStore`. The server validates the byte length against the\ndeclared `file_size`, stores the blob and records the cached path.\nUploads sign the path for this cache. Re-uploading an existing store path\nreuses the cached path and only adds this cache's signature.\nAn upload can register the path again even after removal from this cache.\nResponses without a signature for that path in the cache contain `signed: false`.\nCaches send 409 when they have a signed copy of the path with different content or references,\nor a copy that the server never verified.\n\nThe route's body limit is `GRADIENT_NAR_MAX_UPLOAD_SIZE` (default 512 MiB).\nThe bundled reverse proxy additionally caps each request body at 100 MiB,\nso NARs above that must use the chunked endpoints\n(`PUT .../nars/{hash}/chunk` + `POST .../nars/{hash}/finalize`).\n\nDeclared `file_size` plus 10 MiB over free storage on the cache or instance -> 409 upload rejection from the server.\n\nUploads fail with 409 when `trust.isolateProjects` is on and the path refers to a path that this cache does not contain and no public cache signed. Upload the referenced path first.",
    params(CachePath),
    request_body(content = NarUploadForm, content_type = "multipart/form-data"),
    responses((status = CREATED, description = "NAR stored", body = StoredNar), WebError)
)]
pub async fn nars_upload(
    CacheScope { cache, user, .. }: CacheScope<RequiresOrJobToken<can::WriteStore>>,
    credential: Option<Extension<RateLimitBucketOwner>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    UploadBody {
        content: mut multipart,
        ..
    }: UploadBody<Multipart>,
) -> WebResult<impl IntoResponse> {
    let cache = ensure_cache_enabled(cache)?;
    let (upload, location) = read_nar_upload(
        &state.cache_mapper(cache.id),
        &state.nar_storage,
        &mut multipart,
        max_upload_size(&state.config),
    )
    .await?;
    let stored = async {
        let reservation = try_reserve_upload_bytes(
            &state.db(),
            &state.memory.upload_capacity,
            &cache,
            &user,
            upload.admission_bytes(state.config.nar_store_kind),
        )
        .await?;
        upload
            .refuse_upload_when_reference_missing(&state.db(), cache.id)
            .await?;
        let _permit = admit_nar(
            &state.config,
            &state.memory.upload_admission,
            &user,
            &upload.stored_hash,
            upload.file_size,
        )
        .await?;
        let verified = verify_store_nar(&state.nar_storage, &location, &upload).await?;
        let outcome = insert_and_sign_nar(
            &state.db(),
            &state.graph,
            build_rest_upload_producer_record(cache.id, &user, credential),
            &verified,
            &upload,
        )
        .await?;
        reservation.mark_stored();
        WebResult::Ok(outcome)
    }
    .await;
    match location {
        NarUploadLocation::InMemory(_) => while let Ok(Some(_)) = multipart.next_field().await {},
        NarUploadLocation::ServerTemporaryObject(temporary) if stored.is_err() => {
            delete_temporary_nar(&state.nar_storage, &temporary).await;
        }
        NarUploadLocation::ServerTemporaryObject(_) | NarUploadLocation::Chunks { .. } => {}
    }
    let NarStoreOutcome { created, signed } = stored?;

    audit.write(Action::CacheNarUpload, EventOwner::cache(cache.id), json!({ "cache_id": cache.id.to_string(), "cache_name": cache.name, "store_path": upload.client_path, "created": created, }))
    .await;

    Ok((
        StatusCode::CREATED,
        ok_json(StoredNar {
            store_path: upload.client_path,
            created,
            signed,
        }),
    ))
}

enum NarUploadLocation {
    InMemory(Bytes),
    ServerTemporaryObject(ServerWrittenTemporaryNarKey),
    Chunks {
        upload_try_id: Uuid,
        chunks: Vec<(Uuid, u64)>,
    },
}

impl NarUploadLocation {
    fn from_row(staged: &ChunkedUploadRow) -> Self {
        Self::Chunks {
            upload_try_id: staged.upload_try_id,
            chunks: staged.ordered_chunks_with_sizes(),
        }
    }
}

/// Return a NAR of at most 8 MiB before reading the rest of the form. Unread forms take one of the
/// limited slots for request bodies. The remaining slots limit the memory that these NARs can use.
async fn read_nar_upload(
    mapper: &StorePathMapper,
    nar_storage: &NarStore,
    multipart: &mut Multipart,
    max: u64,
) -> WebResult<(MappedUpload, NarUploadLocation)> {
    let mut upload: Option<MappedUpload> = None;
    let mut temporary = None;
    let complete = async {
        while let Some(field) = multipart
            .next_field()
            .await
            .map_err(upload_error_to_http(CacheRefusal::MultipartFieldUnreadable))?
        {
            match (field.name(), upload.take()) {
                (Some("narinfo"), _) => {
                    let text = field
                        .text()
                        .await
                        .map_err(upload_error_to_http(CacheRefusal::MultipartFieldUnreadable))?;
                    let narinfo = serde_json::from_str(&text).map_err(|e| {
                        CacheRefusal::InvalidNarinfoJson {
                            reason: e.to_string(),
                        }
                    })?;
                    upload = Some(MappedUpload::new(narinfo, mapper, max)?);
                }
                (Some("nar"), Some(small))
                    if temporary.is_none()
                        && small.file_size <= MAX_IN_MEMORY_COMPRESSED_NAR_BYTES =>
                {
                    let nar = read_nar_of_declared_size(field, small.file_size).await?;
                    return Ok((small, Some(nar)));
                }
                (Some("nar"), other) if temporary.is_none() => {
                    upload = other;
                    temporary = Some(
                        nar_storage
                            .stream_reader_to_temporary_upload("oneshot", into_async_read(field))
                            .await
                            .context("write the uploaded NAR to a temporary storage object")?,
                    );
                }
                (_, other) => upload = other,
            }
        }

        let upload = upload.ok_or(CacheRefusal::MissingPart("narinfo"))?;
        let size = temporary
            .as_ref()
            .map(|(_, size)| *size)
            .ok_or(CacheRefusal::MissingPart("nar"))?;
        if size != upload.file_size {
            return Err(CacheRefusal::UploadedNarSizeMismatch {
                declared: upload.narinfo.file_size,
                got: size,
            }
            .into());
        }
        WebResult::Ok((upload, None))
    }
    .await;
    match (complete, temporary) {
        (Ok((upload, Some(nar))), _) => Ok((upload, NarUploadLocation::InMemory(nar))),
        (Ok((upload, None)), Some((temporary, _))) => {
            Ok((upload, NarUploadLocation::ServerTemporaryObject(temporary)))
        }
        (Ok((_, None)), None) => Err(CacheRefusal::MissingPart("nar").into()),
        (Err(error), temporary) => {
            if let Some((temporary, _)) = temporary {
                delete_temporary_nar(nar_storage, &temporary).await;
            }
            Err(error)
        }
    }
}

async fn delete_temporary_nar(nar_storage: &NarStore, temporary: &ServerWrittenTemporaryNarKey) {
    let _ = nar_storage
        .delete_temporary_nar_upload(temporary.as_str())
        .await;
}

async fn read_nar_of_declared_size(mut field: Field<'_>, declared: u64) -> WebResult<Bytes> {
    let mut nar = BytesMut::with_capacity(usize::try_from(declared).unwrap_or_default());
    while let Some(bytes) = field
        .chunk()
        .await
        .map_err(upload_error_to_http(CacheRefusal::MultipartFieldUnreadable))?
    {
        nar.extend_from_slice(&bytes);
        if nar.len() as u64 > declared {
            break;
        }
    }
    if nar.len() as u64 != declared {
        return Err(CacheRefusal::UploadedNarSizeMismatch {
            declared: i64::try_from(declared).unwrap_or(i64::MAX),
            got: nar.len() as u64,
        }
        .into());
    }
    Ok(nar.freeze())
}

async fn verify_store_nar(
    nar_storage: &NarStore,
    location: &NarUploadLocation,
    upload: &MappedUpload,
) -> WebResult<ServerComputedNarAndCompressedFileHashesAndSizes> {
    let narinfo = &upload.narinfo;
    let claimed = gradient_storage::ClientClaimedNarUploadHashesAndSizes {
        file_hash: &narinfo.file_hash,
        file_size: upload.file_size,
        nar_hash: &narinfo.nar_hash,
        nar_size: narinfo.nar_size.unsigned_abs(),
        claimed_store_path_references: &upload.claimed_store_path_references,
        uploaded_nar_with_stated_content_address_to_check: Some(
            gradient_storage::UploadedStorePathAndContentAddress {
                store_path: &upload.client_path,
                content_address: upload.stated.parsed_content_address(),
            },
        ),
    };
    let hash = &upload.stored_hash;
    match location {
        NarUploadLocation::InMemory(nar) => {
            nar_storage
                .store_verified_zstd_nar(hash, nar.as_ref(), &claimed)
                .await
        }
        NarUploadLocation::ServerTemporaryObject(temporary) => {
            nar_storage
                .verify_temp_nar_and_move_to_final_storage_key(hash, temporary, &claimed)
                .await
        }
        NarUploadLocation::Chunks {
            upload_try_id,
            chunks,
        } => {
            let nar = nar_storage.stream_chunks(*upload_try_id, chunks.clone());
            nar_storage
                .store_verified_zstd_nar(hash, nar, &claimed)
                .await
        }
    }
    .map_err(verify_error_to_web_error)
}

async fn insert_and_sign_nar(
    db: &DbContext,
    graph: &Graph,
    producer: StoredContentProducer,
    verified: &ServerComputedNarAndCompressedFileHashesAndSizes,
    upload: &MappedUpload,
) -> WebResult<NarStoreOutcome> {
    let upload_caches = match &producer {
        StoredContentProducer::Upload { caches, .. } => caches.clone(),
        _ => Vec::new(),
    };

    let outcome = graph
        .commit_nar(upload.import_input(verified).to_commit(producer))
        .await
        .map_err(WebError::from)?;

    if !outcome.already_holding_caches.is_empty() {
        return Err(CacheRefusal::SignedCopyDiffers {
            store_path: upload.client_path.clone(),
        }
        .into());
    }

    let signed = upload_caches
        .iter()
        .any(|cache| outcome.signed.contains(cache));
    for cache in outcome.signed {
        db.events.publish(NarSigned {
            cache,
            hash: upload.original_hash.clone(),
            dispatched_job: None,
        });
    }
    Ok(NarStoreOutcome {
        created: outcome.created,
        signed,
    })
}

fn verify_error_to_web_error(error: VerifyError) -> WebError {
    if error.is_caused_by_uploader() {
        return CacheRefusal::NarVerificationFailed {
            reason: error.to_string(),
        }
        .into();
    }
    anyhow::Error::from(error)
        .context("check and store the uploaded NAR")
        .into()
}

fn chunked_upload_key(store_hash: &str, client_upload_id: Option<Uuid>) -> String {
    match client_upload_id {
        Some(id) => format!("{store_hash}/{id}"),
        None => store_hash.to_owned(),
    }
}

fn nar_upload_key(cache: CacheId, name: &str) -> ChunkedUploadKey<'_> {
    ChunkedUploadKey {
        kind: UploadKind::Nar,
        owner: cache.into_inner(),
        name,
    }
}

fn max_upload_size(config: &RuntimeConfig) -> u64 {
    u64::try_from(config.nar.max_upload_size.get()).unwrap_or(u64::MAX)
}

struct MappedUpload {
    client_path: String,
    original_hash: String,
    stored_hash: String,
    file_size: u64,
    claimed_store_path_references: Vec<String>,
    stated: CheckedUploadedStorePathReferencesDeriverAndContentAddress,
    narinfo: NarinfoPart,
}

impl MappedUpload {
    fn new(
        mut narinfo: NarinfoPart,
        mapper: &StorePathMapper,
        max_file_size: u64,
    ) -> WebResult<Self> {
        let file_size =
            u64::try_from(narinfo.file_size).map_err(|_| CacheRefusal::NegativeNarInfoSize)?;
        let nar_size =
            u64::try_from(narinfo.nar_size).map_err(|_| CacheRefusal::NegativeNarInfoSize)?;
        if file_size > max_file_size {
            return Err(CacheRefusal::NarTooLarge { max: max_file_size }.into());
        }
        let max_nar_size = max_file_size.saturating_mul(UNPACKED_SIZE_FACTOR);
        if nar_size > max_nar_size {
            return Err(CacheRefusal::DeclaredNarTooLarge { max: max_nar_size }.into());
        }
        let original = OriginalStorePath::parse(&narinfo.store_path)
            .map_err(|_| CacheRefusal::InvalidStoreHash)?;
        let client_stated = CheckedUploadedStorePathReferencesDeriverAndContentAddress::checked_from_references_deriver_and_content_address(
            std::mem::take(&mut narinfo.references),
            narinfo.deriver.take(),
            narinfo.ca.take(),
        )?;
        let claimed_store_path_references = client_stated.references().to_vec();
        let stated = client_stated.rewrite_reference_and_deriver_hashes_to_stored_hashes(mapper)?;
        let client_path = narinfo.store_path.clone();
        narinfo.store_path = mapper
            .inbound_text_if_exact_store_path(&narinfo.store_path)
            .map_err(|_| CacheRefusal::InvalidStoreHash)?;
        Ok(Self {
            client_path,
            original_hash: original.hash().to_string(),
            stored_hash: mapper.inbound_hash(original.hash().clone()).to_string(),
            file_size,
            claimed_store_path_references,
            stated,
            narinfo,
        })
    }

    fn new_matching_url_hash(
        narinfo: NarinfoPart,
        stored_hash: &str,
        mapper: &StorePathMapper,
        max_file_size: u64,
    ) -> WebResult<Self> {
        let upload = Self::new(narinfo, mapper, max_file_size)?;
        if stored_hash != upload.stored_hash {
            return Err(CacheRefusal::UrlPathStoreHashNarInfoStorePathHashMismatch.into());
        }
        Ok(upload)
    }

    fn nar_size_mismatch(&self, staged: u64) -> CacheRefusal {
        CacheRefusal::StagedNarSizeMismatch {
            declared: self.narinfo.file_size,
            staged,
        }
    }

    async fn load_complete_upload(
        &self,
        db: &WebDb,
        key: ChunkedUploadKey<'_>,
    ) -> WebResult<ChunkedUploadRow> {
        match find_chunked_upload(db, key).await? {
            Some(staged) if staged.received_bytes == self.file_size => Ok(staged),
            other => Err(self
                .nar_size_mismatch(other.map_or(0, |staged| staged.received_bytes))
                .into()),
        }
    }

    async fn is_nar_in_storage(
        &self,
        nar_storage: &NarStore,
        verified: &ServerComputedNarAndCompressedFileHashesAndSizes,
    ) -> WebResult<bool> {
        let key = verified
            .object_storage_key_for_store_path_hash_and_compressed_file_sha256(&self.stored_hash);
        Ok(nar_storage.exists(&key).await?)
    }

    async fn refuse_upload_when_reference_missing(
        &self,
        db: &DbContext,
        cache: CacheId,
    ) -> WebResult<()> {
        if !db.config.trust.isolate_projects {
            return Ok(());
        }
        let missing = first_unreadable_reference_for_uploader(
            &db.web_db,
            UploadDestination::Cache(cache),
            &self.stored_hash,
            self.stated.references(),
        )
        .await?;
        match missing {
            Some(position) => Err(CacheRefusal::ReferencedPathNotStored {
                store_path: self.client_path.clone(),
                reference: self.claimed_store_path_references[position].clone(),
            }
            .into()),
            None => Ok(()),
        }
    }

    fn admission_bytes(&self, kind: NarStoreKind) -> u64 {
        let nar_size = u64::try_from(self.narinfo.nar_size).unwrap_or_default();
        admission_bytes(kind, self.file_size, nar_size)
    }

    fn import_input<'a>(
        &'a self,
        verified: &'a ServerComputedNarAndCompressedFileHashesAndSizes,
    ) -> ImportInput<'a> {
        ImportInput {
            store_path: &self.narinfo.store_path,
            verified,
            references: self.stated.references(),
            deriver: self.stated.deriver(),
            ca: self.stated.checked_content_address_text(),
        }
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct NarChunkQuery {
    offset: u64,
    client_upload_id: Option<Uuid>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct NarChunkFinalizeQuery {
    client_upload_id: Option<Uuid>,
}

fn build_rest_upload_producer_record(
    cache: CacheId,
    uploader: &WorkCaller,
    credential: Option<Extension<RateLimitBucketOwner>>,
) -> StoredContentProducer {
    StoredContentProducer::Upload {
        caches: vec![cache],
        user: uploader.user_id(),
        api_key: match credential {
            Some(Extension(RateLimitBucketOwner::ApiKey(key))) => Some(key),
            _ => None,
        },
        channel: CacheUploadChannel::RestHttpApiUpload,
    }
}

fn parse_upload_path_to_store_hash(segment: &str, mapper: &StorePathMapper) -> WebResult<String> {
    let original_hash = StoreHash::parse(segment)
        .or_else(|_| OriginalStorePath::parse(segment).map(|path| path.hash().clone()))
        .map_err(|_| CacheRefusal::InvalidStoreHash)?;
    Ok(mapper.inbound_hash(original_hash).to_string())
}

#[utoipa::path(
    put,
    path = "/caches/{cache}/nars/{hash}/chunk",
    operation_id = "uploadCacheNarChunk",
    tag = "caches",
    summary = "Append a chunk of a NAR being uploaded",
    description = "Store one NAR slice per `(cache, hash)` in the staged upload.\nAll server instances share the staged upload, so consecutive chunks can reach different instances.\nUse this endpoint to upload a large NAR in multiple requests when the NAR is larger than the per-request body size limit of the reverse proxy.\nA request to this endpoint must include `writeStore`.\nA `offset == 0` can start a new upload (and discard previously staged bytes).\nAdd a chunk only if the value of `offset` is equal to the bytes that are already staged.\nThe `received` of the response is the authoritative value.\nThe client can set the next offset to that value, resend the chunk when there is no progress and call `POST .../finalize` when `received` is equal to the NAR size.\n\nThe chunk with `offset == 0` can start an upload. The API can return 409 when free storage on the cache or instance is under 10 MiB. Only the first chunk is subject to the check, so later chunks of an upload in progress can complete. Calls to `POST .../finalize` compare the declared `file_size` with free storage again.\n\nThe client can send chunks of one NAR in parallel and in any order, and add `client_upload_id`, a client-created UUID for each upload. Pass the same value in `POST .../finalize`. The server can store each offset once, so the client can safely resend chunks. `received` is the total of all stored chunks. The server can check free storage per chunk. Servers that support this respond to `POST .../nars/missing` with `accepts_parallel_chunks: true`.\n\nThe server can read a limited number of upload bodies at the same time. Additional requests wait 20 seconds, then return a 503 with `Retry-After`. The header `Prefer: wait=<seconds>` can extend this time up to 600 seconds.",
    params(CachePath, ("hash" = String, Path), NarChunkQuery),
    request_body(content = Binary, content_type = "application/octet-stream"),
    responses((status = OK, description = "Chunk staged", body = ChunkReceived), WebError)
)]
pub async fn nar_chunk(
    CacheScope {
        cache,
        user,
        params,
        ..
    }: CacheScope<RequiresOrJobToken<can::WriteStore>>,
    state: State<Arc<ServerState>>,
    Query(NarChunkQuery {
        offset,
        client_upload_id,
    }): Query<NarChunkQuery>,
    UploadBody {
        content: body,
        stated_size,
    }: UploadBody<Body>,
) -> WebResult<impl IntoResponse> {
    let cache = ensure_cache_enabled(cache)?;
    if offset == 0 || client_upload_id.is_some() {
        drop(
            try_reserve_upload_bytes(&state.db(), &state.memory.upload_capacity, &cache, &user, 0)
                .await?,
        );
    }
    let store_hash = parse_upload_path_to_store_hash(
        &params.param::<String>("hash")?,
        &state.cache_mapper(cache.id),
    )?;

    let max = max_upload_size(&state.config);
    if offset.saturating_add(stated_size.unwrap_or_default()) > max {
        return Err(CacheRefusal::NarTooLarge { max }.into());
    }

    let name = chunked_upload_key(&store_hash, client_upload_id);
    let key = nar_upload_key(cache.id, &name);
    let (db, storage) = (&state.web_db, &state.nar_storage);
    let received = match client_upload_id {
        Some(_) => write_chunk_at_any_offset(db, storage, key, offset, body, max).await?,
        None => write_chunk_at_offset(db, storage, key, offset, body, max).await?,
    };

    Ok((StatusCode::OK, ok_json(ChunkReceived { received })))
}

#[derive(Serialize, Deserialize)]
struct VerifiedUpload {
    narinfo: NarinfoPart,
    server_computed: ServerComputedNarAndCompressedFileHashesAndSizes,
}

#[utoipa::path(
    post,
    path = "/caches/{cache}/nars/{hash}/verify",
    operation_id = "verifyCacheNarUpload",
    tag = "caches",
    summary = "Verify a chunked NAR upload",
    description = "Verify the uploaded chunks against the narinfo and store the NAR. Don't add the path to the cache yet. A client can call this request after sending all chunks, while referenced paths still upload. Later `POST .../finalize` calls with the same narinfo only add the path to the cache.\n\nThis request is optional. Servers support it when responses to `POST .../nars/missing` include `accepts_parallel_chunks: true`.\n\nRequires `writeStore`. Fails with 409 when the declared `file_size` plus 10 MiB is more than the free storage of the cache or the instance.",
    params(CachePath, ("hash" = String, Path), NarChunkFinalizeQuery),
    request_body = NarinfoPart,
    responses((status = NO_CONTENT, description = "NAR checked and stored"), WebError)
)]
pub async fn nar_verify(
    CacheScope {
        cache,
        user,
        params,
        ..
    }: CacheScope<RequiresOrJobToken<can::WriteStore>>,
    state: State<Arc<ServerState>>,
    Query(NarChunkFinalizeQuery { client_upload_id }): Query<NarChunkFinalizeQuery>,
    JsonBody(narinfo): JsonBody<NarinfoPart>,
) -> WebResult<StatusCode> {
    let cache = ensure_cache_enabled(cache)?;
    let mapper = state.cache_mapper(cache.id);
    let store_hash = parse_upload_path_to_store_hash(&params.param::<String>("hash")?, &mapper)?;
    let stated_narinfo = narinfo.clone();
    let upload = MappedUpload::new_matching_url_hash(
        narinfo,
        &store_hash,
        &mapper,
        max_upload_size(&state.config),
    )?;
    let reservation = try_reserve_upload_bytes(
        &state.db(),
        &state.memory.upload_capacity,
        &cache,
        &user,
        upload.admission_bytes(state.config.nar_store_kind),
    )
    .await?;
    let name = chunked_upload_key(&store_hash, client_upload_id);
    let staged = upload
        .load_complete_upload(&state.web_db, nar_upload_key(cache.id, &name))
        .await?;
    let permit = admit_nar(
        &state.config,
        &state.memory.upload_admission,
        &user,
        &upload.stored_hash,
        upload.file_size,
    )
    .await?;
    spawn_detached(&state.shutdown.clone(), async move {
        let _held = (reservation, permit);
        let chunks = NarUploadLocation::from_row(&staged);
        let saved = VerifiedUpload {
            narinfo: stated_narinfo,
            server_computed: verify_store_nar(&state.nar_storage, &chunks, &upload).await?,
        };
        save_verification_result_if_try_matches_and_no_new_chunk(
            &state.web_db,
            nar_upload_key(cache.id, &name),
            &staged,
            &serde_json::to_value(saved).context("serialize the verified narinfo")?,
        )
        .await?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post,
    path = "/caches/{cache}/nars/{hash}/finalize",
    operation_id = "finalizeCacheNarUpload",
    tag = "caches",
    summary = "Finalize a chunked NAR upload",
    description = "Validate a fully staged NAR against the matching narinfo.\nRequire a staged byte length of `file_size`.\nPass the same `client_upload_id` as in the chunk requests.\nImport the NAR exactly like a single upload.\nDiscard the staged upload.\nRequire `writeStore`.\n\nFinalize requests fail with 409 when the declared `file_size` plus 10 MiB go over free storage of the cache or the instance.\n\nUploads fail with 409 when `trust.isolateProjects` is on and the path refers to a path that this cache does not contain and no public cache signed. Upload the referenced path first.",
    params(CachePath, ("hash" = String, Path), NarChunkFinalizeQuery),
    request_body = NarinfoPart,
    responses((status = CREATED, description = "NAR stored", body = StoredNar), WebError)
)]
pub async fn nar_finalize(
    CacheScope {
        cache,
        user,
        params,
        ..
    }: CacheScope<RequiresOrJobToken<can::WriteStore>>,
    credential: Option<Extension<RateLimitBucketOwner>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    Query(NarChunkFinalizeQuery { client_upload_id }): Query<NarChunkFinalizeQuery>,
    JsonBody(narinfo): JsonBody<NarinfoPart>,
) -> WebResult<impl IntoResponse> {
    let cache = ensure_cache_enabled(cache)?;
    let mapper = state.cache_mapper(cache.id);
    let store_hash = parse_upload_path_to_store_hash(&params.param::<String>("hash")?, &mapper)?;
    let stated_narinfo = narinfo.clone();
    let upload = MappedUpload::new_matching_url_hash(
        narinfo,
        &store_hash,
        &mapper,
        max_upload_size(&state.config),
    )?;
    let reservation = try_reserve_upload_bytes(
        &state.db(),
        &state.memory.upload_capacity,
        &cache,
        &user,
        upload.admission_bytes(state.config.nar_store_kind),
    )
    .await?;
    upload
        .refuse_upload_when_reference_missing(&state.db(), cache.id)
        .await?;

    let name = chunked_upload_key(&store_hash, client_upload_id);
    let key = nar_upload_key(cache.id, &name);
    let staged = upload.load_complete_upload(&state.web_db, key).await?;
    let verified = staged
        .verified_narinfo
        .clone()
        .and_then(|saved| serde_json::from_value::<VerifiedUpload>(saved).ok())
        .filter(|saved| saved.narinfo == stated_narinfo)
        .map(|saved| saved.server_computed);
    let verified = match verified {
        Some(verified)
            if upload
                .is_nar_in_storage(&state.nar_storage, &verified)
                .await? =>
        {
            Some(verified)
        }
        _ => None,
    };
    let permit = match &verified {
        Some(_) => None,
        None => Some(
            admit_nar(
                &state.config,
                &state.memory.upload_admission,
                &user,
                &upload.stored_hash,
                upload.file_size,
            )
            .await?,
        ),
    };
    let stored = spawn_detached(&state.shutdown.clone(), async move {
        let key = nar_upload_key(cache.id, &name);
        if !delete_chunked_upload_if_try_id_matches(&state.web_db, key, staged.upload_try_id)
            .await?
        {
            return Err(upload.nar_size_mismatch(0).into());
        }
        let outcome = async {
            let verified = match verified {
                Some(verified) => verified,
                None => {
                    let chunks = NarUploadLocation::from_row(&staged);
                    verify_store_nar(&state.nar_storage, &chunks, &upload).await?
                }
            };
            insert_and_sign_nar(
                &state.db(),
                &state.graph,
                build_rest_upload_producer_record(cache.id, &user, credential),
                &verified,
                &upload,
            )
            .await
        }
        .await;
        drop(permit);
        delete_chunks_or_restore_upload(
            &state.web_db,
            &state.nar_storage,
            &state.shutdown,
            key,
            &staged,
            &outcome,
        )
        .await;
        let NarStoreOutcome { created, signed } = outcome?;
        reservation.mark_stored();

        audit.write(Action::CacheNarUpload, EventOwner::cache(cache.id), json!({ "cache_id": cache.id.to_string(), "cache_name": cache.name, "store_path": upload.client_path, "created": created, "chunked": true, }))
            .await;
        Ok(StoredNar {
            store_path: upload.client_path,
            created,
            signed,
        })
    })
    .await?;

    Ok((StatusCode::CREATED, ok_json(stored)))
}

#[cfg(test)]
mod tests {
    use super::{MappedUpload, NarinfoPart, parse_upload_path_to_store_hash};
    use gradient_entity::{
        EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, IdentityMapping, RotatedHashMapping,
    };
    use gradient_types::{CacheId, StorePathMapper};
    use std::sync::Arc;

    const MAX_FILE_SIZE: u64 = 1 << 20;

    fn part(store_path: String, references: Vec<String>) -> NarinfoPart {
        NarinfoPart {
            store_path,
            file_hash: "sha256:0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73".into(),
            file_size: 5,
            nar_size: 5,
            nar_hash: "sha256:0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73".into(),
            references,
            deriver: None,
            ca: None,
        }
    }

    fn rotated() -> StorePathMapper {
        StorePathMapper::for_cache(Arc::new(RotatedHashMapping), CacheId::nil())
    }

    fn narinfo_part_for_bytes_with_matching_hashes(compressed: &[u8], nar: &[u8]) -> NarinfoPart {
        use sha2::Digest as _;
        NarinfoPart {
            file_hash: gradient_storage::file_hash_sri(compressed),
            file_size: compressed.len() as i64,
            nar_size: nar.len() as i64,
            nar_hash: format!("sha256:{}", hex::encode(sha2::Sha256::digest(nar))),
            ..part(
                format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-hello"),
                Vec::new(),
            )
        }
    }

    fn rest_http_api_upload_producer_with_nil_cache_id_and_no_user_or_api_key()
    -> gradient_proto::import::StoredContentProducer {
        gradient_proto::import::StoredContentProducer::Upload {
            caches: vec![CacheId::nil()],
            user: None,
            api_key: None,
            channel: super::CacheUploadChannel::RestHttpApiUpload,
        }
    }

    fn test_server_state_with_empty_database_and_local_nar_storage(
        dir: &std::path::Path,
    ) -> Arc<gradient_core::ServerState> {
        gradient_test_support::state::TestState::new()
            .web_db(gradient_fixtures::mock::empty_db())
            .nar_storage(gradient_storage::NarStore::local(dir).unwrap())
            .build()
    }

    fn collect_regular_file_paths_recursively(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .flat_map(|entry| {
                let path = entry.path();
                if path.is_dir() {
                    collect_regular_file_paths_recursively(&path)
                } else {
                    vec![path]
                }
            })
            .collect()
    }

    #[test]
    fn rest_upload_rejects_malformed_content_address() {
        let mut metadata = part(uploaded_nar_store_path(), Vec::new());
        metadata.ca = Some("not-a-content-address".to_owned());
        assert!(MappedUpload::new(metadata, &identity(), MAX_FILE_SIZE).is_err());
    }

    #[tokio::test]
    async fn rest_upload_verifies_and_preserves_content_address() {
        for mapper in [identity(), rotated()] {
            for valid in [true, false] {
                let nar_dir = tempfile::TempDir::new().unwrap();
                let state =
                    test_server_state_with_empty_database_and_local_nar_storage(nar_dir.path());
                let contents = b"tarball bytes";
                let fixed_output = gradient_test_support::content_address_and_store_path::flat_fixed_output_store_path_and_content_address_from_file_name_and_bytes(
                    "source.tar.gz",
                    contents,
                );
                let nar = gradient_util::nar::single_file_nar(
                    if valid { contents } else { b"wrong bytes" },
                    false,
                );
                let compressed = zstd::encode_all(nar.as_slice(), 3).unwrap();
                let upload = MappedUpload::new(
                    NarinfoPart {
                        store_path: fixed_output.store_path,
                        ca: Some(fixed_output.content_address.clone()),
                        ..narinfo_part_for_bytes_with_matching_hashes(&compressed, &nar)
                    },
                    &mapper,
                    MAX_FILE_SIZE,
                )
                .unwrap();
                let result = super::verify_store_nar(
                    &state.nar_storage,
                    &super::NarUploadLocation::InMemory(compressed.into()),
                    &upload,
                )
                .await;
                if valid {
                    let verified = result.unwrap();
                    assert_eq!(
                        upload.import_input(&verified).ca,
                        Some(fixed_output.content_address.as_str()),
                    );
                } else {
                    assert!(result.is_err());
                }
            }
        }
    }

    #[tokio::test]
    async fn rejects_rest_upload_when_zstd_nar_decodes_to_bytes_not_matching_claimed_nar_hash() {
        let nar_dir = tempfile::TempDir::new().unwrap();
        let state = test_server_state_with_empty_database_and_local_nar_storage(nar_dir.path());
        let compressed = zstd::encode_all(&b"nar X"[..], 3).unwrap();
        let upload = MappedUpload::new(
            narinfo_part_for_bytes_with_matching_hashes(&compressed, b"nar Y"),
            &rotated(),
            MAX_FILE_SIZE,
        )
        .unwrap();

        let refused = super::verify_store_nar(
            &state.nar_storage,
            &super::NarUploadLocation::InMemory(compressed.into()),
            &upload,
        )
        .await;

        let Err(error) = refused else {
            panic!("Reject a byte sequence of NAR X with the declared hash of NAR Y.")
        };
        assert!(
            format!("{error:?}").contains("Decoded NAR hash does not match"),
            "{error:?}"
        );
        assert_eq!(
            collect_regular_file_paths_recursively(nar_dir.path()),
            Vec::<std::path::PathBuf>::new()
        );
    }

    const OTHER_EXAMPLE_STORE_PATH_HASH_BEFORE_CACHE_REWRITE: &str =
        "abcdfghijklmnpqrsvwxyz0123456789";

    fn uploaded_nar_store_path() -> String {
        format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-hello")
    }

    fn other_path() -> String {
        format!("/nix/store/{OTHER_EXAMPLE_STORE_PATH_HASH_BEFORE_CACHE_REWRITE}-bash")
    }

    fn identity() -> StorePathMapper {
        StorePathMapper::for_cache(Arc::new(IdentityMapping), CacheId::nil())
    }

    async fn run_staged_rest_nar_upload(
        nar_dir: &std::path::Path,
        store_path: String,
        nar: &[u8],
        references: Vec<String>,
        deriver: Option<String>,
        mapper: &StorePathMapper,
    ) -> crate::error::WebResult<bool> {
        let state = test_server_state_with_empty_database_and_local_nar_storage(nar_dir);
        let compressed = zstd::encode_all(nar, 3).unwrap();
        let upload = MappedUpload::new(
            NarinfoPart {
                store_path,
                references,
                deriver,
                ..narinfo_part_for_bytes_with_matching_hashes(&compressed, nar)
            },
            mapper,
            MAX_FILE_SIZE,
        )?;
        let verified = super::verify_store_nar(
            &state.nar_storage,
            &super::NarUploadLocation::InMemory(compressed.into()),
            &upload,
        )
        .await?;
        super::insert_and_sign_nar(
            &state.db(),
            &state.graph,
            rest_http_api_upload_producer_with_nil_cache_id_and_no_user_or_api_key(),
            &verified,
            &upload,
        )
        .await
        .map(|outcome| outcome.created)
    }

    #[tokio::test]
    async fn cache_upload_rejects_reference_hash_missing_from_nar_bytes_with_bad_request_and_no_stored_nar()
     {
        use axum::response::IntoResponse as _;
        let nar_dir = tempfile::TempDir::new().unwrap();
        let nar = format!("nar of hello linked to {}", uploaded_nar_store_path());

        let refused = run_staged_rest_nar_upload(
            nar_dir.path(),
            uploaded_nar_store_path(),
            nar.as_bytes(),
            vec![uploaded_nar_store_path(), other_path()],
            None,
            &identity(),
        )
        .await;

        let Err(error) = refused else {
            panic!("Refuse a claimed reference that the NAR does not contain.")
        };
        assert!(format!("{error:?}").contains(&other_path()), "{error:?}");
        assert_eq!(
            error.into_response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );
        assert_eq!(
            collect_regular_file_paths_recursively(nar_dir.path()),
            Vec::<std::path::PathBuf>::new()
        );
    }

    #[tokio::test]
    async fn nar_upload_with_all_claimed_references_present_is_stored_with_identity_mapping() {
        let nar_dir = tempfile::TempDir::new().unwrap();
        let nar = format!(
            "nar of hello linked to {} and {}",
            other_path(),
            uploaded_nar_store_path()
        );

        run_staged_rest_nar_upload(
            nar_dir.path(),
            uploaded_nar_store_path(),
            nar.as_bytes(),
            vec![other_path(), uploaded_nar_store_path()],
            None,
            &identity(),
        )
        .await
        .unwrap();

        assert!(!collect_regular_file_paths_recursively(nar_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn upload_is_stored_when_store_path_hash_mapping_changes_hashes() {
        let nar_dir = tempfile::TempDir::new().unwrap();
        let nar = format!(
            "nar of hello linked to {} and {}",
            other_path(),
            uploaded_nar_store_path()
        );

        run_staged_rest_nar_upload(
            nar_dir.path(),
            uploaded_nar_store_path(),
            nar.as_bytes(),
            vec![other_path(), uploaded_nar_store_path()],
            Some(format!(
                "{OTHER_EXAMPLE_STORE_PATH_HASH_BEFORE_CACHE_REWRITE}-hello.drv"
            )),
            &rotated(),
        )
        .await
        .unwrap();

        assert!(!collect_regular_file_paths_recursively(nar_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn upload_rejects_invalid_store_path_reference_and_deriver_fields_with_400_and_no_stored_nar()
     {
        use axum::response::IntoResponse as _;
        let line_feed_path = format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-hello\nInjected: 1");
        let drv = format!("{EXAMPLE_ORIGINAL_HASH}-hello.drv");
        let cases = [
            (
                "store path name with a line feed",
                Some(line_feed_path.clone()),
                vec![],
                None,
            ),
            (
                "reference with a line feed",
                None,
                vec![line_feed_path.clone()],
                None,
            ),
            (
                "reference that is no store path",
                None,
                vec!["hello".to_owned()],
                None,
            ),
            (
                "deriver with a line feed",
                None,
                vec![],
                Some(format!("{drv}\nInjected: 1")),
            ),
            (
                "deriver that is no .drv",
                None,
                vec![],
                Some(uploaded_nar_store_path()),
            ),
        ];
        let mut accepted = Vec::new();
        for (case, store_path, references, deriver) in cases {
            let nar_dir = tempfile::TempDir::new().unwrap();
            let nar = format!("nar of hello linked to {}", uploaded_nar_store_path());
            let compressed = zstd::encode_all(nar.as_bytes(), 3).unwrap();
            let narinfo = NarinfoPart {
                store_path: store_path.unwrap_or_else(uploaded_nar_store_path),
                references,
                deriver,
                ..narinfo_part_for_bytes_with_matching_hashes(&compressed, nar.as_bytes())
            };
            let outcome = match MappedUpload::new(narinfo, &identity(), MAX_FILE_SIZE) {
                Err(error) => Err(error),
                Ok(upload) => {
                    run_staged_rest_nar_upload(
                        nar_dir.path(),
                        uploaded_nar_store_path(),
                        nar.as_bytes(),
                        upload.claimed_store_path_references.clone(),
                        upload.stated.deriver().map(str::to_owned),
                        &identity(),
                    )
                    .await
                }
            };
            match outcome {
                Err(error) => {
                    assert_eq!(
                        error.into_response().status(),
                        axum::http::StatusCode::BAD_REQUEST,
                        "{case}"
                    );
                    assert_eq!(
                        collect_regular_file_paths_recursively(nar_dir.path()),
                        Vec::<std::path::PathBuf>::new()
                    );
                }
                Ok(_) => accepted.push(case),
            }
        }
        assert_eq!(accepted, Vec::<&str>::new());
    }

    #[tokio::test]
    async fn rest_upload_rejects_drv_whose_text_does_not_produce_uploaded_store_path_and_stores_no_nar()
     {
        use axum::response::IntoResponse as _;
        let nar_dir = tempfile::TempDir::new().unwrap();
        let changed = include_str!("../../../../gradient-ssh/testdata/input-addressed-top.drv")
            .replace("x86_64-linux", "aarch64-linux");
        let input = include_str!("../../../../gradient-ssh/testdata/input-addressed-dep.drv.path");

        let refused = run_staged_rest_nar_upload(
            nar_dir.path(),
            include_str!("../../../../gradient-ssh/testdata/input-addressed-top.drv.path")
                .trim()
                .to_owned(),
            &gradient_util::nar::single_file_nar(changed.as_bytes(), false),
            vec![input.trim().to_owned()],
            None,
            &identity(),
        )
        .await;

        let Err(error) = refused else {
            panic!(
                "Reject a derivation whose store path does not match the one computed from its text."
            )
        };
        assert_eq!(
            error.into_response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );
        assert_eq!(
            collect_regular_file_paths_recursively(nar_dir.path()),
            Vec::<std::path::PathBuf>::new()
        );
    }

    #[tokio::test]
    async fn test_rest_cache_upload_stores_drv_at_path_derived_from_text_and_references() {
        let nar_dir = tempfile::TempDir::new().unwrap();
        let input = include_str!("../../../../gradient-ssh/testdata/input-addressed-dep.drv.path");

        run_staged_rest_nar_upload(
            nar_dir.path(),
            include_str!("../../../../gradient-ssh/testdata/input-addressed-top.drv.path")
                .trim()
                .to_owned(),
            &gradient_util::nar::single_file_nar(
                include_bytes!("../../../../gradient-ssh/testdata/input-addressed-top.drv"),
                false,
            ),
            vec![input.trim().to_owned()],
            None,
            &identity(),
        )
        .await
        .unwrap();

        assert!(!collect_regular_file_paths_recursively(nar_dir.path()).is_empty());
    }

    #[tokio::test]
    async fn rest_cache_upload_real_fixed_output_file_is_stored() {
        let nar_dir = tempfile::TempDir::new().unwrap();
        let contents = b"tarball bytes";
        let fixed_output = gradient_test_support::content_address_and_store_path::flat_fixed_output_store_path_and_content_address_from_file_name_and_bytes(
            "source.tar.gz",
            contents,
        );

        run_staged_rest_nar_upload(
            nar_dir.path(),
            fixed_output.store_path,
            &gradient_util::nar::single_file_nar(contents, false),
            Vec::new(),
            None,
            &identity(),
        )
        .await
        .unwrap();

        assert!(!collect_regular_file_paths_recursively(nar_dir.path()).is_empty());
    }

    #[test]
    fn an_uploaded_narinfo_is_stored_under_its_mapped_hash() {
        let (o, s) = (EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH);
        let uploaded = NarinfoPart {
            deriver: Some(format!("{o}-hello.drv")),
            ..part(
                format!("/nix/store/{o}-hello"),
                vec![format!("/nix/store/{o}-hello")],
            )
        };

        let stored = MappedUpload::new(uploaded, &rotated(), MAX_FILE_SIZE).unwrap();

        assert_eq!(stored.narinfo.store_path, format!("/nix/store/{s}-hello"));
        assert_eq!(
            stored.stated.references(),
            [format!("/nix/store/{s}-hello")]
        );
        assert_eq!(
            stored.stated.deriver(),
            Some(format!("{s}-hello.drv").as_str())
        );
        assert_eq!(
            stored.claimed_store_path_references,
            [format!("/nix/store/{o}-hello")]
        );
        assert_eq!(stored.narinfo.file_size, 5);
    }

    #[test]
    fn an_uploaded_narinfo_with_a_short_hash_is_refused() {
        let o = EXAMPLE_ORIGINAL_HASH;
        assert!(
            MappedUpload::new(
                part("abc-hello".into(), Vec::new()),
                &rotated(),
                MAX_FILE_SIZE
            )
            .is_err()
        );
        assert!(
            MappedUpload::new(
                part(format!("{o}-hello"), vec!["abc-bash".into()]),
                &rotated(),
                MAX_FILE_SIZE
            )
            .is_err()
        );
    }

    #[test]
    fn negative_and_too_large_declared_sizes_are_refused() {
        let path = format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-hello");
        let max = MAX_FILE_SIZE as i64;
        let accepted = |file_size, nar_size| {
            let narinfo = NarinfoPart {
                file_size,
                nar_size,
                ..part(path.clone(), Vec::new())
            };
            MappedUpload::new(narinfo, &rotated(), MAX_FILE_SIZE).is_ok()
        };
        assert!(accepted(max, 128 * max));
        for (file_size, nar_size) in [(-1, 5), (5, -1), (max + 1, 5), (5, 128 * max + 1)] {
            assert!(!accepted(file_size, nar_size), "{file_size} {nar_size}");
        }
    }

    #[test]
    fn a_finalize_url_must_name_the_narinfo_store_path() {
        let path = format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-hello");
        let upload = MappedUpload::new(part(path, Vec::new()), &rotated(), MAX_FILE_SIZE).unwrap();

        for segment in [
            EXAMPLE_ORIGINAL_HASH.to_owned(),
            format!("{EXAMPLE_ORIGINAL_HASH}-hello"),
            format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-hello"),
        ] {
            assert_eq!(
                parse_upload_path_to_store_hash(&segment, &rotated()).unwrap(),
                upload.stored_hash
            );
        }
        assert_ne!(
            parse_upload_path_to_store_hash(EXAMPLE_STORED_HASH, &rotated()).unwrap(),
            upload.stored_hash
        );
    }

    #[test]
    fn accepts_a_normal_store_basename() {
        let segment = format!("{EXAMPLE_ORIGINAL_HASH}-linux-rpi-6.12.75");
        assert!(parse_upload_path_to_store_hash(&segment, &rotated()).is_ok());
    }

    #[test]
    fn rejects_traversal_and_separators() {
        for bad in ["", "../etc/passwd", "a/b", "..", "x/.."] {
            assert!(
                parse_upload_path_to_store_hash(bad, &rotated()).is_err(),
                "{bad:?} must be rejected"
            );
        }
    }
}
