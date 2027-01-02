/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::events::evaluation;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result, anyhow};
use gradient_db::scheduling::dependency_graph::EvaluationDerivation;
use gradient_db::store_path_content_variant_trust::{
    ProvenWorkerCredentialIds, writing_subscription,
};
use gradient_db::{
    DbContext, MissingRow, WorkerDb,
    status::{
        EvaluationFailure, insert_evaluation_messages, insert_worker_message,
        update_evaluation_status_with_error,
    },
};
use gradient_entity::StorePath;
use gradient_entity::build::BuildStatus;
use gradient_entity::entry_point::{self, Licenses};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::evaluation_message::MessageLevel;
use gradient_types::exec::{TaskExecSwitch, exec_image_attr, exec_refusal};
use gradient_types::*;
use gradient_wire::types::{DerivationOutput, DiscoveredDerivation, License, attr_eval_source};
use sea_orm::{ActiveEnum, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Value};
use tracing::{debug, error, warn};

use crate::known::{CompleteDerivation, drv_hash_name, load_complete_derivations};
use crate::messages::{EvaluationBatchDerivation, RecordBatch, RecordReport, UpstreamHit};
use crate::writer::queue_builds_for_stored_inputs;

gradient_db::sql! {
    WALKED_UPSERT = r#"
INSERT INTO derivation
    (id, hash, name, architecture, pname, prefer_local_build, is_fixed_output, allow_substitutes, inputs_recorded, unrecorded_input_closure_count, timeout_secs, max_silent_secs, created_at)
SELECT d.id, d.hash, d.name, d.architecture, NULLIF(d.pname, ''), d.prefer_local_build,
       d.is_fixed_output, d.allow_substitutes, true, d.unrecorded_input_closure_count,
       NULLIF(d.timeout_secs, 0), NULLIF(d.max_silent_secs, 0), $10
FROM unnest($1::uuid[], $2::text[], $3::text[], $4::text[], $5::text[], $6::bool[], $7::bool[], $8::bool[], $9::int[], $11::bigint[], $12::bigint[])
     AS d(id, hash, name, architecture, pname, prefer_local_build, is_fixed_output, allow_substitutes, unrecorded_input_closure_count, timeout_secs, max_silent_secs)
ON CONFLICT (hash, name) DO UPDATE SET
    architecture = EXCLUDED.architecture,
    pname = EXCLUDED.pname,
    prefer_local_build = EXCLUDED.prefer_local_build,
    is_fixed_output = EXCLUDED.is_fixed_output,
    allow_substitutes = EXCLUDED.allow_substitutes,
    inputs_recorded = true,
    unrecorded_input_closure_count = EXCLUDED.unrecorded_input_closure_count,
    timeout_secs = EXCLUDED.timeout_secs,
    max_silent_secs = EXCLUDED.max_silent_secs
WHERE NOT derivation.inputs_recorded
RETURNING hash
"#,
        params = [
            NewUuids(64), DerivationHashes(64), Texts("hello", 64), Texts("x86_64-linux", 64),
            Texts("hello-1.0", 64), Bools(false, 64), Bools(false, 64), Bools(true, 64), Ints(0, 64),
            Now, Ints(3600, 64), Ints(600, 64),
        ];

    STUB_INSERT = r#"
INSERT INTO derivation (id, hash, name, architecture, inputs_recorded, created_at)
SELECT d.id, d.hash, d.name, '', false, $4
FROM unnest($1::uuid[], $2::text[], $3::text[]) AS d(id, hash, name)
ON CONFLICT (hash, name) DO NOTHING
"#,
        params = [NewUuids(64), DerivationHashes(64), Texts("hello", 64), Now];

    RESOLVE_IDS = "SELECT id, hash FROM derivation WHERE hash = ANY($1::text[])",
        params = [DerivationHashes(64)];

    SHARED_BUILD_IDS_OF_DERIVATIONS =
        "SELECT derivation, id FROM derivation_build WHERE derivation = ANY($1::uuid[])",
        params = [DerivationIds(64)];

    EDGE_INSERT = r#"
INSERT INTO derivation_dependency (derivation, dependency, dependency_outputs)
SELECT e.derivation, e.dependency, string_to_array(NULLIF(e.outputs, ''), ' ')
FROM unnest($1::uuid[], $2::uuid[], $3::text[]) AS e(derivation, dependency, outputs)
ON CONFLICT (derivation, dependency) DO NOTHING
RETURNING derivation
"#,
        params = [DerivationIds(64), DerivationIds(64), Texts("out", 64)];

    OUTPUT_INSERT = r#"
INSERT INTO derivation_output
    (id, derivation, name, hash, package, ca, nar_size, external_url, verified_by_upstream, nar_hash, file_hash, file_size, references_list, deriver, path_known_after_build, created_at)
SELECT o.id, o.derivation, o.name, NULLIF(o.hash, ''), NULLIF(o.package, ''), NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
       o.path_known_after_build, $7
FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::text[], $5::text[], $6::bool[])
     AS o(id, derivation, name, hash, package, path_known_after_build)
ON CONFLICT (derivation, name) DO NOTHING
"#,
        params = [
            NewUuids(64), DerivationIds(64), Texts("out", 64),
            Texts("0123456789abcdfghijklmnpqrsvwxyz", 64), Texts("hello-1.0", 64), Bools(false, 64), Now,
        ];

    SHARED_BUILD_INSERT = r#"
INSERT INTO derivation_build
    (id, derivation, status, cache_available, unneeded_outputs, probed, probed_at, substituted, fetchable, blocking_deps, missing_runtime_deps, wanted, prioritized, attempt, created_at, updated_at, queued_at, ready_at, dispatched_at)
SELECT b.id, b.derivation, b.status, false, '{}', false, NULL, b.substituted, false, 0, 0, false, false, 0, $5, $5, NULL, NULL, NULL
FROM unnest($1::uuid[], $2::uuid[], $3::int[], $4::bool[]) AS b(id, derivation, status, substituted)
WHERE NOT EXISTS (SELECT 1 FROM derivation_build existing WHERE existing.derivation = b.derivation)
ON CONFLICT (derivation) DO NOTHING
"#,
        params = [NewUuids(64), DerivationIds(64), Ints(0, 64), Bools(false, 64), Now];

    BUILD_JOB_INSERT = r#"
INSERT INTO build_job (id, evaluation, derivation, derivation_build, score, score_breakdown, aborted, created_at)
SELECT j.id, $4, j.derivation, j.derivation_build, 0, '{}', false, $5
FROM unnest($1::uuid[], $2::uuid[], $3::uuid[]) AS j(id, derivation, derivation_build)
ON CONFLICT (evaluation, derivation) DO NOTHING
RETURNING derivation
"#,
        params = [NewUuids(64), DerivationIds(64), SharedBuildIds(64), EvaluationId, Now];

    ENTRY_POINT_INSERT = r#"
INSERT INTO entry_point
    (id, task, evaluation, derivation, eval, created_at, repo_check_id, dep_counts_version, dep_counts_computed_at, licenses, exec)
SELECT e.id, $6, $7, e.derivation, e.eval, $8, NULL, NULL, NULL, e.licenses, NULLIF(e.exec, 'null'::jsonb)
FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::jsonb[], $5::jsonb[]) AS e(id, derivation, eval, licenses, exec)
ON CONFLICT (evaluation, eval) DO NOTHING
RETURNING id
"#,
        params = [
            NewUuids(64), DerivationIds(64), Texts("packages.x86_64-linux.hello", 64),
            Texts("[]", 64), Texts("null", 64), TaskId, EvaluationId, Now,
        ];

    RENAME_IMPORT_ON_HASH_CONFLICT = r#"
UPDATE entry_point listed
SET eval = listed.eval || '-' || left(d.hash, 8)
FROM unnest($2::text[], $3::text[]) AS import(hash, eval), derivation d
WHERE listed.evaluation = $1
  AND listed.eval = import.eval
  AND d.id = listed.derivation
  AND d.ifd
  AND d.hash COLLATE "C" > import.hash
"#,
        params = [EvaluationId, DerivationHashes(64), Texts("other.x86_64-linux.source", 64)];

    ENTRY_POINT_INSERT_HASH_SUFFIX = r#"
INSERT INTO entry_point (id, task, evaluation, derivation, eval, created_at)
SELECT e.id, $5, $6, e.derivation, e.eval || '-' || left(e.hash, 8), $7
FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::text[]) AS e(id, derivation, hash, eval)
WHERE NOT EXISTS (
    SELECT 1 FROM entry_point known
    WHERE known.evaluation = $6 AND known.eval = e.eval AND known.derivation = e.derivation
)
ON CONFLICT (evaluation, eval) DO NOTHING
"#,
        params = [
            NewUuids(64), DerivationIds(64), DerivationHashes(64),
            Texts("other.x86_64-linux.source", 64), TaskId, EvaluationId, Now,
        ];

    INPUT_SOURCE_INSERT = r#"
INSERT INTO derivation_input_source (derivation, hash, store_path, created_at)
SELECT s.derivation, s.hash, s.store_path, $4
FROM unnest($1::uuid[], $2::text[], $3::text[]) AS s(derivation, hash, store_path)
ON CONFLICT (derivation, hash) DO NOTHING
"#,
        params = [
            DerivationIds(64), Texts("0123456789abcdfghijklmnpqrsvwxyz", 64),
            Texts("0123456789abcdfghijklmnpqrsvwxyz-hello-1.0", 64), Now,
        ];

    INSERT_DERIVATION_TEXTS_RETURNING_IDS = r#"
INSERT INTO derivation_text (derivation, compressed_drv)
SELECT t.derivation, t.compressed_drv
FROM unnest($1::uuid[], $2::bytea[]) AS t(derivation, compressed_drv)
ON CONFLICT (derivation) DO UPDATE SET compressed_drv = EXCLUDED.compressed_drv
    WHERE derivation_text.compressed_drv <> EXCLUDED.compressed_drv
RETURNING derivation
"#,
        params = [DerivationIds(64), Blobs(64)];

    SYSTEM_REQUIREMENT_FEATURE_NAME_INSERT_IF_ABSENT = r#"
INSERT INTO system_requirement (id, name, kind)
SELECT f.id, f.name, 'feature'
FROM unnest($1::uuid[], $2::text[]) AS f(id, name)
ON CONFLICT (name, kind) DO NOTHING
"#,
        params = [NewUuids(64), Texts("kvm", 64)];

    DERIVATION_FEATURE_INSERT_SQL = r#"
INSERT INTO derivation_feature (id, derivation, feature)
SELECT l.id, l.derivation, f.id
FROM unnest($1::uuid[], $2::uuid[], $3::text[]) AS l(id, derivation, name)
JOIN system_requirement f ON f.name = l.name AND f.kind = 'feature'
ON CONFLICT (derivation, feature) DO NOTHING
"#,
        params = [NewUuids(64), DerivationIds(64), Texts("kvm", 64)];

    PERSIST_NARINFO = r#"
UPDATE derivation_output o SET
    external_url = h.external_url, verified_by_upstream = h.verified_by_upstream,
    nar_hash = h.nar_hash, file_hash = h.file_hash, file_size = h.file_size,
    references_list = h.references_list, deriver = h.deriver,
    nar_size = COALESCE(o.nar_size, h.nar_size), ca = COALESCE(o.ca, h.ca)
FROM jsonb_to_recordset($1::jsonb) AS h(
    id uuid, external_url text, verified_by_upstream uuid, nar_hash text, file_hash text,
    file_size bigint, references_list text, deriver text, nar_size bigint, ca text)
WHERE o.id = h.id
  AND NOT (
    o.external_url IS NOT NULL
    AND EXISTS (SELECT 1 FROM cache_upstream held
                WHERE held.id = o.verified_by_upstream AND held.active AND held.never_copy_to_cache)
  )
"#,
        params = [Text(r#"[{"id": "00000000-0000-0000-0000-000000000000", "nar_size": 5}]"#)];

    MARK_IFD = "UPDATE derivation SET ifd = true WHERE hash = ANY($1::text[]) AND NOT ifd",
        params = [DerivationHashes(64)];

    FILL_STORED_HASH_MODULO_AND_FIND_DIFFERING_HASHES = r#"
WITH derivation_hash_and_serialized_hash_input_rows AS (
    SELECT * FROM unnest($1::text[], $2::text[]) AS c(hash, value)
), updated_derivation_rows_with_verified_hash_modulo AS (
    UPDATE derivation d SET serialized_derivation_hash_for_dependent_output_paths = c.value
    FROM derivation_hash_and_serialized_hash_input_rows c
    WHERE d.hash = c.hash AND d.serialized_derivation_hash_for_dependent_output_paths IS NULL
    RETURNING d.hash
)
SELECT d.hash FROM derivation d JOIN derivation_hash_and_serialized_hash_input_rows c ON c.hash = d.hash
WHERE d.serialized_derivation_hash_for_dependent_output_paths <> c.value
"#,
        params = [DerivationHashes(64), Texts("drv:sha256:00", 64)];
}

gradient_db::sql_fn! {
    INSERT_DERIVATION_TEXT_PRODUCER = || format!(r#"
INSERT INTO derivation_text_producer (derivation, worker_registration, team_worker, writable_cache_uuids)
SELECT p.derivation,
       nullif(p.worker_registration, '00000000-0000-0000-0000-000000000000'), nullif(p.team_worker, '00000000-0000-0000-0000-000000000000'),
       coalesce(writable.caches, '{{}}')
FROM unnest($1::uuid[], $2::uuid[], $3::uuid[], $4::uuid[])
    AS p(derivation, project, worker_registration, team_worker)
LEFT JOIN (SELECT subscription.project, array_agg(subscription.cache) AS caches
           FROM project_cache subscription
           WHERE subscription.project = ANY($2::uuid[]) AND {writing}
           GROUP BY subscription.project) writable ON writable.project = p.project
ORDER BY p.derivation
ON CONFLICT ON CONSTRAINT derivation_text_producer_unique DO UPDATE SET writable_cache_uuids =
    ARRAY(SELECT unnest(derivation_text_producer.writable_cache_uuids)
          UNION SELECT unnest(EXCLUDED.writable_cache_uuids))
    WHERE NOT derivation_text_producer.writable_cache_uuids @> EXCLUDED.writable_cache_uuids
"#, writing = writing_subscription("subscription")),
        params = [DerivationIds(64), RepeatedProjectIds(64), NewUuids(64), NewUuids(64)];

    FLIP_CACHE_AVAILABLE = flip_cache_available_sql,
        params = [DerivationIds(64), DerivationIds(64), Texts("dev", 64)];

    EARLIER_CACHE_MISSES = earlier_cache_misses_sql,
        params = [DerivationIds(64), EvaluationId];

    RENEW_OR_CLEAR_OLD_CACHE_MISSES = renew_or_clear_old_cache_misses_sql,
        params = [DerivationIds(64), Bools(true, 64), EvaluationId],
        tier = Hot,
        budget = gradient_db::sql::Budget::hot().buffers(4_000)
            .because("This statement can update at most 64 builds and their index entries. The statement read about 2,300 buffers on an instance that already contained an evaluation with 44,000 builds.");

    MARK_PROBED = mark_probed_sql,
        params = [DerivationIds(64)];

    WAITING_INPUTS = waiting_inputs_sql,
        params = [DerivationIds(64)],
        tier = Bulk;

    SELECT_DERIVATION_OUTPUT_IDS_WITH_TRUSTED_CONTENT_VARIANT_FOR_ALL_LIVE_PROJECTS_ON_SHARED_BUILD =
        select_outputs_trusted_by_projects_with_live_jobs_sql,
        params = [DerivationIds(64)],
        tier = Hot,
        budget = gradient_db::sql::Budget::hot().buffers(4_000).amplification(150)
            .because("Each live build job in the derivation process can trigger the trust check for its project. \
                      The statement read 3758 buffers on an amplified dump with 1000 unfinished evaluations. \
                      The end-to-end gate measured 107 rows scanned for each returned row. \
                      Every output hash can have several stored copies. \
                      The check must rank those copies.");
}

fn select_outputs_trusted_by_projects_with_live_jobs_sql() -> String {
    format!(
        "SELECT output.id FROM derivation_output output \
         JOIN derivation_build reader_build ON reader_build.derivation = output.derivation \
         WHERE output.derivation = ANY($1::uuid[]) AND output.hash IS NOT NULL \
           AND EXISTS ({trusted})",
        trusted = gradient_db::store_path_content_variant_reader_choice::select_best_stored_copy_for_own_build_outputs_trusted_by_all_projects_with_live_jobs_excluding_direct_use(
            "output.hash",
            "reader_build",
        ),
    )
}

async fn cached_output_ids_trusted_by_live_project_jobs<C: ConnectionTrait>(
    db: &C,
    outputs: &[MDerivationOutput],
) -> Result<HashSet<DerivationOutputId>> {
    let mut derivations: Vec<uuid::Uuid> =
        outputs.iter().map(|o| o.derivation.into_inner()).collect();
    derivations.sort_unstable();
    derivations.dedup();
    let mut trusted = HashSet::new();
    for chunk in derivations.chunks(gradient_db::IN_CHUNK_SIZE) {
        let rows = db
            .query_all_raw(
                SELECT_DERIVATION_OUTPUT_IDS_WITH_TRUSTED_CONTENT_VARIANT_FOR_ALL_LIVE_PROJECTS_ON_SHARED_BUILD
                    .bind([chunk.to_vec().into()]),
            )
            .await
            .context("Find the outputs held by the cache in the variants that the shared build can trust.")?;
        trusted.extend(
            rows.iter()
                .filter_map(|r| r.try_get::<uuid::Uuid>("", "id").ok())
                .map(DerivationOutputId::new),
        );
    }
    Ok(trusted)
}

fn waiting_input_predicate(alias: &str) -> String {
    format!("({alias}.wanted AND {alias}.probed AND NOT {alias}.cache_available)")
}

fn waiting_inputs_sql() -> String {
    format!(
        "WITH batch_dependency AS MATERIALIZED ( \
           SELECT DISTINCT e.dependency FROM derivation_dependency e \
           WHERE e.derivation = ANY($1::uuid[])) \
         SELECT bd.dependency AS derivation FROM batch_dependency bd \
         JOIN derivation_build db ON db.derivation = bd.dependency \
         WHERE {predicate} \
         ORDER BY 1",
        predicate = waiting_input_predicate("db"),
    )
}

fn earlier_cache_miss_predicate(evaluation_param: &str) -> String {
    format!(
        "({droppable} AND db.probed_at < \
          (SELECT ev.created_at FROM evaluation ev WHERE ev.id = {evaluation_param}))",
        droppable = gradient_db::graph::predicates::cache_miss_can_be_dropped("db"),
    )
}

fn earlier_cache_misses_sql() -> String {
    format!(
        "SELECT db.derivation FROM derivation_build db \
         WHERE db.derivation = ANY($1::uuid[]) AND {earlier_miss}",
        earlier_miss = earlier_cache_miss_predicate("$2"),
    )
}

fn renew_or_clear_old_cache_misses_sql() -> String {
    format!(
        "WITH without_upstream_cache AS MATERIALIZED ({builds_without_upstream_cache}), \
         batch AS MATERIALIZED ( \
           SELECT given.derivation, given.newly_recorded, \
                  given.derivation IN (SELECT derivation FROM without_upstream_cache) \
                    AS no_upstream_cache \
           FROM unnest($1::uuid[], $2::bool[]) AS given(derivation, newly_recorded)) \
         UPDATE derivation_build db SET \
         probed = batch.no_upstream_cache OR db.wanted, \
         probed_at = CASE WHEN batch.no_upstream_cache THEN now() AT TIME ZONE 'UTC' END, \
         updated_at = (now() AT TIME ZONE 'UTC') \
         FROM batch \
         WHERE db.derivation = batch.derivation \
           AND ({earlier_miss} \
                OR (batch.newly_recorded AND (NOT db.probed OR {withdrawn}) \
                    AND batch.no_upstream_cache)) \
         RETURNING db.derivation, db.probed_at IS NOT NULL AS answered",
        builds_without_upstream_cache = builds_without_upstream_cache_sql(),
        earlier_miss = earlier_cache_miss_predicate("$3"),
        withdrawn = gradient_db::graph::predicates::probe_answer_withdrawn("db"),
    )
}

fn builds_without_upstream_cache_sql() -> String {
    format!(
        "SELECT db.derivation FROM derivation_build db \
         WHERE db.derivation = ANY($1::uuid[]) \
           AND EXISTS (SELECT 1 FROM derivation w WHERE w.id = db.derivation AND w.inputs_recorded) \
           AND EXISTS (SELECT 1 FROM derivation_output o WHERE o.derivation = db.derivation) \
           AND EXISTS (SELECT 1 FROM build_job own \
                       WHERE own.derivation = db.derivation AND own.evaluation = $3 OFFSET 0) \
           AND NOT EXISTS (SELECT 1 FROM build_job bj \
                           JOIN evaluation ev ON ev.id = bj.evaluation \
                           LEFT JOIN task t ON t.id = ev.task \
                           WHERE bj.derivation = db.derivation \
                             AND (t.id IS NULL OR {upstream}))",
        upstream =
            gradient_db::caches::upstream::sql_project_has_usable_upstream_cache("t.project"),
    )
}

fn mark_probed_sql() -> String {
    format!(
        "UPDATE derivation_build db \
         SET probed = true, probed_at = (now() AT TIME ZONE 'UTC'), \
             updated_at = (now() AT TIME ZONE 'UTC') \
         WHERE db.derivation = ANY($1::uuid[]) AND (NOT db.probed OR {withdrawn}) \
           AND EXISTS (SELECT 1 FROM derivation w WHERE w.id = db.derivation AND w.inputs_recorded) \
           AND EXISTS (SELECT 1 FROM derivation_output o WHERE o.derivation = db.derivation) \
         RETURNING db.derivation",
        withdrawn = gradient_db::graph::predicates::probe_answer_withdrawn("db"),
    )
}

fn flip_cache_available_sql() -> String {
    format!(
        "UPDATE derivation_build db SET cache_available = true, \
         unneeded_outputs = coalesce((SELECT array_agg(u.name ORDER BY u.name) \
                                      FROM unnest($2::uuid[], $3::text[]) AS u(derivation, name) \
                                      WHERE u.derivation = db.derivation), '{{}}'), \
         updated_at = (now() AT TIME ZONE 'UTC') \
         WHERE db.derivation = ANY($1::uuid[]) AND NOT db.cache_available \
           AND db.status NOT IN ({terminal_success}) \
         RETURNING db.derivation, \
                   db.unneeded_outputs <> '{{}}' AND NOT {present_before} AS freshly_present",
        terminal_success = gradient_db::sql::status::build_in(&BuildStatus::TERMINAL_SUCCESS),
        present_before = gradient_db::graph::predicates::present_predicate("old"),
    )
}

#[derive(Default)]
struct EarlierCacheMisses {
    answered: Vec<DerivationId>,
    cleared: Vec<DerivationId>,
}

fn sorted_unique_ids(mut derivations: Vec<DerivationId>) -> Vec<DerivationId> {
    derivations.sort_unstable();
    derivations.dedup();
    derivations
}

struct Resolved {
    by_path: HashMap<String, DerivationId>,
    by_hash: HashMap<String, DerivationId>,
}

#[derive(Default)]
struct EdgeOutputs(BTreeMap<(DerivationId, DerivationId), Option<Vec<String>>>);

impl EdgeOutputs {
    fn add(
        &mut self,
        derivation: DerivationId,
        dependency: DerivationId,
        named: Option<&Vec<String>>,
    ) {
        let named = named.filter(|names| !names.is_empty()).cloned();
        self.0
            .entry((derivation, dependency))
            .and_modify(|known| *known = merged_outputs(known.take(), named.clone()))
            .or_insert(named);
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn into_columns(self) -> [sea_orm::Value; 3] {
        let mut from: Vec<uuid::Uuid> = Vec::with_capacity(self.0.len());
        let mut to: Vec<uuid::Uuid> = Vec::with_capacity(self.0.len());
        let mut outputs: Vec<String> = Vec::with_capacity(self.0.len());
        for ((derivation, dependency), named) in self.0 {
            from.push(derivation.into_inner());
            to.push(dependency.into_inner());
            outputs.push(named.map(|names| names.join(" ")).unwrap_or_default());
        }

        [from.into(), to.into(), outputs.into()]
    }
}

fn merged_outputs(known: Option<Vec<String>>, named: Option<Vec<String>>) -> Option<Vec<String>> {
    let (mut known, named) = (known?, named?);
    for name in named {
        if !known.contains(&name) {
            known.push(name);
        }
    }

    Some(known)
}

struct BatchWriter<'a> {
    ctx: &'a DbContext,
    evaluation_id: EvaluationId,
}

impl BatchWriter<'_> {
    fn db(&self) -> &WorkerDb {
        &self.ctx.worker_db
    }

    fn txn(&self) -> Result<&sea_orm::DatabaseTransaction> {
        self.db()
            .as_transaction()
            .context("a batch is written inside the graph writer's transaction")
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn upsert_walked(&self, derivations: &[DiscoveredDerivation]) -> Result<HashSet<String>> {
        let mut seen = HashSet::new();
        let mut ids: Vec<uuid::Uuid> = Vec::new();
        let mut hashes: Vec<String> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        let mut architectures: Vec<String> = Vec::new();
        let mut pnames: Vec<String> = Vec::new();
        let mut prefer_local: Vec<bool> = Vec::new();
        let mut fixed_output: Vec<bool> = Vec::new();
        let mut allow_substitutes: Vec<bool> = Vec::new();
        let mut input_counts: Vec<i32> = Vec::new();
        let mut timeouts: Vec<i64> = Vec::new();
        let mut silents: Vec<i64> = Vec::new();
        for d in derivations {
            let (hash, name) = drv_hash_name(&d.drv_path).ok_or_else(|| {
                anyhow!(
                    "reported derivation is not a derivation path: {}",
                    d.drv_path
                )
            })?;
            if !seen.insert(hash.clone()) {
                continue;
            }

            ids.push(DerivationId::now_v7().into_inner());
            hashes.push(hash);
            names.push(name);
            architectures.push(d.architecture.clone());
            pnames.push(d.pname.clone().unwrap_or_default());
            prefer_local.push(d.prefer_local_build);
            fixed_output.push(d.is_fixed_output);
            allow_substitutes.push(d.allow_substitutes);
            input_counts.push(
                i32::try_from(d.dependencies.iter().collect::<HashSet<_>>().len())
                    .unwrap_or(i32::MAX),
            );
            timeouts.push(
                d.timeout_secs
                    .map_or(0, |v| i64::try_from(v).unwrap_or(i64::MAX)),
            );
            silents.push(
                d.max_silent_secs
                    .map_or(0, |v| i64::try_from(v).unwrap_or(i64::MAX)),
            );
        }

        if hashes.is_empty() {
            return Ok(HashSet::new());
        }

        let rows = self
            .db()
            .query_all_raw(WALKED_UPSERT.bind([
                ids.into(),
                hashes.into(),
                names.into(),
                architectures.into(),
                pnames.into(),
                prefer_local.into(),
                fixed_output.into(),
                allow_substitutes.into(),
                input_counts.into(),
                Value::ChronoDateTime(Some(gradient_types::now())),
                timeouts.into(),
                silents.into(),
            ]))
            .await
            .context("upsert walked derivations")?;

        Ok(rows
            .into_iter()
            .filter_map(|r| r.try_get::<String>("", "hash").ok())
            .collect())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn store_serialized_derivation_hash_for_dependent_output_paths_rejecting_conflicts(
        &self,
        derivations: &[EvaluationBatchDerivation],
    ) -> Result<()> {
        let (hashes, values): (Vec<String>, Vec<String>) = derivations
            .iter()
            .filter_map(|d| {
                let value = d.closure_checked_hash_modulo.as_ref()?;
                let (hash, _) = drv_hash_name(
                    d.store_path_verified_derivation_record
                        .derivation_file_store_path(),
                )?;
                Some((hash, value.as_str().to_owned()))
            })
            .unzip();
        if hashes.is_empty() {
            return Ok(());
        }

        let derivation_hashes_with_mismatched_stored_hash_modulo: Vec<String> = self
            .db()
            .query_all_raw(
                FILL_STORED_HASH_MODULO_AND_FIND_DIFFERING_HASHES
                    .bind([hashes.into(), values.into()]),
            )
            .await
            .context("fill the stored hash modulo of verified derivations")?
            .into_iter()
            .filter_map(|r| r.try_get::<String>("", "hash").ok())
            .collect();
        if !derivation_hashes_with_mismatched_stored_hash_modulo.is_empty() {
            let hashes = derivation_hashes_with_mismatched_stored_hash_modulo.join(", ");
            error!(%hashes, evaluation = %self.evaluation_id, "The hash modulo stored for {hashes} does not match the hash modulo computed from the validated derivation file.");
            return Err(anyhow!(
                "The hash modulo stored for {hashes} does not match the hash modulo computed from the validated derivation file."
            ));
        }
        Ok(())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn mark_imported(&self, derivations: &[DiscoveredDerivation]) -> Result<()> {
        let hashes: Vec<String> = derivations
            .iter()
            .filter(|d| d.ifd)
            .filter_map(|d| drv_hash_name(&d.drv_path).map(|(hash, _)| hash))
            .collect();
        if hashes.is_empty() {
            return Ok(());
        }

        self.db()
            .execute_raw(MARK_IFD.bind([hashes.into()]))
            .await
            .context("mark imported derivations")?;

        Ok(())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn insert_stubs(&self, derivations: &[DiscoveredDerivation]) -> Result<()> {
        let walked: HashSet<&str> = derivations.iter().map(|d| d.drv_path.as_str()).collect();
        let mut seen = HashSet::new();
        let mut ids: Vec<uuid::Uuid> = Vec::new();
        let mut hashes: Vec<String> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for d in derivations {
            for dep in &d.dependencies {
                if walked.contains(dep.as_str()) {
                    continue;
                }

                let (hash, name) = drv_hash_name(dep).ok_or_else(|| {
                    anyhow!(
                        "derivation {} depends on {dep}, which is not a derivation path",
                        d.drv_path
                    )
                })?;
                if !seen.insert(hash.clone()) {
                    continue;
                }

                ids.push(DerivationId::now_v7().into_inner());
                hashes.push(hash);
                names.push(name);
            }
        }

        if hashes.is_empty() {
            return Ok(());
        }

        self.db()
            .execute_raw(STUB_INSERT.bind([
                ids.into(),
                hashes.into(),
                names.into(),
                Value::ChronoDateTime(Some(gradient_types::now())),
            ]))
            .await
            .context("insert dependency stubs")?;

        Ok(())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn resolve_ids(&self, derivations: &[DiscoveredDerivation]) -> Result<Resolved> {
        let paths: HashSet<&str> = derivations
            .iter()
            .flat_map(|d| {
                std::iter::once(d.drv_path.as_str())
                    .chain(d.dependencies.iter().map(String::as_str))
            })
            .collect();
        let hashes: Vec<String> = paths
            .iter()
            .filter_map(|p| drv_hash_name(p).map(|(h, _)| h))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let mut by_hash: HashMap<String, DerivationId> = HashMap::new();
        for chunk in hashes.chunks(gradient_db::IN_CHUNK_SIZE) {
            let rows = self
                .db()
                .query_all_raw(RESOLVE_IDS.bind([chunk.to_vec().into()]))
                .await
                .context("resolve derivation ids")?;
            for r in rows {
                if let (Ok(id), Ok(hash)) = (
                    r.try_get::<uuid::Uuid>("", "id"),
                    r.try_get::<String>("", "hash"),
                ) {
                    by_hash.insert(hash, DerivationId::new(id));
                }
            }
        }

        let by_path = paths
            .into_iter()
            .filter_map(|p| {
                let (hash, _) = drv_hash_name(p)?;
                by_hash.get(&hash).map(|id| (p.to_owned(), *id))
            })
            .collect();

        Ok(Resolved { by_path, by_hash })
    }

    #[tracing::instrument(level = "debug", skip_all, fields(entry_points = entry_points.len()))]
    async fn resolve_entry_points(
        &self,
        entry_points: &[DiscoveredDerivation],
        ids: &mut HashMap<String, DerivationId>,
    ) -> Result<Vec<DiscoveredDerivation>> {
        let hashes: HashSet<String> = entry_points
            .iter()
            .filter_map(|d| drv_hash_name(&d.drv_path).map(|(hash, _)| hash))
            .collect();
        if hashes.is_empty() {
            return Ok(Vec::new());
        }

        let complete: HashMap<(String, String), CompleteDerivation> =
            load_complete_derivations(self.db(), hashes.into_iter().collect())
                .await
                .context("load the derivations of known entry points")?
                .into_iter()
                .map(|d| ((d.hash.clone(), d.name.clone()), d))
                .collect();
        let mut resolved = Vec::with_capacity(entry_points.len());
        for entry_point in entry_points {
            let Some(found) =
                drv_hash_name(&entry_point.drv_path).and_then(|name| complete.get(&name))
            else {
                debug!(evaluation = %self.evaluation_id, drv = %entry_point.drv_path, "known entry point is not completely recorded any more");
                continue;
            };
            if entry_point.ifd && !found.built_output_stored {
                debug!(evaluation = %self.evaluation_id, drv = %entry_point.drv_path, "the output of an import from an earlier evaluation is not stored any more");
                continue;
            }
            ids.insert(entry_point.drv_path.clone(), DerivationId::new(found.id));
            if !entry_point.ifd {
                ids.extend(
                    found
                        .dependencies
                        .iter()
                        .cloned()
                        .zip(found.dependency_ids.iter().copied().map(DerivationId::new)),
                );
            }
            resolved.push(DiscoveredDerivation {
                architecture: found.architecture.clone(),
                outputs: found
                    .outputs
                    .iter()
                    .map(|path| DerivationOutput {
                        name: String::new(),
                        path: path.clone(),
                    })
                    .collect(),
                dependencies: found.dependencies.clone(),
                ..entry_point.clone()
            });
        }

        Ok(resolved)
    }

    /// Re-asserting the full declared set on every walk is the only repair for a lost edge.
    /// Both inserts are conflict-guarded no-ops on a record already written.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn insert_records(
        &self,
        derivations: &[DiscoveredDerivation],
        ids: &HashMap<String, DerivationId>,
    ) -> Result<Vec<DerivationId>> {
        let mut output_ids: Vec<uuid::Uuid> = Vec::new();
        let mut output_derivations: Vec<uuid::Uuid> = Vec::new();
        let mut output_names: Vec<String> = Vec::new();
        let mut output_hashes: Vec<String> = Vec::new();
        let mut output_packages: Vec<String> = Vec::new();
        let mut output_paths_known_after_build: Vec<bool> = Vec::new();
        let mut edges = EdgeOutputs::default();
        for d in derivations {
            let Some(&id) = ids.get(&d.drv_path) else {
                continue;
            };
            for output in &d.outputs {
                let (hash, package) = output_hash_name(&output.path).unwrap_or_default();
                output_ids.push(DerivationOutputId::now_v7().into_inner());
                output_derivations.push(id.into_inner());
                output_names.push(output.name.clone());
                output_hashes.push(hash);
                output_packages.push(package);
                output_paths_known_after_build.push(output.path.is_empty());
            }

            for (at, dep) in d.dependencies.iter().enumerate() {
                if let Some(&dep_id) = ids.get(dep) {
                    edges.add(id, dep_id, d.dependency_outputs.get(at));
                }
            }
        }

        if !output_ids.is_empty() {
            self.db()
                .execute_raw(OUTPUT_INSERT.bind([
                    output_ids.into(),
                    output_derivations.into(),
                    output_names.into(),
                    output_hashes.into(),
                    output_packages.into(),
                    output_paths_known_after_build.into(),
                    Value::ChronoDateTime(Some(gradient_types::now())),
                ]))
                .await
                .context("insert derivation outputs")?;
        }

        if edges.is_empty() {
            return Ok(Vec::new());
        }

        let grew = self
            .db()
            .query_all_raw(EDGE_INSERT.bind(edges.into_columns()))
            .await
            .context("insert dependency edges")?;

        let mut grown: Vec<DerivationId> = grew
            .iter()
            .filter_map(|r| r.try_get::<uuid::Uuid>("", "derivation").ok())
            .map(DerivationId::new)
            .collect();
        grown.sort_unstable();
        grown.dedup();

        Ok(grown)
    }

    fn add_to_dependency_graph(
        &self,
        derivations: &[DiscoveredDerivation],
        ids: &HashMap<String, DerivationId>,
    ) {
        let recorded: Vec<EvaluationDerivation> = derivations
            .iter()
            .filter_map(|d| {
                let id = *ids.get(&d.drv_path)?;
                let (hash, name) = drv_hash_name(&d.drv_path)?;
                Some(EvaluationDerivation {
                    id,
                    hash,
                    name,
                    drv_file_reported: true,
                    build_dependency_ids: d
                        .dependencies
                        .iter()
                        .map(|dependency| ids.get(dependency).copied())
                        .collect::<Option<_>>()?,
                })
            })
            .collect();
        self.ctx
            .memory
            .derivation_dependencies
            .add_derivations(Some(self.evaluation_id), &recorded);
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn record_walk_completeness(
        &self,
        resolved: &Resolved,
        newly_walked: &HashSet<String>,
        grew: &[DerivationId],
    ) -> Result<()> {
        let walked: Vec<DerivationId> = newly_walked
            .iter()
            .filter_map(|h| resolved.by_hash.get(h).copied())
            .collect();
        if walked.is_empty() && grew.is_empty() {
            return Ok(());
        }

        gradient_db::graph::walk_completeness::seed_walk_completeness(self.txn()?, &walked, grew)
            .await
            .context("seed unrecorded_input_closure_count")?;

        Ok(())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn stored_derivations(
        &self,
        derivations: &[DiscoveredDerivation],
        ids: &HashMap<String, DerivationId>,
    ) -> Result<HashSet<DerivationId>> {
        let outputs_by_drv: Vec<(DerivationId, Vec<String>)> = derivations
            .iter()
            .filter_map(|d| {
                let hashes: Vec<String> = d
                    .outputs
                    .iter()
                    .filter_map(|o| StorePath::parse_stored(&o.path).ok())
                    .map(|sp| sp.hash().to_owned())
                    .collect();
                ids.get(&d.drv_path)
                    .filter(|_| !hashes.is_empty())
                    .map(|id| (*id, hashes))
            })
            .collect();
        let all_hashes: Vec<String> = outputs_by_drv
            .iter()
            .flat_map(|(_, hashes)| hashes.iter().cloned())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        let db = self.db();
        let evaluation = self.evaluation_id;
        let complete: HashSet<String> =
            gradient_db::fetch_in_chunks(&all_hashes, |chunk| async move {
                gradient_db::graph::runtime_can_start::complete_output_hashes(
                    db, evaluation, &chunk,
                )
                .await
            })
            .await
            .context("look up the batch's complete outputs")?
            .into_iter()
            .collect();

        Ok(outputs_by_drv
            .into_iter()
            .filter(|(_, hashes)| hashes.iter().all(|h| complete.contains(h)))
            .map(|(id, _)| id)
            .collect())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn resolve_shared_builds(
        &self,
        ids: &HashMap<String, DerivationId>,
        stored: &HashSet<DerivationId>,
    ) -> Result<Vec<DerivationId>> {
        let now = gradient_types::now();
        let mut all_ids: Vec<DerivationId> = ids.values().copied().collect();
        all_ids.sort_unstable();
        all_ids.dedup();
        if all_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut build_ids: Vec<uuid::Uuid> = Vec::with_capacity(all_ids.len());
        let mut build_derivations: Vec<uuid::Uuid> = Vec::with_capacity(all_ids.len());
        let mut build_statuses: Vec<i32> = Vec::with_capacity(all_ids.len());
        let mut build_substituted: Vec<bool> = Vec::with_capacity(all_ids.len());
        for &drv_id in &all_ids {
            let status = if stored.contains(&drv_id) {
                BuildStatus::Substituted
            } else {
                BuildStatus::Created
            };
            build_ids.push(DerivationBuildId::now_v7().into_inner());
            build_derivations.push(drv_id.into_inner());
            build_statuses.push(status.to_value());
            build_substituted.push(status == BuildStatus::Substituted);
        }

        self.db()
            .execute_raw(SHARED_BUILD_INSERT.bind([
                build_ids.into(),
                build_derivations.clone().into(),
                build_statuses.into(),
                build_substituted.into(),
                Value::ChronoDateTime(Some(now)),
            ]))
            .await
            .context("upsert shared builds")?;

        let db = self.db();
        let shared_build_by_drv: HashMap<DerivationId, DerivationBuildId> = db
            .query_all_raw(SHARED_BUILD_IDS_OF_DERIVATIONS.bind([build_derivations.into()]))
            .await
            .context("read the shared builds of the batch")?
            .into_iter()
            .map(|r| {
                Ok((
                    DerivationId::new(r.try_get::<uuid::Uuid>("", "derivation")?),
                    DerivationBuildId::new(r.try_get::<uuid::Uuid>("", "id")?),
                ))
            })
            .collect::<std::result::Result<_, sea_orm::DbErr>>()
            .context("decode the shared builds of the batch")?;

        let mut job_ids: Vec<uuid::Uuid> = Vec::with_capacity(all_ids.len());
        let mut job_derivations: Vec<uuid::Uuid> = Vec::with_capacity(all_ids.len());
        let mut job_shared_builds: Vec<uuid::Uuid> = Vec::with_capacity(all_ids.len());
        for drv_id in &all_ids {
            if let Some(shared_build_id) = shared_build_by_drv.get(drv_id) {
                job_ids.push(gradient_types::ids::BuildJobId::now_v7().into_inner());
                job_derivations.push(drv_id.into_inner());
                job_shared_builds.push(shared_build_id.into_inner());
            }
        }

        let mut inserted_derivations = Vec::new();
        if !job_ids.is_empty() {
            let rows = db
                .query_all_raw(BUILD_JOB_INSERT.bind([
                    job_ids.into(),
                    job_derivations.into(),
                    job_shared_builds.into(),
                    self.evaluation_id.into_inner().into(),
                    Value::ChronoDateTime(Some(now)),
                ]))
                .await
                .context("upsert build_job rows")?;
            for row in &rows {
                inserted_derivations.push(DerivationId::new(
                    row.try_get::<uuid::Uuid>("", "derivation")?,
                ));
            }
        }

        if !stored.is_empty() {
            let stored_ids: Vec<DerivationId> = stored.iter().copied().collect();
            let changes =
                gradient_db::graph::promotion::substitute_created_shared_builds(db, &stored_ids)
                    .await
                    .context("substitute created shared builds")?;
            gradient_db::status::emit_transition_effects(self.ctx, &changes).await?;
        }

        Ok(inserted_derivations)
    }

    /// The un-promote is covering a row the stale-low ripple queued and the seed raised again.
    /// Only the net transition committed and only the net transition may fan out.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn advance_can_start(
        &self,
        seed_lock: &gradient_db::graph::can_start::SeedLock<'_>,
        seeded: &[DerivationId],
    ) -> Result<()> {
        if seeded.is_empty() {
            return Ok(());
        }

        let txn = self.txn()?;
        let fetchable = gradient_db::graph::can_start::became_fetchable(seed_lock)
            .await
            .context("advance fetchable shared builds")?;
        self.ctx
            .request_parent_build_checks_for_dependency_derivations_with_fetchable_outputs(
                fetchable.marked,
                fetchable.parents_still_blocked,
            );
        let mut changes = fetchable.changes;
        gradient_db::graph::can_start::seed_blocking_deps(seed_lock)
            .await
            .context("seed blocking_deps")?;
        changes.extend(
            gradient_db::graph::can_start::promote(txn, seeded)
                .await
                .context("promote the batch's shared builds")?,
        );
        changes.extend(
            gradient_db::graph::can_start::unpromote_ungated(txn, seeded)
                .await
                .context("settle the queue against the seeded counts")?,
        );
        let net = gradient_db::status::collapse_transitions(changes);
        Ok(gradient_db::status::emit_transition_effects(self.ctx, &net).await?)
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn adopt_references(
        &self,
        resolved: &Resolved,
        newly_walked: &HashSet<String>,
    ) -> Result<Vec<DerivationId>> {
        let walked: Vec<DerivationId> = newly_walked
            .iter()
            .filter_map(|h| resolved.by_hash.get(h).copied())
            .collect();
        if walked.is_empty() {
            return Ok(Vec::new());
        }

        let txn = self.txn()?;
        let produced =
            gradient_db::graph::store_path_references::fetch_derivation_output_hashes(txn, &walked)
                .await?;
        let wanted_by =
            gradient_db::graph::store_path_references::select_derivations_referencing_hashes(
                txn, &produced,
            )
            .await
            .context("find the derivations that reference outputs of newly recorded derivations")?;
        let mut changes = Vec::new();
        if !wanted_by.is_empty() {
            debug!(
                wanted_by = wanted_by.len(),
                "newly recorded derivations produce paths that other derivations reference"
            );
            changes = gradient_db::graph::can_start::update_and_settle_need(txn, &wanted_by)
                .await?
                .changes;
        }
        let seed_lock =
            gradient_db::graph::can_start::lock_seed_shared_builds(txn, &wanted_by).await?;
        let seeded =
            gradient_db::graph::runtime_can_start::seed_runtime_deps(&seed_lock, &[], &produced)
                .await?;
        changes.extend(seeded.build_status_transitions);
        if !seeded.incomplete.is_empty() {
            let lock =
                gradient_db::graph::can_start::lock_shared_builds(txn, &seeded.incomplete).await?;
            changes.extend(gradient_db::graph::can_start::lost_fetchability(&lock).await?);
        }
        gradient_db::status::emit_transition_effects(self.ctx, &changes).await?;

        Ok(wanted_by)
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn finish_batch(
        &self,
        named: &[DerivationId],
        need_roots: Vec<DerivationId>,
        inserted_derivations: &[DerivationId],
        newly_cache_available: &[DerivationId],
    ) -> Result<Vec<DerivationId>> {
        let db = self.db();
        let settled = gradient_db::graph::can_start::gain_and_settle_need(
            db,
            &sorted_unique_ids(need_roots),
            inserted_derivations,
            newly_cache_available,
        )
        .await
        .context("settle what this batch needs built")?;
        let mut changes = settled.changes;
        let named = sorted_unique_ids([named, newly_cache_available].concat());
        changes.extend(
            gradient_db::graph::can_start::settle_created(db, &named)
                .await
                .context("settle the shared builds this batch left created")?,
        );
        gradient_db::status::emit_transition_effects(self.ctx, &changes).await?;

        Ok(settled.moved.gained)
    }

    async fn earlier_cache_misses(&self, named: &[DerivationId]) -> Result<Vec<DerivationId>> {
        let mut earlier = Vec::new();
        for chunk in named.chunks(gradient_db::IN_CHUNK_SIZE) {
            let ids: Vec<uuid::Uuid> = chunk.iter().map(|d| d.into_inner()).collect();
            let evaluation = Value::Uuid(Some(self.evaluation_id.into_inner()));
            let rows = self
                .db()
                .query_all_raw(EARLIER_CACHE_MISSES.bind([ids.into(), evaluation]))
                .await
                .context("find cache misses older than the current evaluation")?;
            for row in &rows {
                earlier.push(DerivationId::new(row.try_get("", "derivation")?));
            }
        }

        Ok(earlier)
    }

    /// A probe miss stays with the evaluation that asked. An upstream cache can gain the outputs
    /// before a later evaluation names the same shared build and a miss still answered would
    /// let the need of that evaluation descend below it before the probe asks again.
    async fn renew_or_clear_old_cache_misses(
        &self,
        unanswered: &[DerivationId],
        newly_recorded: &[DerivationId],
    ) -> Result<EarlierCacheMisses> {
        let newly_recorded: HashSet<&DerivationId> = newly_recorded.iter().collect();
        let mut misses = EarlierCacheMisses::default();
        for chunk in unanswered.chunks(gradient_db::IN_CHUNK_SIZE) {
            let ids: Vec<uuid::Uuid> = chunk.iter().map(|d| d.into_inner()).collect();
            let new: Vec<bool> = chunk.iter().map(|d| newly_recorded.contains(d)).collect();
            let rows = self
                .db()
                .query_all_raw(RENEW_OR_CLEAR_OLD_CACHE_MISSES.bind([
                    ids.into(),
                    new.into(),
                    Value::Uuid(Some(self.evaluation_id.into_inner())),
                ]))
                .await
                .context("respond to cache misses for the batch or clear them")?;
            for row in &rows {
                let derivation = DerivationId::new(row.try_get::<uuid::Uuid>("", "derivation")?);
                if row.try_get("", "answered")? {
                    misses.answered.push(derivation);
                } else {
                    misses.cleared.push(derivation);
                }
            }
        }

        let changes = gradient_db::graph::can_start::unpromote_ungated(self.db(), &misses.cleared)
            .await
            .context("hold back the shared builds whose miss the probe must confirm")?;
        gradient_db::status::emit_transition_effects(self.ctx, &changes).await?;

        Ok(misses)
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn persist_input_sources(
        &self,
        derivations: &[DiscoveredDerivation],
        drv_path_to_id: &HashMap<String, DerivationId>,
    ) -> Result<()> {
        let mut source_derivations: Vec<uuid::Uuid> = Vec::new();
        let mut source_hashes: Vec<String> = Vec::new();
        let mut source_store_paths: Vec<String> = Vec::new();
        let mut seen: HashSet<(DerivationId, String)> = HashSet::new();
        for d in derivations {
            let Some(&drv_id) = drv_path_to_id.get(&d.drv_path) else {
                continue;
            };

            for src in &d.input_sources {
                let Ok(store_path) = StorePath::parse_stored(src) else {
                    continue;
                };

                let hash = store_path.hash().to_owned();
                if !seen.insert((drv_id, hash.clone())) {
                    continue;
                }

                source_derivations.push(drv_id.into_inner());
                source_hashes.push(hash);
                source_store_paths.push(store_path.base());
            }
        }

        if source_derivations.is_empty() {
            return Ok(());
        }

        self.ctx
            .worker_db
            .execute_raw(INPUT_SOURCE_INSERT.bind([
                source_derivations.into(),
                source_hashes.into(),
                source_store_paths.into(),
                Value::ChronoDateTime(Some(gradient_types::now())),
            ]))
            .await
            .context("Insert the input sources of the derivations in a batch.")?;

        Ok(())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn persist_derivation_texts(
        &self,
        reported: &[EvaluationBatchDerivation],
        ids: &HashMap<String, DerivationId>,
    ) -> Result<Vec<DerivationId>> {
        let mut texts: BTreeMap<uuid::Uuid, Vec<u8>> = BTreeMap::new();
        let mut producers: BTreeSet<[uuid::Uuid; 4]> = BTreeSet::new();
        for entry in reported {
            let drv_path = entry
                .store_path_verified_derivation_record
                .derivation_file_store_path();
            let (Some(text), Some(id)) = (&entry.derivation_to_insert, ids.get(drv_path)) else {
                continue;
            };
            let id = id.into_inner();
            texts
                .entry(id)
                .or_insert_with(|| text.compressed_drv.clone());
            let project = text.project.into_inner();
            let ProvenWorkerCredentialIds {
                worker_registrations,
                team_worker,
            } = &text.credentials;
            let nil = uuid::Uuid::nil();
            let registrations = worker_registrations
                .iter()
                .map(|registration| [id, project, registration.into_inner(), nil]);
            let team_worker =
                team_worker.map(|team_worker| [id, project, nil, team_worker.into_inner()]);
            producers.extend(registrations.chain(team_worker));
        }
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        // The role setting can turn synchronous_commit off. An acknowledged batch must survive a crash, because the database has the only copy of the derivation text.
        self.txn()?
            .execute_unprepared("SET LOCAL synchronous_commit = on")
            .await?;
        let (text_ids, compressed_drvs): (Vec<uuid::Uuid>, Vec<Vec<u8>>) =
            texts.into_iter().unzip();
        let inserted = self
            .db()
            .query_all_raw(
                INSERT_DERIVATION_TEXTS_RETURNING_IDS
                    .bind([text_ids.into(), compressed_drvs.into()]),
            )
            .await
            .context("Insert the texts of the derivation files in a batch.")?;
        let column = |index: usize| -> Vec<uuid::Uuid> {
            producers.iter().map(|producer| producer[index]).collect()
        };
        self.db()
            .execute_raw(INSERT_DERIVATION_TEXT_PRODUCER.bind([
                column(0).into(),
                column(1).into(),
                column(2).into(),
                column(3).into(),
            ]))
            .await
            .context(
                "Insert the projects and workers that sent the derivation files in a batch.",
            )?;
        inserted
            .iter()
            .map(|row| Ok(row.try_get("", "derivation")?))
            .collect()
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn add_system_features(
        &self,
        derivations: &[DiscoveredDerivation],
        drv_path_to_id: &HashMap<String, DerivationId>,
    ) -> Result<()> {
        let mut derivation_feature_ids: Vec<uuid::Uuid> = Vec::new();
        let mut derivation_ids_for_feature_links: Vec<uuid::Uuid> = Vec::new();
        let mut feature_names_per_derivation_feature_link_row: Vec<String> = Vec::new();
        for d in derivations {
            let Some(&drv_id) = drv_path_to_id.get(&d.drv_path) else {
                continue;
            };
            for name in &d.required_features {
                derivation_feature_ids.push(DerivationFeatureId::now_v7().into_inner());
                derivation_ids_for_feature_links.push(drv_id.into_inner());
                feature_names_per_derivation_feature_link_row.push(name.clone());
            }
        }

        if derivation_feature_ids.is_empty() {
            return Ok(());
        }

        let required_system_feature_names: Vec<String> = BTreeSet::from_iter(
            feature_names_per_derivation_feature_link_row
                .iter()
                .cloned(),
        )
        .into_iter()
        .collect();
        let new_uuid_v7_ids_for_feature_names: Vec<uuid::Uuid> = required_system_feature_names
            .iter()
            .map(|_| FeatureId::now_v7().into_inner())
            .collect();

        self.db()
            .execute_raw(SYSTEM_REQUIREMENT_FEATURE_NAME_INSERT_IF_ABSENT.bind([
                new_uuid_v7_ids_for_feature_names.into(),
                required_system_feature_names.into(),
            ]))
            .await
            .context("insert system features")?;
        self.db()
            .execute_raw(DERIVATION_FEATURE_INSERT_SQL.bind([
                derivation_feature_ids.into(),
                derivation_ids_for_feature_links.into(),
                feature_names_per_derivation_feature_link_row.into(),
            ]))
            .await
            .context("link a derivation to a system feature")?;
        Ok(())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn claim_cached_outputs(&self, ids: &HashMap<String, DerivationId>) -> Result<()> {
        let mut jobs: Vec<DerivationId> = ids.values().copied().collect();
        jobs.sort_unstable();
        jobs.dedup();

        crate::claims::claim_reused_outputs(self.ctx, self.evaluation_id, &jobs)
            .await
            .context("claim the cached outputs of the batch's jobs")
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn record_eval_messages(&self, warnings: &[String], errors: &[String]) -> Result<()> {
        let messages: Vec<(MessageLevel, String)> = warnings
            .iter()
            .map(|warning| (MessageLevel::Warning, warning.clone()))
            .chain(
                errors
                    .iter()
                    .map(|error| (MessageLevel::Error, error.clone())),
            )
            .collect();
        insert_evaluation_messages(self.db(), self.evaluation_id, &messages, "nix-eval")
            .await
            .context("Recording of Evaluation Messages")
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn process_entry_points(
        &self,
        task_id: TaskId,
        derivations: &[DiscoveredDerivation],
        drv_path_to_id: &HashMap<String, DerivationId>,
    ) -> Result<(Vec<DerivationId>, usize)> {
        let now = gradient_types::now();
        let refused = self.refused_exec_attrs(task_id, derivations).await?;
        let mut exec_ids: HashSet<EntryPointId> = HashSet::new();

        let mut entry_point_drvs: Vec<DerivationId> = Vec::new();
        let mut entry_point_ids: Vec<uuid::Uuid> = Vec::new();
        let mut entry_point_derivations: Vec<uuid::Uuid> = Vec::new();
        let mut entry_point_attrs: Vec<String> = Vec::new();
        let mut entry_point_license_lists: Vec<sea_orm::JsonValue> = Vec::new();
        let mut entry_point_exec_specs: Vec<sea_orm::JsonValue> = Vec::new();

        for d in derivations {
            if d.attr.is_empty() || refused.contains(&d.attr) {
                continue;
            }

            if let Some(&drv_id) = drv_path_to_id.get(&d.drv_path) {
                let id = EntryPointId::now_v7();
                entry_point_drvs.push(drv_id);
                if d.exec.is_some() {
                    exec_ids.insert(id);
                }
                entry_point_ids.push(id.into_inner());
                entry_point_derivations.push(drv_id.into_inner());
                entry_point_attrs.push(d.attr.clone());
                entry_point_license_lists.push(
                    serde_json::to_value(entry_point_licenses(&d.licenses))
                        .context("encode the licenses of an entry point")?,
                );
                entry_point_exec_specs.push(entry_point_exec(d).unwrap_or_default());
            }
        }

        if entry_point_ids.is_empty() {
            return Ok((entry_point_drvs, 0));
        }

        self.rename_imports_on_hash_conflict(derivations).await?;
        let exec_entry_points = self
            .ctx
            .worker_db
            .query_all_raw(ENTRY_POINT_INSERT.bind([
                entry_point_ids.into(),
                entry_point_derivations.into(),
                entry_point_attrs.into(),
                entry_point_license_lists.into(),
                entry_point_exec_specs.into(),
                task_id.into_inner().into(),
                self.evaluation_id.into_inner().into(),
                Value::ChronoDateTime(Some(now)),
            ]))
            .await
            .context("insert entry points")?
            .into_iter()
            .filter_map(|r| r.try_get::<uuid::Uuid>("", "id").ok())
            .filter(|id| exec_ids.contains(&EntryPointId::new(*id)))
            .count();
        self.insert_imported_entry_points_with_hash_suffix(task_id, derivations, drv_path_to_id)
            .await?;

        Ok((entry_point_drvs, exec_entry_points))
    }

    async fn rename_imports_on_hash_conflict(
        &self,
        derivations: &[DiscoveredDerivation],
    ) -> Result<()> {
        let (hashes, attrs): (Vec<String>, Vec<String>) = derivations
            .iter()
            .filter(|d| d.ifd)
            .filter_map(|d| Some((drv_hash_name(&d.drv_path)?.0, d.attr.clone())))
            .unzip();
        if hashes.is_empty() {
            return Ok(());
        }

        self.ctx
            .worker_db
            .execute_raw(RENAME_IMPORT_ON_HASH_CONFLICT.bind([
                self.evaluation_id.into_inner().into(),
                hashes.into(),
                attrs.into(),
            ]))
            .await
            .context("rename listed imports with an equal name")?;
        Ok(())
    }

    async fn insert_imported_entry_points_with_hash_suffix(
        &self,
        task_id: TaskId,
        derivations: &[DiscoveredDerivation],
        drv_path_to_id: &HashMap<String, DerivationId>,
    ) -> Result<()> {
        let mut ids: Vec<uuid::Uuid> = Vec::new();
        let mut imported: Vec<uuid::Uuid> = Vec::new();
        let mut hashes: Vec<String> = Vec::new();
        let mut attrs: Vec<String> = Vec::new();
        for d in derivations.iter().filter(|d| d.ifd) {
            let (Some(id), Some((hash, _))) =
                (drv_path_to_id.get(&d.drv_path), drv_hash_name(&d.drv_path))
            else {
                continue;
            };
            ids.push(EntryPointId::now_v7().into_inner());
            imported.push(id.into_inner());
            hashes.push(hash);
            attrs.push(d.attr.clone());
        }
        if ids.is_empty() {
            return Ok(());
        }

        self.ctx
            .worker_db
            .execute_raw(ENTRY_POINT_INSERT_HASH_SUFFIX.bind([
                ids.into(),
                imported.into(),
                hashes.into(),
                attrs.into(),
                task_id.into_inner().into(),
                self.evaluation_id.into_inner().into(),
                Value::ChronoDateTime(Some(gradient_types::now())),
            ]))
            .await
            .context("insert entry points of imports with an equal name")?;
        Ok(())
    }

    async fn refused_exec_attrs(
        &self,
        task_id: TaskId,
        derivations: &[DiscoveredDerivation],
    ) -> Result<HashSet<String>> {
        let image_suffix = exec_image_attr("");
        let is_image = |d: &DiscoveredDerivation| d.attr.ends_with(image_suffix.as_str());
        if !derivations.iter().any(|d| d.exec.is_some() || is_image(d)) {
            return Ok(HashSet::new());
        }

        let task_switch = self.task_exec_switch(task_id).await?;
        let Some(message) = exec_refusal(self.ctx.config.exec.enable, task_switch) else {
            return Ok(HashSet::new());
        };
        let mut refused = HashSet::new();
        for d in derivations {
            if d.exec.is_some() {
                self.refuse_exec(&d.attr, message).await?;
            } else if !is_image(d) {
                continue;
            }
            refused.insert(d.attr.clone());
        }

        Ok(refused)
    }

    async fn task_exec_switch(&self, task_id: TaskId) -> Result<TaskExecSwitch> {
        let task = ETask::find_by_id(task_id)
            .one(self.db())
            .await
            .context("fetch the task of an exec entry point")?
            .with_context(|| format!("task {task_id} not found"))?;
        let project = EProject::find_by_id(task.project)
            .one(self.db())
            .await
            .context("Get the project for the exec entry point.")?
            .with_context(|| format!("project {} not found", task.project))?;
        Ok(gradient_db::build_request_task::task_exec_switch(
            &task, &project,
        ))
    }

    async fn refuse_exec(&self, attr: &str, message: &str) -> Result<()> {
        insert_worker_message(
            self.db(),
            self.evaluation_id,
            MessageLevel::Error,
            message.to_owned(),
            attr_eval_source(attr),
        )
        .await
        .context("record the exec refusal")
    }
}

fn entry_point_exec(d: &DiscoveredDerivation) -> Option<sea_orm::JsonValue> {
    d.exec
        .as_ref()
        .and_then(|spec| serde_json::to_value(spec).ok())
}

fn entry_point_licenses(licenses: &[License]) -> Licenses {
    Licenses(
        licenses
            .iter()
            .map(|license| match license {
                License::Spdx { id } => entry_point::License::Spdx { id: id.clone() },
                License::Name { name } => entry_point::License::Name { name: name.clone() },
            })
            .collect(),
    )
}

fn built_entry_point_name(import: &DiscoveredDerivation) -> String {
    drv_hash_name(&import.drv_path)
        .map(|(_, name)| format!("other.{}.{name}", import.architecture))
        .unwrap_or_default()
}

fn accepts_batches(status: EvaluationStatus, held: bool) -> bool {
    !EvaluationStatus::TERMINAL.contains(&status) && (status != EvaluationStatus::Building || held)
}

async fn continues_its_evaluation(ctx: &DbContext, batch: &RecordBatch) -> Result<bool> {
    let Some(job) = batch.continuation else {
        return Ok(false);
    };

    gradient_db::exec_jobs::continuations::is_queued(&ctx.worker_db, job)
        .await
        .context("check the continuation of the batch")
}

#[tracing::instrument(level = "debug", skip_all, fields(eval_id = %batch.evaluation, derivations = batch.derivations.len()))]
pub(crate) async fn apply_batch(ctx: &DbContext, batch: &RecordBatch) -> Result<RecordReport> {
    let evaluation_id = batch.evaluation;
    let evaluation = EEvaluation::find_by_id(evaluation_id)
        .one(&ctx.worker_db)
        .await
        .context("fetch evaluation")?;
    let held = match evaluation.as_ref().map(|e| e.status) {
        Some(EvaluationStatus::Building) => {
            ctx.is_evaluation_held(evaluation_id)
                .await
                .context("check the holds on the evaluation")?
                || continues_its_evaluation(ctx, batch).await?
        }
        _ => false,
    };
    match evaluation {
        Some(e) if !accepts_batches(e.status, held) => {
            warn!(%evaluation_id, status = ?e.status, "batch for an evaluation that is not streaming; dropped as stale");
            return Ok(RecordReport {
                evaluation: evaluation_id,
                task: batch.task,
                skipped: true,
                ..Default::default()
            });
        }
        Some(_) => {}
        None => anyhow::bail!(MissingRow::Evaluation { id: evaluation_id }),
    }

    let writer = BatchWriter { ctx, evaluation_id };
    let mut report = RecordReport {
        evaluation: evaluation_id,
        task: batch.task,
        ..Default::default()
    };
    if batch.row_count() > 0 {
        let mut derivations: Vec<DiscoveredDerivation> = batch
            .derivations
            .iter()
            .map(EvaluationBatchDerivation::to_discovered_derivation)
            .collect();
        let newly_walked = writer.upsert_walked(&derivations).await?;
        writer
            .store_serialized_derivation_hash_for_dependent_output_paths_rejecting_conflicts(
                &batch.derivations,
            )
            .await?;
        writer.mark_imported(&derivations).await?;
        writer.insert_stubs(&derivations).await?;
        let mut resolved = writer.resolve_ids(&derivations).await?;
        let grew = writer
            .insert_records(&derivations, &resolved.by_path)
            .await?;
        derivations.extend(
            writer
                .resolve_entry_points(&batch.entry_points, &mut resolved.by_path)
                .await?,
        );
        for import in derivations.iter_mut().filter(|d| d.ifd) {
            import.attr = built_entry_point_name(import);
        }
        derivations.sort_by_cached_key(|d| d.ifd.then(|| d.drv_path.clone()));
        let ids = &resolved.by_path;
        writer.add_to_dependency_graph(&derivations, ids);
        writer
            .record_walk_completeness(&resolved, &newly_walked, &grew)
            .await?;
        writer.persist_input_sources(&derivations, ids).await?;
        let newly_readable = writer
            .persist_derivation_texts(&batch.derivations, ids)
            .await?;
        let stored = writer.stored_derivations(&derivations, ids).await?;
        let inserted_derivations = writer.resolve_shared_builds(ids, &stored).await?;
        writer.add_system_features(&derivations, ids).await?;
        let adopted = writer.adopt_references(&resolved, &newly_walked).await?;
        ctx.request_signature_sweep_to_check_parent_build_derivations(
            ids.values().chain(&adopted).copied(),
        );
        (report.entry_points, report.exec_entry_points) = match batch.task {
            Some(task) => writer.process_entry_points(task, &derivations, ids).await?,
            None => (Vec::new(), 0),
        };
        let newly_recorded: Vec<DerivationId> = newly_walked
            .iter()
            .filter_map(|h| resolved.by_hash.get(h).copied())
            .collect();
        let need_roots = [&newly_recorded[..], &grew, &adopted].concat();
        let seeded = sorted_unique_ids(
            need_roots
                .iter()
                .chain(&stored)
                .chain(&newly_readable)
                .copied()
                .collect(),
        );
        let named = sorted_unique_ids(ids.values().copied().collect());
        let unanswered = sorted_unique_ids(
            [
                writer.earlier_cache_misses(&named).await?,
                newly_recorded.clone(),
            ]
            .concat(),
        );
        let seed_lock = gradient_db::graph::can_start::lock_shared_builds_for_batch(
            writer.txn()?,
            &seeded,
            &unanswered,
        )
        .await?;
        let misses = writer
            .renew_or_clear_old_cache_misses(&unanswered, &newly_recorded)
            .await?;
        let newly_cache_available =
            substitute_with_inputs(ctx, &misses.answered, Found::HeldBeforeTheProbe).await?;
        writer.advance_can_start(&seed_lock, &seeded).await?;
        let need_roots = [&need_roots[..], &report.entry_points, &misses.answered].concat();
        report.to_probe = writer
            .finish_batch(
                &named,
                need_roots,
                &inserted_derivations,
                &newly_cache_available,
            )
            .await?;
        report.to_probe.extend(newly_recorded);
        report.to_probe.extend(misses.cleared);
        let answered: HashSet<DerivationId> = misses.answered.into_iter().collect();
        report.to_probe.retain(|d| !answered.contains(d));

        let mut changed =
            gradient_db::task_board::dep_counts::evaluations_with_build_jobs(writer.db(), &grew)
                .await
                .context("find the evaluations sharing the new edges")?;
        changed.push(evaluation_id);
        gradient_db::task_board::dep_counts::bump_graph_version_deferred(ctx, &changed)
            .await
            .context("bump the graph version for the batch")?;

        writer.claim_cached_outputs(ids).await?;
        let newly_readable: HashSet<DerivationId> = newly_readable.into_iter().collect();
        let newly_stored_drv_hashes: Vec<String> = resolved
            .by_hash
            .iter()
            .filter(|(_, id)| newly_readable.contains(id))
            .map(|(hash, _)| hash.clone())
            .collect();
        if !newly_stored_drv_hashes.is_empty() {
            queue_builds_for_stored_inputs(ctx, &newly_stored_drv_hashes).await?;
        }
        report.walked = newly_walked.len();
        debug!(%evaluation_id, walked = report.walked, named = ids.len(), "batch written");
    }

    writer
        .record_eval_messages(&batch.warnings, &batch.errors)
        .await?;
    Ok(report)
}

#[derive(Default)]
struct Substitutable {
    shared_builds: Vec<DerivationId>,
    unneeded: Vec<(DerivationId, String)>,
}

enum Found<'a> {
    UpstreamHits {
        hits: &'a HashMap<String, UpstreamHit>,
        incomplete_build_ids: &'a [DerivationId],
        touched_store_path_hashes: &'a [String],
    },
    HeldBeforeTheProbe,
}

fn substitutable(
    outputs: &[MDerivationOutput],
    available: impl Fn(&MDerivationOutput) -> bool,
    needed: &HashSet<(DerivationId, String)>,
) -> Substitutable {
    let mut by_shared_build: BTreeMap<DerivationId, Vec<(&str, bool)>> = BTreeMap::new();
    for o in outputs {
        by_shared_build
            .entry(o.derivation)
            .or_default()
            .push((o.name.as_str(), available(o)));
    }

    let mut found = Substitutable::default();
    for (derivation, outputs) in by_shared_build {
        let blocked = outputs
            .iter()
            .any(|(name, held)| !held && needed.contains(&(derivation, (*name).to_owned())));
        if blocked || !outputs.iter().any(|(_, held)| *held) {
            continue;
        }

        found.shared_builds.push(derivation);
        found.unneeded.extend(
            outputs
                .iter()
                .filter(|(_, held)| !held)
                .map(|(name, _)| (derivation, (*name).to_owned())),
        );
    }

    found
}

struct Flipped {
    all: Vec<DerivationId>,
    freshly_present: Vec<DerivationId>,
}

async fn flip_cache_available<C: ConnectionTrait>(
    db: &C,
    substitutable: Substitutable,
) -> Result<Flipped> {
    if substitutable.shared_builds.is_empty() {
        return Ok(Flipped {
            all: Vec::new(),
            freshly_present: Vec::new(),
        });
    }

    let ids: Vec<uuid::Uuid> = substitutable
        .shared_builds
        .iter()
        .map(|d| d.into_inner())
        .collect();
    let (owners, names): (Vec<uuid::Uuid>, Vec<String>) = substitutable
        .unneeded
        .into_iter()
        .map(|(derivation, name)| (derivation.into_inner(), name))
        .unzip();
    let rows = db
        .query_all_raw(FLIP_CACHE_AVAILABLE.bind([ids.into(), owners.into(), names.into()]))
        .await
        .context("flag shared builds cache_available from upstream")?;

    let mut flipped = Flipped {
        all: Vec::new(),
        freshly_present: Vec::new(),
    };
    for row in &rows {
        let Ok(derivation) = row.try_get::<uuid::Uuid>("", "derivation") else {
            continue;
        };
        let derivation = DerivationId::new(derivation);
        flipped.all.push(derivation);
        if row.try_get::<bool>("", "freshly_present").unwrap_or(false) {
            flipped.freshly_present.push(derivation);
        }
    }

    Ok(flipped)
}

pub(crate) async fn apply_upstream_hits(
    ctx: &DbContext,
    hits: &HashMap<String, UpstreamHit>,
) -> Result<Vec<DerivationId>> {
    if hits.is_empty() {
        return Ok(Vec::new());
    }

    let db = &ctx.worker_db;
    let hashes: Vec<String> = hits.keys().cloned().collect();
    let mut hit_rows = gradient_db::fetch_in_chunks(&hashes, |chunk| async move {
        EDerivationOutput::find()
            .filter(CDerivationOutput::Hash.is_in(chunk))
            .all(db)
            .await
    })
    .await
    .context("load the outputs an upstream hit names")?;
    let stored = cached_output_ids_trusted_by_live_project_jobs(db, &hit_rows).await?;
    hit_rows.retain(|o| !stored.contains(&o.id));

    let mut touched: Vec<DerivationId> = hit_rows.iter().map(|o| o.derivation).collect();
    touched.sort_unstable();
    touched.dedup();
    if touched.is_empty() {
        return Ok(Vec::new());
    }

    let txn = db
        .as_transaction()
        .context("write upstream hits inside a transaction")?;
    let seed_lock = gradient_db::graph::can_start::lock_seed_shared_builds(txn, &touched).await?;
    let complete_before: HashSet<DerivationId> =
        gradient_db::graph::runtime_can_start::complete_locked_builds(&seed_lock)
            .await?
            .into_iter()
            .collect();
    let incomplete_build_ids: Vec<DerivationId> = touched
        .iter()
        .copied()
        .filter(|d| !complete_before.contains(d))
        .collect();
    let touched_store_path_hashes = persist_narinfo(db, &hit_rows, hits).await?;

    let newly_cache_available = substitute_with_inputs(
        ctx,
        &touched,
        Found::UpstreamHits {
            hits,
            incomplete_build_ids: &incomplete_build_ids,
            touched_store_path_hashes: &touched_store_path_hashes,
        },
    )
    .await?;

    let mut roots = touched;
    roots.extend_from_slice(&newly_cache_available);
    roots.sort_unstable();
    roots.dedup();

    let mut changes = Vec::new();
    let mut gained_need = Vec::new();
    for chunk in roots.chunks(gradient_db::IN_CHUNK_SIZE) {
        let settled =
            gradient_db::graph::can_start::update_adopt_unchanged_and_settle_need(db, chunk)
                .await
                .context("settle what an upstream hit needs built")?;
        changes.extend(settled.changes);
        gained_need.extend_from_slice(&settled.moved.gained);
    }
    changes
        .extend(gradient_db::graph::can_start::settle_created(db, &newly_cache_available).await?);
    gradient_db::status::emit_transition_effects(ctx, &changes).await?;

    Ok(gained_need)
}

/// A parent that counted as built here while unanswered can block an input it no longer needs
/// once it turns available, so every newly available shared build has its inputs checked again.
async fn substitute_with_inputs(
    ctx: &DbContext,
    shared_builds: &[DerivationId],
    found: Found<'_>,
) -> Result<Vec<DerivationId>> {
    let mut available = substitute_available(ctx, shared_builds, found).await?;
    let mut parents = available.clone();
    while !parents.is_empty() {
        let inputs = waiting_inputs(&ctx.worker_db, &parents).await?;
        parents = substitute_available(ctx, &inputs, Found::HeldBeforeTheProbe).await?;
        available.extend_from_slice(&parents);
    }
    available.sort_unstable();
    available.dedup();
    Ok(available)
}

async fn waiting_inputs<C: ConnectionTrait>(
    db: &C,
    parents: &[DerivationId],
) -> Result<Vec<DerivationId>> {
    let mut inputs = Vec::new();
    for chunk in parents.chunks(gradient_db::IN_CHUNK_SIZE) {
        let ids: Vec<uuid::Uuid> = chunk.iter().map(|d| d.into_inner()).collect();
        let rows = db
            .query_all_raw(WAITING_INPUTS.bind([ids.into()]))
            .await
            .context("find the wanted inputs of shared builds that turned available")?;
        inputs.extend(
            rows.iter()
                .filter_map(|r| r.try_get::<uuid::Uuid>("", "derivation").ok())
                .map(DerivationId::new),
        );
    }
    inputs.sort_unstable();
    inputs.dedup();
    Ok(inputs)
}

/// Outputs that our cache held before the probe never come back as hits. Outputs that an earlier
/// probe already found upstream never come back as hits either. A shared build missing only
/// unneeded outputs apart from those outputs is fetched instead of built.
async fn substitute_available(
    ctx: &DbContext,
    shared_builds: &[DerivationId],
    found: Found<'_>,
) -> Result<Vec<DerivationId>> {
    let db = &ctx.worker_db;
    let txn = db.as_transaction().context(
        "substitution must run inside a transaction: the complete-closure seed takes shared build locks",
    )?;

    let outputs = gradient_db::fetch_in_chunks(shared_builds, |chunk| async move {
        EDerivationOutput::find()
            .filter(CDerivationOutput::Derivation.is_in(chunk))
            .all(db)
            .await
    })
    .await
    .context("load every output of the shared builds")?;
    let stored = cached_output_ids_trusted_by_live_project_jobs(db, &outputs).await?;
    let stored_here = |o: &MDerivationOutput| stored.contains(&o.id);
    let hit = |o: &MDerivationOutput| match found {
        Found::UpstreamHits { hits, .. } => o.hash.as_ref().is_some_and(|h| hits.contains_key(h)),
        Found::HeldBeforeTheProbe => false,
    };
    let available = |o: &MDerivationOutput| hit(o) || o.external_url.is_some() || stored_here(o);
    if matches!(found, Found::HeldBeforeTheProbe) && !outputs.iter().any(available) {
        return Ok(Vec::new());
    }
    let mut partial: Vec<DerivationId> = outputs
        .iter()
        .filter(|o| !available(o))
        .map(|o| o.derivation)
        .collect();
    partial.sort_unstable();
    partial.dedup();
    let needed = gradient_db::graph::needed_outputs::needed_outputs(db, &partial)
        .await
        .context("find the outputs a wanted parent needs")?;
    let seed_lock =
        gradient_db::graph::can_start::lock_seed_shared_builds(txn, shared_builds).await?;
    let substitutable = substitutable(&outputs, available, &needed);
    let mut partly_unneeded: Vec<DerivationId> =
        substitutable.unneeded.iter().map(|(d, _)| *d).collect();
    partly_unneeded.dedup();
    let flipped = flip_cache_available(db, substitutable).await?;
    gradient_db::graph::needed_outputs::extend_unneeded_outputs_for_builds(db, &partly_unneeded)
        .await
        .context("mark outputs referencing a missing unneeded sibling as unneeded")?;
    let mut freshly_present = flipped.freshly_present;
    let mut touched: &[String] = &[];
    let mut changes = match found {
        Found::UpstreamHits {
            incomplete_build_ids,
            touched_store_path_hashes,
            ..
        } => {
            touched = touched_store_path_hashes;
            freshly_present.extend_from_slice(incomplete_build_ids);
            let trusted_cached_outputs: Vec<(DerivationId, String)> = outputs
                .iter()
                .filter(|o| stored_here(o))
                .map(|o| (o.derivation, o.name.clone()))
                .collect();
            gradient_db::graph::promotion::substitute_cache_available_shared_builds(
                db,
                shared_builds,
                &trusted_cached_outputs,
            )
            .await
            .context("substitute shared builds that need no job for outputs")?
        }
        Found::HeldBeforeTheProbe => Vec::new(),
    };

    let seeded = gradient_db::graph::runtime_can_start::seed_runtime_deps(
        &seed_lock,
        &freshly_present,
        touched,
    )
    .await?;
    changes.extend(seeded.build_status_transitions);
    let mut newly_fetchable_build_ids = seeded.complete;
    newly_fetchable_build_ids.extend(changes.iter().map(|change| change.derivation));
    newly_fetchable_build_ids.sort_unstable();
    newly_fetchable_build_ids.dedup();
    if !newly_fetchable_build_ids.is_empty() {
        let lock =
            gradient_db::graph::can_start::lock_shared_builds(txn, &newly_fetchable_build_ids)
                .await?;
        let fetchable = gradient_db::graph::can_start::became_fetchable(&lock).await?;
        ctx.request_parent_build_checks_for_dependency_derivations_with_fetchable_outputs(
            fetchable.marked,
            fetchable.parents_still_blocked,
        );
        changes.extend(fetchable.changes);
    }
    gradient_db::status::emit_transition_effects(ctx, &changes).await?;

    Ok(flipped.all)
}

pub(crate) async fn mark_probed(
    ctx: &DbContext,
    shared_builds: &[DerivationId],
) -> Result<Vec<DerivationId>> {
    let db = &ctx.worker_db;
    let txn = db.as_transaction().context(
        "Probe answers run inside a transaction. Shared build locks stay held until commit.",
    )?;
    // Acquire shared build locks before the write of the probed flag. The NAR commit can hold
    // dependency locks and then update parent rows. A probe response can update parent rows first
    // and then wait on dependency locks. That order can deadlock and block both writers until the
    // 1-second deadlock timeout.
    let _ = gradient_db::graph::can_start::lock_seed_shared_builds(txn, shared_builds).await?;
    let mut answered: Vec<DerivationId> = Vec::new();
    for chunk in shared_builds.chunks(gradient_db::IN_CHUNK_SIZE) {
        let ids: Vec<uuid::Uuid> = chunk.iter().map(|d| d.into_inner()).collect();
        let rows = db
            .query_all_raw(MARK_PROBED.bind([ids.into()]))
            .await
            .context("record the shared builds the upstream probe answered for")?;
        answered.extend(
            rows.iter()
                .filter_map(|r| r.try_get::<uuid::Uuid>("", "derivation").ok())
                .map(DerivationId::new),
        );
    }

    apply_probed_builds(ctx, shared_builds, answered).await
}

async fn apply_probed_builds(
    ctx: &DbContext,
    requested: &[DerivationId],
    marked: Vec<DerivationId>,
) -> Result<Vec<DerivationId>> {
    if requested.is_empty() {
        return Ok(Vec::new());
    }

    let db = &ctx.worker_db;
    let mut answered = marked;
    let newly_cache_available =
        substitute_with_inputs(ctx, requested, Found::HeldBeforeTheProbe).await?;
    let hits: HashSet<DerivationId> = newly_cache_available.iter().copied().collect();
    answered.extend_from_slice(&newly_cache_available);
    answered.sort_unstable();
    answered.dedup();

    let mut changes = Vec::new();
    let mut gained_need = Vec::new();
    for chunk in answered.chunks(gradient_db::IN_CHUNK_SIZE) {
        let (chunk_hits, chunk_misses): (Vec<DerivationId>, Vec<DerivationId>) =
            chunk.iter().partition(|d| hits.contains(d));
        let settled = gradient_db::graph::can_start::gain_and_update_and_settle_need(
            db,
            &chunk_misses,
            &chunk_hits,
        )
        .await
        .context("settle what an answered shared build needs built")?;
        changes.extend(settled.changes);
        gained_need.extend_from_slice(&settled.moved.gained);
        changes.extend(
            gradient_db::graph::can_start::promote(db, chunk)
                .await
                .context("queue the shared builds the answer made promotable")?,
        );
    }
    changes
        .extend(gradient_db::graph::can_start::settle_created(db, &newly_cache_available).await?);
    gradient_db::status::emit_transition_effects(ctx, &changes).await?;

    Ok(gained_need)
}

async fn persist_narinfo(
    db: &WorkerDb,
    rows: &[MDerivationOutput],
    hits: &HashMap<String, UpstreamHit>,
) -> Result<Vec<String>> {
    let hit_rows: Vec<(&MDerivationOutput, &UpstreamHit)> = rows
        .iter()
        .filter_map(|o| Some((o, hits.get(o.hash.as_ref()?)?)))
        .collect();

    for chunk in hit_rows.chunks(gradient_db::IN_CHUNK_SIZE) {
        let narinfo_rows: Vec<serde_json::Value> = chunk
            .iter()
            .map(|(o, hit)| {
                serde_json::json!({
                    "id": o.id.into_inner(),
                    "external_url": hit.url,
                    "verified_by_upstream": hit.verified_by.map(|u| u.into_inner()),
                    "nar_hash": hit.nar_hash,
                    "file_hash": hit.file_hash,
                    "file_size": hit.file_size,
                    "references_list": hit.references,
                    "deriver": hit.deriver,
                    "nar_size": hit.nar_size,
                    "ca": hit.ca,
                })
            })
            .collect();
        db.execute_raw(
            PERSIST_NARINFO.bind([serde_json::Value::Array(narinfo_rows).to_string().into()]),
        )
        .await
        .context("persist the narinfo of the outputs an upstream cache holds")?;
    }

    let mut references_by_referrer: Vec<(String, Vec<String>)> = hit_rows
        .iter()
        .filter_map(|(o, hit)| {
            let tokens: Vec<String> = hit
                .references
                .as_deref()?
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            Some((o.hash.clone()?, tokens))
        })
        .collect();
    references_by_referrer.sort_unstable();
    references_by_referrer.dedup();

    Ok(
        gradient_db::graph::store_path_references::insert_path_references(
            db,
            &references_by_referrer,
        )
        .await?,
    )
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn after_commit(ctx: &DbContext, batch: &RecordBatch, report: &RecordReport) {
    if report.skipped {
        return;
    }

    if batch.task.is_some()
        && let Err(e) = gradient_db::status::announce_entry_point_statuses(
            ctx,
            report.evaluation,
            &report.entry_points,
        )
        .await
    {
        error!(error = %e, evaluation = %report.evaluation, "failed to report the entry points");
    }

    ctx.memory.probe_requests.send(report.to_probe.clone());

    ctx.events.publish(evaluation::Progress {
        evaluation_id: report.evaluation,
        task: batch.task,
    });
}

pub(crate) async fn fail_evaluation(ctx: &DbContext, evaluation: EvaluationId, message: &str) {
    if let Ok(Some(eval)) = EEvaluation::find_by_id(evaluation)
        .one(&ctx.worker_db)
        .await
        && let Err(e) = update_evaluation_status_with_error(
            ctx,
            eval,
            EvaluationStatus::Failed,
            &EvaluationFailure::GraphInsert(message),
        )
        .await
    {
        error!(error = %e, %evaluation, "failed to fail the evaluation");
    }
}

fn output_hash_name(path: &str) -> Option<(String, String)> {
    let sp = StorePath::parse_stored(path).ok()?;
    Some((sp.hash().to_owned(), sp.name().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_held_evaluation_takes_batches_after_its_stream_ended() {
        assert!(accepts_batches(
            EvaluationStatus::EvaluatingDerivation,
            false
        ));
        assert!(accepts_batches(EvaluationStatus::Building, true));
        assert!(accepts_batches(EvaluationStatus::Queued, false));
        assert!(accepts_batches(EvaluationStatus::Waiting, false));
        assert!(!accepts_batches(EvaluationStatus::Building, false));
        assert!(!accepts_batches(EvaluationStatus::Aborted, true));
    }

    #[test]
    fn waiting_inputs_index_uses_the_waiting_input_predicate() {
        let index = gradient_migration::index_sql("idx-derivation_build-waiting-input");
        let predicate = waiting_input_predicate("derivation_build");
        assert!(
            index.ends_with(&format!(" WHERE {predicate};")),
            "{index}\n{predicate}"
        );
    }
}
