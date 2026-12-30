/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::io::Read;
use std::net::IpAddr;
use std::sync::Arc;

use anyhow::Context;
use axum::body::Body;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures::TryFutureExt;
use gradient_api_types::{
    PublishSbomRequest, PublishSbomsRequest, PublishedSbom, PublishedSbomChanges,
    PublishedSbomVersion, ReleaseSbomResult, SbomPublishFailure, SeenRelease,
};
use gradient_core::ServerState;
use gradient_db::lookup::by_ids;
use gradient_db::sbom::compare_published_sboms;
use gradient_db::sbom::publish::{
    SbomFileFormat, find_published_sbom, load_published_sboms_for_product,
    load_published_sboms_for_release, load_sbom_archive, queue_tagged_sbom_uploads,
};
use gradient_db::sbom::sbom_zstd::{open_zstd_reader, read_uncompressed_size};
use gradient_db::sbom::settings_checks::{SbomCheckError, check_request_text};
use gradient_db::users::usernames_by_id;
use gradient_db::{DbContext, WebDb};
use gradient_entity::released_sbom::ReleasedSbomListRow;
use gradient_sources::sbom_publish::{CannotPublishReason, freeze_release_sbom};
use gradient_storage::nar_extract::{
    DOWNLOAD_CHUNK_BYTES, send_chunk_with_timeout, stream_byte_chunks,
};
use gradient_types::events::audit::Action;
use gradient_types::events::release::StateChanged;
use gradient_types::input::vec_to_hex;
use gradient_types::*;
use gradient_util::download_limit::{DownloadLimit, DownloadPermitPair};
use sea_orm::{ColumnTrait, Condition, TransactionTrait};
use serde::Deserialize;
use tokio::sync::Semaphore;

use super::sbom::acquire_comparison_permit;
use super::{EDIT_PRODUCTS, READ, ReleaseAccessContext, build_product_release_audit_log_json};
use crate::access::Caller;
use crate::api_spec::Binary;
use crate::audit::Audit;
use crate::authorization::{MaybeApiKey, MaybeUser};
use crate::client_ip::ClientIp;
use crate::endpoints::products::ProductAccessContext;
use crate::endpoints::{acquire_file_download_slot, hardened};
use crate::error::{ErrorCode, WebError, WebResult};
use crate::extractors::{
    DEPENDENCY_CLOSURE_PERMIT_WAIT, DependencyClosurePermit, JsonBody, Path, Query,
};
use crate::helpers::{OptionExt, ok_json};
use crate::lookup::require;
use crate::resource::Resource;

const MAX_REASON_CHARS: usize = 1000;
const MAX_RELEASES: usize = 20;
pub(super) const SIGNED_IN_SBOM_CACHE_CONTROL: &str = "private, no-cache";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, utoipa::ToSchema)]
pub enum PublishedSbomFile {
    #[serde(rename = "cyclonedx")]
    Cyclonedx,
    #[serde(rename = "cyclonedx.sig")]
    CyclonedxSignature,
    #[serde(rename = "spdx")]
    Spdx,
    #[serde(rename = "spdx.sig")]
    SpdxSignature,
}

impl From<CannotPublishReason> for WebError {
    fn from(reason: CannotPublishReason) -> Self {
        match to_error_code(&reason) {
            Some(code) => Self::Conflict(code, reason.to_string()),
            None => match reason {
                CannotPublishReason::Database(sea_orm::DbErr::RecordNotFound(_)) => {
                    Self::not_found(Resource::Release)
                }
                CannotPublishReason::Database(error) => error.into(),
                CannotPublishReason::Lock(error) => error.into(),
                CannotPublishReason::LoadSlotsBusy => Self::DependencyWalkBusy {
                    retry_after: DEPENDENCY_CLOSURE_PERMIT_WAIT,
                },
                other => Self::Conflict(ErrorCode::CONFLICT, other.to_string()),
            },
        }
    }
}

fn to_error_code(reason: &CannotPublishReason) -> Option<ErrorCode> {
    use CannotPublishReason::*;
    Some(match reason {
        NextRelease => ErrorCode::NEXT_RELEASE,
        StillReading => ErrorCode::RELEASE_STILL_READING,
        LockFilesNotRead(_) => ErrorCode::LOCK_FILES_NOT_READ,
        CommitMismatch => ErrorCode::COMMIT_MISMATCH,
        NoManufacturer => ErrorCode::MANUFACTURER_MISSING,
        MissingReason(_) => ErrorCode::PUBLISH_REASON_REQUIRED,
        OnlyWhenComplete(_) => ErrorCode::PUBLISH_ONLY_COMPLETE,
        NothingChanged => ErrorCode::NOTHING_CHANGED,
        PackageReadFailed(_) => ErrorCode::RELEASE_READ_FAILED,
        BuildRemovedByCleanup => ErrorCode::RELEASE_BUILD_REMOVED,
        BuildChangedAfterLoad | ReleaseChangedAfterLoad | ReleaseChangedByOthers => {
            ErrorCode::RELEASE_CHANGED_MEANWHILE
        }
        FileTooLarge(_) => ErrorCode::FILE_TOO_LARGE,
        LoadSlotsBusy | Lock(_) | Database(_) => return None,
    })
}

fn normalize_publish_reason(reason: Option<String>) -> Result<Option<String>, SbomCheckError> {
    reason
        .filter(|reason| !reason.trim().is_empty())
        .map(|reason| check_request_text("The reason", &reason, MAX_REASON_CHARS))
        .transpose()
}

pub(super) async fn api_key_names_by_id(
    db: &WebDb,
    keys: impl IntoIterator<Item = Option<ApiId>>,
) -> HashMap<ApiId, String> {
    let ids: Vec<ApiId> = keys.into_iter().flatten().collect();
    let keys = by_ids::<EApi, _>(db, &ids).await;
    let keys = keys.unwrap_or_else(|error| {
        tracing::warn!(%error, "Failed to read the names of API keys. The response shows no key name.");
        HashMap::new()
    });
    keys.into_iter().map(|(id, key)| (id, key.name)).collect()
}

pub(crate) async fn rows_to_published_sboms(
    db: &WebDb,
    rows: Vec<ReleasedSbomListRow>,
    show_people: bool,
) -> WebResult<Vec<PublishedSbom>> {
    let people = || rows.iter().filter(|_| show_people);
    let names = usernames_by_id(db, people().map(|row| row.published_by)).await?;
    let key_ids = people().map(|row| row.published_by_api_key_id);
    let key_names = api_key_names_by_id(db, key_ids).await;
    let published = |row: ReleasedSbomListRow| PublishedSbom {
        document_version: row.document_version.unsigned_abs(),
        published_at: row.published_at,
        published_by: row.published_by.and_then(|user| names.get(&user).cloned()),
        published_by_key: row
            .published_by_api_key_id
            .and_then(|key| key_names.get(&key).cloned()),
        complete: row.complete,
        open_questions: row.open_questions.unsigned_abs(),
        unknown_dependency_package_count: row.unknown_dependency_package_count.unsigned_abs(),
        reason: row.reason,
        cyclonedx_signature: row.cyclonedx_signature,
        spdx_signature: row.spdx_signature,
        public_key: row.public_key,
        build_git_tag_name: row.build_git_tag_name,
        attachment_status: row.attachment_status,
        attachment_message: row.attachment_message,
        attachment_url: row.attachment_url,
        changes: row
            .changes
            .and_then(|changes| serde_json::from_value(changes).ok()),
        previous_release_version: row.previous_release_version,
    };
    Ok(rows.into_iter().map(published).collect())
}

async fn publish_release_sbom(
    db: &DbContext,
    permits: &Arc<Semaphore>,
    audit: &Audit,
    published_by: Option<UserOrApiKey>,
    ctx: &ReleaseAccessContext,
    seen: SeenRelease,
    reason: Option<String>,
) -> WebResult<PublishedSbom> {
    let project = ctx.project.id;
    let seen = SeenRelease {
        evaluation: seen.evaluation.or(ctx.release.evaluation),
        ..seen
    };
    let acquire = || {
        let permit = DependencyClosurePermit::acquire(permits);
        permit.map_err(|_| CannotPublishReason::LoadSlotsBusy)
    };
    let sbom = freeze_release_sbom(db, project, &seen, published_by, reason, acquire).await?;
    let mut metadata = build_product_release_audit_log_json(&ctx.product, &ctx.release);
    metadata["document_version"] = sbom.document_version.into();
    metadata["complete"] = sbom.complete.into();
    metadata["open_questions"] = sbom.open_questions.into();
    metadata["reason"] = sbom.reason.into();
    metadata["signed"] = sbom.public_key.is_some().into();
    if let Some(key) = sbom.published_by_api_key_id {
        let names = api_key_names_by_id(&db.web_db, [Some(key)]).await;
        metadata["api_key_name"] = names.get(&key).cloned().into();
    }
    audit
        .write(Action::ReleaseSbomPublish, ctx.owner(), metadata)
        .await;
    let release = CProductRelease::Id.eq(ctx.release.id);
    let row = find_published_sbom(&db.web_db, release, Some(sbom.document_version)).await?;
    rows_to_published_sboms(&db.web_db, row.into_iter().collect(), ctx.show_people)
        .await?
        .pop()
        .or_not_found(Resource::PublishedSbom)
}

async fn publish_release_sbom_detached(
    db: DbContext,
    permits: &Arc<Semaphore>,
    audit: &Audit,
    published_by: Option<UserOrApiKey>,
    ctx: ReleaseAccessContext,
    seen: SeenRelease,
    reason: Option<String>,
) -> WebResult<PublishedSbom> {
    let (permits, audit) = (Arc::clone(permits), audit.clone());
    let shutdown = db.shutdown.clone();
    let publish = async move {
        publish_release_sbom(&db, &permits, &audit, published_by, &ctx, seen, reason).await
    };
    let published = shutdown.spawn(publish).await;
    published.context("the publishing of an SBOM stopped")?
}

#[utoipa::path(
    post,
    path = "/releases/{release}/published",
    operation_id = "publishReleaseSbom",
    tag = "releases",
    summary = "Publish SBOM of a release",
    description = "Store the release CycloneDX and SPDX files under the next number and sign them with the key of the signing cache. Published files never change. If the SBOM fails to publish, the response is `409`. Causes like `nothing_changed` and `publish_reason_required` show up in `code`. `lock_files_not_read` means the server hasn't read all lock files yet and packages are missing. `commit_mismatch` means the release came from a commit different from `commit`. `release_changed_meanwhile` means the build or SBOM values differ from what the user saw, or the task moved to another project. `delete_in_progress` means the server has begun deletion of the task or its project. The caller needs `editProducts` permission.",
    params(("release" = ProductReleaseId, Path)),
    request_body = PublishSbomRequest,
    responses((status = OK, description = "The published SBOM", body = PublishedSbom), WebError)
)]
pub async fn publish_sbom(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    audit: Audit,
    Path(release): Path<ProductReleaseId>,
    JsonBody(body): JsonBody<PublishSbomRequest>,
) -> WebResult<Json<BaseResponse<PublishedSbom>>> {
    let db = &state.web_db;
    let caller = Caller::from_user_and_api_key(&user, api_key.as_ref());
    let published_by = caller.user_or_api_key();
    let ctx =
        ReleaseAccessContext::load(db, release, caller, api_key.as_ref(), EDIT_PRODUCTS).await?;
    let reason = normalize_publish_reason(body.reason)?;
    if let (Some(expected), Some(evaluation)) = (body.evaluation, ctx.release.evaluation)
        && expected != evaluation
    {
        return Err(CannotPublishReason::BuildChangedAfterLoad.into());
    }
    if let (Some(expected), Some(evaluation)) = (body.commit, ctx.release.evaluation) {
        let evaluation = require::<EEvaluation>(db, evaluation).await?;
        let commit = require::<ECommit>(db, evaluation.commit).await?;
        if !vec_to_hex(&commit.hash).eq_ignore_ascii_case(expected.trim()) {
            return Err(CannotPublishReason::CommitMismatch.into());
        }
    }
    let seen = SeenRelease {
        release,
        evaluation: body.evaluation,
        change_key: body.change_key,
    };
    let published = publish_release_sbom_detached(
        state.db(),
        &state.memory.dependency_closure_permits,
        &audit,
        published_by,
        ctx,
        seen,
        reason,
    )
    .await?;
    Ok(ok_json(published))
}

#[utoipa::path(
    get,
    path = "/releases/{release}/published",
    operation_id = "listPublishedReleaseSboms",
    tag = "releases",
    summary = "List published SBOMs of a release",
    description = "Lists all published SBOMs of a release, newest number first, with their signatures and the changes since the number before. The first number has the changes since the previous release. Everyone with read access to the task can call this endpoint.",
    params(("release" = ProductReleaseId, Path)),
    responses((status = OK, description = "Published SBOMs", body = Vec<PublishedSbom>), WebError)
)]
pub async fn list_published_sboms(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(release): Path<ProductReleaseId>,
) -> WebResult<Json<BaseResponse<Vec<PublishedSbom>>>> {
    let (db, api_key) = (&state.web_db, api_key.as_ref());
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key);
    let ctx = ReleaseAccessContext::load(db, release, caller, api_key, READ).await?;
    let rows = load_published_sboms_for_release(db, ctx.release.id).await?;
    Ok(ok_json(
        rows_to_published_sboms(db, rows, ctx.show_people).await?,
    ))
}

#[utoipa::path(
    get,
    path = "/products/{product}/published-sboms",
    operation_id = "listProductPublishedSboms",
    tag = "releases",
    summary = "List published SBOMs of a product",
    description = "List published SBOMs for all releases of a product in newest-first order. Use `id` from this list to compare a published SBOM with another SBOM. Anyone with read access to the task can call this endpoint.",
    params(("product" = ProductId, Path)),
    responses((status = OK, description = "Published SBOMs", body = Vec<PublishedSbomVersion>), WebError)
)]
pub async fn list_product_published_sboms(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(product): Path<ProductId>,
) -> WebResult<Json<BaseResponse<Vec<PublishedSbomVersion>>>> {
    let (db, api_key) = (&state.web_db, api_key.as_ref());
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key);
    ProductAccessContext::load(db, product, caller, api_key, READ, Resource::Product).await?;
    let published = load_published_sboms_for_product(db, product).await?;
    let published = published.into_iter().map(|row| PublishedSbomVersion {
        id: row.id,
        version: row.version,
        document_version: row.document_version.unsigned_abs(),
        published_at: row.published_at,
    });
    Ok(ok_json(published.collect()))
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SbomComparisonQuery {
    /// The `id` of the published SBOM to compare with.
    pub compare_to_sbom_id: ReleasedSbomId,
}

#[utoipa::path(
    get,
    path = "/releases/{release}/published/{number}/changes",
    operation_id = "getPublishedSbomDiff",
    tag = "releases",
    summary = "Compare two published SBOMs",
    description = "Compare a published SBOM with another published SBOM of the same product. The endpoint can return changes since that SBOM. The response for another SBOM from a different product is `404`. The server can handle one comparison at a time. A wait over 10 seconds can return `503` and `Retry-After`. Anyone with read access to the task can call this endpoint.",
    params(("release" = ProductReleaseId, Path), ("number" = i32, Path), SbomComparisonQuery),
    responses((status = OK, description = "Changes since the other SBOM", body = PublishedSbomChanges), WebError)
)]
pub async fn get_published_sbom_diff(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path((release, number)): Path<(ProductReleaseId, i32)>,
    Query(SbomComparisonQuery { compare_to_sbom_id }): Query<SbomComparisonQuery>,
) -> WebResult<Json<BaseResponse<PublishedSbomChanges>>> {
    let (db, api_key) = (&state.web_db, api_key.as_ref());
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key);
    let ctx = ReleaseAccessContext::load(db, release, caller, api_key, READ).await?;
    let after = find_published_sbom(db, CProductRelease::Id.eq(release), Some(number))
        .await?
        .or_not_found(Resource::PublishedSbom)?;
    let of_same_product = Condition::all()
        .add(CProductRelease::Product.eq(ctx.product.id))
        .add(CReleasedSbom::Id.eq(compare_to_sbom_id));
    let before = find_published_sbom(db, of_same_product, None)
        .await?
        .or_not_found(Resource::PublishedSbom)?;
    let permit = acquire_comparison_permit().await?;
    let changes = compare_published_sboms(db, permit, before.id, after.id).await?;
    Ok(ok_json(changes.or_not_found(Resource::PublishedSbom)?))
}

#[utoipa::path(
    get,
    path = "/releases/{release}/published/{number}/{format}",
    operation_id = "downloadPublishedReleaseSbom",
    tag = "releases",
    summary = "Download published SBOM",
    description = "Download the stored bytes of a published file. `format` can be `cyclonedx` or `spdx`. Append `.sig` to get the file's Ed25519 signature in format `name:base64`, or `404` for files without a signature. This endpoint works even when the customer page stays disabled. Anyone with read access to the task can call this endpoint.",
    params(
        ("release" = ProductReleaseId, Path),
        ("number" = i32, Path),
        ("format" = PublishedSbomFile, Path)
    ),
    responses(
        (status = OK, description = "CycloneDX file, SPDX file or signature", content((Binary = "application/vnd.cyclonedx+json"), (Binary = "application/ld+json"), (String = "text/plain"))),
        WebError
    )
)]
pub async fn download_file_or_signature(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(ClientIp(client_ip)): Extension<ClientIp>,
    Path((release, number, file)): Path<(ProductReleaseId, i32, PublishedSbomFile)>,
) -> WebResult<Response> {
    let (db, api_key) = (&state.web_db, api_key.as_ref());
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key);
    let ctx = ReleaseAccessContext::load(db, release, caller, api_key, READ).await?;
    let sbom = find_published_sbom(db, CProductRelease::Id.eq(release), Some(number))
        .await?
        .or_not_found(Resource::PublishedSbom)?;
    let version = ctx.release.version.as_deref().unwrap_or_default();
    let response = build_download_response(
        db,
        (&state.memory.file_downloads, client_ip),
        (&ctx.product.name, version),
        sbom,
        file,
    );
    let cache_control = [(header::CACHE_CONTROL, SIGNED_IN_SBOM_CACHE_CONTROL)];
    Ok((cache_control, response.await?).into_response())
}

pub(crate) async fn build_download_response(
    db: &WebDb,
    (file_downloads, client_ip): (&DownloadLimit, IpAddr),
    (product, version): (&str, &str),
    sbom: ReleasedSbomListRow,
    file: PublishedSbomFile,
) -> WebResult<Response> {
    let (format, signature) = match file {
        PublishedSbomFile::Cyclonedx => (SbomFileFormat::Cyclonedx, None),
        PublishedSbomFile::Spdx => (SbomFileFormat::Spdx, None),
        PublishedSbomFile::CyclonedxSignature => {
            (SbomFileFormat::Cyclonedx, Some(sbom.cyclonedx_signature))
        }
        PublishedSbomFile::SpdxSignature => (SbomFileFormat::Spdx, Some(sbom.spdx_signature)),
    };
    let version = format!("{version}-sbom-{}", sbom.document_version);
    let name = format.safe_download_file_name(product, &version);
    if let Some(signature) = signature {
        let signature = signature.or_not_found(Resource::PublishedSbom)?;
        let disposition = format!("attachment; filename=\"{name}.sig\"");
        let headers = hardened("text/plain; charset=utf-8", disposition);
        return Ok((headers, signature).into_response());
    }
    let slot = acquire_file_download_slot(file_downloads, client_ip).await?;
    let stored = load_sbom_archive(db, sbom.id, format)
        .await?
        .or_not_found(Resource::PublishedSbom)?;
    let disposition = format!("attachment; filename=\"{name}\"");
    let headers = hardened(format.mime_type(), disposition);
    let size = read_uncompressed_size(&stored).map(|size| [(header::CONTENT_LENGTH, size)]);
    let body = stream_decompressed_sbom(slot, stored);
    Ok(match size {
        Some(size) => (headers, size, body).into_response(),
        None => (headers, body).into_response(),
    })
}

fn stream_decompressed_sbom(slot: DownloadPermitPair, stored: Vec<u8>) -> Body {
    Body::from_stream(stream_byte_chunks(move |chunks| async move {
        let _slot = slot;
        let mut reader = open_zstd_reader(&stored)?;
        loop {
            let mut chunk = Vec::with_capacity(DOWNLOAD_CHUNK_BYTES);
            let part = reader.by_ref().take(DOWNLOAD_CHUNK_BYTES as u64);
            if { part }.read_to_end(&mut chunk)? == 0 {
                return Ok(());
            }
            send_chunk_with_timeout(&chunks, chunk.into()).await?;
        }
    }))
}

#[utoipa::path(
    post,
    path = "/releases/{release}/published/{number}/attachment",
    operation_id = "attachPublishedReleaseSbom",
    tag = "releases",
    summary = "Attach published SBOM to the Git host again",
    description = "Re-queue the upload of CycloneDX files, SPDX files and their signatures to the release on the Git host. The uploads happen later in the background. The `attachment_status` in the response is `Waiting`. The response is `409` for an SBOM of a build without a Git tag, for an SBOM that's not the latest in the release and for products with `attach_to_git_host_release` off. Callers need the `editProducts` permission.",
    params(("release" = ProductReleaseId, Path), ("number" = i32, Path)),
    responses((status = OK, description = "The published SBOM", body = PublishedSbom), WebError)
)]
pub async fn attach_published_files(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    audit: Audit,
    Path((release, number)): Path<(ProductReleaseId, i32)>,
) -> WebResult<Json<BaseResponse<PublishedSbom>>> {
    let (db, caller) = (&state.web_db, Caller::User(&user));
    let ctx =
        ReleaseAccessContext::load(db, release, caller, api_key.as_ref(), EDIT_PRODUCTS).await?;
    let of_release = || CProductRelease::Id.eq(release);
    let sbom = find_published_sbom(db, of_release(), Some(number))
        .await?
        .or_not_found(Resource::PublishedSbom)?;
    let newest = find_published_sbom(db, of_release(), None).await?;
    let refusal = if sbom.build_git_tag_name.is_none() {
        Some(
            "The build of this SBOM has no Git tag, so there is no release on the Git host for it.",
        )
    } else if !ctx.product.attach_to_git_host_release {
        Some("First turn on 'Attach to the release on the Git host' in the product settings.")
    } else if newest.is_none_or(|newest| newest.document_version != number) {
        Some("This release already has a newer published SBOM. Attach only the newest one.")
    } else {
        None
    };
    if let Some(refusal) = refusal {
        return Err(WebError::Conflict(ErrorCode::CONFLICT, refusal.to_owned()));
    }
    let tx = db.begin().await?;
    queue_tagged_sbom_uploads(&tx, ctx.project.id, &[release]).await?;
    tx.commit().await?;
    let mut metadata = build_product_release_audit_log_json(&ctx.product, &ctx.release);
    metadata["document_version"] = number.into();
    audit
        .write(Action::ReleaseSbomAttach, ctx.owner(), metadata)
        .await;
    let task = ctx.task.id;
    state.db().events.publish(StateChanged { release, task });
    let row = find_published_sbom(db, of_release(), Some(number)).await?;
    let published = rows_to_published_sboms(db, row.into_iter().collect(), ctx.show_people).await?;
    let published = published.into_iter().next();
    Ok(ok_json(published.or_not_found(Resource::PublishedSbom)?))
}

#[utoipa::path(
    post,
    path = "/products/{product}/published-updates",
    operation_id = "publishReleaseSboms",
    tag = "releases",
    summary = "Publish SBOMs of several releases",
    description = "Publish a new SBOM for each release in the request, one at a time, in order. A request can include up to 20 releases. Send more releases in groups. Include `reason` only in incomplete SBOMs. Return one result per release in the same order. The other releases continue after a publish failure for one release. `failure` has the same codes as a request for one release. Callers need `editProducts` permission.",
    params(("product" = ProductId, Path)),
    request_body = PublishSbomsRequest,
    responses((status = OK, description = "One result per release", body = Vec<ReleaseSbomResult>), WebError)
)]
pub async fn publish_sbom_for_releases(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    audit: Audit,
    Path(product): Path<ProductId>,
    JsonBody(body): JsonBody<PublishSbomsRequest>,
) -> WebResult<Json<BaseResponse<Vec<ReleaseSbomResult>>>> {
    let (db, api_key) = (&state.web_db, api_key.as_ref());
    let (caller, label) = (Caller::User(&user), Resource::Product);
    ProductAccessContext::load(db, product, caller, api_key, EDIT_PRODUCTS, label).await?;
    if body.releases.is_empty() || body.releases.len() > MAX_RELEASES {
        return Err(WebError::BadRequest(
            ErrorCode::INPUT_VALIDATION,
            format!("Send between 1 and {MAX_RELEASES} releases in one request."),
        ));
    }
    let mut seen: HashMap<ProductReleaseId, SeenRelease> = HashMap::new();
    for entry in body.seen_releases {
        if let Some(twice) = seen.insert(entry.release, entry) {
            return Err(WebError::BadRequest(
                ErrorCode::INPUT_VALIDATION,
                format!(
                    "Multiple occurrences of this release exist in `seen_releases`: {}",
                    twice.release
                ),
            ));
        }
    }
    if let Some(unknown) = seen.keys().find(|id| !body.releases.contains(id)) {
        return Err(WebError::BadRequest(
            ErrorCode::INPUT_VALIDATION,
            format!("This release is in `seen_releases` but missing from `releases`: {unknown}"),
        ));
    }
    let reason = normalize_publish_reason(body.reason)?;
    let publish = async |release: ProductReleaseId| {
        let caller = Caller::User(&user);
        let ctx = ReleaseAccessContext::load(db, release, caller, api_key, EDIT_PRODUCTS).await?;
        if ctx.product.id != product {
            return Err(WebError::not_found(Resource::Release));
        }
        let seen = seen.get(&release).cloned().unwrap_or(SeenRelease {
            release,
            evaluation: None,
            change_key: None,
        });
        let reason = reason.clone();
        publish_release_sbom_detached(
            state.db(),
            &state.memory.dependency_closure_permits,
            &audit,
            Some(UserOrApiKey::User(user.id)),
            ctx,
            seen,
            reason,
        )
        .await
    };
    let mut results = Vec::with_capacity(body.releases.len());
    for release in body.releases {
        let (published, failure) = match publish(release).await {
            Ok(published) => (Some(published), None),
            Err(error) => {
                if let WebError::Internal(error) = &error {
                    tracing::error!(%release, error = format!("{error:#}"), "Failed to publish the SBOM of a release.");
                }
                let code = error.code().to_string();
                let message = match &error {
                    WebError::DependencyWalkBusy { .. } => {
                        CannotPublishReason::LoadSlotsBusy.to_string()
                    }
                    other => other.public_message(),
                };
                (None, Some(SbomPublishFailure { code, message }))
            }
        };
        results.push(ReleaseSbomResult {
            release,
            published,
            failure,
        });
    }
    Ok(ok_json(results))
}
