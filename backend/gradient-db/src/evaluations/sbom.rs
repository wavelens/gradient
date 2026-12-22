/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;

use gradient_api_types::HashAlgorithm;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_types::*;
use gradient_util::store_path::strip_store_prefix;
use gradient_wire::types::OutputPathHashes;

use crate::store_path_content_variant_trust::project_trusts_content_variant_exists_sql;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, FromQueryResult,
    IntoActiveModel, TransactionTrait, Value,
};

const MISSING_HASH_OUTPUT_QUERY_BUDGET: crate::sql::Budget = crate::sql::Budget::sweep()
    .buffers(3_000_000)
    .because("These queries read all build outputs of an evaluation. They only run to create the hash jobs of an SBOM evaluation, and at its end.");

crate::sql_fn! {
    ACTIVE_SBOM_EVALUATION_IDS_SQL = || format!(
        "SELECT id FROM evaluation WHERE kind = {sbom} AND status IN ({active})",
        sbom = i32::from(EvaluationKind::Sbom),
        active = crate::sql::status::eval_in(&EvaluationStatus::ACTIVE),
    ),
        params = [];

    CACHED_BUILD_OUTPUT_MISSING_HASHES_QUERY =
        || missing_hash_outputs_sql("e.id = ANY($1::uuid[])"),
        params = [EvaluationIds(4)],
        tier = Sweep,
        budget = MISSING_HASH_OUTPUT_QUERY_BUDGET;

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

fn missing_hash_outputs_sql(condition: &str) -> String {
    let all = HashAlgorithm::ALL
        .map(|a| i16::from(a).to_string())
        .join(", ");
    let readable = readable_by_evaluation_project("cp");
    let missing = |table: &str| {
        format!(
            "ARRAY(SELECT unnest(ARRAY[{all}]::int2[]) EXCEPT \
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingHashWork {
    pub evaluation: EvaluationId,
    pub project: ProjectId,
    pub derivation: DerivationId,
    pub outputs: Vec<(String, String)>,
    pub nar: Vec<HashAlgorithm>,
    pub files: Vec<HashAlgorithm>,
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

fn merge_algorithms(into: &mut Vec<HashAlgorithm>, codes: &[i16]) {
    into.extend(
        codes
            .iter()
            .filter_map(|code| HashAlgorithm::try_from(*code).ok()),
    );
    into.sort_unstable();
    into.dedup();
}

fn group_by_derivation(rows: Vec<OutputMissingAlgorithms>) -> Vec<PendingHashWork> {
    let mut work: BTreeMap<(EvaluationId, DerivationId), PendingHashWork> = BTreeMap::new();
    for row in rows {
        let entry = work
            .entry((row.evaluation, row.derivation))
            .or_insert_with(|| PendingHashWork {
                evaluation: row.evaluation,
                project: row.project,
                derivation: row.derivation,
                outputs: Vec::new(),
                nar: Vec::new(),
                files: Vec::new(),
            });
        entry.outputs.push((
            row.name,
            gradient_util::store_path::nix_store_path(&format!("{}-{}", row.hash, row.package)),
        ));
        merge_algorithms(&mut entry.nar, &row.nar);
        merge_algorithms(&mut entry.files, &row.files);
    }
    work.into_values().collect()
}

pub async fn active_evaluation_ids<C: ConnectionTrait>(db: &C) -> Result<Vec<EvaluationId>, DbErr> {
    db.query_all_raw(ACTIVE_SBOM_EVALUATION_IDS_SQL.stmt())
        .await?
        .iter()
        .map(|row| row.try_get::<uuid::Uuid>("", "id").map(EvaluationId::new))
        .collect()
}

pub async fn start_sbom_evaluation<C: ConnectionTrait>(
    db: &C,
    source: EvaluationId,
) -> Result<EvaluationId, DbErr> {
    let source = EEvaluation::find_by_id(source)
        .one(db)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound(format!("evaluation {source}")))?;
    let now = gradient_types::now();
    let evaluation = MEvaluation {
        id: EvaluationId::now_v7(),
        task: source.task,
        repository: source.repository,
        commit: source.commit,
        base_repository: source.base_repository,
        base_commit_hash: source.base_commit_hash,
        wildcard: source.wildcard,
        branch: source.branch,
        flake_source: source.flake_source,
        concurrent: true,
        status: EvaluationStatus::Building,
        kind: EvaluationKind::Sbom,
        previous: Some(source.id),
        created_at: now,
        updated_at: now,
        building_started_at: Some(now),
        ..Default::default()
    }
    .into_active_model()
    .insert(db)
    .await?;
    Ok(evaluation.id)
}

pub async fn list_derivations_missing_output_hash_algorithms<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
) -> Result<Vec<PendingHashWork>, DbErr> {
    if evaluations.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<uuid::Uuid> = evaluations.iter().map(|e| e.into_inner()).collect();
    let rows = OutputMissingAlgorithms::find_by_statement(
        CACHED_BUILD_OUTPUT_MISSING_HASHES_QUERY.bind([ids.into()]),
    )
    .all(db)
    .await?;
    Ok(group_by_derivation(rows))
}

pub async fn sbom_evaluation_has_missing_output_hash_algorithms<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    derivation: DerivationId,
) -> Result<bool, DbErr> {
    let missing =
        OutputMissingAlgorithms::find_by_statement(SBOM_EVALUATION_DERIVATION_QUERY.bind([
            Value::from(evaluation.into_inner()),
            Value::from(derivation.into_inner()),
        ]))
        .one(db)
        .await?;
    Ok(missing.is_some())
}

pub async fn sbom_evaluation_has_missing_hashes<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<bool, DbErr> {
    SOURCE_OUTPUT_MISSING_HASH_QUERY
        .scalar(db, [Value::from(evaluation.into_inner())], "missing")
        .await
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
        if paths.is_empty() {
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
