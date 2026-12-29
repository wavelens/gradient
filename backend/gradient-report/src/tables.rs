/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Columns are named one by one and never with `*`. A table gaining a secret column later cannot
//! start exporting it unnoticed. Booleans are cast to `int` and everything else to `text`. SQLite
//! column affinity is converting each value back on insert.

use gradient_types::StorePathMapper;
use gradient_util::http_base_url::strip_url_credentials_query_and_fragment_from_text;

use crate::json_values::rewrite_json_column;
use crate::redact::Redactor;
use crate::schema::ReportOptions;

pub type Row = Vec<Option<String>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnValueChange {
    Plain,
    Identity(&'static str),
    Feature,
    Url,
    Repository,
    Package,
    PackageList,
    Attribute,
    StoreHash,
    StorePath,
    StorePathList,
    FreeText,
    Json,
    JsonWithInstance,
    JsonForSuperuser,
    UnknownText,
}

impl ColumnValueChange {
    pub fn is_exported(self, opts: &ReportOptions, superuser: bool) -> bool {
        match self {
            Self::JsonWithInstance => opts.include_instance,
            Self::JsonForSuperuser => opts.include_instance && superuser,
            _ => true,
        }
    }

    pub fn can_change_text(self, opts: &ReportOptions) -> bool {
        match self {
            Self::Plain | Self::StoreHash => false,
            Self::Url
            | Self::Repository
            | Self::FreeText
            | Self::Json
            | Self::JsonWithInstance
            | Self::JsonForSuperuser
            | Self::UnknownText => true,
            Self::Identity(_) | Self::Feature => opts.anonymize_identities,
            Self::Package
            | Self::PackageList
            | Self::Attribute
            | Self::StorePath
            | Self::StorePathList => opts.anonymize_packages,
        }
    }

    pub fn apply(
        self,
        redactor: &mut Redactor,
        mapper: &StorePathMapper,
        column: &str,
        value: String,
    ) -> String {
        let original = |text: &str| {
            mapper
                .outbound_text(text)
                .unwrap_or_else(|_| text.to_owned())
        };
        match self {
            Self::Plain => value,
            Self::Identity(kind) => redactor.identity(&value, kind),
            Self::Feature => redactor.feature(&value),
            Self::Url => redactor.url(&value),
            Self::Repository => redactor.repository(&mapper.outbound_if_store_path(&value)),
            Self::Package => redactor.package(&value),
            Self::PackageList => map_words(value.split(','), ",", |name| redactor.package(name)),
            Self::Attribute => redactor.attribute(&value),
            Self::StoreHash => original(&value),
            Self::StorePath => redactor.store_path(&original(&value)),
            Self::StorePathList => map_words(value.split_whitespace(), " ", |path| {
                redactor.store_path(&original(path))
            }),
            Self::FreeText => {
                let text = strip_url_credentials_query_and_fragment_from_text(&value);
                redactor.register_tokens_from_text(&text);
                text
            }
            Self::Json | Self::JsonWithInstance | Self::JsonForSuperuser => {
                rewrite_json_column(redactor, mapper, column, &value)
            }
            Self::UnknownText => redactor.anonymize_unknown(&value),
        }
    }
}

fn map_words<'a>(
    words: impl Iterator<Item = &'a str>,
    separator: &str,
    change: impl FnMut(&str) -> String,
) -> String {
    words.map(change).collect::<Vec<_>>().join(separator)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectParameters {
    Evaluation,
    Project,
    EvaluationAndCaches,
}

pub struct TableSpec {
    pub name: &'static str,
    pub ddl: &'static str,
    pub sql: &'static str,
    pub scope: &'static str,
    pub superuser_select: Option<(&'static str, &'static str)>,
    pub parameters: SelectParameters,
    pub columns: &'static [(&'static str, ColumnValueChange)],
}

impl TableSpec {
    pub fn column_names(&self) -> impl Iterator<Item = &'static str> {
        self.columns.iter().map(|(name, _)| *name)
    }

    pub fn select_and_scope(&self, superuser: bool) -> (&'static str, &'static str) {
        self.superuser_select
            .filter(|_| superuser)
            .unwrap_or((self.sql, self.scope))
    }

    pub fn has_free_text(&self) -> bool {
        self.columns
            .iter()
            .any(|(_, change)| *change == ColumnValueChange::FreeText)
    }
}

macro_rules! spec {
    (@superuser) => { None };
    (@superuser $sql:literal, $scope:literal) => { Some(($sql, $scope)) };
    (
        $name:literal, $ddl:literal, $sql:expr, $scope:literal,
        $((superuser = $superuser:literal => $superuser_scope:literal),)?
        $parameters:ident,
        [$($col:literal => $change:ident $(($kind:literal))?),* $(,)?]
    ) => {
        TableSpec {
            name: $name,
            ddl: $ddl,
            sql: $sql,
            scope: $scope,
            superuser_select: spec!(@superuser $($superuser, $superuser_scope)?),
            parameters: SelectParameters::$parameters,
            columns: &[$(($col, ColumnValueChange::$change $(($kind))?)),*],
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

macro_rules! is_readable_cache {
    () => {
        "(s.cache IN (SELECT pc.cache FROM project_cache pc WHERE pc.project = $3::uuid) OR $2::uuid[] IS NULL OR s.cache = ANY($2::uuid[]))"
    };
}

macro_rules! exported_json_keys {
    ($column:literal, $keys:literal) => {
        concat!(
            "(SELECT COALESCE(jsonb_object_agg(k.key, k.value), '{}'::jsonb) FROM jsonb_each(",
            $column,
            ") k WHERE k.key = ANY(ARRAY[",
            $keys,
            "]))"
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
            Evaluation,
            [
                "id" => Plain,
                "task" => Plain,
                "repository" => Repository,
                "commit_id" => Plain,
                "wildcard" => Attribute,
                "status" => Plain,
                "previous" => Plain,
                "next" => Plain,
                "created_at" => Plain,
                "updated_at" => Plain,
                "flake_source" => Repository,
                "waiting_reason" => Json,
                "trigger_id" => Plain,
                "concurrent" => Plain,
                "fetch_started_at" => Plain,
                "eval_flake_started_at" => Plain,
                "eval_drv_started_at" => Plain,
                "building_started_at" => Plain,
                "finished_at" => Plain,
                "started_by" => Identity("user"),
                "cache_status" => Plain,
                "kind" => Plain,
            ]
        ),
        spec!(
            "commit",
            "CREATE TABLE \"commit\" (id TEXT, hash TEXT, author TEXT, author_name TEXT, message TEXT)",
            "SELECT c.id::text, encode(c.hash, 'hex'), c.author::text, c.author_name::text, c.message::text FROM commit c WHERE c.id IN (SELECT commit FROM evaluation WHERE id = $1)",
            "the evaluation's commit",
            Evaluation,
            [
                "id" => Plain,
                "hash" => Identity("commit"),
                "author" => Identity("user"),
                "author_name" => Identity("user"),
                "message" => FreeText,
            ]
        ),
        spec!(
            "evaluation_message",
            "CREATE TABLE evaluation_message (id TEXT, evaluation TEXT, level INTEGER, message TEXT, source TEXT, created_at TEXT)",
            "SELECT id::text, evaluation::text, level::text, message::text, source::text, created_at::text FROM evaluation_message WHERE evaluation = $1",
            "the evaluation",
            Evaluation,
            [
                "id" => Plain,
                "evaluation" => Plain,
                "level" => Plain,
                "message" => FreeText,
                "source" => Attribute,
                "created_at" => Plain,
            ]
        ),
        spec!(
            "evaluation_metric",
            "CREATE TABLE evaluation_metric (id TEXT, evaluation TEXT, total_thunks INTEGER, fn_calls INTEGER, primop_calls INTEGER, lookups INTEGER, alloc_bytes INTEGER, peak_heap_mb INTEGER, peak_rss_mb INTEGER, fetch_ms INTEGER, eval_flake_ms INTEGER, eval_drv_ms INTEGER, total_eval_ms INTEGER, worker_id TEXT, created_at TEXT)",
            "SELECT id::text, evaluation::text, total_thunks::text, fn_calls::text, primop_calls::text, lookups::text, alloc_bytes::text, peak_heap_mb::text, peak_rss_mb::text, fetch_ms::text, eval_flake_ms::text, eval_drv_ms::text, total_eval_ms::text, worker_id::text, created_at::text FROM evaluation_metric WHERE evaluation = $1",
            "the evaluation",
            Evaluation,
            [
                "id" => Plain,
                "evaluation" => Plain,
                "total_thunks" => Plain,
                "fn_calls" => Plain,
                "primop_calls" => Plain,
                "lookups" => Plain,
                "alloc_bytes" => Plain,
                "peak_heap_mb" => Plain,
                "peak_rss_mb" => Plain,
                "fetch_ms" => Plain,
                "eval_flake_ms" => Plain,
                "eval_drv_ms" => Plain,
                "total_eval_ms" => Plain,
                "worker_id" => Identity("worker"),
                "created_at" => Plain,
            ]
        ),
        spec!(
            "entry_point",
            "CREATE TABLE entry_point (id TEXT, task TEXT, evaluation TEXT, created_at TEXT, eval TEXT, repo_check_id TEXT, derivation TEXT)",
            "SELECT id::text, task::text, evaluation::text, created_at::text, eval::text, repo_check_id::text, derivation::text FROM entry_point WHERE evaluation = $1",
            "the evaluation",
            Evaluation,
            [
                "id" => Plain,
                "task" => Plain,
                "evaluation" => Plain,
                "created_at" => Plain,
                "eval" => Attribute,
                "repo_check_id" => Identity("check"),
                "derivation" => Plain,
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
            Evaluation,
            [
                "id" => Plain,
                "evaluation" => Plain,
                "derivation" => Plain,
                "derivation_build" => Plain,
                "score" => Plain,
                "score_breakdown" => JsonWithInstance,
                "created_at" => Plain,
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
            Evaluation,
            [
                "id" => Plain,
                "derivation" => Plain,
                "status" => Plain,
                "cache_available" => Plain,
                "probed" => Plain,
                "substituted" => Plain,
                "attempt" => Plain,
                "timeout_secs" => Plain,
                "max_silent_secs" => Plain,
                "created_at" => Plain,
                "updated_at" => Plain,
                "queued_at" => Plain,
                "ready_at" => Plain,
                "dispatched_at" => Plain,
                "fetchable" => Plain,
                "blocking_deps" => Plain,
                "wanted" => Plain,
                "missing_runtime_deps" => Plain,
                "last_unblocked_parent_id" => Plain,
                "unneeded_outputs" => Plain,
                "probed_at" => Plain,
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
            Evaluation,
            [
                "id" => Plain,
                "created_at" => Plain,
                "architecture" => Plain,
                "hash" => StoreHash,
                "name" => Package,
                "pname" => Package,
                "prefer_local_build" => Plain,
                "allow_substitutes" => Plain,
                "closure_size" => Plain,
                "is_fixed_output" => Plain,
                "inputs_recorded" => Plain,
                "unrecorded_input_closure_count" => Plain,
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
            Evaluation,
            [
                "id" => Plain,
                "derivation" => Plain,
                "name" => Plain,
                "hash" => StoreHash,
                "package" => Package,
                "ca" => Plain,
                "nar_size" => Plain,
                "created_at" => Plain,
                "external_url" => Url,
                "nar_hash" => Plain,
                "file_size" => Plain,
                "references_list" => StorePathList,
                "deriver" => StorePath,
                "file_hash" => Plain,
                "verified_by_upstream" => Plain,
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
            Evaluation,
            [
                "derivation" => Plain,
                "hash" => StoreHash,
                "store_path" => StorePath,
                "created_at" => Plain,
            ]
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
            Evaluation,
            [
                "id" => Plain,
                "build_job" => Plain,
                "derivation_build" => Plain,
                "dispatched_job" => Plain,
                "substitute" => Plain,
                "outcome" => Plain,
                "reason" => Plain,
                "failure_message" => FreeText,
                "build_context" => Json,
                "build_started_at" => Plain,
                "build_finished_at" => Plain,
                "created_at" => Plain,
            ]
        ),
        spec!(
            "dispatched_job",
            "CREATE TABLE dispatched_job (id TEXT, kind INTEGER, evaluation_id TEXT, project TEXT, task TEXT, worker_id TEXT, score REAL, queued_at TEXT, ready_at TEXT, dispatched_at TEXT, finished_at TEXT, outcome INTEGER, score_breakdown TEXT, worker_context TEXT, job_context TEXT, candidates TEXT, created_at TEXT, instance_context TEXT, worker_elapsed_ms INTEGER, cluster_attempt TEXT)",
            "SELECT id::text, kind::text, evaluation_id::text, project::text, task::text, worker_id::text, score::text, queued_at::text, ready_at::text, dispatched_at::text, finished_at::text, outcome::text, score_breakdown::text, worker_context::text, job_context::text, candidates::text, created_at::text, instance_context::text, worker_elapsed_ms::text, cluster_attempt::text FROM dispatched_job WHERE evaluation_id = $1",
            "the evaluation",
            Evaluation,
            [
                "id" => Plain,
                "kind" => Plain,
                "evaluation_id" => Plain,
                "project" => Plain,
                "task" => Plain,
                "worker_id" => Identity("worker"),
                "score" => Plain,
                "queued_at" => Plain,
                "ready_at" => Plain,
                "dispatched_at" => Plain,
                "finished_at" => Plain,
                "outcome" => Plain,
                "score_breakdown" => JsonWithInstance,
                "worker_context" => JsonWithInstance,
                "job_context" => JsonWithInstance,
                "candidates" => JsonForSuperuser,
                "created_at" => Plain,
                "instance_context" => JsonForSuperuser,
                "worker_elapsed_ms" => Plain,
                "cluster_attempt" => Plain,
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
            Evaluation,
            [
                "id" => Plain,
                "status" => Plain,
                "same_zone" => Plain,
                "attempts" => Plain,
                "retry_budget" => Plain,
                "attempts_outside_budget" => Plain,
                "created_at" => Plain,
                "updated_at" => Plain,
                "dissolve_after" => Plain,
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
            Evaluation,
            [
                "id" => Plain,
                "cluster_job" => Plain,
                "evaluation" => Plain,
                "derivation_build" => Plain,
                "exec_job" => Plain,
                "role" => Plain,
                "primary" => Plain,
                "pin" => Identity("worker"),
                "eval_index" => Plain,
                "min_free_ram_mb" => Plain,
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
            Evaluation,
            [
                "id" => Plain,
                "cluster_job" => Plain,
                "created_at" => Plain,
                "started_at" => Plain,
                "finished_at" => Plain,
                "outcome" => Plain,
            ]
        ),
        spec!(
            "dispatched_job_phase",
            "CREATE TABLE dispatched_job_phase (id TEXT, dispatched_job TEXT, seq INTEGER, parent_seq INTEGER, phase INTEGER, start_ms INTEGER, end_ms INTEGER, paths INTEGER, bytes INTEGER, created_at TEXT)",
            "SELECT p.id::text, p.dispatched_job::text, p.seq::text, p.parent_seq::text, p.phase::text, p.start_ms::text, p.end_ms::text, p.paths::text, p.bytes::text, p.created_at::text FROM dispatched_job_phase p WHERE p.dispatched_job IN (SELECT id FROM dispatched_job WHERE evaluation_id = $1)",
            "the evaluation",
            Evaluation,
            [
                "id" => Plain,
                "dispatched_job" => Plain,
                "seq" => Plain,
                "parent_seq" => Plain,
                "phase" => Plain,
                "start_ms" => Plain,
                "end_ms" => Plain,
                "paths" => Plain,
                "bytes" => Plain,
                "created_at" => Plain,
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
            Evaluation,
            [
                "id" => Plain,
                "derivation" => Plain,
                "worker_id" => Identity("worker"),
                "build_time_ms" => Plain,
                "peak_ram_mb" => Plain,
                "oom_killed" => Plain,
                "concurrent_builds" => Plain,
                "cpu_core_score" => Plain,
                "build_cores" => Plain,
                "input_pnames" => PackageList,
                "created_at" => Plain,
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
            Evaluation,
            [
                "id" => Plain,
                "subject_kind" => Plain,
                "subject_id" => Plain,
                "phase" => Plain,
                "event" => Plain,
                "at" => Plain,
                "worker_id" => Identity("worker"),
                "detail" => Json,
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
            Evaluation,
            [
                "derivation" => Plain,
                "dependency" => Plain,
            ]
        ),
        spec!(
            "store_path_reference",
            "CREATE TABLE store_path_reference (referrer TEXT, referenced TEXT)",
            concat!(
                report_cte!(),
                "SELECT r.referrer::text, r.referenced::text FROM store_path_reference r WHERE r.referrer IN (SELECT hash FROM exported_path_hashes)"
            ),
            "the references of every exported store path",
            Evaluation,
            [
                "referrer" => StoreHash,
                "referenced" => StoreHash,
            ]
        ),
        spec!(
            "path_closure_completeness",
            "CREATE TABLE path_closure_completeness (hash TEXT, missing_references INTEGER, is_missing INTEGER)",
            concat!(
                report_cte!(),
                "SELECT p.hash::text, p.missing_references::text, p.is_missing::int::text FROM path_closure_completeness p WHERE p.hash IN (SELECT hash FROM exported_path_hashes UNION SELECT r.referenced FROM store_path_reference r WHERE r.referrer IN (SELECT hash FROM exported_path_hashes))"
            ),
            "every exported store path and every path such a store path references",
            Evaluation,
            [
                "hash" => StoreHash,
                "missing_references" => Plain,
                "is_missing" => Plain,
            ]
        ),
        spec!(
            "cached_path",
            "CREATE TABLE cached_path (id TEXT, hash TEXT, package TEXT, file_hash TEXT, file_size INTEGER, nar_size INTEGER, nar_hash TEXT, ca TEXT, created_at TEXT, deriver TEXT, \"references\" TEXT, signatures_in_other_caches INTEGER)",
            concat!(
                report_cte!(),
                "SELECT c.id::text, c.hash::text, c.package::text, c.file_hash::text, c.file_size::text, c.nar_size::text, c.nar_hash::text, c.ca::text, c.created_at::text, c.deriver::text, c.\"references\"::text, (SELECT count(*) FROM cached_path_signature s WHERE s.cached_path = c.id AND NOT ",
                is_readable_cache!(),
                ")::text FROM cached_path c WHERE c.hash IN (SELECT hash FROM exported_path_hashes)"
            ),
            "the exported derivations' outputs, .drv files and input sources, shared with every other evaluation that produced them",
            EvaluationAndCaches,
            [
                "id" => Plain,
                "hash" => StoreHash,
                "package" => Package,
                "file_hash" => Plain,
                "file_size" => Plain,
                "nar_size" => Plain,
                "nar_hash" => Plain,
                "ca" => Plain,
                "created_at" => Plain,
                "deriver" => StorePath,
                "references" => StorePathList,
                "signatures_in_other_caches" => Plain,
            ]
        ),
        spec!(
            "derivation_text",
            "CREATE TABLE derivation_text (hash TEXT)",
            concat!(
                report_cte!(),
                "SELECT d.hash::text FROM derivation d JOIN derivation_text t ON t.derivation = d.id WHERE d.hash IN (SELECT hash FROM exported_path_hashes)"
            ),
            "the hashes of .drv files with a text in the database, without the text",
            Evaluation,
            ["hash" => StoreHash]
        ),
        spec!(
            "cached_path_signature",
            "CREATE TABLE cached_path_signature (id TEXT, cached_path TEXT, cache TEXT, cache_name TEXT, signed INTEGER, last_fetched_at TEXT, fetch_count INTEGER, created_at TEXT)",
            concat!(
                report_cte!(),
                "SELECT s.id::text, s.cached_path::text, s.cache::text, c.name::text, (s.signature IS NOT NULL)::int::text, s.last_fetched_at::text, s.fetch_count::text, s.created_at::text FROM cached_path_signature s LEFT JOIN cache c ON c.id = s.cache WHERE s.cached_path IN (SELECT cp.id FROM cached_path cp WHERE cp.hash IN (SELECT hash FROM exported_path_hashes)) AND ",
                is_readable_cache!()
            ),
            "the exported cached paths, one row per cache of the project and per cache the requester can read. cached_path counts the others",
            EvaluationAndCaches,
            [
                "id" => Plain,
                "cached_path" => Plain,
                "cache" => Plain,
                "cache_name" => Identity("cache"),
                "signed" => Plain,
                "last_fetched_at" => Plain,
                "fetch_count" => Plain,
                "created_at" => Plain,
            ]
        ),
        spec!(
            "evaluation_input_update",
            "CREATE TABLE evaluation_input_update (id TEXT, evaluation TEXT, base_commit TEXT, generator TEXT, target_inputs TEXT, bumped_inputs TEXT, discover_only INTEGER, created_at TEXT, updated_at TEXT)",
            "SELECT id::text, evaluation::text, base_commit::text, generator::text, target_inputs::text, bumped_inputs::text, discover_only::int::text, created_at::text, updated_at::text FROM evaluation_input_update WHERE evaluation = $1",
            "the evaluation's input-update sidecar",
            Evaluation,
            [
                "id" => Plain,
                "evaluation" => Plain,
                "base_commit" => Identity("commit"),
                "generator" => Plain,
                "target_inputs" => Json,
                "bumped_inputs" => Json,
                "discover_only" => Plain,
                "created_at" => Plain,
                "updated_at" => Plain,
            ]
        ),
    ];

    SPECS
}

pub fn instance_tables() -> &'static [TableSpec] {
    const SPECS: &[TableSpec] = &[
        spec!(
            "worker_registration",
            "CREATE TABLE worker_registration (id TEXT, peer_id TEXT, worker_id TEXT, created_at TEXT, managed INTEGER, url TEXT, active INTEGER, display_name TEXT, created_by TEXT, enable_network INTEGER, enable_secrets INTEGER, enable_exec INTEGER, enable_eval INTEGER, enable_build INTEGER, can_manage_workers INTEGER, max_added_workers INTEGER)",
            "SELECT id::text, peer_id::text, worker_id::text, created_at::text, managed::int::text, url::text, active::int::text, display_name::text, created_by::text, enable_network::int::text, enable_secrets::int::text, enable_exec::int::text, enable_eval::int::text, enable_build::int::text, can_manage_workers::int::text, max_added_workers::text FROM worker_registration WHERE peer_id = $1",
            "the project's own workers",
            (superuser = "SELECT id::text, peer_id::text, worker_id::text, created_at::text, managed::int::text, url::text, active::int::text, display_name::text, created_by::text, enable_network::int::text, enable_secrets::int::text, enable_exec::int::text, enable_eval::int::text, enable_build::int::text, can_manage_workers::int::text, max_added_workers::text FROM worker_registration WHERE $1::uuid IS NOT NULL" => "the whole instance"),
            Project,
            [
                "id" => Plain,
                "peer_id" => Plain,
                "worker_id" => Identity("worker"),
                "created_at" => Plain,
                "managed" => Plain,
                "url" => Url,
                "active" => Plain,
                "display_name" => Identity("worker"),
                "created_by" => Identity("user"),
                "enable_network" => Plain,
                "enable_secrets" => Plain,
                "enable_exec" => Plain,
                "enable_eval" => Plain,
                "enable_build" => Plain,
                "can_manage_workers" => Plain,
                "max_added_workers" => Plain,
            ]
        ),
        spec!(
            "worker_connection",
            "CREATE TABLE worker_connection (id TEXT, worker_id TEXT, connected_at TEXT, disconnected_at TEXT, capabilities TEXT, reason INTEGER, proxy_worker_id TEXT, display_name TEXT)",
            "WITH w AS (SELECT created_at AS started, COALESCE(finished_at, (now() AT TIME ZONE 'UTC')) AS ended FROM evaluation WHERE id = $1) SELECT c.id::text, c.worker_id::text, c.connected_at::text, c.disconnected_at::text, c.capabilities::text, c.reason::text, c.proxy_worker_id::text, c.display_name::text FROM worker_connection c, w WHERE c.worker_id IN (SELECT worker_id FROM dispatched_job WHERE evaluation_id = $1) AND c.connected_at <= w.ended AND (c.disconnected_at IS NULL OR c.disconnected_at >= w.started)",
            "the workers that ran this evaluation, while it ran",
            Evaluation,
            [
                "id" => Plain,
                "worker_id" => Identity("worker"),
                "connected_at" => Plain,
                "disconnected_at" => Plain,
                "capabilities" => Json,
                "reason" => Plain,
                "proxy_worker_id" => Identity("worker"),
                "display_name" => Identity("worker"),
            ]
        ),
        spec!(
            "worker_sample",
            "CREATE TABLE worker_sample (id TEXT, worker_id TEXT, at TEXT, cpu_usage_pct REAL, ram_free_mb INTEGER, ram_total_mb INTEGER, disk_speed_mbps REAL, upload_speed_mbps REAL, download_speed_mbps REAL, assigned_jobs INTEGER, max_concurrent_builds INTEGER, state INTEGER, capabilities TEXT)",
            "WITH w AS (SELECT created_at AS started, COALESCE(finished_at, (now() AT TIME ZONE 'UTC')) AS ended FROM evaluation WHERE id = $1) SELECT s.id::text, s.worker_id::text, s.at::text, s.cpu_usage_pct::text, s.ram_free_mb::text, s.ram_total_mb::text, s.disk_speed_mbps::text, s.upload_speed_mbps::text, s.download_speed_mbps::text, s.assigned_jobs::text, s.max_concurrent_builds::text, s.state::text, s.capabilities::text FROM worker_sample s, w WHERE s.worker_id IN (SELECT worker_id FROM dispatched_job WHERE evaluation_id = $1) AND s.at BETWEEN w.started AND w.ended",
            "the workers that ran this evaluation, while it ran",
            Evaluation,
            [
                "id" => Plain,
                "worker_id" => Identity("worker"),
                "at" => Plain,
                "cpu_usage_pct" => Plain,
                "ram_free_mb" => Plain,
                "ram_total_mb" => Plain,
                "disk_speed_mbps" => Plain,
                "upload_speed_mbps" => Plain,
                "download_speed_mbps" => Plain,
                "assigned_jobs" => Plain,
                "max_concurrent_builds" => Plain,
                "state" => Plain,
                "capabilities" => Json,
            ]
        ),
        spec!(
            "cache_upstream",
            "CREATE TABLE cache_upstream (id TEXT, cache TEXT, display_name TEXT, mode INTEGER, upstream_cache TEXT, url TEXT, public_key TEXT, kind INTEGER, remote_cache_name TEXT, active INTEGER, never_copy_to_cache INTEGER)",
            "SELECT u.id::text, u.cache::text, u.display_name::text, u.mode::text, u.upstream_cache::text, u.url::text, u.public_key::text, u.kind::text, u.remote_cache_name::text, u.active::int::text, u.never_copy_to_cache::int::text FROM cache_upstream u WHERE u.cache IN (SELECT cache FROM project_cache WHERE project = $1)",
            "the caches this project subscribes to",
            Project,
            [
                "id" => Plain,
                "cache" => Plain,
                "display_name" => Identity("cache"),
                "mode" => Plain,
                "upstream_cache" => Plain,
                "url" => Url,
                "public_key" => Identity("key"),
                "kind" => Plain,
                "remote_cache_name" => Identity("cache"),
                "active" => Plain,
                "never_copy_to_cache" => Plain,
            ]
        ),
        spec!(
            "upstream_narinfo",
            "CREATE TABLE upstream_narinfo (upstream TEXT, store_hash TEXT, hit INTEGER, checked_at TEXT)",
            "SELECT n.upstream::text, n.store_hash::text, (n.narinfo IS NOT NULL)::int::text, n.checked_at::text FROM upstream_narinfo n WHERE n.upstream IN (SELECT u.id FROM cache_upstream u WHERE u.cache IN (SELECT cache FROM project_cache WHERE project = $1))",
            "the stored answers of the upstreams this project's caches use",
            Project,
            [
                "upstream" => Plain,
                "store_hash" => Plain,
                "hit" => Plain,
                "checked_at" => Plain,
            ]
        ),
        spec!(
            "upstream_metric",
            "CREATE TABLE upstream_metric (id TEXT, bucket_time TEXT, latency_ms_sum INTEGER, request_count INTEGER, narinfo_hits INTEGER, narinfo_misses INTEGER, upstream_url TEXT)",
            "SELECT id::text, bucket_time::text, latency_ms_sum::text, request_count::text, narinfo_hits::text, narinfo_misses::text, upstream_url::text FROM upstream_metric WHERE upstream_url IN (SELECT u.url FROM cache_upstream u WHERE u.cache IN (SELECT cache FROM project_cache WHERE project = $1)) AND bucket_time > (now() AT TIME ZONE 'UTC') - interval '7 days'",
            "the upstreams this project's caches use, last 7 days",
            (superuser = "SELECT id::text, bucket_time::text, latency_ms_sum::text, request_count::text, narinfo_hits::text, narinfo_misses::text, upstream_url::text FROM upstream_metric WHERE $1::uuid IS NOT NULL AND bucket_time > (now() AT TIME ZONE 'UTC') - interval '7 days'" => "the whole instance, last 7 days"),
            Project,
            [
                "id" => Plain,
                "bucket_time" => Plain,
                "latency_ms_sum" => Plain,
                "request_count" => Plain,
                "narinfo_hits" => Plain,
                "narinfo_misses" => Plain,
                "upstream_url" => Url,
            ]
        ),
        spec!(
            "message_timing",
            "CREATE TABLE message_timing (metric TEXT, message_kind TEXT, minute TEXT, count INTEGER, sum REAL, min REAL, max REAL)",
            "SELECT NULL::text, NULL::text, NULL::text, NULL::text, NULL::text, NULL::text, NULL::text FROM evaluation WHERE id = $1 AND FALSE",
            "always empty here, because only a superuser can export values of the whole instance",
            (superuser = "WITH w AS (SELECT created_at AS started, COALESCE(finished_at, (now() AT TIME ZONE 'UTC')) AS ended FROM evaluation WHERE id = $1) SELECT m.metric::text, (m.scope->>'label')::text, m.bucket_start::text, m.count::text, m.sum::text, m.min::text, m.max::text FROM metric_rollup m, w WHERE m.granularity = 0 AND m.metric IN ('graph.transaction_ms', 'scheduler.message_ms', 'scheduler.abandoned_dispatch_claims') AND m.bucket_start BETWEEN date_trunc('minute', w.started) AND w.ended" => "the whole instance, while this evaluation ran"),
            Evaluation,
            [
                "metric" => Plain,
                "message_kind" => Plain,
                "minute" => Plain,
                "count" => Plain,
                "sum" => Plain,
                "min" => Plain,
                "max" => Plain,
            ]
        ),
        spec!(
            "team_worker",
            "CREATE TABLE team_worker (id TEXT, team TEXT, worker_id TEXT, display_name TEXT, url TEXT, active INTEGER, gradient_ci INTEGER, enable_network INTEGER, enable_secrets INTEGER, enable_exec INTEGER, enable_eval INTEGER, enable_build INTEGER, can_manage_workers INTEGER, max_added_workers INTEGER, created_by TEXT, created_at TEXT)",
            "SELECT id::text, team::text, worker_id::text, display_name::text, url::text, active::int::text, gradient_ci::int::text, enable_network::int::text, enable_secrets::int::text, enable_exec::int::text, enable_eval::int::text, enable_build::int::text, can_manage_workers::int::text, max_added_workers::text, created_by::text, created_at::text FROM team_worker WHERE team IN (SELECT team FROM team_project WHERE project = $1 AND includes_workers)",
            "the workers that teams share with this project",
            (superuser = "SELECT id::text, team::text, worker_id::text, display_name::text, url::text, active::int::text, gradient_ci::int::text, enable_network::int::text, enable_secrets::int::text, enable_exec::int::text, enable_eval::int::text, enable_build::int::text, can_manage_workers::int::text, max_added_workers::text, created_by::text, created_at::text FROM team_worker WHERE $1::uuid IS NOT NULL" => "the whole instance"),
            Project,
            [
                "id" => Plain,
                "team" => Plain,
                "worker_id" => Identity("worker"),
                "display_name" => Identity("worker"),
                "url" => Url,
                "active" => Plain,
                "gradient_ci" => Plain,
                "enable_network" => Plain,
                "enable_secrets" => Plain,
                "enable_exec" => Plain,
                "enable_eval" => Plain,
                "enable_build" => Plain,
                "can_manage_workers" => Plain,
                "max_added_workers" => Plain,
                "created_by" => Identity("user"),
                "created_at" => Plain,
            ]
        ),
        spec!(
            "team_project",
            "CREATE TABLE team_project (id TEXT, team TEXT, project TEXT, includes_users INTEGER, includes_workers INTEGER, created_at TEXT)",
            "SELECT id::text, team::text, project::text, includes_users::int::text, includes_workers::int::text, created_at::text FROM team_project WHERE project = $1",
            "this project's team grants",
            Project,
            [
                "id" => Plain,
                "team" => Plain,
                "project" => Plain,
                "includes_users" => Plain,
                "includes_workers" => Plain,
                "created_at" => Plain,
            ]
        ),
    ];

    SPECS
}

pub fn exec_tables() -> &'static [TableSpec] {
    const SPECS: &[TableSpec] = &[
        spec!(
            "exec_job",
            "CREATE TABLE exec_job (id TEXT, evaluation TEXT, entry_point TEXT, program_derivation TEXT, image_derivation TEXT, node_index INTEGER, requirement TEXT, spec TEXT, retries_left INTEGER, status INTEGER, waiting_reason TEXT, message TEXT, keep_vm_running INTEGER, waits_for_manual_start INTEGER, waits_for_entry_points TEXT, program_exit_code INTEGER, created_at TEXT, started_at TEXT, finished_at TEXT)",
            concat!(
                "SELECT e.id::text, e.evaluation::text, e.entry_point::text, e.program_derivation::text, e.image_derivation::text, e.node_index::text, ",
                exported_json_keys!(
                    "e.requirement",
                    "'architecture', 'labels', 'devices', 'mounts', 'network', 'ssh', 'ports', 'custom_image', 'secrets', 'nodes', 'guest'"
                ),
                "::text, (",
                exported_json_keys!(
                    "e.spec",
                    "'nodes', 'labels', 'devices', 'guest', 'mounts', 'secrets', 'network', 'ssh', 'ports', 'image', 'timeout_secs', 'max_silent_secs', 'retries', 'manual_start', 'depends_on'"
                ),
                " || jsonb_build_object('sops_files', jsonb_path_query_array(e.spec, '$.sops[*].path')))::text, e.retries_left::text, e.status::text, e.waiting_reason::text, e.message::text, e.keep_vm_running::int::text, e.waits_for_manual_start::int::text, e.waits_for_entry_points::text, e.program_exit_code::text, e.created_at::text, e.started_at::text, e.finished_at::text FROM exec_job e WHERE e.evaluation = $1"
            ),
            "the evaluation, with only the listed fields of each job's spec and requirement",
            Evaluation,
            [
                "id" => Plain,
                "evaluation" => Plain,
                "entry_point" => Plain,
                "program_derivation" => Plain,
                "image_derivation" => Plain,
                "node_index" => Plain,
                "requirement" => Json,
                "spec" => Json,
                "retries_left" => Plain,
                "status" => Plain,
                "waiting_reason" => Json,
                "message" => FreeText,
                "keep_vm_running" => Plain,
                "waits_for_manual_start" => Plain,
                "waits_for_entry_points" => Plain,
                "program_exit_code" => Plain,
                "created_at" => Plain,
                "started_at" => Plain,
                "finished_at" => Plain,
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
            Evaluation,
            [
                "id" => Plain,
                "exec_job" => Plain,
                "assignment_id" => Plain,
                "worker" => Identity("worker"),
                "number" => Plain,
                "started_at" => Plain,
                "ended_at" => Plain,
                "end_reason" => Plain,
                "message" => FreeText,
                "master_port" => Plain,
                "guest_address" => Identity("address"),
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
            Evaluation,
            [
                "id" => Plain,
                "exec_job" => Plain,
                "attempt" => Plain,
                "name" => Identity("phase"),
                "payload_bytes" => Plain,
                "created_at" => Plain,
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
            Evaluation,
            [
                "exec_job" => Plain,
                "attempt" => Plain,
                "sequence" => Plain,
                "received_at" => Plain,
                "window_ms" => Plain,
                "cpu_avg" => Plain,
                "cpu_max" => Plain,
                "ram_avg_bytes" => Plain,
                "ram_max_bytes" => Plain,
                "ram_total_bytes" => Plain,
                "disk_max_bytes" => Plain,
                "disk_total_bytes" => Plain,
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
            Evaluation,
            [
                "exec_job" => Plain,
                "evaluation" => Plain,
                "attributes" => Attribute,
                "status" => Plain,
                "message" => FreeText,
                "created_at" => Plain,
                "updated_at" => Plain,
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
            Evaluation,
            [
                "exec_job" => Plain,
                "path" => Identity("file"),
                "size" => Plain,
                "content_type" => Plain,
                "created_at" => Plain,
                "updated_at" => Plain,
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
            Evaluation,
            [
                "id" => Plain,
                "exec_job" => Plain,
                "git_host_connection" => Plain,
                "url" => Url,
                "branch" => FreeText,
                "number" => Plain,
                "created_at" => Plain,
            ]
        ),
    ];

    SPECS
}

#[cfg(test)]
pub(crate) fn identity_store_path_mapper() -> StorePathMapper {
    StorePathMapper::for_cache(
        std::sync::Arc::new(gradient_entity::IdentityMapping),
        gradient_entity::ids::CacheId::nil(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::tests::redactor;
    use gradient_entity::ids::CacheId;
    use gradient_entity::{
        EXAMPLE_ORIGINAL_HASH as O, EXAMPLE_STORED_HASH as S, RotatedHashMapping,
    };
    use std::sync::Arc;

    fn exported(
        redactor: &mut Redactor,
        mapper: &StorePathMapper,
        table: &str,
        column: &str,
        value: &str,
    ) -> String {
        let (_, change) = eval_scope_tables()
            .iter()
            .chain(instance_tables())
            .chain(exec_tables())
            .find(|spec| spec.name == table)
            .and_then(|spec| spec.columns.iter().find(|(name, _)| *name == column))
            .expect("column");
        change.apply(redactor, mapper, column, value.to_owned())
    }

    #[test]
    fn a_worker_has_one_token_in_every_table() {
        let mut r = redactor(true, false);
        let mapper = identity_store_path_mapper();
        let sample = exported(&mut r, &mapper, "worker_sample", "worker_id", "gpu-1");
        assert_ne!(sample, "gpu-1");
        for (table, column) in [
            ("cluster_member", "pin"),
            ("exec_job_attempt", "worker"),
            ("dispatched_job", "worker_id"),
        ] {
            assert_eq!(
                exported(&mut r, &mapper, table, column, "gpu-1"),
                sample,
                "{table}.{column}"
            );
        }
    }

    #[test]
    fn urls_of_upstream_caches_and_outputs_lose_login_and_query_without_any_option() {
        for (table, column) in [
            ("cache_upstream", "url"),
            ("upstream_metric", "upstream_url"),
            ("derivation_output", "external_url"),
        ] {
            assert_eq!(
                exported(
                    &mut redactor(false, false),
                    &identity_store_path_mapper(),
                    table,
                    column,
                    "https://user:secret@cache.example/path?token=x"
                ),
                "https://cache.example/path",
                "{table}.{column}"
            );
        }
    }

    #[test]
    fn stored_hashes_are_mapped_to_the_original_ones() {
        let mapper = StorePathMapper::for_cache(Arc::new(RotatedHashMapping), CacheId::nil());
        for (table, column, stored, original) in [
            ("derivation_output", "hash", S.to_owned(), O.to_owned()),
            (
                "cached_path",
                "deriver",
                format!("/nix/store/{S}-a.drv"),
                format!("/nix/store/{O}-a.drv"),
            ),
            (
                "derivation_output",
                "references_list",
                format!("/nix/store/{S}-a /nix/store/{S}-b"),
                format!("/nix/store/{O}-a /nix/store/{O}-b"),
            ),
            (
                "exec_job",
                "spec",
                format!(r#"{{"image":"/nix/store/{S}-app"}}"#),
                format!(r#"{{"image":"/nix/store/{O}-app"}}"#),
            ),
            (
                "dispatched_job",
                "job_context",
                format!(r#"{{"derivations":[{{"drv_path":"{S}-a.drv","pname":"a"}}]}}"#),
                format!(r#"{{"derivations":[{{"drv_path":"{O}-a.drv","pname":"a"}}]}}"#),
            ),
            (
                "derivation",
                "name",
                format!("{S}-name"),
                format!("{S}-name"),
            ),
        ] {
            assert_eq!(
                exported(&mut redactor(false, false), &mapper, table, column, &stored),
                original,
                "{table}.{column}"
            );
        }
    }
}
