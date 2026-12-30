/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod answer_reads;
pub mod answer_releases;
pub mod answers;
mod byte_lru_cache;
pub mod copy_sbom_to_project;
mod license_text_recognition;
mod lockfile_and_vendor_texts;
mod merge_input_from_rows;
pub mod package_changes;
mod parsed_lock_file_cache;
pub mod pgp_key_check;
pub mod publish;
mod release_inputs;
mod release_read_limits;
pub mod release_values;
pub mod sbom_zstd;
mod select_package_files;
pub mod settings_checks;
pub mod settings_reads;
mod store_path_rows;
mod stored_fact_queries;
#[cfg(test)]
mod tests;

use gradient_api_types::PublishedSbomChanges;
use gradient_sbom::{BillOfMaterials, MergeSbomInput, merge_sbom_inputs};
use gradient_types::ReleasedSbomId;
use gradient_util::shutdown::CancellationToken;
use sea_orm::{ConnectionTrait, DbErr};
use tokio::sync::{AcquireError, Semaphore, SemaphorePermit};

pub use gradient_sbom_wasm::MAX_PROGRAM_BYTES;

pub use self::lockfile_and_vendor_texts::{
    LockFileToRead, ReadLockFile, UploadedProgramCheckError, VendoredSourceFile,
    compile_readers_in_background, compile_refusal_reason, load_release_lock_packages,
    run_wasm_file_read_on_sample, wait_and_compile_wasm_file_reads,
};
pub use self::release_inputs::{
    SbomPurpose, load_release_inputs, load_release_inputs_from_earlier_runs,
    load_release_inputs_with_permit, packages_still_being_read,
};
pub use self::release_read_limits::ReleaseReadLimits;
pub use self::stored_fact_queries::package_field_from_answer;

use self::lockfile_and_vendor_texts::run_blocking_and_map_panic;

static BOM_WRITE_SEMAPHORE: Semaphore = Semaphore::const_new(2);
static BOM_COMPARISON_SEMAPHORE: Semaphore = Semaphore::const_new(1);

pub async fn write_merged_sbom<T: Send + 'static>(
    input: MergeSbomInput,
    write: impl FnOnce(&BillOfMaterials) -> T + Send + 'static,
) -> Result<T, DbErr> {
    let permit = BOM_WRITE_SEMAPHORE.acquire().await;
    let permit = permit.map_err(semaphore_closed_error)?;
    run_blocking_and_map_panic(move || {
        let _permit = permit;
        write(&merge_sbom_inputs(&input))
    })
    .await
}

fn semaphore_closed_error(error: AcquireError) -> DbErr {
    DbErr::Custom(error.to_string())
}

pub struct SbomComparisonPermit {
    _permit: SemaphorePermit<'static>,
}

impl SbomComparisonPermit {
    pub async fn acquire() -> Result<Self, DbErr> {
        let permit = BOM_COMPARISON_SEMAPHORE.acquire().await;
        permit
            .map(|_permit| Self { _permit })
            .map_err(semaphore_closed_error)
    }
}

pub async fn compare_published_sboms<C: ConnectionTrait>(
    db: &C,
    permit: SbomComparisonPermit,
    before: ReleasedSbomId,
    after: ReleasedSbomId,
) -> Result<Option<PublishedSbomChanges>, DbErr> {
    let format = publish::SbomFileFormat::Cyclonedx;
    let before = publish::load_sbom_archive(db, before, format).await?;
    let after = publish::load_sbom_archive(db, after, format).await?;
    let Some((before, after)) = before.zip(after) else {
        return Ok(None);
    };
    run_blocking_and_map_panic(move || {
        let _permit = permit;
        let after = sbom_zstd::decompress(&after).map_err(serde_json::Error::io)?;
        let before = sbom_zstd::open_zstd_reader(&before).map_err(serde_json::Error::io)?;
        package_changes::read_package_changes(before, &after)
    })
    .await?
    .map(Some)
    .map_err(|error| DbErr::Custom(error.to_string()))
}

pub async fn compare_merged_sbom<D, T, E>(
    permit: SbomComparisonPermit,
    input: MergeSbomInput,
    write: impl FnOnce(&BillOfMaterials) -> Result<D, E> + Send + 'static,
    compare: impl FnOnce(D) -> Result<T, E> + Send + 'static,
) -> Result<T, E>
where
    T: Send + 'static,
    E: From<DbErr> + Send + 'static,
{
    let cancellation = CancellationToken::new();
    let _cancel_when_dropped = cancellation.clone().drop_guard();
    run_blocking_and_map_panic(move || {
        let _permit = permit;
        let stop_if_cancelled = || match cancellation.is_cancelled() {
            true => Err(DbErr::Custom("the comparison was cancelled".to_owned())),
            false => Ok(()),
        };
        stop_if_cancelled()?;
        let bom = merge_sbom_inputs(&input);
        stop_if_cancelled()?;
        let document = write(&bom)?;
        stop_if_cancelled()?;
        compare(document)
    })
    .await?
}
