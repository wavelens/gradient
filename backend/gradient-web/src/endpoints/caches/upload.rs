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
    delete_chunks_or_restore_upload, spawn_detached, write_chunk_at_offset,
};
use crate::error::{WebError, WebResult};
use crate::extractors::{JsonBody, Query};
use crate::helpers::ok_json;
use crate::scope::{CacheScope, RequiresOrJobToken, WorkCaller, can};
use crate::upload_body::{UploadBody, into_async_read, upload_error_to_http};
use anyhow::Context;
use axum::Extension;
use axum::body::Body;
use axum::extract::{Multipart, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
pub use gradient_api_types::NarinfoPart;
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_db::caches::capacity::admission_bytes;
use gradient_db::chunked_upload_queries::{
    ChunkedUploadKey, UploadKind, delete_chunked_upload_if_try_id_matches, find_chunked_upload,
};
use gradient_db::upload_reference_check::{
    UploadDestination, first_unreadable_reference_for_uploader,
};
use gradient_entity::store_path_content_producer::CacheUploadChannel;
use gradient_graph::Graph;
use gradient_proto::import::{ImportInput, StoredContentProducer};
use gradient_storage::admission::HeldPermit;
use gradient_storage::{NarStore, ServerWrittenTemporaryNarKey};
use gradient_types::checked_uploader_stated_store_path_metadata::CheckedUploadedStorePathReferencesDeriverAndContentAddress;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::events::cache::NarSigned;
use gradient_types::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;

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
    description = "Uploads a single NAR (its bytes plus narinfo metadata) to this cache.\nRequires `writeStore`. The server validates the byte length against the\ndeclared `file_size`, stores the blob and records the cached path.\nUploads sign the path for this cache. Re-uploading an existing store path\nreuses the cached path and only adds this cache's signature.\nAn upload can register the path again even after removal from this cache.\nResponses without a signature for that path in the cache contain `signed: false`.\nCaches with a separate signed copy of that path send 409.\n\nThe route's body limit is `GRADIENT_NAR_MAX_UPLOAD_SIZE` (default 512 MiB).\nThe bundled reverse proxy additionally caps each request body at 100 MiB,\nso NARs above that must use the chunked endpoints\n(`PUT .../nars/{hash}/chunk` + `POST .../nars/{hash}/finalize`).\n\nDeclared `file_size` plus 10 MiB over free storage on the cache or instance -> 409 upload rejection from the server.\n\nUploads fail with 409 when `trust.isolateProjects` is on and the path refers to a path that this cache does not contain and no public cache signed. Upload the referenced path first.",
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
        content: multipart, ..
    }: UploadBody<Multipart>,
) -> WebResult<impl IntoResponse> {
    let cache = ensure_cache_enabled(cache)?;
    let max = max_upload_size(&state.config);
    let (upload, temporary) = read_nar_upload(
        &state.cache_mapper(cache.id),
        &state.nar_storage,
        multipart,
        max,
    )
    .await?;
    let accepted = async {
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
        WebResult::Ok(reservation)
    }
    .await;
    let reservation = match accepted {
        Ok(reservation) => reservation,
        Err(e) => {
            let _ = state
                .nar_storage
                .delete_temporary_nar_upload(temporary.as_str())
                .await;
            return Err(e);
        }
    };
    let NarStoreOutcome { created, signed } = admit_verify_import_sign_and_publish_staged_nar(
        &state.db(),
        admit_nar(
            &state.config,
            &state.memory.upload_admission,
            &upload.stored_hash,
            upload.file_size,
        ),
        &state.graph,
        build_rest_upload_producer_record(cache.id, &user, credential),
        temporary,
        &upload,
    )
    .await?;
    reservation.mark_stored();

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

async fn read_nar_upload(
    mapper: &StorePathMapper,
    nar_storage: &NarStore,
    mut multipart: Multipart,
    max: u64,
) -> WebResult<(MappedUpload, ServerWrittenTemporaryNarKey)> {
    let mut temporary = None;
    let upload = async {
        let mut narinfo: Option<NarinfoPart> = None;
        let mut staged_size = None;
        while let Some(field) = multipart
            .next_field()
            .await
            .map_err(upload_error_to_http(CacheRefusal::MultipartFieldUnreadable))?
        {
            match field.name() {
                Some("narinfo") => {
                    let text = field
                        .text()
                        .await
                        .map_err(upload_error_to_http(CacheRefusal::MultipartFieldUnreadable))?;
                    let parsed = serde_json::from_str(&text).map_err(|e| {
                        CacheRefusal::InvalidNarinfoJson {
                            reason: e.to_string(),
                        }
                    })?;
                    narinfo = Some(parsed);
                }
                Some("nar") if temporary.is_none() => {
                    let (key, size) = nar_storage
                        .stream_reader_to_temporary_upload("oneshot", into_async_read(field))
                        .await
                        .context("write the uploaded NAR to a temporary storage object")?;
                    temporary = Some(key);
                    staged_size = Some(size);
                }
                _ => {}
            }
        }

        let narinfo = narinfo.ok_or(CacheRefusal::MissingPart("narinfo"))?;
        let upload = MappedUpload::new(narinfo, mapper, max)?;
        let staged_size = staged_size.ok_or(CacheRefusal::MissingPart("nar"))?;
        if staged_size != upload.file_size {
            return Err(CacheRefusal::UploadedNarSizeMismatch {
                declared: upload.narinfo.file_size,
                got: staged_size,
            }
            .into());
        }
        WebResult::Ok(upload)
    }
    .await;
    match (upload, temporary) {
        (Ok(upload), Some(temporary)) => Ok((upload, temporary)),
        (Ok(_), None) => Err(CacheRefusal::MissingPart("nar").into()),
        (Err(e), temporary) => {
            if let Some(temporary) = temporary {
                let _ = nar_storage
                    .delete_temporary_nar_upload(temporary.as_str())
                    .await;
            }
            Err(e)
        }
    }
}

async fn admit_verify_import_sign_and_publish_staged_nar(
    db: &DbContext,
    admission: impl Future<Output = WebResult<HeldPermit>>,
    graph: &Graph,
    producer: StoredContentProducer,
    temporary: ServerWrittenTemporaryNarKey,
    upload: &MappedUpload,
) -> WebResult<NarStoreOutcome> {
    let nar_storage = &db.storage.nar_storage;
    let placed = async {
        let claim = admission.await?;
        let verified =
            verify_temporary_upload_and_move_to_variant_storage_key(db, &temporary, upload).await?;
        WebResult::Ok((verified, claim))
    }
    .await;
    if placed.is_err() {
        let _ = nar_storage
            .delete_temporary_nar_upload(temporary.as_str())
            .await;
    }
    let (verified, claim) = placed?;
    let upload_caches = match &producer {
        StoredContentProducer::Upload { caches, .. } => caches.clone(),
        _ => Vec::new(),
    };

    let outcome = graph
        .commit_nar(upload.import_input(&verified).to_commit(producer))
        .await
        .map_err(WebError::from)?;
    drop(claim);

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

async fn verify_temporary_upload_and_move_to_variant_storage_key(
    db: &DbContext,
    temporary: &ServerWrittenTemporaryNarKey,
    upload: &MappedUpload,
) -> WebResult<gradient_storage::ServerComputedNarAndCompressedFileHashesAndSizes> {
    let nar_storage = &db.storage.nar_storage;
    let narinfo = &upload.narinfo;
    let verified = nar_storage
        .read_uploaded_nar_at_temporary_key_and_check_client_hash_and_sizes(
            temporary,
            &gradient_storage::ClientClaimedNarUploadHashesAndSizes {
                file_hash: &narinfo.file_hash,
                file_size: upload.file_size,
                nar_hash: &narinfo.nar_hash,
                nar_size: narinfo.nar_size.unsigned_abs(),
                claimed_store_path_references: &upload.claimed_store_path_references,
                uploaded_nar_with_stated_content_address_to_check: Some(
                    gradient_storage::UploadedStorePathAndContentAddress {
                        store_path: &upload.client_path,
                        content_address: None,
                    },
                ),
            },
        )
        .await
        .map_err(|e| CacheRefusal::NarVerificationFailed {
            reason: e.to_string(),
        })?;

    let key = verified
        .object_storage_key_for_store_path_hash_and_compressed_file_sha256(&upload.stored_hash);
    if nar_storage
        .has_object_of_size(&key, verified.file_size())
        .await?
    {
        nar_storage
            .delete_temporary_nar_upload(temporary.as_str())
            .await?;
    } else {
        nar_storage
            .move_verified_upload_to_final_storage_key(&upload.stored_hash, temporary, &verified)
            .await?;
    }
    Ok(verified)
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
            None,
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
        verified: &'a gradient_storage::ServerComputedNarAndCompressedFileHashesAndSizes,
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
    description = "Store one NAR slice per `(cache, hash)` in the staged upload.\nAll server instances share the staged upload, so consecutive chunks can reach different instances.\nUse this endpoint to upload a large NAR in multiple requests when the NAR is larger than the per-request body size limit of the reverse proxy.\nA request to this endpoint must include `writeStore`.\nA `offset == 0` can start a new upload (and discard previously staged bytes).\nAdd a chunk only if the value of `offset` is equal to the bytes that are already staged.\nThe `received` of the response is the authoritative value.\nThe client can set the next offset to that value, resend the chunk when there is no progress and call `POST .../finalize` when `received` is equal to the NAR size.\n\nThe chunk with `offset == 0` can start an upload. The API can return 409 when free storage on the cache or instance is under 10 MiB. Only the first chunk is subject to the check, so later chunks of an upload in progress can complete. Calls to `POST .../finalize` compare the declared `file_size` with free storage again.",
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
    Query(NarChunkQuery { offset }): Query<NarChunkQuery>,
    UploadBody {
        content: body,
        stated_size,
    }: UploadBody<Body>,
) -> WebResult<impl IntoResponse> {
    let cache = ensure_cache_enabled(cache)?;
    if offset == 0 {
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

    let received = write_chunk_at_offset(
        &state.web_db,
        &state.nar_storage,
        ChunkedUploadKey {
            kind: UploadKind::Nar,
            owner: cache.id.into_inner(),
            name: &store_hash,
        },
        offset,
        body,
        max,
    )
    .await?;

    Ok((StatusCode::OK, ok_json(ChunkReceived { received })))
}

#[utoipa::path(
    post,
    path = "/caches/{cache}/nars/{hash}/finalize",
    operation_id = "finalizeCacheNarUpload",
    tag = "caches",
    summary = "Finalize a chunked NAR upload",
    description = "Validate a fully staged NAR against the matching narinfo.\nRequire a staged byte length of `file_size`.\nImport the NAR exactly like a single upload.\nDiscard the staged upload.\nRequire `writeStore`.\n\nFinalize requests fail with 409 when the declared `file_size` plus 10 MiB go over free storage of the cache or the instance.\n\nUploads fail with 409 when `trust.isolateProjects` is on and the path refers to a path that this cache does not contain and no public cache signed. Upload the referenced path first.",
    params(CachePath, ("hash" = String, Path)),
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
    JsonBody(narinfo): JsonBody<NarinfoPart>,
) -> WebResult<impl IntoResponse> {
    let cache = ensure_cache_enabled(cache)?;
    let mapper = state.cache_mapper(cache.id);
    let store_hash = parse_upload_path_to_store_hash(&params.param::<String>("hash")?, &mapper)?;
    let upload = MappedUpload::new(narinfo, &mapper, max_upload_size(&state.config))?;
    if store_hash != upload.stored_hash {
        return Err(CacheRefusal::UrlPathStoreHashNarInfoStorePathHashMismatch.into());
    }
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

    let key = ChunkedUploadKey {
        kind: UploadKind::Nar,
        owner: cache.id.into_inner(),
        name: &store_hash,
    };
    let size_mismatch = |staged| CacheRefusal::StagedNarSizeMismatch {
        declared: upload.narinfo.file_size,
        staged,
    };
    let staged = match find_chunked_upload(&state.web_db, key).await? {
        Some(staged) if staged.received_bytes == upload.file_size => staged,
        other => {
            return Err(size_mismatch(other.map_or(0, |staged| staged.received_bytes)).into());
        }
    };
    let permit = admit_nar(
        &state.config,
        &state.memory.upload_admission,
        &upload.stored_hash,
        upload.file_size,
    )
    .await?;
    let already_taken = size_mismatch(0);
    let stored = spawn_detached(&state.shutdown.clone(), async move {
        let key = ChunkedUploadKey {
            kind: UploadKind::Nar,
            owner: cache.id.into_inner(),
            name: &upload.stored_hash,
        };
        if !delete_chunked_upload_if_try_id_matches(&state.web_db, key, staged.upload_try_id)
            .await?
        {
            return Err(already_taken.into());
        }
        let outcome = async {
            let (temporary, _) = state
                .nar_storage
                .stream_reader_to_temporary_upload(
                    &upload.stored_hash,
                    state
                        .nar_storage
                        .stream_chunks(staged.upload_try_id, staged.chunk_ids.clone()),
                )
                .await
                .context("copy the staged NAR to a temporary storage object")?;
            admit_verify_import_sign_and_publish_staged_nar(
                &state.db(),
                std::future::ready(Ok(permit)),
                &state.graph,
                build_rest_upload_producer_record(cache.id, &user, credential),
                temporary,
                &upload,
            )
            .await
        }
        .await;
        delete_chunks_or_restore_upload(&state.web_db, &state.nar_storage, key, &staged, &outcome)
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

    async fn store_temp_nar(
        state: &gradient_core::ServerState,
        upload: &MappedUpload,
        compressed: &[u8],
    ) -> gradient_storage::ServerWrittenTemporaryNarKey {
        state
            .nar_storage
            .stream_reader_to_temporary_upload(&upload.stored_hash, compressed)
            .await
            .unwrap()
            .0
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
        let temporary = store_temp_nar(&state, &upload, &compressed).await;

        let refused = super::admit_verify_import_sign_and_publish_staged_nar(
            &state.db(),
            super::admit_nar(
                &state.config,
                &state.memory.upload_admission,
                &upload.stored_hash,
                upload.file_size,
            ),
            &state.graph,
            rest_http_api_upload_producer_with_nil_cache_id_and_no_user_or_api_key(),
            temporary,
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

    #[tokio::test]
    async fn stored_nar_keeps_original_bytes_when_staging_file_is_overwritten_during_admission_wait()
     {
        let nar_dir = tempfile::TempDir::new().unwrap();
        let state = test_server_state_with_empty_database_and_local_nar_storage(nar_dir.path());
        let nar = b"nar of the legitimate build";
        let compressed = zstd::encode_all(&nar[..], 3).unwrap();
        let replacement = zstd::encode_all(&b"replacement bytes"[..], 3).unwrap();
        let upload = MappedUpload::new(
            narinfo_part_for_bytes_with_matching_hashes(&compressed, nar),
            &rotated(),
            MAX_FILE_SIZE,
        )
        .unwrap();
        let upload_try_id = uuid::Uuid::now_v7();
        let (chunk, _) = state
            .nar_storage
            .write_upload_chunk(upload_try_id, compressed.as_slice())
            .await
            .unwrap();
        let (temporary, _) = state
            .nar_storage
            .stream_reader_to_temporary_upload(
                &upload.stored_hash,
                state.nar_storage.stream_chunks(upload_try_id, vec![chunk]),
            )
            .await
            .unwrap();

        let write_replacement_chunk_then_wait_for_admission_future = async {
            state
                .nar_storage
                .write_upload_chunk(uuid::Uuid::now_v7(), replacement.as_slice())
                .await
                .unwrap();
            for staged in
                collect_regular_file_paths_recursively(&nar_dir.path().join("upload-chunks"))
            {
                std::fs::write(staged, &replacement).unwrap();
            }
            super::admit_nar(
                &state.config,
                &state.memory.upload_admission,
                &upload.stored_hash,
                upload.file_size,
            )
            .await
        };
        super::admit_verify_import_sign_and_publish_staged_nar(
            &state.db(),
            write_replacement_chunk_then_wait_for_admission_future,
            &state.graph,
            rest_http_api_upload_producer_with_nil_cache_id_and_no_user_or_api_key(),
            temporary,
            &upload,
        )
        .await
        .unwrap();

        let key = gradient_storage::verify_zstd_nar_stream_sha256_and_sizes_against_claims(
            compressed.as_slice(),
            &gradient_storage::ClientClaimedNarUploadHashesAndSizes {
                file_hash: &upload.narinfo.file_hash,
                file_size: upload.file_size,
                nar_hash: &upload.narinfo.nar_hash,
                nar_size: nar.len() as u64,
                claimed_store_path_references: &[],
                uploaded_nar_with_stated_content_address_to_check: None,
            },
        )
        .await
        .unwrap()
        .object_storage_key_for_store_path_hash_and_compressed_file_sha256(&upload.stored_hash);
        let stored = state.db().storage.nar_storage.get(&key).await.unwrap();
        assert_eq!(stored, Some(compressed));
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
        let temporary = store_temp_nar(&state, &upload, &compressed).await;
        super::admit_verify_import_sign_and_publish_staged_nar(
            &state.db(),
            super::admit_nar(
                &state.config,
                &state.memory.upload_admission,
                &upload.stored_hash,
                upload.file_size,
            ),
            &state.graph,
            rest_http_api_upload_producer_with_nil_cache_id_and_no_user_or_api_key(),
            temporary,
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
