/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use chrono::NaiveDateTime;
use gradient_entity::cache::{Column as CCache, Entity as ECache, Model as MCache};
use gradient_entity::cache_upstream::{
    CacheUpstreamKind, Column as CCacheUpstream, Entity as ECacheUpstream, Model as MCacheUpstream,
};
use gradient_entity::derivation_output::{
    Column as CDerivationOutput, Entity as EDerivationOutput,
};
use gradient_entity::project_cache::{
    CacheSubscriptionMode, Column as CProjectCache, Entity as EProjectCache,
};
use sea_orm::sea_query::extension::postgres::PgFunc;
use sea_orm::sea_query::{Expr, ExprTrait, Query};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter,
    QuerySelect, TransactionTrait,
};

use gradient_entity::cached_path_signature::{
    Column as CCachedPathSignature, Entity as ECachedPathSignature,
};
use std::collections::{HashMap, HashSet};

use gradient_types::ids::{
    CacheId, CacheUpstreamId, CachedPathId, DerivationId, EvaluationId, ProjectId,
};
use gradient_util::http_base_url::{
    ValidatedHttpBaseUrl,
    upstream_cache_url_for_display_without_username_password_query_and_fragment,
};

pub fn parse_stored_upstream_cache_url(
    upstream: CacheUpstreamId,
    raw: &str,
) -> Option<ValidatedHttpBaseUrl> {
    raw.parse()
        .inspect_err(|error| {
            tracing::warn!(%upstream, %error, "Skip upstream cache with an invalid base URL.");
        })
        .ok()
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamEndpoint {
    pub id: CacheUpstreamId,
    pub url: ValidatedHttpBaseUrl,
    pub public_key: Option<String>,
    pub http1_only: bool,
    pub never_copy_to_cache: bool,
    pub want_mass_query: bool,
    pub nix_cache_info_fetched_at: Option<NaiveDateTime>,
    pub avg_latency_ms: Option<f64>,
    pub hit_rate: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct UpstreamAccum {
    pub latency_ms_sum: f64,
    pub request_count: i64,
    pub narinfo_hits: i64,
    pub narinfo_misses: i64,
}

impl UpstreamAccum {
    pub fn record_hit(&mut self, latency_ms: f64) {
        self.latency_ms_sum += latency_ms;
        self.request_count += 1;
        self.narinfo_hits += 1;
    }

    pub fn record_miss(&mut self, latency_ms: f64) {
        self.latency_ms_sum += latency_ms;
        self.request_count += 1;
        self.narinfo_misses += 1;
    }

    pub fn record_error(&mut self, latency_ms: f64) {
        self.latency_ms_sum += latency_ms;
        self.request_count += 1;
    }

    pub fn merge(&mut self, other: &UpstreamAccum) {
        self.latency_ms_sum += other.latency_ms_sum;
        self.request_count += other.request_count;
        self.narinfo_hits += other.narinfo_hits;
        self.narinfo_misses += other.narinfo_misses;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GradientProtoUpstream {
    pub id: CacheUpstreamId,
    pub url: ValidatedHttpBaseUrl,
    pub remote_cache: String,
    pub public_key: Option<String>,
    pub encrypted_credential: Option<String>,
}

pub async fn pull_through_upstream_caches<C: ConnectionTrait>(
    db: &C,
    cache: &MCache,
) -> Result<Vec<MCacheUpstream>, DbErr> {
    if !cache.pull_through {
        return Ok(Vec::new());
    }

    ECacheUpstream::find()
        .filter(CCacheUpstream::Cache.eq(cache.id))
        .filter(CCacheUpstream::Active.eq(true))
        .all(db)
        .await
}

pub async fn load_active_upstream_caches_by_cache_id<C: ConnectionTrait>(
    db: &C,
    caches: Vec<CacheId>,
) -> Result<HashMap<CacheId, Vec<MCacheUpstream>>, DbErr> {
    let rows = ECacheUpstream::find()
        .filter(ExprTrait::eq(
            Expr::col(CCacheUpstream::Cache),
            PgFunc::any(caches),
        ))
        .filter(CCacheUpstream::Active.eq(true))
        .all(db)
        .await?;

    let mut by_cache: HashMap<CacheId, Vec<MCacheUpstream>> = HashMap::new();
    for row in rows {
        by_cache.entry(row.cache).or_default().push(row);
    }
    Ok(by_cache)
}

pub async fn gradient_proto_upstream_caches_for_project<C: ConnectionTrait>(
    db: &C,
    project_id: ProjectId,
) -> Result<Vec<GradientProtoUpstream>, DbErr> {
    let project_cache_rows = EProjectCache::find()
        .filter(
            sea_orm::Condition::all()
                .add(CProjectCache::Project.eq(project_id))
                .add(CProjectCache::Mode.ne(CacheSubscriptionMode::WriteOnly)),
        )
        .all(db)
        .await?;

    let cache_ids: Vec<CacheId> = project_cache_rows.iter().map(|r| r.cache).collect();
    if cache_ids.is_empty() {
        return Ok(Vec::new());
    }

    let upstream_rows = ECacheUpstream::find()
        .filter(
            sea_orm::Condition::all()
                .add(CCacheUpstream::Cache.is_in(cache_ids))
                .add(CCacheUpstream::Kind.eq(CacheUpstreamKind::GradientProto))
                .add(CCacheUpstream::Active.eq(true))
                .add(CCacheUpstream::Mode.ne(CacheSubscriptionMode::WriteOnly)),
        )
        .all(db)
        .await?;

    Ok(upstream_rows
        .into_iter()
        .filter_map(|r| {
            Some(GradientProtoUpstream {
                id: r.id,
                url: parse_stored_upstream_cache_url(r.id, r.url.as_deref()?)?,
                remote_cache: r.remote_cache_name?,
                public_key: r.public_key,
                encrypted_credential: r.encrypted_credential,
            })
        })
        .collect())
}

/// Workers download NARs directly from upstream caches. Store no credential for such a cache.
const SQL_WHERE_FOR_UPSTREAM_CACHES_WORKERS_MAY_USE: &str = "cu.kind = 2 AND cu.mode <> 2 AND cu.active \
     AND cu.url IS NOT NULL AND cu.encrypted_credential IS NULL";

fn sql_where_project_upstream_caches_workers_may_use(project: &str) -> String {
    format!(
        "oc.project = {project} AND oc.mode <> 2 AND {SQL_WHERE_FOR_UPSTREAM_CACHES_WORKERS_MAY_USE}"
    )
}

pub fn sql_project_has_usable_upstream_cache(project: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM project_cache oc JOIN cache_upstream cu ON cu.cache = oc.cache \
         WHERE {})",
        sql_where_project_upstream_caches_workers_may_use(project)
    )
}

fn upstream_select_sql(window_minutes: i64, join: &str, filter: &str) -> String {
    format!(
        "SELECT cu.id AS id, cu.url AS url, cu.public_key AS public_key, cu.http1_only AS http1_only, \
                cu.never_copy_to_cache AS never_copy_to_cache, \
                cu.want_mass_query AS want_mass_query, \
                cu.nix_cache_info_fetched_at AS nix_cache_info_fetched_at, \
                SUM(um.latency_ms_sum) / NULLIF(SUM(um.request_count), 0) AS avg_latency_ms, \
                SUM(um.narinfo_hits)::float8 \
                  / NULLIF(SUM(um.narinfo_hits + um.narinfo_misses), 0) AS hit_rate \
         FROM cache_upstream cu \
         {join} \
         LEFT JOIN upstream_metric um ON um.upstream_url = cu.url \
              AND um.bucket_time >= (now() AT TIME ZONE 'UTC') - interval '{window_minutes} minutes' \
         WHERE {filter} \
         GROUP BY cu.id, cu.url, cu.public_key, cu.http1_only, cu.never_copy_to_cache, \
                  cu.want_mass_query, cu.nix_cache_info_fetched_at",
    )
}

fn upstream_endpoints_sql(window_minutes: i64) -> String {
    upstream_select_sql(
        window_minutes,
        "JOIN project_cache oc ON oc.cache = cu.cache",
        &sql_where_project_upstream_caches_workers_may_use("$1"),
    )
}

pub async fn clear_nar_url_and_upstream_reference_for_build_outputs_verified_by_upstream<
    C: ConnectionTrait,
>(
    db: &C,
    upstream: CacheUpstreamId,
) -> Result<(), DbErr> {
    EDerivationOutput::update_many()
        .col_expr(CDerivationOutput::ExternalUrl, Expr::value(None::<String>))
        .col_expr(
            CDerivationOutput::VerifiedByUpstream,
            Expr::value(None::<uuid::Uuid>),
        )
        .filter(CDerivationOutput::VerifiedByUpstream.eq(upstream))
        .exec(db)
        .await?;
    Ok(())
}

fn upstream_source_changed(
    stored: &MCacheUpstream,
    updated: Option<&MCacheUpstream>,
    credential_changed: bool,
) -> bool {
    credential_changed
        || updated.is_none_or(|u| {
            u.url != stored.url
                || u.public_key != stored.public_key
                || u.remote_cache_name != stored.remote_cache_name
        })
}

pub fn row_change_ends_holds(
    stored: &MCacheUpstream,
    updated: Option<&MCacheUpstream>,
    credential_changed: bool,
) -> bool {
    stored.never_copy_to_cache
        && stored.active
        && updated.is_none_or(|u| {
            !u.active
                || !u.never_copy_to_cache
                || upstream_source_changed(stored, updated, credential_changed)
        })
}

pub async fn invalidate_upstream_narinfo(
    txn: &sea_orm::DatabaseTransaction,
    stored: &MCacheUpstream,
    updated: Option<&MCacheUpstream>,
    credential_changed: bool,
) -> Result<Vec<crate::status::TransitionChange>, DbErr> {
    let source_changed = upstream_source_changed(stored, updated, credential_changed);
    let never_copy_turned_on =
        !stored.never_copy_to_cache && updated.is_some_and(|u| u.never_copy_to_cache);

    if row_change_ends_holds(stored, updated, credential_changed) {
        return crate::caches::demotion::end_cache_hold(txn, stored.id, None).await;
    }
    if updated.is_some() && (source_changed || never_copy_turned_on) {
        clear_nar_url_and_upstream_reference_for_build_outputs_verified_by_upstream(txn, stored.id)
            .await?;
    }
    if updated.is_some() && source_changed {
        crate::caches::upstream_narinfo::forget_upstream_narinfo_answers(txn, stored.id).await?;
    }

    Ok(Vec::new())
}

crate::sql_fn! {
    UPSTREAM_ENDPOINTS_FOR_PROJECT = || upstream_endpoints_sql(60),
        params = [ProjectId];
}

pub async fn upstream_endpoints_for_project<C: ConnectionTrait>(
    db: &C,
    project_id: ProjectId,
    window_minutes: i64,
) -> Result<Vec<UpstreamEndpoint>, DbErr> {
    // `window_minutes` is baked into the text instead of bound.
    // The exemplar above is then the shape the plan gate is checking.
    let rows = db
        .query_all_raw(UPSTREAM_ENDPOINTS_FOR_PROJECT.bind_built(
            upstream_endpoints_sql(window_minutes),
            [project_id.into_inner().into()],
        ))
        .await?;

    Ok(rows.iter().filter_map(endpoint_from_row).collect())
}

crate::sql_fn! {
    UPSTREAM_ENDPOINTS_BY_IDS = || upstream_select_sql(
        60,
        "",
        "cu.id = ANY($1) AND cu.active AND cu.encrypted_credential IS NULL",
    ),
        params = [NewUuids(8)];
}

pub async fn upstream_endpoints_by_ids<C: ConnectionTrait>(
    db: &C,
    ids: &[CacheUpstreamId],
) -> Result<Vec<UpstreamEndpoint>, DbErr> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<uuid::Uuid> = ids.iter().map(|id| id.into_inner()).collect();
    Ok(db
        .query_all_raw(UPSTREAM_ENDPOINTS_BY_IDS.bind([ids.into()]))
        .await?
        .iter()
        .filter_map(endpoint_from_row)
        .collect())
}

fn endpoint_from_row(r: &sea_orm::QueryResult) -> Option<UpstreamEndpoint> {
    let id = CacheUpstreamId::new(r.try_get("", "id").ok()?);
    let url: String = r.try_get("", "url").ok()?;
    Some(UpstreamEndpoint {
        url: parse_stored_upstream_cache_url(id, &url)?,
        id,
        public_key: r.try_get("", "public_key").ok().flatten(),
        http1_only: r.try_get("", "http1_only").unwrap_or(false),
        never_copy_to_cache: r.try_get("", "never_copy_to_cache").unwrap_or(false),
        want_mass_query: r.try_get("", "want_mass_query").unwrap_or(false),
        nix_cache_info_fetched_at: r.try_get("", "nix_cache_info_fetched_at").ok().flatten(),
        avg_latency_ms: r.try_get("", "avg_latency_ms").ok(),
        hit_rate: r.try_get("", "hit_rate").ok(),
    })
}

crate::sql! {
    UPDATE_WANT_MASS_QUERY_SQL = "UPDATE cache_upstream \
         SET want_mass_query = COALESCE($2, want_mass_query), \
             nix_cache_info_fetched_at = (now() AT TIME ZONE 'UTC') \
         WHERE id = $1",
        params = [NewUuid, Bool(true)];
}

pub async fn store_want_mass_query<C: ConnectionTrait>(
    db: &C,
    upstream: CacheUpstreamId,
    want_mass_query: Option<bool>,
) -> Result<()> {
    db.execute_raw(
        UPDATE_WANT_MASS_QUERY_SQL.bind([upstream.into_inner().into(), want_mass_query.into()]),
    )
    .await?;
    Ok(())
}

crate::sql! {
    HELD_OUTPUTS_BY_STORE_HASH_SQL = "SELECT DISTINCT o.hash AS hash, o.verified_by_upstream AS upstream \
         FROM derivation_output o \
         JOIN cache_upstream cu ON cu.id = o.verified_by_upstream \
         WHERE o.hash = ANY($1) AND o.external_url IS NOT NULL \
           AND cu.never_copy_to_cache AND cu.active",
        params = [CachedPathHashes(64)];

    WRITE_NEVER_COPY_OUTPUTS_SQL = r#"
WITH hit AS (
    SELECT h.* FROM jsonb_to_recordset($1::jsonb) AS h(
        hash text, upstream uuid, url text, nar_hash text, file_hash text, file_size bigint,
        nar_size bigint, "references" text, deriver text, ca text)
    JOIN cache_upstream cu ON cu.id = h.upstream
    WHERE cu.never_copy_to_cache AND cu.active
), written AS (
    UPDATE derivation_output o SET
        external_url = hit.url, verified_by_upstream = hit.upstream,
        nar_hash = hit.nar_hash, file_hash = hit.file_hash, file_size = hit.file_size,
        references_list = hit."references", deriver = hit.deriver,
        nar_size = COALESCE(o.nar_size, hit.nar_size), ca = COALESCE(o.ca, hit.ca)
    FROM hit
    WHERE o.hash = hit.hash AND o.derivation = ANY($2::uuid[])
      AND NOT EXISTS (SELECT 1 FROM cache_upstream cur
                      WHERE cur.id = o.verified_by_upstream
                        AND cur.never_copy_to_cache AND cur.active)
    RETURNING o.hash
)
SELECT hash FROM written
UNION ALL
SELECT o.hash FROM derivation_output o
JOIN cache_upstream cur ON cur.id = o.verified_by_upstream
WHERE o.hash IN (SELECT hash FROM hit) AND o.external_url IS NOT NULL
  AND cur.never_copy_to_cache AND cur.active
"#,
        params = [
            Text(r#"[{"hash": "[hash0]", "upstream": "00000000-0000-0000-0000-000000000000", "url": "https://cache.example/nar/x.nar"}]"#),
            DerivationIds(64)
        ];
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct VerifiedUpstreamNarInfo {
    pub hash: String,
    pub upstream: CacheUpstreamId,
    pub url: String,
    pub nar_hash: Option<String>,
    pub file_hash: Option<String>,
    pub file_size: Option<i64>,
    pub nar_size: Option<i64>,
    pub references: Option<String>,
    pub deriver: Option<String>,
    pub ca: Option<String>,
}

pub async fn held_outputs_for_store_hashes<C: ConnectionTrait>(
    db: &C,
    hashes: &[String],
) -> Result<Vec<(String, CacheUpstreamId)>, DbErr> {
    if hashes.is_empty() {
        return Ok(Vec::new());
    }

    db.query_all_raw(HELD_OUTPUTS_BY_STORE_HASH_SQL.bind([hashes.to_vec().into()]))
        .await?
        .iter()
        .map(|r| {
            Ok((
                r.try_get("", "hash")?,
                CacheUpstreamId::new(r.try_get("", "upstream")?),
            ))
        })
        .collect()
}

crate::sql_fn! {
    UPSTREAM_OUTPUTS_FOR_ALL_BUILDING_PROJECTS = || format!(
        "SELECT hit.hash FROM unnest($1::text[], $2::uuid[]) hit(hash, upstream) \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM derivation_output o \
             JOIN build_job bj ON bj.derivation = o.derivation \
             JOIN evaluation e ON e.id = bj.evaluation \
             JOIN task t ON t.id = e.task \
             WHERE o.hash = hit.hash \
               AND NOT EXISTS (SELECT 1 FROM cache_upstream cu JOIN project_cache oc ON oc.cache = cu.cache \
                               WHERE cu.id = hit.upstream AND {may_use}))",
        may_use = sql_where_project_upstream_caches_workers_may_use("t.project"),
    ),
        params = [CachedPathHashes(8), NewUuids(8)],
        tier = Bulk;
}

async fn filter_outputs_when_all_projects_use_upstream_cache<C: ConnectionTrait>(
    db: &C,
    hits: &[VerifiedUpstreamNarInfo],
) -> Result<Vec<VerifiedUpstreamNarInfo>, DbErr> {
    let hashes: Vec<String> = hits.iter().map(|hit| hit.hash.clone()).collect();
    let upstreams: Vec<uuid::Uuid> = hits.iter().map(|hit| hit.upstream.into_inner()).collect();
    let usable: std::collections::HashSet<String> = db
        .query_all_raw(
            UPSTREAM_OUTPUTS_FOR_ALL_BUILDING_PROJECTS.bind([hashes.into(), upstreams.into()]),
        )
        .await?
        .iter()
        .map(|row| row.try_get("", "hash"))
        .collect::<Result<_, _>>()?;

    Ok(hits
        .iter()
        .filter(|hit| usable.contains(&hit.hash))
        .cloned()
        .collect())
}

/// Store hashes with no row for a derivation output stay out of the result.
/// Workers still upload those paths.
pub async fn write_never_copy_outputs(
    ctx: &crate::DbContext,
    hits: &[VerifiedUpstreamNarInfo],
) -> Result<Vec<String>, DbErr> {
    let usable_hits;
    let hits = if ctx.config.trust.isolate_projects {
        usable_hits =
            filter_outputs_when_all_projects_use_upstream_cache(&ctx.worker_db, hits).await?;
        &usable_hits
    } else {
        hits
    };
    if hits.is_empty() {
        return Ok(Vec::new());
    }

    let hashes: Vec<String> = hits.iter().map(|hit| hit.hash.clone()).collect();
    let narinfo_rows = serde_json::to_string(hits)
        .map_err(|e| DbErr::Custom(format!("serialize never-copy narinfo: {e}")))?;

    let written = crate::caches::demotion::retry_upstream_hold_write_after_lock_conflict(|| {
        write_never_copy_outputs_in_transaction(ctx, hits, &hashes, &narinfo_rows)
    })
    .await?;
    ctx.request_parent_build_checks_for_dependency_derivations_with_fetchable_outputs(
        written.fetchable,
        written.parents_still_blocked,
    );
    if let Err(error) = crate::status::emit_transition_effects(ctx, &written.changes).await {
        tracing::warn!(%error, "failed to emit never-copy upstream retention effects");
    }

    Ok(written.held)
}

struct WrittenNeverCopyOutputs {
    held: Vec<String>,
    changes: Vec<crate::status::TransitionChange>,
    fetchable: Vec<DerivationId>,
    parents_still_blocked: bool,
}

async fn write_never_copy_outputs_in_transaction(
    ctx: &crate::DbContext,
    hits: &[VerifiedUpstreamNarInfo],
    hashes: &[String],
    narinfo_rows: &str,
) -> Result<WrittenNeverCopyOutputs, DbErr> {
    let txn = crate::caches::demotion::begin_upstream_hold_transaction(ctx).await?;
    let mut producers = crate::graph::reachability::lock_producers_of_hashes(&txn, hashes).await?;
    producers.sort_unstable();
    producers.dedup();

    let references_by_referrer: Vec<(String, Vec<String>)> = hits
        .iter()
        .filter_map(|hit| {
            let tokens: Vec<String> = hit
                .references
                .as_deref()?
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            Some((hit.hash.clone(), tokens))
        })
        .collect();
    let seed_lock = crate::graph::can_start::lock_seed_shared_builds(&txn, &producers).await?;
    let mut touched =
        crate::graph::store_path_references::insert_path_references(&txn, &references_by_referrer)
            .await?;
    let mut changes = Vec::new();
    if references_by_referrer
        .iter()
        .any(|(_, tokens)| !tokens.is_empty())
    {
        changes.extend(
            crate::graph::can_start::update_and_settle_need(&txn, &producers)
                .await?
                .changes,
        );
    }

    let complete_before: std::collections::HashSet<DerivationId> =
        crate::graph::runtime_can_start::complete_locked_builds(&seed_lock)
            .await?
            .into_iter()
            .collect();
    let incomplete_build_ids: Vec<DerivationId> = producers
        .iter()
        .copied()
        .filter(|d| !complete_before.contains(d))
        .collect();

    let producer_ids: Vec<uuid::Uuid> = producers.iter().map(|d| d.into_inner()).collect();
    let rows = txn
        .query_all_raw(
            WRITE_NEVER_COPY_OUTPUTS_SQL
                .bind([narinfo_rows.to_owned().into(), producer_ids.into()]),
        )
        .await?;
    let mut held = rows
        .iter()
        .map(|r| r.try_get::<String>("", "hash"))
        .collect::<Result<Vec<_>, DbErr>>()?;
    held.sort_unstable();
    held.dedup();

    touched.extend(held.iter().cloned());
    touched.sort_unstable();
    touched.dedup();
    let seeded = crate::graph::runtime_can_start::seed_runtime_deps(
        &seed_lock,
        &incomplete_build_ids,
        &touched,
    )
    .await?;
    let (mut fetchable, mut parents_still_blocked) = (Vec::new(), false);
    if !seeded.complete.is_empty() {
        let lock = crate::graph::can_start::lock_shared_builds(&txn, &seeded.complete).await?;
        let became_fetchable = crate::graph::can_start::became_fetchable(&lock).await?;
        changes.extend(became_fetchable.changes);
        fetchable = became_fetchable.marked;
        parents_still_blocked = became_fetchable.parents_still_blocked;
    }
    if !seeded.incomplete.is_empty() {
        let lock = crate::graph::can_start::lock_shared_builds(&txn, &seeded.incomplete).await?;
        changes.extend(crate::graph::can_start::lost_fetchability(&lock).await?);
    }
    changes.extend(seeded.build_status_transitions);
    txn.commit().await?;

    Ok(WrittenNeverCopyOutputs {
        held,
        changes,
        fetchable,
        parents_still_blocked,
    })
}

crate::sql! {
    FAILING_UPSTREAMS_FOR_EVALUATION = "SELECT cu.url AS url \
         FROM cache_upstream cu \
         JOIN project_cache oc ON oc.cache = cu.cache \
         JOIN upstream_metric um ON um.upstream_url = cu.url \
              AND um.bucket_time >= (now() AT TIME ZONE 'UTC') - interval '5 minutes' \
         WHERE oc.project = (SELECT t.project FROM evaluation e JOIN task t ON t.id = e.task WHERE e.id = $1) \
               AND oc.mode <> 2 AND cu.kind = 2 AND cu.mode <> 2 AND cu.active AND cu.url IS NOT NULL \
         GROUP BY cu.url \
         HAVING SUM(um.request_count) > SUM(um.narinfo_hits + um.narinfo_misses) \
         ORDER BY cu.url",
        params = [EvaluationId];
}

pub async fn failing_upstreams_for_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Vec<String>> {
    Ok(db
        .query_all_raw(FAILING_UPSTREAMS_FOR_EVALUATION.bind([evaluation.into_inner().into()]))
        .await?
        .into_iter()
        .filter_map(|r| r.try_get::<String>("", "url").ok())
        .filter_map(|stored| {
            Some(
                upstream_cache_url_for_display_without_username_password_query_and_fragment(
                    &stored,
                )?
                .url,
            )
        })
        .collect())
}

crate::sql! {
    UPSERT_UPSTREAM_METRIC = "INSERT INTO upstream_metric \
                 (id, upstream_url, bucket_time, latency_ms_sum, request_count, narinfo_hits, narinfo_misses) \
             VALUES (uuidv7(), $1, $2, $3, $4, $5, $6) \
             ON CONFLICT (upstream_url, bucket_time) DO UPDATE SET \
                 latency_ms_sum = upstream_metric.latency_ms_sum + EXCLUDED.latency_ms_sum, \
                 request_count  = upstream_metric.request_count  + EXCLUDED.request_count, \
                 narinfo_hits   = upstream_metric.narinfo_hits   + EXCLUDED.narinfo_hits, \
                 narinfo_misses = upstream_metric.narinfo_misses + EXCLUDED.narinfo_misses",
        params = [Text("https://cache.example/"), Now, Int(120), Int(4), Int(3), Int(1)];
}

pub async fn upsert_upstream_metrics<C: ConnectionTrait>(
    db: &C,
    bucket: chrono::NaiveDateTime,
    accum: &std::collections::HashMap<String, UpstreamAccum>,
) -> Result<()> {
    let to_column = |count: i64| i32::try_from(count).unwrap_or(i32::MAX);
    let mut ordered: Vec<(&String, &UpstreamAccum)> = accum.iter().collect();
    ordered.sort_unstable_by_key(|(url, _)| *url);
    for (url, a) in ordered {
        if a.request_count == 0 {
            continue;
        }

        db.execute_raw(UPSERT_UPSTREAM_METRIC.bind([
            url.clone().into(),
            bucket.into(),
            a.latency_ms_sum.into(),
            to_column(a.request_count).into(),
            to_column(a.narinfo_hits).into(),
            to_column(a.narinfo_misses).into(),
        ]))
        .await?;
    }

    Ok(())
}

fn upstream_urls_for_projects_sql(project_list: &str) -> String {
    format!(
        "SELECT DISTINCT cu.url AS url FROM cache_upstream cu \
         JOIN project_cache oc ON oc.cache = cu.cache \
         WHERE oc.project IN ({project_list}) AND cu.url IS NOT NULL"
    )
}

crate::sql_fn! {
    UPSTREAM_URLS_FOR_PROJECTS = || {
        upstream_urls_for_projects_sql("'11111111-1111-1111-1111-111111111111'")
    },
        params = [];
}

pub async fn upstream_urls_for_projects<C: ConnectionTrait>(
    db: &C,
    project_list: &str,
) -> Result<std::collections::HashSet<String>, DbErr> {
    Ok(db
        .query_all_raw(
            UPSTREAM_URLS_FOR_PROJECTS.bind_built(upstream_urls_for_projects_sql(project_list), []),
        )
        .await?
        .into_iter()
        .filter_map(|r| r.try_get::<String>("", "url").ok())
        .filter_map(|stored| {
            Some(
                upstream_cache_url_for_display_without_username_password_query_and_fragment(
                    &stored,
                )?
                .url,
            )
        })
        .collect())
}

pub async fn of_cache<C: ConnectionTrait>(
    db: &C,
    cache: CacheId,
) -> Result<Vec<MCacheUpstream>, DbErr> {
    ECacheUpstream::find()
        .filter(CCacheUpstream::Cache.eq(cache))
        .all(db)
        .await
}

pub async fn public_caches_for_urls<C: ConnectionTrait>(
    db: &C,
    upstream_urls: &[String],
) -> Result<Vec<MCache>, DbErr> {
    let downloads_with_login = Query::select()
        .column(CCacheUpstream::Cache)
        .from(ECacheUpstream)
        .and_where(CCacheUpstream::Kind.eq(CacheUpstreamKind::Http))
        .and_where(CCacheUpstream::Active.eq(true))
        .and_where(CCacheUpstream::Mode.ne(CacheSubscriptionMode::WriteOnly))
        .and_where(CCacheUpstream::CredentialScheme.is_not_null())
        .and_where(CCacheUpstream::Url.is_in(upstream_urls))
        .to_owned();
    super::ordered_by_name(
        Condition::all()
            .add(CCache::Public.eq(true))
            .add(CCache::Active.eq(true))
            .add(CCache::PullThrough.eq(true))
            .add(CCache::Id.in_subquery(downloads_with_login)),
    )
    .all(db)
    .await
}

pub async fn active_upstream_caches_by_cached_path_id<C: ConnectionTrait>(
    db: &C,
    cached_paths: &[CachedPathId],
) -> Result<HashMap<CachedPathId, Vec<MCacheUpstream>>, DbErr> {
    let claims: Vec<(CachedPathId, CacheId)> = ECachedPathSignature::find()
        .select_only()
        .column(CCachedPathSignature::CachedPath)
        .column(CCachedPathSignature::Cache)
        .filter(CCachedPathSignature::CachedPath.is_in(cached_paths.iter().copied()))
        .into_tuple()
        .all(db)
        .await?;
    let claiming_caches: HashSet<CacheId> = claims.iter().map(|(_, cache)| *cache).collect();
    let mut upstreams_by_cache: HashMap<CacheId, Vec<MCacheUpstream>> = HashMap::new();
    for upstream in ECacheUpstream::find()
        .filter(CCacheUpstream::Cache.is_in(claiming_caches))
        .filter(CCacheUpstream::Active.eq(true))
        .all(db)
        .await?
    {
        upstreams_by_cache
            .entry(upstream.cache)
            .or_default()
            .push(upstream);
    }
    let mut upstreams_by_cached_path: HashMap<CachedPathId, Vec<MCacheUpstream>> = HashMap::new();
    for (cached_path, cache) in claims {
        if let Some(upstreams) = upstreams_by_cache.get(&cache) {
            upstreams_by_cached_path
                .entry(cached_path)
                .or_default()
                .extend(upstreams.iter().cloned());
        }
    }
    Ok(upstreams_by_cached_path)
}

pub const MAX_UPSTREAM_CACHE_COUNT: usize = 32;

/// Lock the cache row so parallel requests don't both pass the count check and go over the limit.
pub async fn insert_upstream_cache_if_below_max_upstream_count<
    C: TransactionTrait<Transaction = sea_orm::DatabaseTransaction>,
>(
    db: &C,
    upstream: MCacheUpstream,
) -> Result<Option<MCacheUpstream>, DbErr> {
    let tx = db.begin().await?;
    ECache::find_by_id(upstream.cache)
        .lock_exclusive()
        .one(&tx)
        .await?;
    let existing = ECacheUpstream::find()
        .filter(CCacheUpstream::Cache.eq(upstream.cache))
        .count(&tx)
        .await?;
    if existing >= MAX_UPSTREAM_CACHE_COUNT as u64 {
        return Ok(None);
    }
    let inserted = crate::rows::insert::<ECacheUpstream, _>(&tx, upstream).await?;
    tx.commit().await?;
    Ok(Some(inserted))
}

pub async fn in_cache<C: ConnectionTrait>(
    db: &C,
    cache: CacheId,
    upstream: CacheUpstreamId,
) -> Result<Option<MCacheUpstream>, DbErr> {
    ECacheUpstream::find_by_id(upstream)
        .filter(CCacheUpstream::Cache.eq(cache))
        .one(db)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::mock_db;
    use sea_orm::DatabaseConnection;

    fn upstream_row() -> MCacheUpstream {
        MCacheUpstream {
            url: Some("https://cache.nixos.org".into()),
            ..Default::default()
        }
    }

    fn db_with_an_active_upstream_cache() -> DatabaseConnection {
        mock_db()
            .append_query_results([vec![upstream_row()]])
            .into_connection()
    }

    #[tokio::test]
    async fn a_pull_through_cache_asks_its_active_upstream_caches() {
        let cache = MCache::default();

        let upstream_caches =
            pull_through_upstream_caches(&db_with_an_active_upstream_cache(), &cache)
                .await
                .unwrap();

        assert_eq!(upstream_caches, vec![upstream_row()]);
    }

    #[tokio::test]
    async fn a_cache_with_pull_through_off_asks_no_upstream_cache() {
        let cache = MCache {
            pull_through: false,
            ..Default::default()
        };

        let upstream_caches =
            pull_through_upstream_caches(&db_with_an_active_upstream_cache(), &cache)
                .await
                .unwrap();

        assert!(upstream_caches.is_empty());
    }

    #[tokio::test]
    async fn test_worker_upstream_list_omits_credentialed_upstream() {
        use gradient_entity::cache_upstream::UpstreamCredentialScheme;
        use gradient_entity::ids::ProjectCacheId;
        use gradient_fixtures::rows;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        crate::rows::insert::<gradient_entity::user::Entity, _>(&connection, rows::user())
            .await
            .expect("insert user");
        crate::rows::insert::<gradient_entity::cache::Entity, _>(&connection, rows::cache())
            .await
            .expect("insert cache");
        let project = crate::rows::insert::<gradient_entity::project::Entity, _>(
            &connection,
            rows::project(),
        )
        .await
        .expect("insert project");
        crate::rows::insert::<EProjectCache, _>(
            &connection,
            rows::project_cache_link(
                ProjectCacheId::now_v7(),
                project.id,
                rows::cache().id,
                CacheSubscriptionMode::ReadOnly,
            ),
        )
        .await
        .expect("insert project cache");
        let open = crate::rows::insert::<ECacheUpstream, _>(
            &connection,
            rows::external_upstream(
                CacheUpstreamId::now_v7(),
                rows::cache().id,
                "https://open.example",
                "open.example-1:key",
            ),
        )
        .await
        .expect("insert upstream cache");
        crate::rows::insert::<ECacheUpstream, _>(
            &connection,
            MCacheUpstream {
                encrypted_credential: Some("c2VjcmV0LWNpcGhlcnRleHQ=".into()),
                credential_scheme: Some(UpstreamCredentialScheme::Basic),
                ..rows::external_upstream(
                    CacheUpstreamId::now_v7(),
                    rows::cache().id,
                    "https://private.example",
                    "private.example-1:key",
                )
            },
        )
        .await
        .expect("insert upstream cache");

        let endpoints = upstream_endpoints_for_project(&connection, project.id, 60)
            .await
            .expect("list upstream endpoints");

        let ids: Vec<CacheUpstreamId> = endpoints.iter().map(|e| e.id).collect();
        assert_eq!(ids, [open.id]);
        db.finish().await;
    }

    #[tokio::test]
    async fn only_public_pull_through_caches_with_a_stored_login_pass_a_private_cache_on() {
        use gradient_entity::cache_upstream::UpstreamCredentialScheme;
        use gradient_fixtures::ids::user_id;
        use gradient_fixtures::rows;

        const PRIVATE_CACHE_URL: &str = "https://gradient.example/cache/private";
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        crate::rows::insert::<gradient_entity::user::Entity, _>(&connection, rows::user())
            .await
            .expect("insert user");
        let with_login = |cache: CacheId| MCacheUpstream {
            encrypted_credential: Some("c2VjcmV0LWNpcGhlcnRleHQ=".into()),
            credential_scheme: Some(UpstreamCredentialScheme::Bearer),
            ..rows::external_upstream(
                CacheUpstreamId::now_v7(),
                cache,
                PRIVATE_CACHE_URL,
                "private-1:key",
            )
        };
        let public_cache = |name: &str| MCache {
            public: true,
            ..rows::cache_with_id(CacheId::now_v7(), name, user_id())
        };
        for name in [
            "open",
            "members-only",
            "switched-off",
            "own-paths-only",
            "without-login",
            "inactive-upstream",
            "other-address",
        ] {
            let mut cache = public_cache(name);
            let mut upstream = with_login(cache.id);
            match name {
                "members-only" => cache.public = false,
                "switched-off" => cache.active = false,
                "own-paths-only" => cache.pull_through = false,
                "without-login" => {
                    upstream.encrypted_credential = None;
                    upstream.credential_scheme = None;
                }
                "inactive-upstream" => upstream.active = false,
                "other-address" => {
                    upstream.url = Some("https://other.example/cache/private".into())
                }
                _ => {}
            }
            crate::rows::insert::<ECache, _>(&connection, cache)
                .await
                .expect("insert cache");
            crate::rows::insert::<ECacheUpstream, _>(&connection, upstream)
                .await
                .expect("insert upstream cache");
        }

        let found = public_caches_for_urls(&connection, &[PRIVATE_CACHE_URL.to_owned()])
            .await
            .expect("list public caches");

        let names: Vec<&str> = found.iter().map(|cache| cache.name.as_str()).collect();
        assert_eq!(names, ["open"]);
        db.finish().await;
    }

    #[tokio::test]
    async fn list_active_upstreams_by_ids() {
        use gradient_entity::cache_upstream::UpstreamCredentialScheme;
        use gradient_fixtures::rows;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        crate::rows::insert::<gradient_entity::user::Entity, _>(&connection, rows::user())
            .await
            .expect("insert user");
        crate::rows::insert::<gradient_entity::cache::Entity, _>(&connection, rows::cache())
            .await
            .expect("insert cache");
        let upstream = |url: &str| {
            rows::external_upstream(
                CacheUpstreamId::now_v7(),
                rows::cache().id,
                url,
                "upstream.example-1:key",
            )
        };
        let never_copy = MCacheUpstream {
            never_copy_to_cache: true,
            ..upstream("https://never-copy.example")
        };
        let inactive = MCacheUpstream {
            active: false,
            ..upstream("https://inactive.example")
        };
        let credentialed = MCacheUpstream {
            encrypted_credential: Some("c2VjcmV0LWNpcGhlcnRleHQ=".into()),
            credential_scheme: Some(UpstreamCredentialScheme::Basic),
            ..upstream("https://private.example")
        };
        for row in [&never_copy, &inactive, &credentialed] {
            crate::rows::insert::<ECacheUpstream, _>(&connection, row.clone())
                .await
                .expect("insert upstream cache");
        }

        let endpoints =
            upstream_endpoints_by_ids(&connection, &[never_copy.id, inactive.id, credentialed.id])
                .await
                .expect("list upstream endpoints");

        let listed: Vec<_> = endpoints
            .iter()
            .map(|e| (e.id, e.never_copy_to_cache, e.url.clone()))
            .collect();
        assert_eq!(
            listed,
            [(
                never_copy.id,
                true,
                "https://never-copy.example".parse().unwrap()
            )]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn deleting_upstream_cache_clears_persisted_nar_urls() {
        use gradient_fixtures::shape::shape;
        use gradient_types::ids::EvaluationId;

        const BUILD_OUTPUT_HASH_WHOSE_UPSTREAM_CACHE_IS_DELETED_BY_SINGLE_DELETE_PATH: &str =
            "a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4";
        const BUILD_OUTPUT_HASH_OF_REMOVED_UPSTREAM_CACHE: &str =
            "b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4";
        let (one_by_one, by_state_apply) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
        let cache = CacheId::now_v7();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation("iiiiiiiiiiiiiiiiiiiiiiiiiiiiiiii-a.drv")
            .cache_available()
            .output(BUILD_OUTPUT_HASH_WHOSE_UPSTREAM_CACHE_IS_DELETED_BY_SINGLE_DELETE_PATH)
            .verified_by(one_by_one)
            .derivation("mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmm-b.drv")
            .cache_available()
            .output(BUILD_OUTPUT_HASH_OF_REMOVED_UPSTREAM_CACHE)
            .verified_by(by_state_apply)
            .into_cache(cache)
            .upstream(
                one_by_one,
                "https://one.example",
                "one.example-1:key",
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                true,
            )
            .upstream(
                by_state_apply,
                "https://state.example",
                "state.example-1:key",
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                true,
            )
            .into_database()
            .await;
        let connection = db.connection();

        ECacheUpstream::delete_by_id(one_by_one)
            .exec(&connection)
            .await
            .unwrap();
        ECacheUpstream::delete_many()
            .filter(CCacheUpstream::Cache.eq(cache))
            .exec(&connection)
            .await
            .unwrap();

        let outputs = db.rows::<EDerivationOutput>().await;
        let persisted: Vec<_> = outputs
            .iter()
            .map(|o| (o.external_url.clone(), o.verified_by_upstream))
            .collect();
        assert_eq!(persisted, [(None, None), (None, None)]);
        let counted_as_available =
            crate::derivation_outputs::output_ids_skipping_build_or_probe_for_external_url_or_cached_variant_trusted_by_shared_build(&connection, &outputs)
                .await
                .unwrap();
        assert!(counted_as_available.is_empty(), "{counted_as_available:?}");
        db.finish().await;
    }
}
