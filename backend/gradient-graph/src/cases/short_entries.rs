/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use gradient_db::graph::walk_completeness::clear_inputs_recorded;
use gradient_entity::build::BuildStatus::{
    Aborted, Building, Completed, FailedPermanent, FailedTransient,
};
use gradient_entity::dispatched_job::DispatchedJobOutcome;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{DerivationId, EvaluationId};
use gradient_fixtures::shape::{Shape, shape};
use gradient_types::exec::{ExecSpec, exec_image_attr};
use gradient_wire::types::{BuildFailureKind, DerivationOutput, DiscoveredDerivation, License};
use sea_orm::TransactionTrait;
use serde_json::Value;

use super::two_writers::until_sessions_wait_on_lock;
use super::{
    A, A_OUT, B, B_OUT, C, C_OUT, Case, D, D_OUT, F, F_OUT, G, G_OUT, H, I, I_OUT, M, M_OUT, drv,
    drv_nar, nar, with_attr, with_output,
};
use crate::messages::{FailedBuildDispatchReport, Transition};
use crate::test_ctx::{Batch, BatchReport};
use crate::writer::{DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS, transact};

fn already_stored(record: &DiscoveredDerivation) -> DiscoveredDerivation {
    DiscoveredDerivation {
        attr: record.attr.clone(),
        drv_path: record.drv_path.clone(),
        licenses: record.licenses.clone(),
        exec: record.exec.clone(),
        already_stored: true,
        ..Default::default()
    }
}

async fn report(
    case: &Case,
    evaluation: EvaluationId,
    full: Vec<DiscoveredDerivation>,
    entry_points: Vec<DiscoveredDerivation>,
) -> BatchReport {
    let batch = Batch {
        entry_points,
        ..case.tasked(evaluation, full).await
    };
    case.walk(batch).await
}

fn building_root() -> DiscoveredDerivation {
    with_attr(with_output(drv(A, &[B]), A_OUT), "pkg.building")
}

fn stored_root() -> DiscoveredDerivation {
    DiscoveredDerivation {
        licenses: vec![
            License::Spdx { id: "MIT".into() },
            License::Name { name: "own".into() },
        ],
        ..with_attr(with_output(drv(C, &[]), C_OUT), "pkg.stored")
    }
}

fn failed_root() -> DiscoveredDerivation {
    with_attr(with_output(drv(D, &[F]), D_OUT), "pkg.failed")
}

fn root_missing_upstream() -> DiscoveredDerivation {
    with_attr(with_output(drv(G, &[]), G_OUT), "pkg.missing-upstream")
}

fn root_with_output_path_known_after_build() -> DiscoveredDerivation {
    let mut root = with_attr(drv(H, &[A]), "pkg.path-after-build");
    root.outputs.push(DerivationOutput {
        name: "out".into(),
        path: String::new(),
    });
    root
}

fn root_with_import() -> DiscoveredDerivation {
    with_attr(with_output(drv(I, &[A, C]), I_OUT), "pkg.shares-inputs")
}

fn new_root() -> DiscoveredDerivation {
    with_attr(with_output(drv(M, &[A, C]), M_OUT), "pkg.new")
}

fn roots() -> Vec<DiscoveredDerivation> {
    vec![
        building_root(),
        stored_root(),
        failed_root(),
        root_missing_upstream(),
        root_with_output_path_known_after_build(),
        root_with_import(),
    ]
}

fn inputs() -> Vec<DiscoveredDerivation> {
    vec![
        with_output(drv(B, &[]), B_OUT),
        with_output(drv(F, &[]), F_OUT),
    ]
}

fn two_evaluations(earlier: EvaluationId, later: EvaluationId) -> Shape {
    shape()
        .evaluation(earlier)
        .with_http_upstream()
        .evaluation(later)
        .same_task_as(earlier)
        .branch("later")
}

async fn case_with_recorded_roots(earlier: EvaluationId, later: EvaluationId) -> Case {
    let case = Case::start(two_evaluations(earlier, later)).await;
    let everything = roots().into_iter().chain(inputs()).collect();
    case.walk(case.tasked(earlier, everything).await).await;
    case.upstream_probed(&[A, B, C, D, F, G, H, I]).await;
    case.commit_nar(nar(C_OUT, "c")).await;
    case.mark_building_and_complete(C).await;
    case.override_sb(B, |build| build.status = Building).await;
    case.build_failed(F, BuildFailureKind::Permanent, &[]).await;
    case.sql(&format!(
        "UPDATE evaluation SET created_at = now() + interval '1 hour' WHERE id = '{later}'"
    ))
    .await;
    case.probe_requests();
    case
}

fn without_ids_and_times(value: &mut Value, labels: &HashMap<String, String>) {
    match value {
        Value::Object(columns) => {
            for (name, column) in columns.iter_mut() {
                if (name == "at" || name.ends_with("_at") || (name == "id" && column.is_number()))
                    && !column.is_null()
                {
                    *column = Value::from("set");
                } else {
                    without_ids_and_times(column, labels);
                }
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| without_ids_and_times(item, labels)),
        Value::String(text) if uuid::Uuid::parse_str(text).is_ok() => {
            *text = labels
                .get(text)
                .cloned()
                .unwrap_or_else(|| "another id".into());
        }
        _ => {}
    }
}

async fn every_row(case: &Case, evaluations: [EvaluationId; 2]) -> BTreeMap<String, Vec<String>> {
    let mut labels: HashMap<String, String> = case
        .db
        .texts("SELECT id::text || ' ' || hash FROM derivation")
        .await
        .iter()
        .filter_map(|row| row.split_once(' '))
        .map(|(id, hash)| (id.to_owned(), format!("derivation {hash}")))
        .collect();
    let [earlier, later] = evaluations.map(|id| id.to_string());
    labels.insert(earlier, "earlier evaluation".into());
    labels.insert(later, "later evaluation".into());

    let tables = case
        .db
        .texts(
            "SELECT table_name::text FROM information_schema.tables \
             WHERE table_schema = current_schema() AND table_type = 'BASE TABLE'",
        )
        .await;
    let mut rows = BTreeMap::new();
    for table in tables {
        let mut content: Vec<String> = case
            .db
            .texts(&format!("SELECT to_jsonb(t)::text FROM \"{table}\" t"))
            .await
            .iter()
            .map(|row| {
                let mut row = serde_json::from_str(row).expect("a row is JSON");
                without_ids_and_times(&mut row, &labels);
                row.to_string()
            })
            .collect();
        content.sort_unstable();
        rows.insert(table, content);
    }
    for own_name in [
        "project",
        "task",
        "user",
        "cache",
        "cache_upstream",
        "worker_registration",
    ] {
        rows.remove(own_name);
    }
    rows
}

async fn hashes_of(case: &Case, ids: impl IntoIterator<Item = DerivationId>) -> BTreeSet<String> {
    let mut hashes = BTreeSet::new();
    for id in ids {
        let found = case
            .db
            .texts(&format!("SELECT hash FROM derivation WHERE id = '{id}'"))
            .await;
        hashes.extend(found);
    }
    hashes
}

struct Saved {
    rows: BTreeMap<String, Vec<String>>,
    walked: usize,
    entry_points: BTreeSet<String>,
    to_probe: BTreeSet<String>,
    probe_requests: BTreeSet<String>,
    derivations_in_memory: usize,
}

async fn save_roots(short: bool) -> Saved {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = case_with_recorded_roots(earlier, later).await;
    let written = if short {
        let known = roots().iter().map(already_stored).collect();
        report(&case, later, vec![new_root()], known).await
    } else {
        let all = roots().into_iter().chain([new_root()]).collect();
        report(&case, later, all, Vec::new()).await
    };
    let probe_requests = case.probe_requests();
    let saved = Saved {
        rows: every_row(&case, [earlier, later]).await,
        walked: written.walked,
        entry_points: hashes_of(&case, written.entry_points).await,
        to_probe: hashes_of(&case, written.to_probe).await,
        probe_requests: hashes_of(&case, probe_requests).await,
        derivations_in_memory: case.ctx.memory.derivation_dependencies.len(),
    };
    case.zero_drift("the later evaluation").await;
    case.finish().await;
    saved
}

#[tokio::test]
async fn known_entry_points_leave_the_same_rows_as_their_full_records() {
    let full = save_roots(false).await;
    let short = save_roots(true).await;

    let differing: Vec<_> = full
        .rows
        .iter()
        .filter(|(table, rows)| short.rows.get(*table) != Some(rows))
        .map(|(table, rows)| (table, rows, short.rows.get(table)))
        .collect();
    assert!(differing.is_empty(), "{differing:#?}");
    assert_eq!(short.rows.len(), full.rows.len());
    assert_eq!(full.rows["entry_point"].len(), 6 + 7);
    assert_eq!(short.walked, full.walked);
    assert_eq!(short.entry_points, full.entry_points);
    assert_eq!(short.entry_points.len(), 7);
    assert_eq!(short.to_probe, full.to_probe);
    assert!(!short.to_probe.is_empty(), "the later evaluation probes");
    assert_eq!(short.probe_requests, full.probe_requests);
    assert_eq!(short.derivations_in_memory, full.derivations_in_memory);
}

#[tokio::test]
async fn the_recorded_roots_of_the_comparison_failed_are_being_built_and_are_stored() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = case_with_recorded_roots(earlier, later).await;

    assert_eq!(case.sb(C).await.status, Completed);
    assert_eq!(case.sb(F).await.status, FailedPermanent);
    assert_eq!(case.sb(B).await.status, Building);
    assert!(case.sb(G).await.probed);
    case.finish().await;
}

#[tokio::test]
async fn only_known_entry_points_in_a_batch_are_saved_with_builds_licenses_and_need() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = case_with_recorded_roots(earlier, later).await;

    let known = roots().iter().map(already_stored).collect();
    let written = report(&case, later, Vec::new(), known).await;

    assert_eq!((written.walked, written.entry_points.len()), (0, 6));
    let stored = case.entry_point(later, "pkg.stored").await.unwrap();
    let before = case.entry_point(earlier, "pkg.stored").await.unwrap();
    assert_eq!(stored.licenses, before.licenses);
    assert_eq!(stored.licenses.0.len(), 2);
    for path in [A, B, C, D, F, G, H, I] {
        assert!(case.job(later, path).await.is_some(), "build job of {path}");
    }
    case.zero_drift("the later evaluation").await;
    case.finish().await;
}

async fn case_with_two_roots(earlier: EvaluationId, later: EvaluationId) -> Case {
    let case = Case::start(two_evaluations(earlier, later)).await;
    let derivations = vec![
        building_root(),
        with_output(drv(B, &[]), B_OUT),
        stored_root(),
    ];
    case.walk(case.tasked(earlier, derivations).await).await;
    case
}

async fn entry_point_names(case: &Case, evaluation: EvaluationId) -> Vec<String> {
    let mut names: Vec<String> = case
        .entry_points(evaluation)
        .await
        .into_iter()
        .map(|point| point.eval)
        .collect();
    names.sort_unstable();
    names
}

#[tokio::test]
async fn an_entry_point_whose_derivation_is_gone_or_incomplete_is_left_out_without_a_failure() {
    let losses = [
        ("deleted", None),
        (
            "an input unrecorded",
            Some("UPDATE derivation SET unrecorded_input_closure_count = 1"),
        ),
        (
            "file retired",
            Some("UPDATE derivation SET inputs_recorded = false"),
        ),
        (
            "without a verified hash",
            Some(
                "UPDATE derivation SET serialized_derivation_hash_for_dependent_output_paths = NULL",
            ),
        ),
    ];
    for (loss, statement) in losses {
        let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let case = case_with_two_roots(earlier, later).await;
        let lost = match statement {
            Some(statement) => {
                case.sql(&format!(
                    "{statement} WHERE hash = split_part('{C}', '-', 1)"
                ))
                .await;
                stored_root()
            }
            None => with_attr(drv(D, &[]), "pkg.stored"),
        };

        let written = report(
            &case,
            later,
            Vec::new(),
            vec![already_stored(&lost), already_stored(&building_root())],
        )
        .await;

        assert_eq!(written.entry_points.len(), 1, "{loss}");
        assert_eq!(
            entry_point_names(&case, later).await,
            ["pkg.building"],
            "{loss}"
        );
        assert!(case.job(later, C).await.is_none(), "{loss}");
        assert_ne!(
            case.evaluation_status(later).await,
            EvaluationStatus::Failed,
            "{loss}"
        );
        case.finish_with_drift().await;
    }
}

#[tokio::test]
async fn a_known_entry_point_with_another_name_in_its_path_is_left_out() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = case_with_two_roots(earlier, later).await;
    let (hash, _) = C.split_once('-').unwrap();
    let mut renamed = already_stored(&stored_root());
    renamed.drv_path = format!("{hash}-another.drv");

    report(&case, later, Vec::new(), vec![renamed]).await;

    assert!(case.entry_points(later).await.is_empty());
    case.finish().await;
}

#[tokio::test]
async fn a_full_record_after_a_lost_entry_point_saves_it_once() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = case_with_two_roots(earlier, later).await;
    case.sql("DELETE FROM entry_point").await;
    case.collect_evaluations(&[earlier]).await;

    let short = vec![already_stored(&building_root())];
    report(&case, later, Vec::new(), short).await;
    for _ in 0..2 {
        report(&case, later, vec![building_root()], Vec::new()).await;
    }

    assert_eq!(entry_point_names(&case, later).await, ["pkg.building"]);
    case.finish_with_drift().await;
}

#[tokio::test]
async fn a_path_counts_as_saved_only_with_every_attribute_asked_in_that_evaluation() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = case_with_two_roots(earlier, later).await;
    let asked = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(attr, path)| ((*attr).to_owned(), format!("/nix/store/{path}")))
            .collect()
    };
    let saved = async |evaluation, pairs: &[(&str, &str)]| {
        case.graph
            .paths_with_all_saved_attributes(evaluation, asked(pairs))
            .await
            .unwrap()
    };

    assert_eq!(
        saved(earlier, &[("pkg.building", A), ("pkg.stored", A)]).await,
        Vec::<String>::new(),
        "one attribute belongs to another derivation"
    );
    assert_eq!(
        saved(
            earlier,
            &[("pkg.building", A), ("pkg.stored", C), ("pkg.failed", D)]
        )
        .await
        .into_iter()
        .collect::<BTreeSet<_>>(),
        [A, C].map(|path| format!("/nix/store/{path}")).into()
    );
    assert!(saved(later, &[("pkg.building", A)]).await.is_empty());
    assert!(saved(earlier, &[("pkg.building", "x")]).await.is_empty());
    assert!(saved(earlier, &[]).await.is_empty());
    case.finish().await;
}

#[tokio::test]
async fn a_known_entry_point_waits_for_an_open_retirement_and_is_left_out() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = case_with_two_roots(earlier, later).await;
    let retired: Vec<DerivationId> = case.ids(&[C]).await.into_iter().collect();
    let retirement = case.ctx.worker_db.begin().await.unwrap();
    clear_inputs_recorded(&retirement, &retired).await.unwrap();

    let known = vec![already_stored(&stored_root())];
    let save = report(&case, later, Vec::new(), known);
    let retire = async {
        let waiting = until_sessions_wait_on_lock(&case, 1).await;
        retirement.commit().await.unwrap();
        waiting
    };
    let (_, waiting) = tokio::join!(save, retire);

    assert!(!case.derivation(C).await.inputs_recorded);
    assert!(case.entry_points(later).await.is_empty());
    assert_eq!(waiting, 1);
    case.finish_with_drift().await;
}

#[tokio::test]
async fn a_derivation_that_became_incomplete_after_the_save_does_not_count_as_saved() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = case_with_two_roots(earlier, later).await;
    let saved = async || {
        let asked = [("pkg.building", A), ("pkg.stored", C)]
            .map(|(attr, path)| (attr.to_owned(), format!("/nix/store/{path}")));
        let mut saved = case
            .graph
            .paths_with_all_saved_attributes(later, asked.into())
            .await
            .unwrap();
        saved.sort_unstable();
        saved
    };
    let known = [building_root(), stored_root()]
        .iter()
        .map(already_stored)
        .collect();
    report(&case, later, Vec::new(), known).await;
    let [building, stored] = [A, C].map(|path| format!("/nix/store/{path}"));
    let mut both = vec![building, stored.clone()];
    both.sort_unstable();
    assert_eq!(saved().await, both);

    let input: Vec<DerivationId> = case.ids(&[B]).await.into_iter().collect();
    let retirement = case.ctx.worker_db.begin().await.unwrap();
    clear_inputs_recorded(&retirement, &input).await.unwrap();
    retirement.commit().await.unwrap();
    assert_eq!(saved().await, [stored], "an input of pkg.building is gone");

    let full = vec![building_root(), with_output(drv(B, &[]), B_OUT)];
    report(&case, later, full, Vec::new()).await;
    assert_eq!(saved().await, both);
    case.finish().await;
}

fn root_without_inputs(number: usize) -> DiscoveredDerivation {
    with_attr(
        with_output(
            drv(&format!("{number:032}-root{number}.drv"), &[]),
            &format!("w{number:031}"),
        ),
        &format!("pkg.root{number}"),
    )
}

async fn sql_of_batch(case: &Case, batch: &Batch) -> Vec<String> {
    let statements = Arc::new(Mutex::new(Vec::new()));
    let mut recorded = case.db.connection();
    let log = Arc::clone(&statements);
    recorded.set_metric_callback(move |info| {
        log.lock().unwrap().push(info.statement.sql.clone());
    });
    let ctx = gradient_db::DbContext {
        worker_db: gradient_db::WorkerDb::new(recorded),
        ..case.ctx.clone()
    };
    transact(
        &ctx,
        DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
        move |scoped| async move { Case::walk_in(&scoped, batch).await },
    )
    .await
    .unwrap();
    std::mem::take(&mut *statements.lock().unwrap())
}

async fn save_report_sql(known: usize) -> Vec<String> {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(two_evaluations(earlier, later)).await;
    let roots: Vec<_> = (0..known).map(root_without_inputs).collect();
    let entry_points = roots.iter().map(already_stored).collect();
    case.walk(case.tasked(earlier, roots).await).await;
    let batch = &Batch {
        entry_points,
        ..case.tasked(later, Vec::new()).await
    };

    let statements = sql_of_batch(&case, batch).await;

    assert_eq!(case.entry_points(later).await.len(), known);
    case.finish_with_drift().await;
    statements
}

#[tokio::test]
async fn a_batch_without_upstream_caches_searches_needed_builds_once() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(earlier)
            .evaluation(later)
            .same_task_as(earlier)
            .branch("later"),
    )
    .await;
    let root = with_attr(with_output(drv(A, &[B]), A_OUT), "pkg.a");
    let known = vec![already_stored(&root)];
    case.walk(
        case.tasked(earlier, vec![root, with_output(drv(B, &[]), B_OUT)])
            .await,
    )
    .await;
    case.sql(&format!(
        "UPDATE evaluation SET created_at = now() + interval '1 hour' WHERE id = '{later}'; \
         UPDATE evaluation SET status = {} WHERE id = '{earlier}'",
        gradient_db::sql::status::eval(EvaluationStatus::Aborted)
    ))
    .await;
    let batch = Batch {
        entry_points: known,
        ..case.tasked(later, Vec::new()).await
    };

    let statements = sql_of_batch(&case, &batch).await;

    assert_eq!(case.jobs(later).await.len(), 2);
    let count = |parts: &[&str]| {
        statements
            .iter()
            .filter(|sql| parts.iter().all(|part| sql.contains(part)))
            .count()
    };
    assert_eq!(count(&["INSERT INTO build_job", "WITH RECURSIVE"]), 1);
    assert_eq!(count(&["roots(derivation)", "bool_or(wanted)"]), 1);
    let batch_probe_updates = statements.iter().filter(|sql| {
        sql.contains("UPDATE derivation_build db SET")
            && (sql.contains(" probed_at = ") || sql.contains(" probed_at) = "))
            && !sql.contains("min(ev.created_at)")
    });
    assert_eq!(batch_probe_updates.count(), 1);
    assert_eq!(
        count(&[
            "pg_advisory_xact_lock_shared(643",
            "derivation_dependency e"
        ]),
        1
    );
    case.finish().await;
}

#[tokio::test]
async fn many_known_entry_points_are_saved_with_as_many_statements_as_one() {
    let one = save_report_sql(1).await;
    let many = save_report_sql(500).await;

    assert_eq!(many.len(), one.len(), "statements of 500 and of 1");
    assert_eq!(many, one);
    let loads = many
        .iter()
        .filter(|sql| sql.contains("FROM derivation d") && sql.contains(" SHARE OF d"))
        .count();
    assert_eq!(loads, 1);
}

#[tokio::test]
async fn a_known_program_that_may_not_run_is_refused_like_its_full_record() {
    let program = DiscoveredDerivation {
        exec: Some(ExecSpec {
            program: format!("/nix/store/{A_OUT}-a/bin/a"),
            ..Default::default()
        }),
        ..building_root()
    };
    let image = with_attr(
        with_output(drv(C, &[]), C_OUT),
        &exec_image_attr("pkg.building"),
    );
    for allowed in [false, true] {
        let mut outcomes = Vec::new();
        for short in [false, true] {
            let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
            let case = case_with_two_roots(earlier, later).await;
            case.sql(&format!("UPDATE task SET exec_enabled = {allowed}"))
                .await;
            let both = vec![program.clone(), image.clone()];
            let written = if short {
                let known = both.iter().map(already_stored).collect();
                report(&case, later, Vec::new(), known).await
            } else {
                report(&case, later, both, Vec::new()).await
            };
            let points: Vec<_> = case
                .entry_points(later)
                .await
                .into_iter()
                .map(|point| (point.eval, point.exec.map(|exec| exec.to_string())))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            outcomes.push((points, case.errors(later).await, written.exec_entry_points));
            case.finish_with_drift().await;
        }
        assert_eq!(outcomes[0], outcomes[1], "allowed: {allowed}");
        assert_eq!(outcomes[1].0.len(), if allowed { 2 } else { 0 });
        assert_eq!(outcomes[1].1.len(), usize::from(!allowed));
    }
}

#[tokio::test]
async fn short_known_entry_point_gets_one_retry_and_ignores_duplicate_failure_report() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = case_with_two_roots(earlier, later).await;
    case.sql("UPDATE task SET auto_learn_wildcards = ARRAY['pkg.*']")
        .await;
    case.set_evaluation_status(earlier, EvaluationStatus::Failed)
        .await;
    report(
        &case,
        later,
        Vec::new(),
        vec![already_stored(&stored_root())],
    )
    .await;
    case.upstream_probed(&[C]).await;
    case.commit_nar(drv_nar(C)).await;
    let dispatched_job = case
        .assigned(later, C, false)
        .await
        .expect("a worker claims C");
    case.build_started(C).await;

    for repeat in 0..2 {
        case.transition(Transition::BuildFailed {
            shared_build: case.sb(C).await.id,
            error: "the test failed".into(),
            log_banner: String::new(),
            kind: BuildFailureKind::Permanent,
            missing_paths: Vec::new(),
            dispatch_that_reported_failure: Some(FailedBuildDispatchReport {
                dispatched_job,
                received_at: gradient_types::now(),
                outcome: DispatchedJobOutcome::Failed,
                substitute: false,
                build_context: serde_json::json!({}),
                metrics: None,
                max_memory_mb: None,
            }),
        })
        .await;

        assert_eq!(case.sb(C).await.status, FailedTransient, "report {repeat}");
        assert!(case.evaluation(later).await.status.is_active());
    }
    case.finish().await;
}

async fn report_earlier_derivation(
    earlier: EvaluationId,
    later: EvaluationId,
    ifd: bool,
    output_stored: bool,
    dependencies: &[&str],
) -> (Case, DiscoveredDerivation) {
    let case = Case::start(two_evaluations(earlier, later)).await;
    let import = DiscoveredDerivation {
        ifd,
        ..with_attr(with_output(drv(C, dependencies), C_OUT), "pkg.real")
    };
    let inputs = [(A, A_OUT), (B, B_OUT)]
        .into_iter()
        .filter(|(path, _)| dependencies.contains(path))
        .map(|(path, out)| with_output(drv(path, &[]), out));
    let batch = std::iter::once(import.clone()).chain(inputs).collect();
    case.walk(case.tasked(earlier, batch).await).await;
    case.upstream_probed(&[C]).await;
    if output_stored {
        case.commit_nar(nar(C_OUT, "c")).await;
        case.mark_building_and_complete(C).await;
    }
    let short = DiscoveredDerivation {
        ifd: true,
        ..already_stored(&import)
    };
    (case, short)
}

#[tokio::test]
async fn an_import_of_an_earlier_evaluation_is_listed_only_while_its_output_is_stored() {
    for (ifd, output_stored) in [(true, true), (true, false), (false, true)] {
        let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let (case, import) =
            report_earlier_derivation(earlier, later, ifd, output_stored, &[]).await;
        let before = (case.sb(C).await, case.derivation(C).await.ifd);

        report(&case, later, Vec::new(), vec![import]).await;

        let label = format!("import: {ifd}, output stored: {output_stored}");
        let names = entry_point_names(&case, later).await;
        if ifd && output_stored {
            assert_eq!(names, ["other.x86_64-linux.c"], "{label}");
            assert_eq!(case.sb(C).await.status, Completed, "{label}");
        } else {
            assert!(names.is_empty(), "{label}");
            assert!(case.job(later, C).await.is_none(), "{label}");
            assert_eq!(case.sb(C).await, before.0, "{label}");
        }
        assert_eq!(case.derivation(C).await.ifd, before.1, "{label}");
        case.zero_drift(&label).await;
        case.finish().await;
    }
}

#[tokio::test]
async fn an_import_of_an_earlier_evaluation_that_runs_again_is_listed_once() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let (case, import) = report_earlier_derivation(earlier, later, true, true, &[]).await;
    let full = DiscoveredDerivation {
        ifd: true,
        ..with_output(drv(C, &[]), C_OUT)
    };

    report(&case, later, Vec::new(), vec![import]).await;
    report(&case, later, vec![full], Vec::new()).await;

    assert_eq!(
        entry_point_names(&case, later).await,
        ["other.x86_64-linux.c"]
    );
    case.zero_drift("the later evaluation").await;
    case.finish().await;
}

#[tokio::test]
async fn a_stored_import_cannot_take_the_name_of_an_attribute() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let (case, import) = report_earlier_derivation(earlier, later, true, true, &[]).await;
    let attribute = with_attr(with_output(drv(D, &[]), D_OUT), &import.attr);

    report(&case, later, Vec::new(), vec![import]).await;
    report(&case, later, vec![attribute], Vec::new()).await;

    assert_eq!(
        case.entry_point(later, "pkg.real")
            .await
            .unwrap()
            .derivation,
        case.derivation(D).await.id
    );
    assert_eq!(
        entry_point_names(&case, later).await,
        ["other.x86_64-linux.c", "pkg.real"]
    );
    case.zero_drift("the later evaluation").await;
    case.finish().await;
}

#[tokio::test]
async fn unfinished_dependencies_of_a_stored_import_do_not_change_the_result() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let (case, import) = report_earlier_derivation(earlier, later, true, true, &[A, B]).await;
    case.override_sb(B, |build| build.status = Aborted).await;
    assert_ne!(case.status(A).await, Completed);

    report(&case, later, Vec::new(), vec![import]).await;
    case.stream_completed(later).await;

    assert_eq!(case.jobs(later).await.len(), 1);
    assert_eq!(
        case.evaluation(later).await.status,
        EvaluationStatus::Completed
    );
    case.finish().await;
}
