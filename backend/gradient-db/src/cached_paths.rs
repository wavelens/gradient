/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::store_path_content_variant_reader_choice::cached_path_by_store_hash_subquery_sql;
use crate::store_path_content_variant_trust::{
    cache_trusts_content_producer_sql, project_isolation_enabled_sql, reading_subscription,
};
use chrono::NaiveDateTime;
pub use gradient_api_types::NarSummary;
use gradient_api_types::{NarFileHashes, NarHash};
use gradient_entity::{nar_extra_hash, nar_file_hash};
use gradient_types::*;
use sea_orm::sea_query::{Order, Query};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, QueryFilter,
    QueryOrder, Value,
};

pub async fn signature_in_cache<C: ConnectionTrait>(
    db: &C,
    cached_path: CachedPathId,
    cache: CacheId,
) -> Result<Option<MCachedPathSignature>, DbErr> {
    ECachedPathSignature::find()
        .filter(
            Condition::all()
                .add(CCachedPathSignature::CachedPath.eq(cached_path))
                .add(CCachedPathSignature::Cache.eq(cache)),
        )
        .one(db)
        .await
}

crate::sql_fn! {
    BUILD_ATTEMPT_THAT_PRODUCED_DERIVATION_OUTPUT_SERVED_BY_CACHE = || format!(
        "SELECT a.id AS id \
         FROM derivation d \
         JOIN derivation_output o ON o.derivation = d.id \
         CROSS JOIN LATERAL ({served}) served \
         JOIN store_path_content_producer p ON p.cached_path = served.id AND {trusted} \
         JOIN build_attempt a ON a.dispatched_job = p.dispatched_job \
         JOIN derivation_build b ON b.id = a.derivation_build AND b.derivation = d.id \
         WHERE d.hash = $1 AND d.name = $2 \
           AND EXISTS (SELECT 1 FROM build_job cache_reading_build_job \
                       JOIN evaluation ON evaluation.id = cache_reading_build_job.evaluation \
                       JOIN task eval_task ON eval_task.id = evaluation.task \
                       JOIN project cache_reading_project ON cache_reading_project.id = eval_task.project \
                       JOIN cache log_cache ON log_cache.id = $3::uuid \
                       WHERE cache_reading_build_job.derivation_build = b.id \
                         AND (evaluation.finished_at IS NULL OR evaluation.finished_at >= a.created_at) \
                         AND (NOT {isolated} OR cache_reading_project.public OR NOT log_cache.public) \
                         AND EXISTS ({reads} AND trust_read.cache = $3::uuid)) \
         ORDER BY a.created_at DESC, a.id DESC \
         LIMIT 1",
        served = cached_path_by_store_hash_subquery_sql("o.hash", "$3::uuid"),
        trusted = cache_trusts_content_producer_sql("p", "$3::uuid"),
        reads = reading_subscription("eval_task.project"),
        isolated = project_isolation_enabled_sql(),
    ),
        params = [DerivationHash, Text("hello"), CacheId];
}

const FETCHABLE_PATH_SQL: &str = "coalesce(cps.signature, cps.previous_signing_key_signature) IS NOT NULL \
     AND EXISTS (SELECT 1 FROM cache served_cache WHERE served_cache.id = cps.cache AND served_cache.active)";

fn nar_stats_sql(where_sql: &str) -> String {
    format!(
        "SELECT COUNT(*) AS total_nars, \
                COALESCE(SUM(cp.nar_size),0)::bigint AS total_nar_size, \
                COALESCE(SUM(COALESCE(cp.file_size, cp.nar_size)),0)::bigint AS total_file_size, \
                MAX(cp.created_at) AS last_uploaded_at, \
                MIN(cps.last_fetched_at) AS oldest_fetched_at \
         FROM cached_path_signature cps \
         JOIN cached_path cp ON cp.id = cps.cached_path \
         WHERE {where_sql}"
    )
}

crate::sql_fn! {
    NAR_STATS = || nar_stats_sql("cps.cache = $1"),
        params = [CacheId],
        tier = Bulk;

    SIGNED_PATH_STATS = || nar_stats_sql(&format!("cps.cache = $1 AND {FETCHABLE_PATH_SQL}")),
        params = [CacheId],
        tier = Bulk,
        budget = crate::sql::Budget::bulk().seq_scan_allowed()
            .because("The query must read every signature row for that cache to compute the sum. One cache can have most rows of the table. A sequential scan can be the cheapest plan in that case.");
}

const MAX_DEPENDENT_DERIVATIONS_VISITED: usize = 5_000;

fn projects_and_tasks_for_store_path_sql() -> String {
    format!(
        "WITH RECURSIVE {dependents}, \
         visited AS MATERIALIZED ( \
             SELECT a.derivation, row_number() OVER () AS n \
             FROM dependents a LIMIT {limit_plus_one}), \
         holders AS ( \
             SELECT ev.task FROM visited v \
             JOIN build_job bj ON bj.derivation = v.derivation \
             JOIN evaluation ev ON ev.id = bj.evaluation \
             WHERE v.n <= {limit} AND ev.task IS NOT NULL \
             UNION \
             SELECT ep.task FROM visited v \
             JOIN entry_point ep ON ep.derivation = v.derivation \
             WHERE v.n <= {limit}) \
         SELECT h.task, (SELECT count(*) > {limit} FROM visited) AS truncated \
         FROM (SELECT 1) one LEFT JOIN holders h ON true",
        dependents = crate::graph::walks::dependency_closure_cte_body(
            "dependents",
            "SELECT seed.derivation FROM ( \
                 SELECT o.derivation FROM derivation_output o WHERE o.hash = $1 \
                 UNION SELECT d.id FROM derivation d WHERE d.hash = $1 \
                 UNION SELECT s.derivation FROM derivation_input_source s WHERE s.hash = $1 \
             ) seed",
            crate::graph::walks::ClosureDirection::WantedBy,
        ),
        limit = MAX_DEPENDENT_DERIVATIONS_VISITED,
        limit_plus_one = MAX_DEPENDENT_DERIVATIONS_VISITED + 1,
    )
}

crate::sql_fn! {
    PROJECTS_AND_TASKS_FOR_STORE_PATH = projects_and_tasks_for_store_path_sql,
        params = [CachedPathHash],
        tier = Walk,
        flags = [Walk];
}

pub struct CappedProjectTaskPairs {
    pub pairs: Vec<(MProject, MTask)>,
    pub truncated: bool,
}

/// A fixed cap on the number of derivations can end the walk. This cap can leave an incomplete
/// list for a path with many dependents in the graph.
pub async fn projects_and_tasks_for_store_path<C>(
    db: &C,
    hash: &str,
) -> Result<CappedProjectTaskPairs, DbErr>
where
    C: ConnectionTrait
        + sea_orm::TransactionTrait<Transaction = sea_orm::DatabaseTransaction>
        + crate::HasOpenTransaction
        + Sync,
{
    let walk = crate::graph::walks::begin_walk(db, &PROJECTS_AND_TASKS_FOR_STORE_PATH).await?;
    let rows = walk
        .query_all_raw(PROJECTS_AND_TASKS_FOR_STORE_PATH.bind([hash.into()]))
        .await?;
    walk.commit().await?;
    let truncated = match rows.first() {
        Some(row) => row.try_get::<bool>("", "truncated")?,
        None => false,
    };
    let tasks = rows
        .iter()
        .filter_map(|row| {
            row.try_get::<Option<uuid::Uuid>>("", "task")
                .map(|task| task.map(TaskId::new))
                .transpose()
        })
        .collect::<Result<Vec<_>, _>>()?;

    let tasks = crate::lookup::by_ids::<ETask, _>(db, &tasks).await?;
    let project_ids: Vec<ProjectId> = tasks.values().map(|task| task.project).collect();
    let projects = crate::lookup::by_ids::<EProject, _>(db, &project_ids).await?;
    let mut pairs: Vec<(MProject, MTask)> = tasks
        .into_values()
        .filter_map(|task| Some((projects.get(&task.project)?.clone(), task)))
        .collect();
    pairs.sort_by(|(a_project, a_task), (b_project, b_task)| {
        (&a_project.name, &a_task.name).cmp(&(&b_project.name, &b_task.name))
    });
    Ok(CappedProjectTaskPairs { pairs, truncated })
}

pub const MAX_HASHED_FILE_PATHS: usize = 1_000;

pub struct CappedNarFileHashes {
    pub files: Vec<NarFileHashes>,
    pub truncated: bool,
}

pub async fn nar_extra_hashes_for_cached_path<C: ConnectionTrait>(
    db: &C,
    cached_path: CachedPathId,
) -> Result<Vec<NarHash>, DbErr> {
    Ok(nar_extra_hash::Entity::find()
        .filter(nar_extra_hash::Column::CachedPath.eq(cached_path))
        .order_by_asc(nar_extra_hash::Column::Algorithm)
        .all(db)
        .await?
        .into_iter()
        .map(|row| NarHash {
            algorithm: row.algorithm,
            digest: row.digest,
        })
        .collect())
}

pub async fn file_hashes_for_store_path<C: ConnectionTrait>(
    db: &C,
    cached_path: CachedPathId,
) -> Result<CappedNarFileHashes, DbErr> {
    let first_file_paths = Query::select()
        .distinct()
        .column(nar_file_hash::Column::FilePath)
        .from(nar_file_hash::Entity)
        .and_where(nar_file_hash::Column::CachedPath.eq(cached_path))
        .order_by(nar_file_hash::Column::FilePath, Order::Asc)
        .limit(MAX_HASHED_FILE_PATHS as u64 + 1)
        .to_owned();
    let rows = nar_file_hash::Entity::find()
        .filter(nar_file_hash::Column::CachedPath.eq(cached_path))
        .filter(nar_file_hash::Column::FilePath.in_subquery(first_file_paths))
        .order_by_asc(nar_file_hash::Column::FilePath)
        .order_by_asc(nar_file_hash::Column::Algorithm)
        .all(db)
        .await?;

    let mut files: Vec<NarFileHashes> = Vec::new();
    for row in rows {
        let hash = NarHash {
            algorithm: row.algorithm,
            digest: row.digest,
        };
        match files.last_mut() {
            Some(file) if file.file_path == row.file_path => file.hashes.push(hash),
            _ => files.push(NarFileHashes {
                file_path: row.file_path,
                hashes: vec![hash],
            }),
        }
    }
    let truncated = files.len() > MAX_HASHED_FILE_PATHS;
    files.truncate(MAX_HASHED_FILE_PATHS);
    Ok(CappedNarFileHashes { files, truncated })
}

pub async fn build_attempt_that_produced_derivation_output_served_by_cache<C: ConnectionTrait>(
    db: &C,
    cache: CacheId,
    drv_hash: &str,
    drv_name: &str,
) -> Result<Option<BuildAttemptId>, DbErr> {
    let row = db
        .query_one_raw(
            BUILD_ATTEMPT_THAT_PRODUCED_DERIVATION_OUTPUT_SERVED_BY_CACHE.bind([
                drv_hash.into(),
                drv_name.into(),
                cache.into_inner().into(),
            ]),
        )
        .await?;
    Ok(row
        .and_then(|r| r.try_get::<uuid::Uuid>("", "id").ok())
        .map(BuildAttemptId::new))
}

#[derive(Debug, FromQueryResult)]
pub struct CacheTotals {
    pub total_nars: i64,
    pub total_nar_size: Option<i64>,
    pub total_file_size: Option<i64>,
    pub last_uploaded_at: Option<NaiveDateTime>,
    pub oldest_fetched_at: Option<NaiveDateTime>,
}

pub async fn totals_of_cache<C: ConnectionTrait>(
    db: &C,
    cache: CacheId,
    include_unsigned_paths: bool,
) -> Result<Option<CacheTotals>, DbErr> {
    let stats = if include_unsigned_paths {
        &NAR_STATS
    } else {
        &SIGNED_PATH_STATS
    };
    CacheTotals::find_by_statement(stats.bind([Value::Uuid(Some(cache.into_inner()))]))
        .one(db)
        .await
}

fn nars_count_sql(where_sql: &str) -> String {
    format!(
        "SELECT COUNT(*) AS total \
         FROM cached_path_signature cps \
         JOIN cached_path cp ON cp.id = cps.cached_path \
         WHERE {where_sql}"
    )
}

fn nars_select_sql(
    where_sql: &str,
    sort_col: &str,
    order_dir: &str,
    limit_idx: usize,
    offset_idx: usize,
) -> String {
    format!(
        "SELECT cp.hash, cp.hash || '-' || cp.package AS store_path, cp.package, \
                cp.nar_size, COALESCE(cp.file_size, cp.nar_size) AS file_size, cp.created_at, cps.last_fetched_at, \
                cps.pinned_at, u.username AS pinned_by_username, \
                coalesce(cps.signature, cps.previous_signing_key_signature) IS NOT NULL AS signed \
         FROM cached_path_signature cps \
         JOIN cached_path cp ON cp.id = cps.cached_path \
         LEFT JOIN \"user\" u ON u.id = cps.pinned_by_user_id \
         WHERE {where_sql} \
         ORDER BY {sort_col} {order_dir} NULLS LAST, cp.id ASC \
         LIMIT ${limit_idx} OFFSET ${offset_idx}"
    )
}

// The package filter is a substring match that no index can answer. The cache scan is the plan, not
// a missing index.
crate::sql_fn! {
    NARS_LIST_COUNT = || nars_count_sql(&format!("cps.cache = $1 AND cp.hash LIKE $2 AND cp.package LIKE $3 AND {FETCHABLE_PATH_SQL}")),
        params = [CacheId, Text("abc%"), Text("%hello%")],
        tier = Bulk,
        budget = crate::sql::Budget::bulk().seq_scan_allowed();

    NARS_LIST_SELECT = || nars_select_sql(
        &format!("cps.cache = $1 AND cp.hash LIKE $2 AND cp.package LIKE $3 AND {FETCHABLE_PATH_SQL}"),
        "cp.created_at",
        "DESC",
        4,
        5,
    ),
        params = [CacheId, Text("abc%"), Text("%hello%"), Int(50), Int(0)],
        tier = Bulk,
        budget = crate::sql::Budget::bulk().seq_scan_allowed();
}

#[derive(Debug, Clone, Copy)]
pub struct NarFilter<'a> {
    pub cache: CacheId,
    pub hash_prefix: Option<&'a str>,
    pub package: Option<&'a str>,
    pub pinned: Option<bool>,
    pub include_unsigned_paths: bool,
}

impl NarFilter<'_> {
    fn conditions(&self) -> (String, Vec<Value>) {
        let mut where_clauses = vec!["cps.cache = $1".to_string()];
        let mut values: Vec<Value> = vec![Value::Uuid(Some(self.cache.into_inner()))];

        if let Some(prefix) = self.hash_prefix {
            let n = values.len() + 1;
            where_clauses.push(format!("cp.hash LIKE ${n}"));
            values.push(Value::String(Some(format!("{prefix}%"))));
        }
        if let Some(needle) = self.package {
            let n = values.len() + 1;
            where_clauses.push(format!("cp.package LIKE ${n}"));
            values.push(Value::String(Some(format!("%{needle}%"))));
        }
        match self.pinned {
            Some(true) => where_clauses.push("cps.pinned_at IS NOT NULL".to_string()),
            Some(false) => where_clauses.push("cps.pinned_at IS NULL".to_string()),
            None => {}
        }
        if !self.include_unsigned_paths {
            where_clauses.push(FETCHABLE_PATH_SQL.to_string());
        }

        (where_clauses.join(" AND "), values)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum NarOrder {
    CreatedAt,
    PackageName,
    NarSize,
    FileSize,
    LastFetchedAt,
    PinnedAt,
}

impl NarOrder {
    fn column(self) -> &'static str {
        match self {
            Self::CreatedAt => "cp.created_at",
            Self::PackageName => "cp.package",
            Self::NarSize => "cp.nar_size",
            Self::FileSize => "COALESCE(cp.file_size, cp.nar_size)",
            Self::LastFetchedAt => "cps.last_fetched_at",
            Self::PinnedAt => "cps.pinned_at",
        }
    }
}

crate::sql! {
    PIN_CACHE_CLAIMS = "UPDATE cached_path_signature s \
         SET pinned_at = $1, pinned_by_user_id = $2 \
         FROM cached_path cp \
         WHERE cp.id = s.cached_path AND s.cache = $3 \
           AND cp.hash = ANY($4::text[]) AND s.pinned_at IS NULL",
        params = [Now, UserId, CacheId, CachedPathHashes(64)],
        budget = crate::sql::Budget::hot().buffers(3_000)
            .because("pins update ≤64 signature rows, set pinned_by_user_id, so not heap-only, \
                      seven indexes take writes per row and unique \
                      idx-cached_path_signature-cache-store_path_hash writes land past Hot's \
                      2000-buffer default");

    UNPIN_CACHE_CLAIMS = "UPDATE cached_path_signature s \
         SET pinned_at = NULL, pinned_by_user_id = NULL \
         FROM cached_path cp \
         WHERE cp.id = s.cached_path AND s.cache = $1 \
           AND cp.hash = ANY($2::text[]) AND s.pinned_at IS NOT NULL",
        params = [CacheId, CachedPathHashes(64)];

    SELECT_CLAIMED_CACHED_PATHS_FOR_CACHE_AND_STORE_PATH_HASHES_ANY_SIGNATURE = "SELECT cp.hash, cp.\"references\" \
         FROM cached_path cp JOIN cached_path_signature s ON s.cached_path = cp.id \
         WHERE s.cache = $1 AND cp.hash = ANY($2::text[])",
        params = [CacheId, CachedPathHashes(64)];

    SELECT_CLAIMED_CACHED_PATH_ROW_FOR_CACHE_AND_STORE_PATH_HASH_ANY_SIGNATURE = "SELECT cp.* \
         FROM cached_path cp JOIN cached_path_signature s ON s.cached_path = cp.id \
         WHERE s.cache = $1 AND cp.hash = $2 LIMIT 1",
        params = [CacheId, CachedPathHash];
}

pub async fn find_cached_path_for_cache_and_store_path_hash_ignoring_signature_and_active<
    C: ConnectionTrait,
>(
    db: &C,
    cache: CacheId,
    hash: &str,
) -> Result<Option<MCachedPath>, DbErr> {
    ECachedPath::find()
        .from_raw_sql(
            SELECT_CLAIMED_CACHED_PATH_ROW_FOR_CACHE_AND_STORE_PATH_HASH_ANY_SIGNATURE
                .bind([Value::Uuid(Some(cache.into_inner())), hash.into()]),
        )
        .one(db)
        .await
}

pub async fn collect_store_path_hashes_held_by_cache_for_closure<C: ConnectionTrait>(
    db: &C,
    cache: CacheId,
    hash: &str,
) -> Result<Vec<String>, DbErr> {
    let mut reached = std::collections::HashSet::from([hash.to_owned()]);
    let mut held = std::collections::BTreeSet::new();
    let mut frontier = vec![hash.to_owned()];
    while !frontier.is_empty() {
        let mut next = Vec::new();
        for chunk in frontier.chunks(crate::IN_CHUNK_SIZE) {
            let rows = db
                .query_all_raw(
                    SELECT_CLAIMED_CACHED_PATHS_FOR_CACHE_AND_STORE_PATH_HASHES_ANY_SIGNATURE
                        .bind([Value::Uuid(Some(cache.into_inner())), chunk.to_vec().into()]),
                )
                .await?;
            for row in rows {
                let references: Option<String> = row.try_get("", "references")?;
                next.extend(
                    references
                        .as_deref()
                        .unwrap_or_default()
                        .split_whitespace()
                        .filter_map(crate::graph::runtime_closure::parse_reference_hash)
                        .filter(|reference| reached.insert(reference.clone())),
                );
                held.insert(row.try_get::<String>("", "hash")?);
            }
        }
        frontier = next;
    }
    Ok(held.into_iter().collect())
}

pub async fn set_claim_pin_timestamp_and_user_for_cached_path_hashes<C: ConnectionTrait>(
    db: &C,
    cache: CacheId,
    user: UserId,
    hashes: &[String],
) -> Result<u64, DbErr> {
    let pinned_at = gradient_types::now();
    let mut changed = 0;
    for chunk in hashes.chunks(crate::IN_CHUNK_SIZE) {
        changed += db
            .execute_raw(PIN_CACHE_CLAIMS.bind([
                Value::ChronoDateTime(Some(pinned_at)),
                Value::Uuid(Some(user.into_inner())),
                Value::Uuid(Some(cache.into_inner())),
                chunk.to_vec().into(),
            ]))
            .await?
            .rows_affected();
    }
    Ok(changed)
}

pub async fn clear_cache_claim_pin_for_cached_path_hashes<C: ConnectionTrait>(
    db: &C,
    cache: CacheId,
    hashes: &[String],
) -> Result<u64, DbErr> {
    let mut changed = 0;
    for chunk in hashes.chunks(crate::IN_CHUNK_SIZE) {
        changed += db
            .execute_raw(
                UNPIN_CACHE_CLAIMS
                    .bind([Value::Uuid(Some(cache.into_inner())), chunk.to_vec().into()]),
            )
            .await?
            .rows_affected();
    }
    Ok(changed)
}

pub async fn count_in_cache<C: ConnectionTrait>(
    db: &C,
    filter: NarFilter<'_>,
) -> Result<u64, DbErr> {
    #[derive(FromQueryResult)]
    struct CountRow {
        total: i64,
    }

    let (where_sql, values) = filter.conditions();
    Ok(
        CountRow::find_by_statement(NARS_LIST_COUNT.bind_built(nars_count_sql(&where_sql), values))
            .one(db)
            .await?
            .map(|r| r.total.max(0) as u64)
            .unwrap_or(0),
    )
}

pub async fn page_in_cache<C: ConnectionTrait>(
    db: &C,
    filter: NarFilter<'_>,
    order: NarOrder,
    ascending: bool,
    limit: u64,
    offset: u64,
) -> Result<Vec<NarSummary>, DbErr> {
    let (where_sql, mut values) = filter.conditions();
    let order_dir = if ascending { "ASC" } else { "DESC" };
    let limit_idx = values.len() + 1;
    let offset_idx = values.len() + 2;
    let select_sql = nars_select_sql(&where_sql, order.column(), order_dir, limit_idx, offset_idx);
    values.push(Value::BigInt(Some(limit as i64)));
    values.push(Value::BigInt(Some(offset as i64)));

    NarSummary::find_by_statement(NARS_LIST_SELECT.bind_built(select_sql, values))
        .all(db)
        .await
}

impl From<CacheTotals> for gradient_api_types::NarStats {
    fn from(totals: CacheTotals) -> Self {
        Self {
            total_nars: totals.total_nars,
            total_nar_size: totals.total_nar_size.unwrap_or(0),
            total_file_size: totals.total_file_size.unwrap_or(0),
            last_uploaded_at: totals.last_uploaded_at,
            oldest_fetched_at: totals.oldest_fetched_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;

    #[tokio::test]
    async fn unsigned_paths_are_listed_and_counted_only_for_callers_that_may_see_them() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        crate::rows::insert::<EUser, _>(&conn, rows::user())
            .await
            .expect("the owner is written");
        let cache = crate::rows::insert::<ECache, _>(&conn, rows::cache())
            .await
            .expect("the cache is written")
            .id;
        db.execute(&format!(
            "INSERT INTO cached_path (id, hash, nar_object_storage_key, package, file_hash, nar_hash, nar_size, created_at) \
             SELECT uuidv7(), h, h, h, 'sha256:file', 'sha256:nar', 1, now() \
             FROM unnest(ARRAY['signed', 'rotating', 'unsigned']) h; \
             INSERT INTO cached_path_signature (id, cached_path, cache, signature, previous_signing_key_signature, signing_allowed_at, fetch_count, created_at) \
             SELECT uuidv7(), id, '{cache}', \
                    CASE hash WHEN 'signed' THEN decode('00', 'hex') END, \
                    CASE hash WHEN 'rotating' THEN decode('00', 'hex') END, now(), 0, now() \
             FROM cached_path",
        ))
        .await;
        let listed = async |include_unsigned_paths| {
            let filter = || NarFilter {
                cache,
                hash_prefix: None,
                package: None,
                pinned: None,
                include_unsigned_paths,
            };
            let mut paths: Vec<(String, bool)> =
                page_in_cache(&conn, filter(), NarOrder::CreatedAt, true, 10, 0)
                    .await
                    .expect("list")
                    .into_iter()
                    .map(|path| (path.hash, path.signed))
                    .collect();
            paths.sort_unstable();
            let count = count_in_cache(&conn, filter()).await.expect("count");
            let totals = totals_of_cache(&conn, cache, include_unsigned_paths)
                .await
                .expect("totals")
                .expect("row");
            assert_eq!(count, paths.len() as u64);
            assert_eq!(totals.total_nars, paths.len() as i64);
            paths
        };

        let signed = [("rotating".to_owned(), true), ("signed".to_owned(), true)];
        assert_eq!(listed(false).await, signed);
        assert_eq!(
            listed(true).await,
            [&signed[..], &[("unsigned".to_owned(), false)]].concat()
        );
        db.execute("UPDATE cache SET active = false").await;
        assert_eq!(listed(false).await, []);
        db.finish().await;
    }

    struct TwoAttemptsOfOneBuild {
        readers: gradient_fixtures::store_path_content_variants::Readers,
        drv_hash: String,
        drv_name: String,
        older_attempt: BuildAttemptId,
    }

    async fn build_a_with_older_attempt_producing_the_cache_one_variant_and_newer_unsigned_rebuild()
    -> TwoAttemptsOfOneBuild {
        use gradient_fixtures::store_path_content_variants::{
            BUILD_A, FIRST_KEY, SHARED, two_variants_of_one_hash_and_one_untrusted_hash,
        };

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let build = readers.db.shared_build(BUILD_A).await;
        let (older_job, newer_job) = (DispatchedJobId::now_v7(), DispatchedJobId::now_v7());
        let (older_attempt, newer_attempt) = (BuildAttemptId::now_v7(), BuildAttemptId::now_v7());
        readers
            .db
            .execute(&format!(
                "INSERT INTO derivation_output (id, derivation, name, hash, package, path_known_after_build, created_at) \
                 VALUES (uuidv7(), '{derivation}', 'out', '{SHARED}', 'shared', false, now()); \
                 INSERT INTO dispatched_job (id, kind, evaluation_id, project, worker_id, score, queued_at, \
                                             dispatched_at, score_breakdown, worker_context, job_context, created_at) \
                 SELECT ids.id, 1, job.evaluation, '{project}', 'worker', 0, ids.at, ids.at, '{{}}', '{{}}', '{{}}', ids.at \
                 FROM (VALUES ('{older_job}'::uuid, now() - interval '1 hour'), ('{newer_job}'::uuid, now())) ids(id, at) \
                 CROSS JOIN (SELECT evaluation FROM build_job WHERE derivation_build = '{build}' LIMIT 1) job; \
                 INSERT INTO build_attempt (id, derivation_build, dispatched_job, substitute, outcome, build_context, created_at) \
                 VALUES ('{older_attempt}', '{build}', '{older_job}', false, 1, '{{}}', now() - interval '1 hour'), \
                        ('{newer_attempt}', '{build}', '{newer_job}', false, 1, '{{}}', now()); \
                 UPDATE store_path_content_producer SET dispatched_job = '{older_job}' \
                 WHERE cached_path = (SELECT id FROM cached_path WHERE nar_object_storage_key = '{FIRST_KEY}'); \
                 INSERT INTO cached_path (id, hash, nar_object_storage_key, package, nar_hash, nar_size, file_hash, created_at) \
                 VALUES (uuidv7(), '{SHARED}', 'rebuilt-by-newer-attempt', 'shared', 'sha256:rebuilt', 1, 'sha256:file', now()); \
                 INSERT INTO store_path_content_producer (id, cached_path, kind, team_worker, dispatched_job, created_at) \
                 SELECT uuidv7(), rebuilt.id, built.kind, built.team_worker, '{newer_job}', now() \
                 FROM cached_path rebuilt, store_path_content_producer built \
                 WHERE rebuilt.nar_object_storage_key = 'rebuilt-by-newer-attempt' \
                   AND built.dispatched_job = '{older_job}';",
                derivation = build.derivation,
                project = readers.project_a,
                build = build.id,
            ))
            .await;
        let named = readers
            .db
            .texts(&format!(
                "SELECT hash || ' ' || name FROM derivation WHERE id = '{}'",
                build.derivation
            ))
            .await;
        let (drv_hash, drv_name) = named[0].split_once(' ').expect("Hash and Name");
        TwoAttemptsOfOneBuild {
            drv_hash: drv_hash.to_owned(),
            drv_name: drv_name.to_owned(),
            readers,
            older_attempt,
        }
    }

    #[tokio::test]
    async fn build_log_attempt_of_a_cache_is_the_attempt_that_produced_the_variant_it_serves_not_the_latest()
     {
        let build =
            build_a_with_older_attempt_producing_the_cache_one_variant_and_newer_unsigned_rebuild()
                .await;

        let found = build_attempt_that_produced_derivation_output_served_by_cache(
            &build.readers.db.connection(),
            build.readers.cache_one,
            &build.drv_hash,
            &build.drv_name,
        )
        .await
        .expect("The lookup ran");

        assert_eq!(
            found,
            Some(build.older_attempt),
            "Cache C1 serves the variant of the older attempt, so its log is the log of that attempt."
        );
        build.readers.db.finish().await;
    }

    #[tokio::test]
    async fn public_cache_hides_private_build_log() {
        let build =
            build_a_with_older_attempt_producing_the_cache_one_variant_and_newer_unsigned_rebuild()
                .await;
        let db = &build.readers.db;
        let conn = db.connection();
        let mut found = Vec::new();
        for (cache_public, project_public, isolated) in [
            (true, false, "true"),
            (true, false, "false"),
            (true, true, "true"),
            (false, false, "true"),
        ] {
            db.execute(&format!(
                "UPDATE cache SET public = {cache_public}; UPDATE project SET public = {project_public}"
            ))
            .await;
            let txn = sea_orm::TransactionTrait::begin(&conn)
                .await
                .expect("a transaction");
            txn.execute_unprepared(&format!(
                "SELECT set_config('{}', '{isolated}', true)",
                crate::store_path_content_variant_trust::ISOLATE_PROJECTS_SETTING_NAME
            ))
            .await
            .expect("the isolation setting");
            found.push(
                build_attempt_that_produced_derivation_output_served_by_cache(
                    &txn,
                    build.readers.cache_one,
                    &build.drv_hash,
                    &build.drv_name,
                )
                .await
                .expect("The lookup ran")
                .is_some(),
            );
        }

        assert_eq!(found, [false, true, true, true]);
        build.readers.db.finish().await;
    }

    #[tokio::test]
    async fn build_log_attempt_of_a_cache_serving_an_uploaded_variant_is_none() {
        let build =
            build_a_with_older_attempt_producing_the_cache_one_variant_and_newer_unsigned_rebuild()
                .await;

        let found = build_attempt_that_produced_derivation_output_served_by_cache(
            &build.readers.db.connection(),
            build.readers.cache_two,
            &build.drv_hash,
            &build.drv_name,
        )
        .await
        .expect("The lookup ran");

        assert_eq!(
            found, None,
            "Cache C2 serves a variant a user uploaded, which no build attempt produced."
        );
        build.readers.db.finish().await;
    }

    #[tokio::test]
    async fn cache_build_log_query_returns_nothing_for_attempt_of_project_that_does_not_read_cache_then_returns_attempt_of_project_that_reads_cache()
     {
        use gradient_entity::project_cache::CacheSubscriptionMode;
        use gradient_fixtures::store_path_content_variants::BUILD_A;

        let build =
            build_a_with_older_attempt_producing_the_cache_one_variant_and_newer_unsigned_rebuild()
                .await;
        let readers = &build.readers;
        let conn = readers.db.connection();
        EProjectCache::update_many()
            .col_expr(
                CProjectCache::Mode,
                sea_orm::sea_query::Expr::value(CacheSubscriptionMode::WriteOnly),
            )
            .filter(CProjectCache::Project.eq(readers.project_a))
            .filter(CProjectCache::Cache.eq(readers.cache_one))
            .exec(&conn)
            .await
            .expect("project A only writes into cache C1");
        let lookup = || {
            build_attempt_that_produced_derivation_output_served_by_cache(
                &conn,
                readers.cache_one,
                &build.drv_hash,
                &build.drv_name,
            )
        };

        assert_eq!(
            lookup().await.expect("The lookup ran"),
            None,
            "Project A can write to cache C1 but can't read from it. A is the only project with a build job for that derivation, so no build logs come from C1."
        );

        let evaluation_b = readers
            .db
            .texts(&format!(
                "SELECT evaluation::text FROM build_job WHERE derivation_build = '{}'",
                readers.build_b
            ))
            .await;
        crate::rows::insert::<EProjectCache, _>(
            &conn,
            gradient_entity::project_cache::Model {
                id: ProjectCacheId::now_v7(),
                project: readers.project_b,
                cache: readers.cache_one,
                mode: CacheSubscriptionMode::ReadOnly,
                sign_outputs: false,
                ..Default::default()
            },
        )
        .await
        .expect("project B reads cache C1");
        crate::rows::insert::<EBuildJob, _>(
            &conn,
            gradient_entity::build_job::Model {
                id: BuildJobId::now_v7(),
                evaluation: EvaluationId::new(evaluation_b[0].parse().expect("an evaluation id")),
                derivation: readers.db.shared_build(BUILD_A).await.derivation,
                derivation_build: readers.build_a,
                score_breakdown: serde_json::json!({}),
                created_at: gradient_fixtures::test_date(),
                ..Default::default()
            },
        )
        .await
        .expect("project B has a build job of the derivation");

        assert_eq!(
            lookup().await.expect("The lookup ran"),
            Some(build.older_attempt),
            "Project B can read cache C1. Project B can have a build job for the same derivation, so C1 can provide the log of the attempt that produced that variant."
        );
        build.readers.db.finish().await;
    }

    async fn set_up_project_a_as_cache_writer_and_project_b_as_reader_with_build_job_for_project_a_creation_time_and_project_b_evaluation_finish_time(
        build: &TwoAttemptsOfOneBuild,
        build_job_created_at: &str,
        evaluation_finished_at: &str,
    ) {
        use gradient_entity::project_cache::CacheSubscriptionMode;
        use gradient_fixtures::store_path_content_variants::BUILD_A;

        let readers = &build.readers;
        let conn = readers.db.connection();
        EProjectCache::update_many()
            .col_expr(
                CProjectCache::Mode,
                sea_orm::sea_query::Expr::value(CacheSubscriptionMode::WriteOnly),
            )
            .filter(CProjectCache::Project.eq(readers.project_a))
            .filter(CProjectCache::Cache.eq(readers.cache_one))
            .exec(&conn)
            .await
            .expect("project A only writes into cache C1");
        let evaluation_b = readers
            .db
            .texts(&format!(
                "SELECT evaluation::text FROM build_job WHERE derivation_build = '{}'",
                readers.build_b
            ))
            .await;
        crate::rows::insert::<EProjectCache, _>(
            &conn,
            gradient_entity::project_cache::Model {
                id: ProjectCacheId::now_v7(),
                project: readers.project_b,
                cache: readers.cache_one,
                mode: CacheSubscriptionMode::ReadOnly,
                sign_outputs: false,
                ..Default::default()
            },
        )
        .await
        .expect("project B reads cache C1");
        let job = crate::rows::insert::<EBuildJob, _>(
            &conn,
            gradient_entity::build_job::Model {
                id: BuildJobId::now_v7(),
                evaluation: EvaluationId::new(evaluation_b[0].parse().expect("an evaluation id")),
                derivation: readers.db.shared_build(BUILD_A).await.derivation,
                derivation_build: readers.build_a,
                score_breakdown: serde_json::json!({}),
                created_at: gradient_fixtures::test_date(),
                ..Default::default()
            },
        )
        .await
        .expect("project B has a build job of the derivation");
        readers
            .db
            .execute(&format!(
                "UPDATE build_job SET created_at = {build_job_created_at} WHERE id = '{job}'; \
                 UPDATE evaluation SET finished_at = {evaluation_finished_at} WHERE id = '{evaluation}'",
                job = job.id,
                evaluation = evaluation_b[0],
            ))
            .await;
    }

    async fn build_attempt_id_served_by_cache_c1(
        build: &TwoAttemptsOfOneBuild,
    ) -> Option<BuildAttemptId> {
        build_attempt_that_produced_derivation_output_served_by_cache(
            &build.readers.db.connection(),
            build.readers.cache_one,
            &build.drv_hash,
            &build.drv_name,
        )
        .await
        .expect("The lookup ran")
    }

    #[tokio::test]
    async fn cache_build_log_query_returns_nothing_when_project_build_job_was_in_evaluation_finished_before_build_attempt_created_and_attempt_was_dispatched_only_for_project_that_does_not_read_cache()
     {
        let build =
            build_a_with_older_attempt_producing_the_cache_one_variant_and_newer_unsigned_rebuild()
                .await;
        set_up_project_a_as_cache_writer_and_project_b_as_reader_with_build_job_for_project_a_creation_time_and_project_b_evaluation_finish_time(
            &build,
            "now() - interval '3 hours'",
            "now() - interval '2 hours'",
        )
        .await;

        assert_eq!(
            build_attempt_id_served_by_cache_c1(&build).await,
            None,
            "Project B can read cache C1, but B's evaluation finished before the attempt that produced the served variant started. That attempt ran only for Project A, which cannot read C1. C1 cannot display a log."
        );
        build.readers.db.finish().await;
    }

    #[tokio::test]
    async fn cache_build_log_query_returns_log_from_cache_when_reading_project_build_job_is_created_after_build_attempt_finished()
     {
        let build =
            build_a_with_older_attempt_producing_the_cache_one_variant_and_newer_unsigned_rebuild()
                .await;
        build
            .readers
            .db
            .execute(&format!(
                "UPDATE build_attempt SET build_finished_at = now() - interval '50 minutes' WHERE id = '{}'",
                build.older_attempt
            ))
            .await;
        set_up_project_a_as_cache_writer_and_project_b_as_reader_with_build_job_for_project_a_creation_time_and_project_b_evaluation_finish_time(
            &build,
            "now() - interval '10 minutes'",
            "now()",
        )
        .await;

        assert_eq!(
            build_attempt_id_served_by_cache_c1(&build).await,
            Some(build.older_attempt),
        );
        build.readers.db.finish().await;
    }

    #[tokio::test]
    async fn cache_build_log_query_returns_log_when_build_job_was_created_during_build_attempt() {
        let build =
            build_a_with_older_attempt_producing_the_cache_one_variant_and_newer_unsigned_rebuild()
                .await;
        build
            .readers
            .db
            .execute(&format!(
                "UPDATE build_attempt SET build_finished_at = now() - interval '30 minutes' WHERE id = '{}'",
                build.older_attempt
            ))
            .await;
        set_up_project_a_as_cache_writer_and_project_b_as_reader_with_build_job_for_project_a_creation_time_and_project_b_evaluation_finish_time(
            &build,
            "now() - interval '45 minutes'",
            "now() - interval '20 minutes'",
        )
        .await;

        assert_eq!(
            build_attempt_id_served_by_cache_c1(&build).await,
            Some(build.older_attempt),
        );
        build.readers.db.finish().await;
    }

    #[tokio::test]
    async fn cache_build_log_query_returns_nothing_when_cache_is_inactive() {
        let build =
            build_a_with_older_attempt_producing_the_cache_one_variant_and_newer_unsigned_rebuild()
                .await;
        build
            .readers
            .db
            .execute(&format!(
                "UPDATE cache SET active = false WHERE id = '{}'",
                build.readers.cache_one
            ))
            .await;

        let found = build_attempt_that_produced_derivation_output_served_by_cache(
            &build.readers.db.connection(),
            build.readers.cache_one,
            &build.drv_hash,
            &build.drv_name,
        )
        .await
        .expect("The lookup ran");

        assert_eq!(
            found, None,
            "No build logs appear because cache C1 is inactive."
        );
        build.readers.db.finish().await;
    }

    fn registration_of_the_worker_cache_one_does_not_trust() -> String {
        format!(
            "(SELECT worker_registration FROM store_path_content_producer \
              WHERE cached_path = (SELECT id FROM cached_path WHERE hash = '{}'))",
            gradient_fixtures::store_path_content_variants::UNTRUSTED,
        )
    }

    #[tokio::test]
    async fn build_log_attempt_of_a_cache_skips_a_newer_attempt_of_a_producer_the_cache_does_not_trust()
     {
        use gradient_fixtures::store_path_content_variants::FIRST_KEY;

        let build =
            build_a_with_older_attempt_producing_the_cache_one_variant_and_newer_unsigned_rebuild()
                .await;
        build
            .readers
            .db
            .execute(&format!(
                "INSERT INTO store_path_content_producer (id, cached_path, kind, worker_registration, dispatched_job, created_at) \
                 SELECT uuidv7(), served.id, 0, {untrusted}, newer.dispatched_job, now() \
                 FROM cached_path served, build_attempt newer \
                 WHERE served.nar_object_storage_key = '{FIRST_KEY}' AND newer.id <> '{older}'",
                untrusted = registration_of_the_worker_cache_one_does_not_trust(),
                older = build.older_attempt,
            ))
            .await;

        let found = build_attempt_that_produced_derivation_output_served_by_cache(
            &build.readers.db.connection(),
            build.readers.cache_one,
            &build.drv_hash,
            &build.drv_name,
        )
        .await
        .expect("The lookup ran");

        assert_eq!(
            found,
            Some(build.older_attempt),
            "A worker that cache C1 does not trust rebuilt the served variant bit for bit, so its newer attempt is not the log of C1."
        );
        build.readers.db.finish().await;
    }

    #[tokio::test]
    async fn build_log_attempt_of_a_cache_is_none_when_the_variant_it_serves_through_an_upload_was_built_only_by_an_untrusted_worker()
     {
        use gradient_fixtures::store_path_content_variants::FIRST_KEY;

        let build =
            build_a_with_older_attempt_producing_the_cache_one_variant_and_newer_unsigned_rebuild()
                .await;
        build
            .readers
            .db
            .execute(&format!(
                "UPDATE store_path_content_producer SET team_worker = NULL, worker_registration = {untrusted} \
                 WHERE cached_path = (SELECT id FROM cached_path WHERE nar_object_storage_key = '{FIRST_KEY}'); \
                 INSERT INTO store_path_content_producer (id, cached_path, kind, cache, upload_channel, created_at) \
                 SELECT uuidv7(), id, 1, '{cache}', 0, now() FROM cached_path WHERE nar_object_storage_key = '{FIRST_KEY}';",
                untrusted = registration_of_the_worker_cache_one_does_not_trust(),
                cache = build.readers.cache_one,
            ))
            .await;

        let found = build_attempt_that_produced_derivation_output_served_by_cache(
            &build.readers.db.connection(),
            build.readers.cache_one,
            &build.drv_hash,
            &build.drv_name,
        )
        .await
        .expect("The lookup ran");

        assert_eq!(
            found, None,
            "Cache C1 serves the variant because it was uploaded into C1; the only attempt that built it ran on a worker C1 does not trust."
        );
        build.readers.db.finish().await;
    }

    #[tokio::test]
    async fn binary_cache_not_trusting_only_output_variant_makes_build_attempt_lookup_return_none()
    {
        use gradient_fixtures::store_path_content_variants::{
            BUILD_A, UNTRUSTED, two_variants_of_one_hash_and_one_untrusted_hash,
        };

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let derivation = readers.db.shared_build(BUILD_A).await.derivation;
        readers
            .db
            .execute(&format!(
                "INSERT INTO derivation_output (id, derivation, name, hash, package, path_known_after_build, created_at) \
                 VALUES (uuidv7(), '{derivation}', 'untrusted', '{UNTRUSTED}', 'untrusted', false, now())"
            ))
            .await;
        let derivation_hash_and_name_rows = readers
            .db
            .texts(&format!(
                "SELECT hash || ' ' || name FROM derivation WHERE id = '{derivation}'"
            ))
            .await;
        let (drv_hash, drv_name) = derivation_hash_and_name_rows[0]
            .split_once(' ')
            .expect("Hash and Name");

        let build_attempt_that_produced_cached_derivation_output =
            build_attempt_that_produced_derivation_output_served_by_cache(
                &readers.db.connection(),
                readers.cache_one,
                drv_hash,
                drv_name,
            )
            .await
            .expect("The lookup ran");

        assert_eq!(
            build_attempt_that_produced_cached_derivation_output, None,
            "Cache C1 has the output signature. Cache C1 doesn't trust the only variant, so the cache serves neither that derivation nor its build log."
        );
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn store_path_lists_every_task_naming_a_dependent_derivation_and_not_unrelated_tasks() {
        const BUNDLE: &str = "j1j1j1j1j1j1j1j1j1j1j1j1j1j1j1j1-bundle-1.0.drv";
        const LIB: &str = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1-lib-1.0.drv";
        const LIB_OUT: &str = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0";
        const APP: &str = "f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1-app-1.0.drv";
        const TOOL: &str = "g1g1g1g1g1g1g1g1g1g1g1g1g1g1g1g1-tool-1.0.drv";
        const UNRELATED: &str = "h1h1h1h1h1h1h1h1h1h1h1h1h1h1h1h1-unrelated-1.0.drv";
        let (building, exporting, bundling, unrelated) = (
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
        );
        let db = gradient_fixtures::shape::shape()
            .evaluation(building)
            .derivation(LIB)
            .output(LIB_OUT)
            .derivation(APP)
            .depends_on(LIB)
            .job()
            .evaluation(exporting)
            .derivation(TOOL)
            .depends_on(LIB)
            .entry_point("packages.x86_64-linux.tool")
            .evaluation(bundling)
            .derivation(BUNDLE)
            .depends_on(APP)
            .job()
            .evaluation(unrelated)
            .derivation(UNRELATED)
            .job()
            .into_database()
            .await;

        let found = projects_and_tasks_for_store_path(&db.connection(), LIB_OUT)
            .await
            .expect("the lookup runs");
        let mut found_tasks: Vec<TaskId> = found.pairs.iter().map(|(_, task)| task.id).collect();
        let mut expected = vec![
            db.task_of(building).await,
            db.task_of(exporting).await,
            db.task_of(bundling).await,
        ];
        expected.sort_unstable();
        found_tasks.sort_unstable();

        assert_eq!(
            (found_tasks, found.truncated),
            (expected, false),
            "APP, TOOL and BUNDLE above APP hold LIB_OUT; UNRELATED does not."
        );
        db.finish().await;
    }
}
