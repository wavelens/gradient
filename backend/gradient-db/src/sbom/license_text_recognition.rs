/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap};
use std::num::NonZero;
use std::sync::{Mutex, PoisonError};
use std::thread;

use gradient_sbom::{DETECTOR_REVISION, DetectedLicense, LicenseDetector, MergeSbomInput};
use sea_orm::{ConnectionTrait, DbErr};
use tokio::sync::Semaphore;
use tracing::warn;

use super::lockfile_and_vendor_texts::{batch_files_by_text_size, run_blocking_and_map_panic};
use super::stored_fact_queries::load_file_texts_by_sha256;

const MAX_LICENSE_RECOGNITION_THREADS: usize = 8;

static LICENSE_RECOGNITION_SEMAPHORE: Semaphore = Semaphore::const_new(1);

crate::sql! {
    TEXT_LICENSE_CHECKS_QUERY =
        "SELECT sha256, octet_length(text)::bigint AS size, \
                coalesce(license_check_revision = $2, false) AS is_checked, \
                spdx_license_expression, license_confidence \
         FROM sbom_file_text WHERE sha256 = ANY($1::bytea[])",
        params = [Byteas("12345678901234567890123456789012", 64), Int(1)],
        tier = Sweep;

    UPDATE_LICENSES_FOR_TEXT_CHECKSUMS_SQL =
        "WITH found AS ( \
           SELECT * FROM unnest($1::bytea[], $2::text[], $3::text[]) \
             AS found(sha256, expression, confidence)), \
         locked AS ( \
           SELECT sha256 FROM sbom_file_text WHERE sha256 = ANY($1::bytea[]) \
           ORDER BY sha256 FOR NO KEY UPDATE) \
         UPDATE sbom_file_text stored \
         SET license_check_revision = $4, \
             spdx_license_expression = nullif(found.expression, ''), \
             license_confidence = nullif(found.confidence, '')::real \
         FROM found JOIN locked USING (sha256) WHERE stored.sha256 = found.sha256",
        params = [
            Byteas("12345678901234567890123456789012", 64), Texts("MIT", 64), Texts("0.97", 64),
            Int(1),
        ];
}

type ChecksumLicenseMap = HashMap<Vec<u8>, Option<DetectedLicense>>;

struct UndetectedLicenseText {
    sha256: Vec<u8>,
    size: Option<i64>,
}

async fn load_license_results_by_checksum_for_revision<C: ConnectionTrait>(
    db: &C,
    checksums: Vec<Vec<u8>>,
) -> Result<(ChecksumLicenseMap, Vec<UndetectedLicenseText>), DbErr> {
    let mut known = HashMap::new();
    let mut unchecked = Vec::new();
    let query = TEXT_LICENSE_CHECKS_QUERY.bind([checksums.into(), DETECTOR_REVISION.into()]);
    for row in db.query_all_raw(query).await? {
        let sha256: Vec<u8> = row.try_get("", "sha256")?;
        if !row.try_get::<bool>("", "is_checked")? {
            let size = row.try_get("", "size")?;
            unchecked.push(UndetectedLicenseText { sha256, size });
            continue;
        }
        let expression: Option<String> = row.try_get("", "spdx_license_expression")?;
        let confidence: Option<f32> = row.try_get("", "license_confidence")?;
        let license = expression.and_then(|expression| expression.parse().ok());
        known.insert(sha256, license.zip(confidence));
    }
    Ok((known, unchecked))
}

async fn store_license_results_by_sha256<C: ConnectionTrait>(
    db: &C,
    licenses: &ChecksumLicenseMap,
) -> Result<(), DbErr> {
    let mut checksums = Vec::with_capacity(licenses.len());
    let mut expressions = Vec::with_capacity(licenses.len());
    let mut confidences = Vec::with_capacity(licenses.len());
    for (sha256, license) in licenses {
        let license = license.as_ref();
        checksums.push(sha256.clone());
        expressions.push(license.map_or_else(String::new, |(license, _)| license.to_string()));
        confidences
            .push(license.map_or_else(String::new, |(_, confidence)| confidence.to_string()));
    }
    db.execute_raw(UPDATE_LICENSES_FOR_TEXT_CHECKSUMS_SQL.bind([
        checksums.into(),
        expressions.into(),
        confidences.into(),
        DETECTOR_REVISION.into(),
    ]))
    .await?;
    Ok(())
}

fn detect_licenses_in_texts(texts: HashMap<Vec<u8>, Vec<u8>>) -> ChecksumLicenseMap {
    let threads = thread::available_parallelism()
        .map_or(1, NonZero::get)
        .min(MAX_LICENSE_RECOGNITION_THREADS)
        .min(texts.len());
    let detector = LicenseDetector::default();
    let texts = Mutex::new(texts.into_iter());
    let next_text = || texts.lock().unwrap_or_else(PoisonError::into_inner).next();
    let check_texts = || {
        std::iter::from_fn(next_text)
            .map(|(sha256, text)| {
                (
                    sha256,
                    detector.detect_license(&String::from_utf8_lossy(&text)),
                )
            })
            .collect::<Vec<_>>()
    };
    thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(check_texts)).collect();
        workers
            .into_iter()
            .flat_map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

async fn detect_licenses_by_checksum<C: ConnectionTrait + crate::HasOpenTransaction>(
    db: &C,
    checksums: Vec<Vec<u8>>,
) -> Result<ChecksumLicenseMap, DbErr> {
    let (mut licenses, unchecked) =
        load_license_results_by_checksum_for_revision(db, checksums).await?;
    for batch in
        batch_files_by_text_size(&unchecked, |text| vec![(text.sha256.as_slice(), text.size)])
    {
        let permit = LICENSE_RECOGNITION_SEMAPHORE
            .acquire()
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?;
        let checksums = batch.iter().map(|text| text.sha256.clone()).collect();
        let (known, unchecked) =
            load_license_results_by_checksum_for_revision(db, checksums).await?;
        licenses.extend(known);
        if unchecked.is_empty() {
            continue;
        }
        let checksums = unchecked.into_iter().map(|text| text.sha256).collect();
        let texts = load_file_texts_by_sha256(db, checksums).await?;
        let (permit, detected) =
            run_blocking_and_map_panic(move || (permit, detect_licenses_in_texts(texts))).await?;
        if db.open_transaction().is_none()
            && let Err(error) = store_license_results_by_sha256(db, &detected).await
        {
            warn!(%error, "Failed to save detected license. The next SBOM can detect the license again.");
        }
        drop(permit);
        licenses.extend(detected);
    }
    Ok(licenses)
}

pub(super) async fn resolve_license_files<C: ConnectionTrait + crate::HasOpenTransaction>(
    db: &C,
    input: &mut MergeSbomInput,
) -> Result<(), DbErr> {
    let checksums: BTreeMap<Vec<u8>, String> = input
        .collect_license_file_checksums_for_recheck()
        .into_iter()
        .filter_map(|checksum| Some((hex::decode(checksum).ok()?, checksum.to_owned())))
        .collect();
    if checksums.is_empty() {
        return Ok(());
    }
    let mut licenses = detect_licenses_by_checksum(db, checksums.keys().cloned().collect()).await?;
    let detected = checksums
        .into_iter()
        .filter_map(|(sha256, checksum)| Some((checksum, licenses.remove(&sha256)??)))
        .collect();
    input.apply_detected_licenses(&detected);
    Ok(())
}
