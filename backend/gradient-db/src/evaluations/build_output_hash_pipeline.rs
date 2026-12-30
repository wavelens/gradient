/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use async_trait::async_trait;
use gradient_api_types::HashAlgorithm;
use gradient_types::*;
use gradient_wire::types::{ComputeStep, OutputPathHashes};
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait};
use tracing::warn;

use super::compute_pipeline::ComputePipeline;
use super::sbom_store_paths::{SbomStorePath, StorePathRole, trusted_report_copy_ids};

crate::sql_fn! {
    INCOMPLETE_DIGEST_ALGORITHMS_QUERY = || {
        let all = HashAlgorithm::ALL.map(|a| i16::from(a).to_string()).join(", ");
        let missing = |table: &str| format!(
            "ARRAY(SELECT unnest(ARRAY[{all}]::int2[]) EXCEPT \
               SELECT done.algorithm FROM {table} done WHERE done.cached_path = path.id)"
        );
        format!(
            "SELECT path.id, {nar} AS nar, {files} AS files FROM unnest($1::uuid[]) path(id)",
            nar = missing("nar_extra_hash"),
            files = missing("nar_file_hash_complete"),
        )
    },
        params = [CachedPathIds(64)],
        tier = Sweep;
}

crate::sql! {

    INSERT_NAR_EXTRA_HASHES_SQL =
        "INSERT INTO nar_extra_hash (cached_path, algorithm, digest) \
         SELECT path.id, hash.algorithm, hash.digest \
         FROM unnest($1::uuid[]) AS path(id) \
         CROSS JOIN unnest($2::int2[], $3::text[]) AS hash(algorithm, digest) \
         ON CONFLICT DO NOTHING",
        params = [CachedPathIds(2), Ints(0, 5), Texts("00", 5)];

    INSERT_NAR_FILE_HASH_BY_CACHED_PATH_SQL =
        "INSERT INTO nar_file_hash (cached_path, file_path, algorithm, digest) \
         SELECT path.id, hash.file_path, hash.algorithm, hash.digest \
         FROM unnest($1::uuid[]) AS path(id) \
         CROSS JOIN unnest($2::text[], $3::int2[], $4::text[]) AS hash(file_path, algorithm, digest) \
         ON CONFLICT DO NOTHING",
        params = [CachedPathIds(2), Texts("bin/hello", 64), Ints(0, 64), Texts("00", 64)];

    INSERT_NAR_FILE_HASH_COMPLETE =
        "INSERT INTO nar_file_hash_complete (cached_path, algorithm) \
         SELECT path.id, algorithm \
         FROM unnest($1::uuid[]) AS path(id) \
         CROSS JOIN unnest($2::int2[]) AS algorithm \
         ON CONFLICT DO NOTHING",
        params = [CachedPathIds(2), Ints(0, 5)];
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct MissingPathHashes {
    pub(super) nar: Vec<HashAlgorithm>,
    pub(super) files: Vec<HashAlgorithm>,
}

impl MissingPathHashes {
    fn all() -> Self {
        Self {
            nar: HashAlgorithm::ALL.to_vec(),
            files: HashAlgorithm::ALL.to_vec(),
        }
    }

    fn steps(self) -> Vec<ComputeStep> {
        let mut steps = Vec::new();
        if !self.nar.is_empty() {
            steps.push(ComputeStep::HashNarOutputs(self.nar));
        }
        if !self.files.is_empty() {
            steps.push(ComputeStep::HashOutputFiles(self.files));
        }
        steps
    }
}

pub(super) async fn missing_hash_algorithms_for_cached_paths<C: ConnectionTrait>(
    db: &C,
    cached_paths: &[CachedPathId],
) -> Result<HashMap<CachedPathId, MissingPathHashes>, DbErr> {
    let ids: Vec<uuid::Uuid> = cached_paths.iter().map(|id| id.into_inner()).collect();
    let algorithms = |codes: Vec<i16>| {
        let mut algorithms: Vec<HashAlgorithm> = codes
            .into_iter()
            .filter_map(|code| HashAlgorithm::try_from(code).ok())
            .collect();
        algorithms.sort_unstable();
        algorithms
    };
    db.query_all_raw(INCOMPLETE_DIGEST_ALGORITHMS_QUERY.bind([ids.into()]))
        .await?
        .iter()
        .map(|row| {
            Ok((
                CachedPathId::new(row.try_get("", "id")?),
                MissingPathHashes {
                    nar: algorithms(row.try_get("", "nar")?),
                    files: algorithms(row.try_get("", "files")?),
                },
            ))
        })
        .collect()
}

pub struct BuildOutputHashPipeline;

#[async_trait]
impl<C: ConnectionTrait> ComputePipeline<C> for BuildOutputHashPipeline {
    async fn missing_steps(
        &self,
        db: &C,
        _project: ProjectId,
        paths: &[SbomStorePath],
    ) -> Result<Vec<Vec<ComputeStep>>, DbErr> {
        let shipped = |path: &&SbomStorePath| path.role == StorePathRole::Shipped;
        let cached: Vec<CachedPathId> = paths
            .iter()
            .filter(shipped)
            .filter_map(|path| path.cached_path)
            .collect();
        let mut missing = missing_hash_algorithms_for_cached_paths(db, &cached).await?;
        Ok(paths
            .iter()
            .map(|path| {
                Some(path)
                    .filter(shipped)
                    .map(|path| {
                        path.cached_path
                            .map_or_else(MissingPathHashes::all, |copy| {
                                missing.remove(&copy).unwrap_or_default()
                            })
                            .steps()
                    })
                    .unwrap_or_default()
            })
            .collect())
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct HashStoreResult {
    pub inserted: u64,
    /// Store paths in the report that don't match any stored copy that the project can read. The server didn't store hashes for these paths.
    pub unmatched: Vec<String>,
}

pub async fn insert_reported_hashes<C>(
    db: &C,
    evaluation: EvaluationId,
    derivation: DerivationId,
    reports: &[OutputPathHashes],
) -> Result<HashStoreResult, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let transaction = db.begin().await?;
    let mut stored = HashStoreResult::default();
    for report in reports {
        let paths = trusted_report_copy_ids(
            &transaction,
            evaluation,
            derivation,
            &report.store_path,
            &report.nar_hash,
        )
        .await?;
        if report.skipped_non_utf8_files > 0 {
            warn!(%evaluation, %derivation, store_path = %report.store_path, skipped = report.skipped_non_utf8_files, "The worker skipped files whose names are not valid UTF-8 while it hashed the output files. The list of file hashes for this output is incomplete.");
        }
        if paths.is_empty() {
            warn!(%evaluation, %derivation, store_path = %report.store_path, "A worker reported the output hash of a store path. That path doesn't belong to this job, or the project can't read the saved copy with this NAR hash. The server didn't save the hash.");
            stored.unmatched.push(report.store_path.clone());
            continue;
        }
        stored.inserted += insert_rows_for_paths(&transaction, &paths, report).await?;
    }
    transaction.commit().await?;
    Ok(stored)
}

async fn insert_rows_for_paths(
    transaction: &DatabaseTransaction,
    paths: &[uuid::Uuid],
    report: &OutputPathHashes,
) -> Result<u64, DbErr> {
    let mut inserted = 0;
    if !report.nar.is_empty() {
        let (algorithms, digests): (Vec<i16>, Vec<String>) = report
            .nar
            .iter()
            .map(|hash| (i16::from(hash.algorithm), hash.hex.clone()))
            .unzip();
        inserted += transaction
            .execute_raw(INSERT_NAR_EXTRA_HASHES_SQL.bind([
                paths.to_vec().into(),
                algorithms.into(),
                digests.into(),
            ]))
            .await?
            .rows_affected();
    }
    if !report.files.is_empty() {
        let mut file_paths = Vec::new();
        let mut algorithms = Vec::new();
        let mut digests = Vec::new();
        for file in &report.files {
            for hash in &file.hashes {
                file_paths.push(file.path.clone());
                algorithms.push(i16::from(hash.algorithm));
                digests.push(hash.hex.clone());
            }
        }
        inserted += transaction
            .execute_raw(INSERT_NAR_FILE_HASH_BY_CACHED_PATH_SQL.bind([
                paths.to_vec().into(),
                file_paths.into(),
                algorithms.into(),
                digests.into(),
            ]))
            .await?
            .rows_affected();
    }
    if !report.complete_file_algorithms.is_empty() {
        let algorithms: Vec<i16> = report
            .complete_file_algorithms
            .iter()
            .copied()
            .map(i16::from)
            .collect();
        inserted += transaction
            .execute_raw(
                INSERT_NAR_FILE_HASH_COMPLETE.bind([paths.to_vec().into(), algorithms.into()]),
            )
            .await?
            .rows_affected();
    }
    Ok(inserted)
}
