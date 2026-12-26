/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use gradient_api_types::HashAlgorithm;
use gradient_types::*;
use gradient_util::store_path::{nix_store_path, strip_store_prefix};
use gradient_wire::types::{ComputeStep, DerivationOutput, OutputPathHashes};
use sea_orm::{
    ConnectionTrait, DatabaseTransaction, DbErr, FromQueryResult, TransactionTrait, Value,
};
use tracing::warn;

use super::compute_pipeline::{ComputePipeline, DerivationToCompute, MissingResultTarget};
use crate::WorkerDb;
use crate::store_path_content_variant_trust::project_trusts_content_variant_exists_sql;

const MISSING_HASH_OUTPUT_QUERY_BUDGET: crate::sql::Budget = crate::sql::Budget::sweep()
    .buffers(3_000_000)
    .because("These queries read all build outputs of an evaluation. They only run to create the jobs of an SBOM evaluation, and at its end.");

crate::sql_fn! {
    CACHED_BUILD_OUTPUT_MISSING_HASHES_QUERY =
        missing_hash_outputs_for_evaluations_sql,
        params = [EvaluationIds(4)],
        tier = Sweep,
        budget = MISSING_HASH_OUTPUT_QUERY_BUDGET.buffers(2_000_000);

    SBOM_EVALUATION_DERIVATION_QUERY =
        || missing_hash_outputs_sql("e.id = $1 AND bj.derivation = $2"),
        params = [EvaluationId, DerivationId];

    SOURCE_OUTPUT_MISSING_HASH_QUERY = || format!(
        "SELECT EXISTS ({}) AS missing",
        missing_hash_outputs_sql("e.id = $1"),
    ),
        params = [EvaluationId],
        tier = Sweep,
        budget = MISSING_HASH_OUTPUT_QUERY_BUDGET;

    OUTPUT_CACHED_PATH_IDS_QUERY = || format!(
        "SELECT cp.id FROM cached_path cp \
         JOIN evaluation e ON e.id = $4 \
         JOIN task t ON t.id = e.task \
         WHERE cp.hash = $1 AND cp.package = $2 AND cp.nar_hash = $3 AND {readable} \
           AND EXISTS (SELECT 1 FROM derivation_output o WHERE o.derivation = $5 AND o.hash = cp.hash)",
        readable = readable_by_evaluation_project("cp"),
    ),
        params = [CachedPathHash, Text("hello"), Text("sha256:0"), EvaluationId, DerivationId];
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

fn readable_by_evaluation_project(cached_path: &str) -> String {
    project_trusts_content_variant_exists_sql(&format!("{cached_path}.id"), "t.project")
}

fn all_hash_codes_sql() -> String {
    let all = HashAlgorithm::ALL
        .map(|a| i16::from(a).to_string())
        .join(", ");
    format!("ARRAY[{all}]::int2[]")
}

fn missing_hash_outputs_sql(condition: &str) -> String {
    let all = all_hash_codes_sql();
    let readable = readable_by_evaluation_project("cp");
    let missing = |table: &str| {
        format!(
            "ARRAY(SELECT unnest({all}) EXCEPT \
               SELECT done.algorithm FROM {table} done WHERE done.cached_path = ANY(readable.ids))"
        )
    };
    format!(
        "SELECT e.id AS evaluation, t.project, bj.derivation, o.name, o.hash, o.package, \
                missing.nar, missing.files \
         FROM evaluation e \
         JOIN task t ON t.id = e.task \
         JOIN build_job bj ON bj.evaluation = e.previous \
         JOIN derivation_output o ON o.derivation = bj.derivation \
         CROSS JOIN LATERAL (SELECT array_agg(cp.id) AS ids FROM cached_path cp \
           WHERE cp.hash = o.hash AND {readable}) readable \
         CROSS JOIN LATERAL (SELECT {nar} AS nar, {files} AS files \
           WHERE readable.ids IS NOT NULL OFFSET 0) missing \
         WHERE {condition} \
           AND (cardinality(missing.nar) > 0 OR cardinality(missing.files) > 0)",
        nar = missing("nar_extra_hash"),
        files = missing("nar_file_hash_complete"),
    )
}

/// The query can check each store path once per project, even when multiple evaluations share that path. The query can join the whole table. `missing_hash_outputs_sql` can check row by row and can handle queries that stop at the first match or read a single derivation.
fn missing_hash_outputs_for_evaluations_sql() -> String {
    let all = all_hash_codes_sql();
    let readable = project_trusts_content_variant_exists_sql("cp.id", "path.project");
    let missing =
        |stored: &str| format!("ARRAY(SELECT unnest({all}) EXCEPT SELECT unnest({stored}))");
    format!(
        "WITH outputs AS MATERIALIZED ( \
           SELECT e.id AS evaluation, t.project, bj.derivation, o.name, o.hash, o.package \
           FROM evaluation e \
           JOIN task t ON t.id = e.task \
           JOIN build_job bj ON bj.evaluation = e.previous \
           JOIN derivation_output o ON o.derivation = bj.derivation \
           WHERE e.id = ANY($1::uuid[]) \
         ), readable_copies AS MATERIALIZED ( \
           SELECT path.project, path.hash, cp.id \
           FROM (SELECT DISTINCT project, hash FROM outputs) path \
           JOIN cached_path cp ON cp.hash = path.hash \
           WHERE {readable} \
         ), stored_hash_algorithms AS ( \
           SELECT copy.project, copy.hash, \
                  array_agg(done.algorithm) FILTER (WHERE NOT done.of_files) AS nar, \
                  array_agg(done.algorithm) FILTER (WHERE done.of_files) AS files \
           FROM readable_copies copy \
           LEFT JOIN ( \
             SELECT cached_path, algorithm, false AS of_files FROM nar_extra_hash \
             UNION ALL \
             SELECT cached_path, algorithm, true FROM nar_file_hash_complete \
           ) done ON done.cached_path = copy.id \
           GROUP BY copy.project, copy.hash \
         ) \
         SELECT outputs.*, missing.nar, missing.files \
         FROM (SELECT project, hash, {nar} AS nar, {files} AS files \
               FROM stored_hash_algorithms stored OFFSET 0) missing \
         JOIN outputs USING (project, hash) \
         WHERE cardinality(missing.nar) > 0 OR cardinality(missing.files) > 0",
        nar = missing("stored.nar"),
        files = missing("stored.files"),
    )
}

#[derive(FromQueryResult)]
struct OutputMissingAlgorithms {
    evaluation: EvaluationId,
    project: ProjectId,
    derivation: DerivationId,
    name: String,
    hash: String,
    package: String,
    nar: Vec<i16>,
    files: Vec<i16>,
}

pub struct BuildOutputHashPipeline;

#[async_trait]
impl ComputePipeline for BuildOutputHashPipeline {
    async fn pending_derivations(
        &self,
        db: &WorkerDb,
        target: MissingResultTarget<'_>,
    ) -> Result<Vec<DerivationToCompute>, DbErr> {
        let query = match target {
            MissingResultTarget::Evaluations(evaluations) => {
                let ids: Vec<uuid::Uuid> = evaluations.iter().map(|e| e.into_inner()).collect();
                CACHED_BUILD_OUTPUT_MISSING_HASHES_QUERY.bind([ids.into()])
            }
            MissingResultTarget::Derivation {
                evaluation,
                derivation,
            } => SBOM_EVALUATION_DERIVATION_QUERY.bind([
                Value::from(evaluation.into_inner()),
                Value::from(derivation.into_inner()),
            ]),
        };
        let mut derivations: BTreeMap<_, Vec<OutputMissingAlgorithms>> = BTreeMap::new();
        for row in db.query_all_raw(query).await? {
            let output = OutputMissingAlgorithms::from_query_result(&row, "")?;
            derivations
                .entry((output.evaluation, output.project, output.derivation))
                .or_default()
                .push(output);
        }
        Ok(derivations
            .into_iter()
            .map(
                |((evaluation, project, derivation), outputs)| DerivationToCompute {
                    evaluation,
                    project,
                    derivation,
                    steps: hash_steps(&outputs),
                    outputs: outputs
                        .into_iter()
                        .map(|output| DerivationOutput {
                            name: output.name,
                            path: nix_store_path(&format!("{}-{}", output.hash, output.package)),
                        })
                        .collect(),
                },
            )
            .collect())
    }

    async fn has_missing_result(
        &self,
        db: &WorkerDb,
        evaluation: EvaluationId,
    ) -> Result<bool, DbErr> {
        db.query_one_raw(SOURCE_OUTPUT_MISSING_HASH_QUERY.bind([evaluation.into_inner().into()]))
            .await?
            .map_or(Ok(false), |row| row.try_get("", "missing"))
    }
}

fn hash_steps(outputs: &[OutputMissingAlgorithms]) -> Vec<ComputeStep> {
    let algorithms = |missing: fn(&OutputMissingAlgorithms) -> &[i16]| -> Vec<HashAlgorithm> {
        outputs
            .iter()
            .flat_map(missing)
            .filter_map(|code| HashAlgorithm::try_from(*code).ok())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    [
        (
            algorithms(|output| &output.nar),
            ComputeStep::HashNarOutputs as fn(_) -> _,
        ),
        (
            algorithms(|output| &output.files),
            ComputeStep::HashOutputFiles,
        ),
    ]
    .into_iter()
    .filter(|(missing, _)| !missing.is_empty())
    .map(|(missing, step)| step(missing))
    .collect()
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
        let paths: Vec<uuid::Uuid> = match strip_store_prefix(&report.store_path).split_once('-') {
            Some((hash, package)) => transaction
                .query_all_raw(OUTPUT_CACHED_PATH_IDS_QUERY.bind([
                    Value::from(hash),
                    Value::from(package),
                    Value::from(report.nar_hash.as_str()),
                    Value::from(evaluation.into_inner()),
                    Value::from(derivation.into_inner()),
                ]))
                .await?
                .iter()
                .map(|row| row.try_get::<uuid::Uuid>("", "id"))
                .collect::<Result<_, _>>()?,
            None => Vec::new(),
        };
        if report.skipped_non_utf8_files > 0 {
            warn!(%evaluation, %derivation, store_path = %report.store_path, skipped = report.skipped_non_utf8_files, "The worker skipped files whose names are not valid UTF-8 while it hashed the output files. The list of file hashes for this output is incomplete.");
        }
        if paths.is_empty() {
            warn!(%evaluation, %derivation, store_path = %report.store_path, "A worker reported output hashes for a store path, but no stored copy of that path that the project can read has this NAR hash. The server did not store these hashes.");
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

#[cfg(test)]
mod tests {
    use super::*;

    fn output_missing(nar: &[HashAlgorithm], files: &[HashAlgorithm]) -> OutputMissingAlgorithms {
        let codes =
            |algorithms: &[HashAlgorithm]| algorithms.iter().copied().map(i16::from).collect();
        OutputMissingAlgorithms {
            evaluation: EvaluationId::now_v7(),
            project: ProjectId::now_v7(),
            derivation: DerivationId::now_v7(),
            name: "out".to_owned(),
            hash: "a".to_owned(),
            package: "a".to_owned(),
            nar: codes(nar),
            files: codes(files),
        }
    }

    #[test]
    fn outputs_with_different_missing_algorithms_share_one_step() {
        let outputs = [
            output_missing(&[HashAlgorithm::Md5], &[]),
            output_missing(&[HashAlgorithm::Md5, HashAlgorithm::Blake3], &[]),
        ];

        assert_eq!(
            hash_steps(&outputs),
            vec![ComputeStep::HashNarOutputs(vec![
                HashAlgorithm::Blake3,
                HashAlgorithm::Md5
            ])]
        );
    }
}
