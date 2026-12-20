/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Columns are named one by one and never with `*`. A table gaining a secret column later cannot
//! start exporting it unnoticed. Booleans are cast to `int` and everything else to `text`. SQLite
//! column affinity is converting each value back on insert.

use crate::redact::Redactor;
use gradient_types::StorePathMapper;
use gradient_util::http_base_url::{
    remove_user_name_and_password_from_urls_in_error_text,
    upstream_cache_url_for_display_without_username_password_query_and_fragment,
};

pub type Row = Vec<Option<String>>;

pub struct TableSpec {
    pub name: &'static str,
    pub ddl: &'static str,
    pub sql: &'static str,
    pub scope: &'static str,
    pub columns: &'static [&'static str],
}

pub fn redact_value(
    r: &Redactor,
    table: &str,
    column: &str,
    value: Option<String>,
) -> Option<String> {
    let v = value?;
    if is_pseudonym_matched_free_text(table, column) {
        return Some(r.text(&remove_user_name_and_password_from_urls_in_error_text(&v)));
    }
    let out = match (table, column) {
        ("evaluation", "repository") | ("evaluation", "flake_source") => r.identity(&v, "repo"),
        ("evaluation", "started_by") => r.identity(&v, "user"),
        ("commit", "author") | ("commit", "author_name") => r.identity(&v, "user"),
        ("dispatched_job", "score_breakdown") | ("build_job", "score_breakdown") => {
            r.redact_other_build_job_ids(&v)
        }
        ("derivation", "name") | ("derivation", "pname") => r.package(&v),
        ("derivation_output", "package") | ("cached_path", "package") => r.package(&v),
        ("derivation_metric", "input_pnames") => r.package_list(&v),
        ("derivation_output", "deriver")
        | ("cached_path", "deriver")
        | ("derivation_input_source", "store_path") => r.store_path(&v),
        ("derivation_output", "references_list") | ("cached_path", "references") => {
            r.store_path_list(&v)
        }
        ("evaluation_metric", "worker_id")
        | ("phase_event", "worker_id")
        | ("dispatched_job", "worker_id")
        | ("derivation_metric", "worker_id")
        | ("worker_connection", "worker_id")
        | ("worker_sample", "worker_id")
        | ("worker_registration", "worker_id") => r.identity(&v, "worker"),
        ("worker_registration", "display_name") => r.identity(&v, "worker"),
        ("team_worker", "worker_id") | ("team_worker", "display_name") => r.identity(&v, "worker"),
        ("worker_registration", "url") | ("team_worker", "url") => r.identity(&v, "url"),
        ("cache_upstream", "url") | ("upstream_metric", "upstream_url") => r.identity(
            &upstream_cache_url_for_display_without_username_password_query_and_fragment(&v)?.url,
            "url",
        ),
        ("cluster_member", "pin") | ("exec_job_attempt", "worker") => r.identity(&v, "worker"),
        ("exec_job_attempt", "guest_address") | ("exec_job_pull_request", "url") => {
            r.identity(&v, "url")
        }
        ("worker_registration", "created_by") | ("team_worker", "created_by") => {
            r.identity(&v, "user")
        }
        ("cache_upstream", "display_name")
        | ("cache_upstream", "remote_cache_name")
        | ("cached_path_signature", "cache_name") => r.identity(&v, "cache"),
        _ => v,
    };

    Some(out)
}

pub fn is_pseudonym_matched_free_text(table: &str, column: &str) -> bool {
    matches!(
        (table, column),
        ("commit", "message")
            | ("build_attempt", "failure_message")
            | ("exec_job", "message")
            | ("exec_job_attempt", "message")
            | ("exec_job_continuation", "message")
            | ("evaluation_message", "message")
            | ("exec_job_pull_request", "branch")
    )
}

pub fn map_stored_value_to_original_form(
    mapper: &StorePathMapper,
    table: &str,
    column: &str,
    value: Option<String>,
) -> Option<String> {
    let v = value?;
    let out = match (table, column) {
        ("derivation", "hash")
        | ("derivation_output", "hash")
        | ("derivation_output", "deriver")
        | ("cached_path", "hash")
        | ("cached_path", "deriver")
        | ("derivation_input_source", "hash")
        | ("derivation_input_source", "store_path")
        | ("store_path_reference", "referrer")
        | ("store_path_reference", "referenced")
        | ("path_closure_completeness", "hash") => mapper.outbound_text(&v).unwrap_or(v),
        ("derivation_output", "references_list") | ("cached_path", "references") => {
            convert_stored_store_path_list_to_original_form(mapper, &v)
        }
        ("evaluation", "repository") | ("evaluation", "flake_source") => {
            mapper.outbound_if_store_path(&v)
        }
        ("exec_job", "spec") => convert_exec_job_spec_paths_to_original_form(mapper, v),
        ("dispatched_job", "job_context") | ("dispatched_job", "candidates") => {
            match serde_json::from_str::<serde_json::Value>(&v) {
                Ok(mut json) => {
                    mapper.rewrite_stored_drv_paths_in_json_to_outbound(&mut json);
                    json.to_string()
                }
                Err(_) => v,
            }
        }
        _ => v,
    };

    Some(out)
}

fn convert_stored_store_path_list_to_original_form(mapper: &StorePathMapper, list: &str) -> String {
    list.split_whitespace()
        .map(|path| {
            mapper
                .outbound_text(path)
                .unwrap_or_else(|_| path.to_owned())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn convert_exec_job_spec_paths_to_original_form(mapper: &StorePathMapper, spec: String) -> String {
    let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&spec) else {
        return spec;
    };
    for field in ["program", "image"] {
        if let Some(serde_json::Value::String(path)) = json.get_mut(field) {
            *path = mapper.outbound_if_store_path(path);
        }
    }
    json.to_string()
}

#[cfg(test)]
pub(crate) fn identity_store_path_mapper() -> StorePathMapper {
    StorePathMapper::for_cache(
        std::sync::Arc::new(gradient_entity::IdentityMapping),
        gradient_entity::ids::CacheId::nil(),
    )
}

macro_rules! spec {
    ($name:literal, $ddl:literal, $sql:expr, $scope:literal, [$($col:literal),* $(,)?]) => {
        TableSpec {
            name: $name,
            ddl: $ddl,
            sql: $sql,
            scope: $scope,
            columns: &[$($col),*],
        }
    };
}

macro_rules! own_derivations {
    () => {
        "SELECT derivation FROM build_job WHERE evaluation = $1"
    };
}

macro_rules! own_shared_builds {
    () => {
        "SELECT derivation_build FROM build_job WHERE evaluation = $1"
    };
}

macro_rules! own_unnamed_dependencies {
    () => {
        concat!(
            "SELECT e.dependency FROM derivation_dependency e WHERE e.derivation IN (",
            own_derivations!(),
            ") AND NOT EXISTS (SELECT 1 FROM derivation_build b WHERE b.derivation = e.dependency)"
        )
    };
}

/// `blocking_deps` is exactly one count per edge in this set. Missing dependencies count as
/// blocking under the `LEFT JOIN ... IS NULL` rule. Exports of an edge without the far end trigger
/// this rule for every omitted dependency. One hop is enough because the dependency's own
/// `blocking_deps` can already summarize that dependency. Direct dependencies without a
/// `derivation_build` row have no such count. The export can then go one hop further and include
/// that dependency's own edges and their far ends.
macro_rules! derivation_scope {
    () => {
        concat!(
            own_derivations!(),
            " UNION SELECT e.dependency FROM derivation_dependency e WHERE e.derivation IN (",
            own_derivations!(),
            ") UNION SELECT u.dependency FROM derivation_dependency u WHERE u.derivation IN (",
            own_unnamed_dependencies!(),
            ")"
        )
    };
}

macro_rules! report_cte {
    () => {
        concat!(
            "WITH exported_derivation_ids AS MATERIALIZED (",
            derivation_scope!(),
            "), exported_path_hashes AS MATERIALIZED (",
            "SELECT o.hash FROM derivation_output o WHERE o.derivation IN (SELECT derivation FROM exported_derivation_ids)",
            " UNION SELECT d.hash FROM derivation d WHERE d.id IN (SELECT derivation FROM exported_derivation_ids)",
            " UNION SELECT s.hash FROM derivation_input_source s WHERE s.derivation IN (SELECT derivation FROM exported_derivation_ids)) "
        )
    };
}

macro_rules! own_exec_jobs {
    () => {
        "SELECT id FROM exec_job WHERE evaluation = $1"
    };
}

macro_rules! cluster_job_scope {
    () => {
        concat!(
            "SELECT m.cluster_job FROM cluster_member m WHERE m.evaluation = $1",
            " UNION SELECT m.cluster_job FROM cluster_member m WHERE m.derivation_build IN (",
            own_shared_builds!(),
            ") UNION SELECT m.cluster_job FROM cluster_member m WHERE m.exec_job IN (",
            own_exec_jobs!(),
            ")"
        )
    };
}

pub fn eval_scope_tables() -> &'static [TableSpec] {
    const SPECS: &[TableSpec] = &[
        spec!(
            "evaluation",
            "CREATE TABLE evaluation (id TEXT, task TEXT, repository TEXT, commit_id TEXT, wildcard TEXT, status INTEGER, previous TEXT, next TEXT, created_at TEXT, updated_at TEXT, flake_source TEXT, waiting_reason TEXT, trigger_id TEXT, concurrent INTEGER, fetch_started_at TEXT, eval_flake_started_at TEXT, eval_drv_started_at TEXT, building_started_at TEXT, finished_at TEXT, started_by TEXT, cache_status INTEGER, kind INTEGER)",
            "SELECT id::text, task::text, repository::text, commit::text, wildcard::text, status::text, previous::text, next::text, created_at::text, updated_at::text, flake_source::text, waiting_reason::text, trigger::text, concurrent::int::text, fetch_started_at::text, eval_flake_started_at::text, eval_drv_started_at::text, building_started_at::text, finished_at::text, started_by::text, cache_status::text, kind::text FROM evaluation WHERE id = $1",
            "the evaluation",
            [
                "id",
                "task",
                "repository",
                "commit_id",
                "wildcard",
                "status",
                "previous",
                "next",
                "created_at",
                "updated_at",
                "flake_source",
                "waiting_reason",
                "trigger_id",
                "concurrent",
                "fetch_started_at",
                "eval_flake_started_at",
                "eval_drv_started_at",
                "building_started_at",
                "finished_at",
                "started_by",
                "cache_status",
                "kind"
            ]
        ),
        spec!(
            "commit",
            "CREATE TABLE \"commit\" (id TEXT, hash TEXT, author TEXT, author_name TEXT, message TEXT)",
            "SELECT c.id::text, encode(c.hash, 'hex'), c.author::text, c.author_name::text, c.message::text FROM commit c WHERE c.id IN (SELECT commit FROM evaluation WHERE id = $1)",
            "the evaluation's commit",
            ["id", "hash", "author", "author_name", "message"]
        ),
        spec!(
            "evaluation_message",
            "CREATE TABLE evaluation_message (id TEXT, evaluation TEXT, level INTEGER, message TEXT, source TEXT, created_at TEXT)",
            "SELECT id::text, evaluation::text, level::text, message::text, source::text, created_at::text FROM evaluation_message WHERE evaluation = $1",
            "the evaluation",
            [
                "id",
                "evaluation",
                "level",
                "message",
                "source",
                "created_at"
            ]
        ),
        spec!(
            "evaluation_metric",
            "CREATE TABLE evaluation_metric (id TEXT, evaluation TEXT, total_thunks INTEGER, fn_calls INTEGER, primop_calls INTEGER, lookups INTEGER, alloc_bytes INTEGER, peak_heap_mb INTEGER, peak_rss_mb INTEGER, fetch_ms INTEGER, eval_flake_ms INTEGER, eval_drv_ms INTEGER, total_eval_ms INTEGER, worker_id TEXT, created_at TEXT)",
            "SELECT id::text, evaluation::text, total_thunks::text, fn_calls::text, primop_calls::text, lookups::text, alloc_bytes::text, peak_heap_mb::text, peak_rss_mb::text, fetch_ms::text, eval_flake_ms::text, eval_drv_ms::text, total_eval_ms::text, worker_id::text, created_at::text FROM evaluation_metric WHERE evaluation = $1",
            "the evaluation",
            [
                "id",
                "evaluation",
                "total_thunks",
                "fn_calls",
                "primop_calls",
                "lookups",
                "alloc_bytes",
                "peak_heap_mb",
                "peak_rss_mb",
                "fetch_ms",
                "eval_flake_ms",
                "eval_drv_ms",
                "total_eval_ms",
                "worker_id",
                "created_at"
            ]
        ),
        spec!(
            "entry_point",
            "CREATE TABLE entry_point (id TEXT, task TEXT, evaluation TEXT, created_at TEXT, eval TEXT, repo_check_id TEXT, derivation TEXT)",
            "SELECT id::text, task::text, evaluation::text, created_at::text, eval::text, repo_check_id::text, derivation::text FROM entry_point WHERE evaluation = $1",
            "the evaluation",
            [
                "id",
                "task",
                "evaluation",
                "created_at",
                "eval",
                "repo_check_id",
                "derivation"
            ]
        ),
        spec!(
            "build_job",
            "CREATE TABLE build_job (id TEXT, evaluation TEXT, derivation TEXT, derivation_build TEXT, score REAL, score_breakdown TEXT, created_at TEXT)",
            concat!(
                "SELECT id::text, evaluation::text, derivation::text, derivation_build::text, score::text, score_breakdown::text, created_at::text FROM build_job WHERE id IN (SELECT id FROM build_job WHERE evaluation = $1 UNION SELECT a.build_job FROM build_attempt a WHERE a.derivation_build IN (",
                own_shared_builds!(),
                "))"
            ),
            "the evaluation, plus every job an exported attempt was made under",
            [
                "id",
                "evaluation",
                "derivation",
                "derivation_build",
                "score",
                "score_breakdown",
                "created_at"
            ]
        ),
        spec!(
            "derivation_build",
            "CREATE TABLE derivation_build (id TEXT, derivation TEXT, status INTEGER, cache_available INTEGER, probed INTEGER, substituted INTEGER, attempt INTEGER, timeout_secs INTEGER, max_silent_secs INTEGER, created_at TEXT, updated_at TEXT, queued_at TEXT, ready_at TEXT, dispatched_at TEXT, fetchable INTEGER, blocking_deps INTEGER, wanted INTEGER, missing_runtime_deps INTEGER, last_unblocked_parent_id TEXT, unneeded_outputs TEXT, probed_at TEXT)",
            concat!(
                "SELECT db.id::text, db.derivation::text, db.status::text, db.cache_available::int::text, db.probed::int::text, db.substituted::int::text, db.attempt::text, drv.timeout_secs::text, drv.max_silent_secs::text, db.created_at::text, db.updated_at::text, db.queued_at::text, db.ready_at::text, db.dispatched_at::text, db.fetchable::int::text, db.blocking_deps::text, db.wanted::int::text, db.missing_runtime_deps::text, db.last_unblocked_parent_id::text, array_to_string(db.unneeded_outputs, ','), db.probed_at::text FROM derivation_build db JOIN derivation drv ON drv.id = db.derivation WHERE db.derivation IN (",
                derivation_scope!(),
                ")"
            ),
            "the evaluation's derivations and their direct dependencies, shared with every other evaluation that built them",
            [
                "id",
                "derivation",
                "status",
                "cache_available",
                "probed",
                "substituted",
                "attempt",
                "timeout_secs",
                "max_silent_secs",
                "created_at",
                "updated_at",
                "queued_at",
                "ready_at",
                "dispatched_at",
                "fetchable",
                "blocking_deps",
                "wanted",
                "missing_runtime_deps",
                "last_unblocked_parent_id",
                "unneeded_outputs",
                "probed_at"
            ]
        ),
        spec!(
            "derivation",
            "CREATE TABLE derivation (id TEXT, created_at TEXT, architecture TEXT, hash TEXT, name TEXT, pname TEXT, prefer_local_build INTEGER, allow_substitutes INTEGER, closure_size INTEGER, is_fixed_output INTEGER, inputs_recorded INTEGER, unrecorded_input_closure_count INTEGER)",
            concat!(
                "SELECT d.id::text, d.created_at::text, d.architecture::text, d.hash::text, d.name::text, d.pname::text, d.prefer_local_build::int::text, d.allow_substitutes::int::text, d.closure_size::text, d.is_fixed_output::int::text, d.inputs_recorded::int::text, d.unrecorded_input_closure_count::text FROM derivation d WHERE d.id IN (",
                derivation_scope!(),
                ")"
            ),
            "the evaluation's derivations and their direct dependencies, shared with every other evaluation that built them",
            [
                "id",
                "created_at",
                "architecture",
                "hash",
                "name",
                "pname",
                "prefer_local_build",
                "allow_substitutes",
                "closure_size",
                "is_fixed_output",
                "inputs_recorded",
                "unrecorded_input_closure_count"
            ]
        ),
        spec!(
            "derivation_output",
            "CREATE TABLE derivation_output (id TEXT, derivation TEXT, name TEXT, hash TEXT, package TEXT, ca TEXT, nar_size INTEGER, created_at TEXT, external_url TEXT, nar_hash TEXT, file_size INTEGER, references_list TEXT, deriver TEXT, file_hash TEXT, verified_by_upstream TEXT)",
            concat!(
                "SELECT o.id::text, o.derivation::text, o.name::text, o.hash::text, o.package::text, o.ca::text, o.nar_size::text, o.created_at::text, o.external_url::text, o.nar_hash::text, o.file_size::text, o.references_list::text, o.deriver::text, o.file_hash::text, o.verified_by_upstream::text FROM derivation_output o WHERE o.derivation IN (",
                derivation_scope!(),
                ")"
            ),
            "the evaluation's derivations and their direct dependencies, shared with every other evaluation that built them",
            [
                "id",
                "derivation",
                "name",
                "hash",
                "package",
                "ca",
                "nar_size",
                "created_at",
                "external_url",
                "nar_hash",
                "file_size",
                "references_list",
                "deriver",
                "file_hash",
                "verified_by_upstream"
            ]
        ),
        spec!(
            "derivation_input_source",
            "CREATE TABLE derivation_input_source (derivation TEXT, hash TEXT, store_path TEXT, created_at TEXT)",
            concat!(
                "SELECT s.derivation::text, s.hash::text, '/nix/store/' || s.store_path, s.created_at::text FROM derivation_input_source s WHERE s.derivation IN (",
                derivation_scope!(),
                ")"
            ),
            "the exported derivations' input sources",
            ["derivation", "hash", "store_path", "created_at"]
        ),
        spec!(
            "build_attempt",
            "CREATE TABLE build_attempt (id TEXT, build_job TEXT, derivation_build TEXT, dispatched_job TEXT, substitute INTEGER, outcome INTEGER, reason INTEGER, failure_message TEXT, build_context TEXT, build_started_at TEXT, build_finished_at TEXT, created_at TEXT)",
            concat!(
                "SELECT a.id::text, job.id::text, a.derivation_build::text, a.dispatched_job::text, a.substitute::int::text, a.outcome::text, a.reason::text, a.failure_message::text, a.build_context::text, a.build_started_at::text, a.build_finished_at::text, a.created_at::text FROM build_attempt a LEFT JOIN build_job job ON job.id = a.build_job WHERE a.derivation_build IN (",
                own_shared_builds!(),
                ")"
            ),
            "the evaluation's shared builds, so attempts made for other evaluations are included",
            [
                "id",
                "build_job",
                "derivation_build",
                "dispatched_job",
                "substitute",
                "outcome",
                "reason",
                "failure_message",
                "build_context",
                "build_started_at",
                "build_finished_at",
                "created_at"
            ]
        ),
        spec!(
            "dispatched_job",
            "CREATE TABLE dispatched_job (id TEXT, kind INTEGER, evaluation_id TEXT, project TEXT, task TEXT, worker_id TEXT, score REAL, queued_at TEXT, ready_at TEXT, dispatched_at TEXT, finished_at TEXT, outcome INTEGER, score_breakdown TEXT, worker_context TEXT, job_context TEXT, candidates TEXT, created_at TEXT, instance_context TEXT, worker_elapsed_ms INTEGER, cluster_attempt TEXT)",
            "SELECT id::text, kind::text, evaluation_id::text, project::text, task::text, worker_id::text, score::text, queued_at::text, ready_at::text, dispatched_at::text, finished_at::text, outcome::text, score_breakdown::text, worker_context::text, job_context::text, candidates::text, created_at::text, instance_context::text, worker_elapsed_ms::text, cluster_attempt::text FROM dispatched_job WHERE evaluation_id = $1",
            "the evaluation",
            [
                "id",
                "kind",
                "evaluation_id",
                "project",
                "task",
                "worker_id",
                "score",
                "queued_at",
                "ready_at",
                "dispatched_at",
                "finished_at",
                "outcome",
                "score_breakdown",
                "worker_context",
                "job_context",
                "candidates",
                "created_at",
                "instance_context",
                "worker_elapsed_ms",
                "cluster_attempt"
            ]
        ),
        spec!(
            "cluster_job",
            "CREATE TABLE cluster_job (id TEXT, status INTEGER, same_zone INTEGER, attempts INTEGER, retry_budget INTEGER, attempts_outside_budget INTEGER, created_at TEXT, updated_at TEXT, dissolve_after TEXT)",
            concat!(
                "SELECT c.id::text, c.status::text, c.same_zone::int::text, c.attempts::text, c.retry_budget::text, c.attempts_outside_budget::text, c.created_at::text, c.updated_at::text, c.dissolve_after::text FROM cluster_job c WHERE c.id IN (",
                cluster_job_scope!(),
                ")"
            ),
            "every cluster job holding the evaluation, its shared builds or its exec jobs",
            [
                "id",
                "status",
                "same_zone",
                "attempts",
                "retry_budget",
                "attempts_outside_budget",
                "created_at",
                "updated_at",
                "dissolve_after"
            ]
        ),
        spec!(
            "cluster_member",
            "CREATE TABLE cluster_member (id TEXT, cluster_job TEXT, evaluation TEXT, derivation_build TEXT, exec_job TEXT, role TEXT, \"primary\" INTEGER, pin TEXT, eval_index INTEGER, min_free_ram_mb INTEGER)",
            concat!(
                "SELECT m.id::text, m.cluster_job::text, m.evaluation::text, m.derivation_build::text, m.exec_job::text, m.role::text, m.\"primary\"::int::text, m.pin::text, m.eval_index::text, m.min_free_ram_mb::text FROM cluster_member m WHERE m.cluster_job IN (",
                cluster_job_scope!(),
                ")"
            ),
            "every sub job of the exported cluster jobs, so members from other evaluations are included",
            [
                "id",
                "cluster_job",
                "evaluation",
                "derivation_build",
                "exec_job",
                "role",
                "primary",
                "pin",
                "eval_index",
                "min_free_ram_mb"
            ]
        ),
        spec!(
            "cluster_attempt",
            "CREATE TABLE cluster_attempt (id TEXT, cluster_job TEXT, created_at TEXT, started_at TEXT, finished_at TEXT, outcome INTEGER)",
            concat!(
                "SELECT a.id::text, a.cluster_job::text, a.created_at::text, a.started_at::text, a.finished_at::text, a.outcome::text FROM cluster_attempt a WHERE a.cluster_job IN (",
                cluster_job_scope!(),
                ")"
            ),
            "the exported cluster jobs",
            [
                "id",
                "cluster_job",
                "created_at",
                "started_at",
                "finished_at",
                "outcome"
            ]
        ),
        spec!(
            "dispatched_job_phase",
            "CREATE TABLE dispatched_job_phase (id TEXT, dispatched_job TEXT, seq INTEGER, parent_seq INTEGER, phase INTEGER, start_ms INTEGER, end_ms INTEGER, paths INTEGER, bytes INTEGER, created_at TEXT)",
            "SELECT p.id::text, p.dispatched_job::text, p.seq::text, p.parent_seq::text, p.phase::text, p.start_ms::text, p.end_ms::text, p.paths::text, p.bytes::text, p.created_at::text FROM dispatched_job_phase p WHERE p.dispatched_job IN (SELECT id FROM dispatched_job WHERE evaluation_id = $1)",
            "the evaluation",
            [
                "id",
                "dispatched_job",
                "seq",
                "parent_seq",
                "phase",
                "start_ms",
                "end_ms",
                "paths",
                "bytes",
                "created_at"
            ]
        ),
        spec!(
            "derivation_metric",
            "CREATE TABLE derivation_metric (id TEXT, derivation TEXT, worker_id TEXT, build_time_ms INTEGER, peak_ram_mb INTEGER, oom_killed INTEGER, concurrent_builds INTEGER, cpu_core_score INTEGER, build_cores INTEGER, input_pnames TEXT, created_at TEXT)",
            concat!(
                "WITH w AS (SELECT created_at AS started, COALESCE(finished_at, (now() AT TIME ZONE 'UTC')) AS ended FROM evaluation WHERE id = $1) SELECT m.id::text, m.derivation::text, m.worker_id::text, m.build_time_ms::text, m.peak_ram_mb::text, m.oom_killed::int::text, m.concurrent_builds::text, m.cpu_core_score::text, m.build_cores::text, array_to_string(m.input_pnames, ','), m.created_at::text FROM derivation_metric m, w WHERE m.derivation IN (",
                own_derivations!(),
                ") AND m.created_at BETWEEN w.started AND w.ended"
            ),
            "the evaluation's own derivations, measured while it ran",
            [
                "id",
                "derivation",
                "worker_id",
                "build_time_ms",
                "peak_ram_mb",
                "oom_killed",
                "concurrent_builds",
                "cpu_core_score",
                "build_cores",
                "input_pnames",
                "created_at"
            ]
        ),
        spec!(
            "phase_event",
            "CREATE TABLE phase_event (id TEXT, subject_kind INTEGER, subject_id TEXT, phase INTEGER, event INTEGER, at TEXT, worker_id TEXT, detail TEXT)",
            concat!(
                "SELECT p.id::text, p.subject_kind::text, p.subject_id::text, p.phase::text, p.event::text, p.at::text, p.worker_id::text, p.detail::text FROM phase_event p WHERE p.subject_id IN (SELECT $1::uuid UNION ",
                own_shared_builds!(),
                ")"
            ),
            "the evaluation and its shared builds, so events from other evaluations are included",
            [
                "id",
                "subject_kind",
                "subject_id",
                "phase",
                "event",
                "at",
                "worker_id",
                "detail"
            ]
        ),
        spec!(
            "derivation_dependency",
            "CREATE TABLE derivation_dependency (derivation TEXT, dependency TEXT)",
            concat!(
                "SELECT dd.derivation::text, dd.dependency::text FROM derivation_dependency dd WHERE dd.derivation IN (",
                own_derivations!(),
                " UNION ",
                own_unnamed_dependencies!(),
                ")"
            ),
            "both ends of every edge exported, plus the evaluation's own derivations and direct dependency edges with no shared build",
            ["derivation", "dependency"]
        ),
        spec!(
            "store_path_reference",
            "CREATE TABLE store_path_reference (referrer TEXT, referenced TEXT)",
            concat!(
                report_cte!(),
                "SELECT r.referrer::text, r.referenced::text FROM store_path_reference r WHERE r.referrer IN (SELECT hash FROM exported_path_hashes)"
            ),
            "the references of every exported store path",
            ["referrer", "referenced"]
        ),
        spec!(
            "path_closure_completeness",
            "CREATE TABLE path_closure_completeness (hash TEXT, missing_references INTEGER, is_missing INTEGER)",
            concat!(
                report_cte!(),
                "SELECT p.hash::text, p.missing_references::text, p.is_missing::int::text FROM path_closure_completeness p WHERE p.hash IN (SELECT hash FROM exported_path_hashes UNION SELECT r.referenced FROM store_path_reference r WHERE r.referrer IN (SELECT hash FROM exported_path_hashes))"
            ),
            "every exported store path and every path such a store path references",
            ["hash", "missing_references", "is_missing"]
        ),
        spec!(
            "cached_path",
            "CREATE TABLE cached_path (id TEXT, hash TEXT, package TEXT, file_hash TEXT, file_size INTEGER, nar_size INTEGER, nar_hash TEXT, ca TEXT, created_at TEXT, deriver TEXT, \"references\" TEXT)",
            concat!(
                report_cte!(),
                "SELECT c.id::text, c.hash::text, c.package::text, c.file_hash::text, c.file_size::text, c.nar_size::text, c.nar_hash::text, c.ca::text, c.created_at::text, c.deriver::text, c.\"references\"::text FROM cached_path c WHERE c.hash IN (SELECT hash FROM exported_path_hashes)"
            ),
            "the exported derivations' outputs, .drv files and input sources, shared with every other evaluation that produced them",
            [
                "id",
                "hash",
                "package",
                "file_hash",
                "file_size",
                "nar_size",
                "nar_hash",
                "ca",
                "created_at",
                "deriver",
                "references"
            ]
        ),
        spec!(
            "cached_path_signature",
            "CREATE TABLE cached_path_signature (id TEXT, cached_path TEXT, cache TEXT, cache_name TEXT, signed INTEGER, last_fetched_at TEXT, fetch_count INTEGER, created_at TEXT)",
            concat!(
                report_cte!(),
                "SELECT s.id::text, s.cached_path::text, s.cache::text, c.name::text, (s.signature IS NOT NULL)::int::text, s.last_fetched_at::text, s.fetch_count::text, s.created_at::text FROM cached_path_signature s LEFT JOIN cache c ON c.id = s.cache WHERE s.cached_path IN (SELECT cp.id FROM cached_path cp WHERE cp.hash IN (SELECT hash FROM exported_path_hashes))"
            ),
            "the exported cached paths, one row per cache holding the path",
            [
                "id",
                "cached_path",
                "cache",
                "cache_name",
                "signed",
                "last_fetched_at",
                "fetch_count",
                "created_at"
            ]
        ),
        spec!(
            "evaluation_input_update",
            "CREATE TABLE evaluation_input_update (id TEXT, evaluation TEXT, base_commit TEXT, generator TEXT, target_inputs TEXT, bumped_inputs TEXT, discover_only INTEGER, created_at TEXT, updated_at TEXT)",
            "SELECT id::text, evaluation::text, base_commit::text, generator::text, target_inputs::text, bumped_inputs::text, discover_only::int::text, created_at::text, updated_at::text FROM evaluation_input_update WHERE evaluation = $1",
            "the evaluation's input-update sidecar",
            [
                "id",
                "evaluation",
                "base_commit",
                "generator",
                "target_inputs",
                "bumped_inputs",
                "discover_only",
                "created_at",
                "updated_at"
            ]
        ),
    ];

    SPECS
}

pub fn instance_tables() -> &'static [TableSpec] {
    const SPECS: &[TableSpec] = &[
        spec!(
            "worker_registration",
            "CREATE TABLE worker_registration (id TEXT, peer_id TEXT, worker_id TEXT, created_at TEXT, managed INTEGER, url TEXT, active INTEGER, display_name TEXT, created_by TEXT, enable_network INTEGER, enable_secrets INTEGER, enable_exec INTEGER, enable_eval INTEGER, enable_build INTEGER)",
            "SELECT id::text, peer_id::text, worker_id::text, created_at::text, managed::int::text, url::text, active::int::text, display_name::text, created_by::text, enable_network::int::text, enable_secrets::int::text, enable_exec::int::text, enable_eval::int::text, enable_build::int::text FROM worker_registration WHERE $1 IS NOT NULL",
            "the whole instance",
            [
                "id",
                "peer_id",
                "worker_id",
                "created_at",
                "managed",
                "url",
                "active",
                "display_name",
                "created_by",
                "enable_network",
                "enable_secrets",
                "enable_exec",
                "enable_eval",
                "enable_build"
            ]
        ),
        spec!(
            "worker_connection",
            "CREATE TABLE worker_connection (id TEXT, worker_id TEXT, connected_at TEXT, disconnected_at TEXT, capabilities TEXT, reason INTEGER)",
            "WITH w AS (SELECT created_at AS started, COALESCE(finished_at, (now() AT TIME ZONE \'UTC\')) AS ended FROM evaluation WHERE id = $1) SELECT c.id::text, c.worker_id::text, c.connected_at::text, c.disconnected_at::text, c.capabilities::text, c.reason::text FROM worker_connection c, w WHERE c.worker_id IN (SELECT worker_id FROM dispatched_job WHERE evaluation_id = $1) AND c.connected_at <= w.ended AND (c.disconnected_at IS NULL OR c.disconnected_at >= w.started)",
            "the workers that ran this evaluation, while it ran",
            [
                "id",
                "worker_id",
                "connected_at",
                "disconnected_at",
                "capabilities",
                "reason"
            ]
        ),
        spec!(
            "worker_sample",
            "CREATE TABLE worker_sample (id TEXT, worker_id TEXT, at TEXT, cpu_usage_pct REAL, ram_free_mb INTEGER, ram_total_mb INTEGER, disk_speed_mbps REAL, upload_speed_mbps REAL, download_speed_mbps REAL, assigned_jobs INTEGER, max_concurrent_builds INTEGER, state INTEGER, capabilities TEXT)",
            "WITH w AS (SELECT created_at AS started, COALESCE(finished_at, (now() AT TIME ZONE \'UTC\')) AS ended FROM evaluation WHERE id = $1) SELECT s.id::text, s.worker_id::text, s.at::text, s.cpu_usage_pct::text, s.ram_free_mb::text, s.ram_total_mb::text, s.disk_speed_mbps::text, s.upload_speed_mbps::text, s.download_speed_mbps::text, s.assigned_jobs::text, s.max_concurrent_builds::text, s.state::text, s.capabilities::text FROM worker_sample s, w WHERE s.worker_id IN (SELECT worker_id FROM dispatched_job WHERE evaluation_id = $1) AND s.at BETWEEN w.started AND w.ended",
            "the workers that ran this evaluation, while it ran",
            [
                "id",
                "worker_id",
                "at",
                "cpu_usage_pct",
                "ram_free_mb",
                "ram_total_mb",
                "disk_speed_mbps",
                "upload_speed_mbps",
                "download_speed_mbps",
                "assigned_jobs",
                "max_concurrent_builds",
                "state",
                "capabilities"
            ]
        ),
        spec!(
            "cache_upstream",
            "CREATE TABLE cache_upstream (id TEXT, cache TEXT, display_name TEXT, mode INTEGER, upstream_cache TEXT, url TEXT, public_key TEXT, kind INTEGER, remote_cache_name TEXT, active INTEGER, never_copy_to_cache INTEGER)",
            "SELECT u.id::text, u.cache::text, u.display_name::text, u.mode::text, u.upstream_cache::text, u.url::text, u.public_key::text, u.kind::text, u.remote_cache_name::text, u.active::int::text, u.never_copy_to_cache::int::text FROM cache_upstream u WHERE u.cache IN (SELECT cache FROM project_cache WHERE project = $1)",
            "the caches this project subscribes to",
            [
                "id",
                "cache",
                "display_name",
                "mode",
                "upstream_cache",
                "url",
                "public_key",
                "kind",
                "remote_cache_name",
                "active",
                "never_copy_to_cache"
            ]
        ),
        spec!(
            "upstream_narinfo",
            "CREATE TABLE upstream_narinfo (upstream TEXT, store_hash TEXT, hit INTEGER, checked_at TEXT)",
            "SELECT n.upstream::text, n.store_hash::text, (n.narinfo IS NOT NULL)::int::text, n.checked_at::text FROM upstream_narinfo n WHERE n.upstream IN (SELECT u.id FROM cache_upstream u WHERE u.cache IN (SELECT cache FROM project_cache WHERE project = $1))",
            "the stored answers of the upstreams this project's caches use",
            ["upstream", "store_hash", "hit", "checked_at"]
        ),
        spec!(
            "upstream_metric",
            "CREATE TABLE upstream_metric (id TEXT, bucket_time TEXT, latency_ms_sum INTEGER, request_count INTEGER, narinfo_hits INTEGER, narinfo_misses INTEGER, upstream_url TEXT)",
            "SELECT id::text, bucket_time::text, latency_ms_sum::text, request_count::text, narinfo_hits::text, narinfo_misses::text, upstream_url::text FROM upstream_metric WHERE $1 IS NOT NULL AND bucket_time > (now() AT TIME ZONE \'UTC\') - interval \'7 days\'",
            "the whole instance, last 7 days",
            [
                "id",
                "bucket_time",
                "latency_ms_sum",
                "request_count",
                "narinfo_hits",
                "narinfo_misses",
                "upstream_url"
            ]
        ),
        spec!(
            "message_timing",
            "CREATE TABLE message_timing (metric TEXT, message_kind TEXT, minute TEXT, count INTEGER, sum REAL, min REAL, max REAL)",
            "WITH w AS (SELECT created_at AS started, COALESCE(finished_at, (now() AT TIME ZONE \'UTC\')) AS ended FROM evaluation WHERE id = $1) SELECT m.metric::text, (m.scope->>\'label\')::text, m.bucket_start::text, m.count::text, m.sum::text, m.min::text, m.max::text FROM metric_rollup m, w WHERE m.granularity = 0 AND m.metric IN (\'graph.transaction_ms\', \'scheduler.message_ms\', \'scheduler.abandoned_dispatch_claims\') AND m.bucket_start BETWEEN date_trunc(\'minute\', w.started) AND w.ended",
            "the whole instance, while this evaluation ran",
            [
                "metric",
                "message_kind",
                "minute",
                "count",
                "sum",
                "min",
                "max"
            ]
        ),
        spec!(
            "team_worker",
            "CREATE TABLE team_worker (id TEXT, team TEXT, worker_id TEXT, display_name TEXT, url TEXT, active INTEGER, gradient_ci INTEGER, enable_network INTEGER, enable_secrets INTEGER, enable_exec INTEGER, enable_eval INTEGER, enable_build INTEGER, created_by TEXT, created_at TEXT)",
            "SELECT id::text, team::text, worker_id::text, display_name::text, url::text, active::int::text, gradient_ci::int::text, enable_network::int::text, enable_secrets::int::text, enable_exec::int::text, enable_eval::int::text, enable_build::int::text, created_by::text, created_at::text FROM team_worker WHERE $1 IS NOT NULL",
            "the whole instance",
            [
                "id",
                "team",
                "worker_id",
                "display_name",
                "url",
                "active",
                "gradient_ci",
                "enable_network",
                "enable_secrets",
                "enable_exec",
                "enable_eval",
                "enable_build",
                "created_by",
                "created_at"
            ]
        ),
        spec!(
            "team_project",
            "CREATE TABLE team_project (id TEXT, team TEXT, project TEXT, includes_users INTEGER, includes_workers INTEGER, created_at TEXT)",
            "SELECT id::text, team::text, project::text, includes_users::int::text, includes_workers::int::text, created_at::text FROM team_project WHERE project = $1",
            "this project's team grants",
            [
                "id",
                "team",
                "project",
                "includes_users",
                "includes_workers",
                "created_at"
            ]
        ),
    ];

    SPECS
}

/// `spec` drops `env` and `args`, and a phase payload stays opaque. A job puts its own values in
/// both.
pub fn exec_tables() -> &'static [TableSpec] {
    const SPECS: &[TableSpec] = &[
        spec!(
            "exec_job",
            "CREATE TABLE exec_job (id TEXT, evaluation TEXT, entry_point TEXT, program_derivation TEXT, image_derivation TEXT, node_index INTEGER, requirement TEXT, spec TEXT, retries_left INTEGER, status INTEGER, waiting_reason TEXT, message TEXT, keep_vm_running INTEGER, waits_for_manual_start INTEGER, waits_for_entry_points TEXT, program_exit_code INTEGER, created_at TEXT, started_at TEXT, finished_at TEXT)",
            "SELECT e.id::text, e.evaluation::text, e.entry_point::text, e.program_derivation::text, e.image_derivation::text, e.node_index::text, e.requirement::text, (e.spec - 'env' - 'args')::text, e.retries_left::text, e.status::text, e.waiting_reason::text, e.message::text, e.keep_vm_running::int::text, e.waits_for_manual_start::int::text, e.waits_for_entry_points::text, e.program_exit_code::text, e.created_at::text, e.started_at::text, e.finished_at::text FROM exec_job e WHERE e.evaluation = $1",
            "the evaluation, without each job's environment and arguments",
            [
                "id",
                "evaluation",
                "entry_point",
                "program_derivation",
                "image_derivation",
                "node_index",
                "requirement",
                "spec",
                "retries_left",
                "status",
                "waiting_reason",
                "message",
                "keep_vm_running",
                "waits_for_manual_start",
                "waits_for_entry_points",
                "program_exit_code",
                "created_at",
                "started_at",
                "finished_at"
            ]
        ),
        spec!(
            "exec_job_attempt",
            "CREATE TABLE exec_job_attempt (id TEXT, exec_job TEXT, assignment_id TEXT, worker TEXT, number INTEGER, started_at TEXT, ended_at TEXT, end_reason INTEGER, message TEXT, master_port INTEGER, guest_address TEXT)",
            concat!(
                "SELECT a.id::text, a.exec_job::text, a.assignment_id::text, a.worker::text, a.number::text, a.started_at::text, a.ended_at::text, a.end_reason::text, a.message::text, a.master_port::text, a.guest_address::text FROM exec_job_attempt a WHERE a.exec_job IN (",
                own_exec_jobs!(),
                ")"
            ),
            "the evaluation's exec jobs",
            [
                "id",
                "exec_job",
                "assignment_id",
                "worker",
                "number",
                "started_at",
                "ended_at",
                "end_reason",
                "message",
                "master_port",
                "guest_address"
            ]
        ),
        spec!(
            "exec_job_phase",
            "CREATE TABLE exec_job_phase (id TEXT, exec_job TEXT, attempt TEXT, name TEXT, payload_bytes INTEGER, created_at TEXT)",
            concat!(
                "SELECT p.id::text, p.exec_job::text, p.attempt::text, p.name::text, octet_length(p.payload)::text, p.created_at::text FROM exec_job_phase p WHERE p.exec_job IN (",
                own_exec_jobs!(),
                ")"
            ),
            "the evaluation's exec jobs, with each payload's size instead of its content",
            [
                "id",
                "exec_job",
                "attempt",
                "name",
                "payload_bytes",
                "created_at"
            ]
        ),
        spec!(
            "exec_job_metric",
            "CREATE TABLE exec_job_metric (exec_job TEXT, attempt TEXT, sequence INTEGER, received_at TEXT, window_ms INTEGER, cpu_avg REAL, cpu_max REAL, ram_avg_bytes INTEGER, ram_max_bytes INTEGER, ram_total_bytes INTEGER, disk_max_bytes INTEGER, disk_total_bytes INTEGER)",
            concat!(
                "SELECT m.exec_job::text, m.attempt::text, m.sequence::text, m.received_at::text, m.window_ms::text, m.cpu_avg::text, m.cpu_max::text, m.ram_avg_bytes::text, m.ram_max_bytes::text, m.ram_total_bytes::text, m.disk_max_bytes::text, m.disk_total_bytes::text FROM exec_job_metric m WHERE m.exec_job IN (",
                own_exec_jobs!(),
                ")"
            ),
            "the evaluation's exec jobs",
            [
                "exec_job",
                "attempt",
                "sequence",
                "received_at",
                "window_ms",
                "cpu_avg",
                "cpu_max",
                "ram_avg_bytes",
                "ram_max_bytes",
                "ram_total_bytes",
                "disk_max_bytes",
                "disk_total_bytes"
            ]
        ),
        spec!(
            "exec_job_continuation",
            "CREATE TABLE exec_job_continuation (exec_job TEXT, evaluation TEXT, attributes TEXT, status INTEGER, message TEXT, created_at TEXT, updated_at TEXT)",
            concat!(
                "SELECT c.exec_job::text, c.evaluation::text, c.attributes::text, c.status::text, c.message::text, c.created_at::text, c.updated_at::text FROM exec_job_continuation c WHERE c.exec_job IN (",
                own_exec_jobs!(),
                ")"
            ),
            "the evaluation's exec jobs",
            [
                "exec_job",
                "evaluation",
                "attributes",
                "status",
                "message",
                "created_at",
                "updated_at"
            ]
        ),
        spec!(
            "exec_job_output",
            "CREATE TABLE exec_job_output (exec_job TEXT, path TEXT, size INTEGER, content_type TEXT, created_at TEXT, updated_at TEXT)",
            concat!(
                "SELECT o.exec_job::text, o.path::text, o.size::text, o.content_type::text, o.created_at::text, o.updated_at::text FROM exec_job_output o WHERE o.exec_job IN (",
                own_exec_jobs!(),
                ")"
            ),
            "the evaluation's exec jobs, listing each output file without its content",
            [
                "exec_job",
                "path",
                "size",
                "content_type",
                "created_at",
                "updated_at"
            ]
        ),
        spec!(
            "exec_job_pull_request",
            "CREATE TABLE exec_job_pull_request (id TEXT, exec_job TEXT, git_host_connection TEXT, url TEXT, branch TEXT, number INTEGER, created_at TEXT)",
            concat!(
                "SELECT r.id::text, r.exec_job::text, r.git_host_connection::text, r.url::text, r.branch::text, r.number::text, r.created_at::text FROM exec_job_pull_request r WHERE r.exec_job IN (",
                own_exec_jobs!(),
                ")"
            ),
            "the evaluation's exec jobs",
            [
                "id",
                "exec_job",
                "git_host_connection",
                "url",
                "branch",
                "number",
                "created_at"
            ]
        ),
    ];

    SPECS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::ReportOptions;

    fn all_tables() -> impl Iterator<Item = &'static TableSpec> {
        eval_scope_tables()
            .iter()
            .chain(instance_tables())
            .chain(exec_tables())
    }

    #[test]
    fn only_the_free_text_columns_are_matched_against_pseudonyms() {
        for spec in all_tables() {
            for column in spec.columns {
                let r = crate::redact::Redactor::new(ReportOptions {
                    anonymize_identities: true,
                    anonymize_packages: true,
                    include_logs: true,
                    include_instance: true,
                    include_exec: true,
                });
                redact_value(&r, spec.name, column, Some("probe".to_owned()));
                assert_eq!(
                    r.matcher_compilations() > 0,
                    is_pseudonym_matched_free_text(spec.name, column),
                    "{}.{column}",
                    spec.name
                );
            }
        }
    }

    fn spec_named(name: &str) -> &'static TableSpec {
        all_tables().find(|s| s.name == name).expect("spec exists")
    }

    #[test]
    fn a_commit_message_is_redacted_against_the_minted_pseudonyms() {
        let r = redactor(true, false);
        let repo = "git@example.invalid:acme/infra.git";
        r.identity(repo, "repo");

        let out = redact_value(
            &r,
            "commit",
            "message",
            Some(format!("fix the build for {repo}")),
        )
        .expect("value");
        assert!(!out.contains("acme/infra"), "{out}");
    }

    #[test]
    fn a_signature_row_names_its_cache() {
        let spec = spec_named("cached_path_signature");
        assert!(spec.columns.contains(&"cache_name"), "{:?}", spec.columns);
        let r = redactor(true, false);
        assert_ne!(
            redact_value(
                &r,
                "cached_path_signature",
                "cache_name",
                Some("wavelens-prod".into())
            ),
            Some("wavelens-prod".into()),
            "a cache name is an identity and follows cache_upstream's policy"
        );
    }

    fn redactor(identities: bool, packages: bool) -> Redactor {
        Redactor::new(ReportOptions {
            anonymize_identities: identities,
            anonymize_packages: packages,
            include_logs: true,
            include_instance: true,
            include_exec: true,
        })
    }

    #[test]
    fn redaction_policy_covers_the_identifying_columns() {
        let r = redactor(true, true);
        let repo = "git@git.supersandro.de:sandro/nixos-config.git";
        assert_ne!(
            redact_value(&r, "evaluation", "repository", Some(repo.into())),
            Some(repo.into())
        );
        assert_ne!(
            redact_value(&r, "derivation", "name", Some("hello-2.12".into())),
            Some("hello-2.12".into())
        );
        assert_ne!(
            redact_value(
                &r,
                "worker_connection",
                "worker_id",
                Some("builder-1".into())
            ),
            Some("builder-1".into())
        );
    }

    #[test]
    fn a_worker_named_by_a_cluster_pin_or_an_exec_attempt_gets_one_pseudonym() {
        let r = redactor(true, false);
        let fleet = redact_value(&r, "worker_sample", "worker_id", Some("gpu-1".into()));
        let pin = redact_value(&r, "cluster_member", "pin", Some("gpu-1".into()));
        let attempt = redact_value(&r, "exec_job_attempt", "worker", Some("gpu-1".into()));

        assert_ne!(pin, Some("gpu-1".into()));
        assert_eq!(pin, fleet, "a pin has to join against the fleet tables");
        assert_eq!(attempt, fleet);
    }

    #[test]
    fn report_export_removes_user_password_and_query_from_upstream_cache_urls_in_both_columns_with_and_without_anonymized_identities()
     {
        let stored = "https://user:secret@cache.example/path?token=x";
        for anonymize_identities in [false, true] {
            let r = redactor(anonymize_identities, false);
            for (table, column) in [
                ("cache_upstream", "url"),
                ("upstream_metric", "upstream_url"),
            ] {
                let exported =
                    redact_value(&r, table, column, Some(stored.into())).unwrap_or_default();
                for secret in ["secret", "user", "token"] {
                    assert!(
                        !exported.contains(secret),
                        "{table}.{column} with anonymize_identities={anonymize_identities} exported {exported}"
                    );
                }
            }
        }
        assert_eq!(
            redact_value(
                &redactor(false, false),
                "cache_upstream",
                "url",
                Some(stored.into())
            ),
            Some("https://cache.example/path".into())
        );
    }

    #[test]
    fn evaluation_report_export_writes_original_hashes_under_rotated_store_path_mapping() {
        use gradient_entity::ids::CacheId;
        use gradient_entity::{
            EXAMPLE_ORIGINAL_HASH as O, EXAMPLE_STORED_HASH as S, RotatedHashMapping,
            StorePathMapper,
        };
        use std::sync::Arc;

        let mapper = StorePathMapper::for_cache(Arc::new(RotatedHashMapping), CacheId::nil());
        let map = |table: &str, column: &str, value: String| {
            map_stored_value_to_original_form(&mapper, table, column, Some(value))
        };

        assert_eq!(map("derivation_output", "hash", S.into()), Some(O.into()));
        assert_eq!(
            map("cached_path", "deriver", format!("/nix/store/{S}-a.drv")),
            Some(format!("/nix/store/{O}-a.drv"))
        );
        assert_eq!(
            map(
                "derivation_output",
                "references_list",
                format!("/nix/store/{S}-a /nix/store/{S}-b")
            ),
            Some(format!("/nix/store/{O}-a /nix/store/{O}-b"))
        );
        let spec = map(
            "exec_job",
            "spec",
            format!(r#"{{"program":"/nix/store/{S}-app/bin/app","image":null}}"#),
        )
        .expect("spec");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&spec).expect("json"),
            serde_json::json!({ "program": format!("/nix/store/{O}-app/bin/app"), "image": null })
        );
        let job_context = map(
            "dispatched_job",
            "job_context",
            format!(r#"{{"derivations":[{{"drv_path":"{S}-a.drv","pname":"a"}}]}}"#),
        )
        .expect("job context");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&job_context).expect("json"),
            serde_json::json!({ "derivations": [{ "drv_path": format!("{O}-a.drv"), "pname": "a" }] })
        );
        assert_eq!(
            map("derivation", "name", format!("{S}-name")),
            Some(format!("{S}-name"))
        );
    }

    #[test]
    fn a_column_with_no_policy_passes_through_untouched() {
        let r = redactor(true, true);
        assert_eq!(
            redact_value(&r, "evaluation", "status", Some("7".into())),
            Some("7".into())
        );
        assert_eq!(redact_value(&r, "evaluation", "repository", None), None);
    }
}
