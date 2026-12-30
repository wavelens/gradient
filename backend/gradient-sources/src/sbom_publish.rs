/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::io;
use std::sync::Arc;

use chrono::{NaiveDateTime, SubsecRound};
use gradient_api_types::SeenRelease;
use gradient_db::DbContext;
use gradient_db::deliveries::release_sbom::enqueue_sign_release_sboms;
use gradient_db::evaluations::sbom::evaluation_error_text;
use gradient_db::lookup::{Key, by_id};
use gradient_db::products::LockError;
use gradient_db::sbom::package_changes::read_package_changes;
use gradient_db::sbom::publish::{
    LastPublishedSbom, SbomFileFormat, find_previous_published_sbom, find_published_sbom,
    load_compressed_cyclonedx, load_newest_published_sbom, load_sbom_archive,
    lock_project_product_release_rows, queue_tagged_sbom_uploads, store_published_sbom,
    unsigned_sbom_ids, write_published_sbom_signature,
};
use gradient_db::sbom::release_values::{
    hash_release_dependencies, newest_published_fields, open_question_keys, split_change_key,
};
use gradient_db::sbom::settings_reads::find_writable_signing_cache;
use gradient_db::sbom::{
    SbomPurpose, load_release_inputs_with_permit, sbom_zstd, write_merged_sbom,
};
use gradient_sbom::{
    BillOfMaterials, DocumentFields, SERVER_VERSION, SbomTooLargeError, write_cyclonedx_json,
    write_spdx_3_json_ld,
};
use gradient_types::events::release::StateChanged;
use gradient_types::*;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, TransactionTrait,
};
use thiserror::Error;
use tracing::warn;

use crate::{CacheSigner, SourceError, format_cache_public_key};

const MAX_PUBLISH_ATTEMPTS: usize = 8;
const MAX_ERROR_PATHS: usize = 20;

#[derive(Debug, Error)]
pub enum CannotPublishReason {
    #[error(
        "Create the release for this build first. The next release has no version, so don't publish the SBOM of that release."
    )]
    NextRelease,
    #[error(
        "The server hasn't finished loading the packages for this release. Try again after the packages load."
    )]
    StillReading,
    #[error(
        "The server hasn't read these lock files yet: {0}. Their packages don't appear in the release. Reload the release page in a few minutes. Change the reader if the files still stay unread."
    )]
    LockFilesNotRead(String),
    #[error("The server is busy with other SBOMs. Try again in a few minutes.")]
    LoadSlotsBusy,
    #[error(
        "The release does not match the commit in the request. A different commit built the release."
    )]
    CommitMismatch,
    #[error(
        "The release now shows another build than the one in the request. Load the page again before you publish."
    )]
    BuildChangedAfterLoad,
    #[error(
        "The SBOM of this release changed since you loaded the page. Load the page again before you publish."
    )]
    ReleaseChangedAfterLoad,
    #[error("Set the name and the contact of the manufacturer before you publish an SBOM.")]
    NoManufacturer,
    #[error("The SBOM is incomplete. Give a reason to publish it. Open questions: {0}.")]
    MissingReason(u32),
    #[error("This product can publish complete SBOMs only. Unresolved questions: {0}.")]
    OnlyWhenComplete(u32),
    #[error("Nothing changed since the last published SBOM.")]
    NothingChanged,
    #[error("Failed to read the packages for this release: {0}")]
    PackageReadFailed(String),
    #[error(
        "A cleanup removed the build of this release. The server can't read its packages anymore."
    )]
    BuildRemovedByCleanup,
    #[error("The release kept changing while the server wrote its SBOM. Try again.")]
    ReleaseChangedByOthers,
    #[error(transparent)]
    FileTooLarge(#[from] SbomTooLargeError),
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Database(#[from] DbErr),
}

impl From<io::Error> for CannotPublishReason {
    fn from(error: io::Error) -> Self {
        Self::Database(DbErr::Custom(error.to_string()))
    }
}

enum PublishOutcome {
    Published(Box<MReleasedSbom>),
    ChangedMeanwhile,
}

struct CacheSignerPublicKey {
    signer: CacheSigner,
    public_key: String,
}

struct PublishSettings {
    unread_lock_files_checksum: Option<String>,
    release: MProductRelease,
    only_when_complete: bool,
    reason: Option<String>,
    published: Option<MReleasedSbom>,
    of_previous_release: Option<(LastPublishedSbom, Vec<u8>)>,
    published_at: NaiveDateTime,
    signer: Option<CacheSignerPublicKey>,
}

struct WrittenSbomFile {
    compressed: Vec<u8>,
    signature: Option<String>,
}

struct MergedSbomFiles {
    sbom: MReleasedSbom,
    open_question_keys: Vec<String>,
    all_packages_known: bool,
    lock_reader_timed_out: bool,
}

pub async fn freeze_release_sbom<P, F>(
    ctx: &DbContext,
    project: ProjectId,
    seen: &SeenRelease,
    published_by: Option<UserOrApiKey>,
    reason: Option<String>,
    acquire: impl Fn() -> F,
) -> Result<MReleasedSbom, CannotPublishReason>
where
    F: Future<Output = Result<P, CannotPublishReason>>,
{
    for _ in 0..MAX_PUBLISH_ATTEMPTS {
        let outcome =
            try_publish_sbom(ctx, project, seen, published_by, reason.clone(), &acquire).await?;
        if let PublishOutcome::Published(sbom) = outcome {
            return Ok(*sbom);
        }
    }
    Err(CannotPublishReason::ReleaseChangedByOthers)
}

/// Both files are ready before the transaction starts, so no lock is held in between. Equal hashes on the
/// locked rows prove that no file values changed in the meantime.
async fn try_publish_sbom<P, F>(
    ctx: &DbContext,
    project: ProjectId,
    seen: &SeenRelease,
    published_by: Option<UserOrApiKey>,
    reason: Option<String>,
    acquire: impl Fn() -> F,
) -> Result<PublishOutcome, CannotPublishReason>
where
    F: Future<Output = Result<P, CannotPublishReason>>,
{
    let db = &ctx.worker_db;
    let current = load_row_or_not_found::<EProductRelease, _>(db, seen.release).await?;
    let product = load_row_or_not_found::<EProduct, _>(db, current.product).await?;
    let task = load_row_or_not_found::<ETask, _>(db, product.task).await?;
    if task.project != project {
        return Err(LockError::TaskInOtherProject.into());
    }
    check_can_publish(db, seen.evaluation, project, &current).await?;

    let dependencies = hash_release_dependencies(db, std::slice::from_ref(&current)).await?;
    let seen_key = seen.change_key.as_deref().map(split_change_key);
    if let Some(key) = &seen_key
        && dependencies.get(&current.id).map(String::as_str) != Some(key.dependencies)
    {
        return Err(CannotPublishReason::ReleaseChangedAfterLoad);
    }
    let cache = find_writable_signing_cache(db, project).await?;
    let published = load_newest_published_sbom(db, current.id).await?;
    let previous = match &published {
        Some(_) => None,
        None => find_previous_published_sbom(db, &current).await?,
    };
    let of_previous_release = match previous {
        Some(previous) => load_compressed_cyclonedx(db, &previous)
            .await?
            .map(|cyclonedx| (previous, cyclonedx)),
        None => None,
    };
    let settings = PublishSettings {
        only_when_complete: product.publish_only_when_complete,
        reason,
        published,
        of_previous_release,
        published_at: now().trunc_subsecs(0),
        signer: cache
            .as_ref()
            .and_then(|cache| create_signing_cache_signer(ctx, project, cache)),
        release: current.clone(),
        unread_lock_files_checksum: seen_key.map(|key| key.unread_lock_files_checksum.to_owned()),
    };
    let mapping = Arc::clone(&ctx.store_path_mapping);
    let purpose = SbomPurpose::Release(&current);
    let permit = acquire().await?;
    let acquire = async || acquire().await;
    let (input, permit) =
        load_release_inputs_with_permit(db, &mapping, purpose, permit, acquire).await?;
    let input = input.ok_or(CannotPublishReason::BuildRemovedByCleanup)?;
    let written = write_merged_sbom(input, move |bom| publish_merged_sbom(bom, &settings));
    let MergedSbomFiles {
        mut sbom,
        open_question_keys,
        all_packages_known,
        lock_reader_timed_out,
    } = written.await??;
    drop(permit);
    (sbom.published_by, sbom.published_by_api_key_id) = UserOrApiKey::split_into_ids(published_by);

    let tx = db.begin().await?;
    let rows = lock_project_product_release_rows(&tx, project, current.id).await?;
    let Some((product, locked)) = rows else {
        return Ok(PublishOutcome::ChangedMeanwhile);
    };
    check_can_publish(&tx, seen.evaluation, project, &locked).await?;
    sbom.build_git_tag_name.clone_from(&locked.git_tag_name);
    sbom.commit_hash = load_release_commit_hash(&tx, &locked)
        .await?
        .ok_or(CannotPublishReason::BuildRemovedByCleanup)?;
    if product.publish_only_when_complete && !sbom.complete {
        let open_questions = sbom.open_questions.unsigned_abs();
        return Err(CannotPublishReason::OnlyWhenComplete(open_questions));
    }
    if hash_release_dependencies(&tx, std::slice::from_ref(&locked)).await? != dependencies
        || find_writable_signing_cache(&tx, project).await? != cache
    {
        return Ok(PublishOutcome::ChangedMeanwhile);
    }
    let published = sbom.clone();
    store_published_sbom(
        &tx,
        &locked,
        published,
        open_question_keys,
        all_packages_known,
        lock_reader_timed_out,
    )
    .await?;
    queue_tagged_sbom_uploads(&tx, project, &[locked.id]).await?;
    if cache.is_some() && !unsigned_sbom_ids(&tx, project).await?.is_empty() {
        enqueue_sign_release_sboms(&tx, project).await?;
    }
    tx.commit().await?;
    ctx.events.publish(StateChanged {
        release: locked.id,
        task: product.task,
    });
    Ok(PublishOutcome::Published(Box::new(sbom)))
}

async fn load_row_or_not_found<E, C>(db: &C, id: Key<E>) -> Result<E::Model, DbErr>
where
    E: EntityTrait,
    C: ConnectionTrait,
{
    let missing = DbErr::RecordNotFound(E::default().table_name().to_owned());
    by_id::<E, _>(db, id).await?.ok_or(missing)
}

async fn load_release_commit_hash<C: ConnectionTrait>(
    db: &C,
    release: &MProductRelease,
) -> Result<Option<Vec<u8>>, DbErr> {
    let Some(build) = release.evaluation else {
        return Ok(None);
    };
    let Some(build) = by_id::<EEvaluation, _>(db, build).await? else {
        return Ok(None);
    };
    let commit = by_id::<ECommit, _>(db, build.commit).await?;
    Ok(commit.map(|commit| commit.hash))
}

async fn check_can_publish<C: ConnectionTrait>(
    db: &C,
    expected_evaluation: Option<EvaluationId>,
    project: ProjectId,
    release: &MProductRelease,
) -> Result<(), CannotPublishReason> {
    if release.version.is_none() {
        return Err(CannotPublishReason::NextRelease);
    }
    if release.evaluation.is_none() {
        return Err(CannotPublishReason::BuildRemovedByCleanup);
    }
    if release.evaluation != expected_evaluation {
        return Err(CannotPublishReason::BuildChangedAfterLoad);
    }
    if release.failure.is_some() {
        let message = release.error.clone().unwrap_or_default();
        return Err(CannotPublishReason::PackageReadFailed(message));
    }
    let reading = match release.sbom_evaluation {
        Some(evaluation) => by_id::<EEvaluation, _>(db, evaluation).await?,
        None => None,
    };
    if let Some(message) = match &reading {
        Some(evaluation) => evaluation_error_text(db, evaluation).await?,
        None => None,
    } {
        return Err(CannotPublishReason::PackageReadFailed(message));
    }
    let is_reading = reading.is_some_and(|evaluation| !evaluation.status.is_terminal());
    if is_reading || release.open_question_keys.is_none() {
        return Err(CannotPublishReason::StillReading);
    }
    let manufacturer = by_id::<EManufacturer, _>(db, project).await?;
    manufacturer
        .filter(|manufacturer| manufacturer.name.is_some() && manufacturer.contact.is_some())
        .map(|_| ())
        .ok_or(CannotPublishReason::NoManufacturer)
}

fn format_file_paths_for_error<'a>(paths: impl Iterator<Item = &'a str>) -> String {
    let paths: Vec<&str> = paths.collect();
    let named = paths[..paths.len().min(MAX_ERROR_PATHS)].join(", ");
    match paths.len().saturating_sub(MAX_ERROR_PATHS) {
        0 => named,
        others => format!("{named} and {others} more"),
    }
}

fn publish_merged_sbom(
    bom: &BillOfMaterials,
    settings: &PublishSettings,
) -> Result<MergedSbomFiles, CannotPublishReason> {
    let unread = format_file_paths_for_error(bom.unread_lock_paths());
    if !unread.is_empty() {
        return Err(CannotPublishReason::LockFilesNotRead(unread));
    }
    let seen = settings.unread_lock_files_checksum.as_ref();
    if seen.is_some_and(|seen| *seen != bom.unread_lock_files_checksum) {
        return Err(CannotPublishReason::ReleaseChangedAfterLoad);
    }
    let release = &settings.release;
    let published = settings.published.as_ref();
    let open_question_keys = open_question_keys(bom, release.product);
    let open_questions = u32::try_from(open_question_keys.len()).unwrap_or(u32::MAX);
    let complete = bom.questions.is_empty() && bom.closure_known;
    if settings.only_when_complete && !complete {
        return Err(CannotPublishReason::OnlyWhenComplete(open_questions));
    }
    if let Some(published) = published
        && files_match_published(bom, release, published)?
    {
        return Err(CannotPublishReason::NothingChanged);
    }
    let reason = settings.reason.clone().filter(|_| !complete);
    if reason.is_none() && !complete {
        return Err(CannotPublishReason::MissingReason(open_questions));
    }

    let document_version = published.map_or(1, |published| published.document_version + 1);
    let fields = DocumentFields {
        serial: release.serial,
        document_version: document_version.unsigned_abs(),
        created: settings.published_at.and_utc(),
        draft: false,
        reason_for_missing: reason.clone(),
        exchange_reason: release.exchange_reason.clone(),
        server_version: SERVER_VERSION.into(),
    };
    let signer = settings.signer.as_ref();
    let document = write_cyclonedx_json(bom, &fields)?;
    let previous = settings.of_previous_release.as_ref();
    let changes = published
        .map(|published| (published.release, &*published.cyclonedx))
        .or_else(|| previous.map(|(previous, cyclonedx)| (previous.release, &**cyclonedx)))
        .and_then(|(release, before)| package_changes_json(release, before, &document));
    let cyclonedx = WrittenSbomFile::sign_and_compress(&document, signer)?;
    drop(document);
    let spdx = WrittenSbomFile::sign_and_compress(&write_spdx_3_json_ld(bom, &fields)?, signer)?;
    let sbom = MReleasedSbom {
        id: ReleasedSbomId::now_v7(),
        release: release.id,
        document_version,
        cyclonedx: cyclonedx.compressed,
        spdx: spdx.compressed,
        cyclonedx_signature: cyclonedx.signature,
        spdx_signature: spdx.signature,
        public_key: signer.map(|signer| signer.public_key.clone()),
        complete,
        reason,
        open_questions: i32::try_from(open_questions).unwrap_or(i32::MAX),
        unknown_dependency_package_count: i32::try_from(bom.unknown_dependency_package_ids().len())
            .unwrap_or(i32::MAX),
        previous_release_version: previous
            .filter(|_| changes.is_some())
            .map(|(previous, _)| previous.version.clone()),
        changes,
        published_at: settings.published_at,
        server_version: fields.server_version,
        ..Default::default()
    };
    Ok(MergedSbomFiles {
        sbom,
        open_question_keys,
        all_packages_known: bom.closure_known,
        lock_reader_timed_out: !bom.timed_out_lock_paths.is_empty(),
    })
}

fn files_match_published(
    bom: &BillOfMaterials,
    release: &MProductRelease,
    published: &MReleasedSbom,
) -> Result<bool, SbomTooLargeError> {
    let fields = newest_published_fields(release, published);
    let matches = |stored: &[u8], document: Vec<u8>| {
        sbom_zstd::compressed_file_matches_bytes(stored, &document).unwrap_or(false)
    };
    Ok(
        matches(&published.cyclonedx, write_cyclonedx_json(bom, &fields)?)
            && matches(&published.spdx, write_spdx_3_json_ld(bom, &fields)?),
    )
}

fn package_changes_json(
    release: ProductReleaseId,
    before: &[u8],
    document: &[u8],
) -> Option<serde_json::Value> {
    let changes = sbom_zstd::open_zstd_reader(before)
        .map_err(serde_json::Error::io)
        .and_then(|before| read_package_changes(before, document))
        .and_then(serde_json::to_value);
    changes
        .inspect_err(|error| {
            warn!(%error, %release, "Failed to read the previously published SBOM. The new SBOM went out without a change list.");
        })
        .ok()
}

impl WrittenSbomFile {
    fn sign_and_compress(
        document: &[u8],
        signer: Option<&CacheSignerPublicKey>,
    ) -> io::Result<Self> {
        Ok(Self {
            signature: signer.map(|signer| signer.signer.sign_file(document)),
            compressed: sbom_zstd::compress(document)?,
        })
    }
}

fn create_signing_cache_signer(
    ctx: &DbContext,
    project: ProjectId,
    cache: &MCache,
) -> Option<CacheSignerPublicKey> {
    let secret_file = &ctx.config.secrets.crypt_file;
    let serve_url = &ctx.config.server.serve_url;
    let create = || -> Result<CacheSignerPublicKey, SourceError> {
        Ok(CacheSignerPublicKey {
            signer: CacheSigner::from_cache(secret_file, cache, serve_url)?,
            public_key: format_cache_public_key(secret_file, cache.clone(), serve_url.clone())?,
        })
    };
    create()
        .inspect_err(|error| {
            warn!(%error, %project, cache = %cache.id, "The signing cache can't sign the SBOMs of this project. They stay unsigned.");
        })
        .ok()
}

pub async fn sign_unsigned_sboms(ctx: &DbContext, project: ProjectId) -> Result<(), DbErr> {
    let db = &ctx.worker_db;
    let signing_key = |cache: &MCache| (cache.id, cache.private_key.clone());
    let Some(cache) = find_writable_signing_cache(db, project).await? else {
        return Ok(());
    };
    let Some(signer) = create_signing_cache_signer(ctx, project, &cache) else {
        return Ok(());
    };
    let CacheSignerPublicKey { signer, public_key } = signer;
    let signer = Arc::new(signer);
    for sbom in unsigned_sbom_ids(db, project).await? {
        let mut signatures = Vec::new();
        for format in [SbomFileFormat::Cyclonedx, SbomFileFormat::Spdx] {
            let Some(stored) = load_sbom_archive(db, sbom, format).await? else {
                break;
            };
            let signer = Arc::clone(&signer);
            let sign =
                move || sbom_zstd::decompress(&stored).map(|document| signer.sign_file(&document));
            let signed = tokio::task::spawn_blocking(sign).await;
            match signed.map_err(|error| DbErr::Custom(error.to_string()))? {
                Ok(signature) => signatures.push(signature),
                Err(error) => {
                    warn!(%error, %sbom, "Failed to unpack the published SBOM. The SBOM is still unsigned.")
                }
            }
        }
        let current = find_writable_signing_cache(db, project).await?;
        if current.is_none_or(|current| signing_key(&current) != signing_key(&cache)) {
            return Ok(());
        }
        if let Ok(signatures) = <[String; 2]>::try_from(signatures) {
            let tx = db.begin().await?;
            if write_published_sbom_signature(&tx, sbom, signatures, &public_key).await? {
                queue_newest_sbom_upload(&tx, project, sbom).await?;
            }
            tx.commit().await?;
        }
    }
    Ok(())
}

async fn queue_newest_sbom_upload(
    tx: &DatabaseTransaction,
    project: ProjectId,
    signed: ReleasedSbomId,
) -> Result<(), DbErr> {
    let Some(sbom) = find_published_sbom(tx, CReleasedSbom::Id.eq(signed), None).await? else {
        return Ok(());
    };
    let newest = find_published_sbom(tx, CReleasedSbom::Release.eq(sbom.release), None).await?;
    if newest.is_some_and(|newest| newest.id == signed) {
        queue_tagged_sbom_uploads(tx, project, &[sbom.release]).await?;
    }
    Ok(())
}
