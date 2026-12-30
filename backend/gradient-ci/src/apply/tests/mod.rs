/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub(crate) mod fixtures;

use super::{ApplyInput, ApplyOutcome, apply_trigger, park_storage_full};
use fixtures::{
    input, make_commit, make_eval, make_task_with_concurrency, make_task_with_last_eval,
    mock_database_returning_task_row_for_lock, one_active_per_branch_violation, with_eval_worker,
    with_writable_cache,
};
use gradient_entity::evaluation::{AbortReason, EvaluationKind, EvaluationStatus};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::mock::empty_db;
use gradient_fixtures::shape::{Shape, shape};
use gradient_types::branch_key;
use gradient_types::events::EventBus;
use gradient_types::ids::CacheId;
use gradient_types::triggers::TriggerType;
use gradient_types::*;
use sea_orm::MockExecResult;

#[tokio::test]
async fn storage_gate_ignores_non_queued_eval() {
    let already_waiting = make_eval(
        EvaluationId::now_v7(),
        TaskId::nil(),
        CommitId::now_v7(),
        EvaluationStatus::Waiting,
    );
    let db = empty_db();
    let out = park_storage_full(&db, already_waiting.clone())
        .await
        .unwrap();
    assert_eq!(out.status, EvaluationStatus::Waiting);
    assert_eq!(out.id, already_waiting.id);
}

#[tokio::test]
async fn skips_when_same_commit_as_last_eval() {
    let prev_eval_id = EvaluationId::now_v7();
    let prev_commit_id = CommitId::now_v7();
    let task = make_task_with_last_eval(Some(prev_eval_id));
    let same_hash = vec![1u8; 20];

    let db = mock_database_returning_task_row_for_lock(&task)
        .append_query_results([vec![make_eval(
            prev_eval_id,
            task.id,
            prev_commit_id,
            EvaluationStatus::Completed,
        )]])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([vec![make_commit(prev_commit_id, same_hash.clone())]])
        .into_connection();

    let trig = TaskTriggerId::now_v7();
    let res = apply_trigger(
        &db,
        &EventBus::default(),
        &task,
        input(trig, TriggerType::Polling, same_hash, false),
    )
    .await
    .unwrap();
    assert!(matches!(res, ApplyOutcome::SkippedSameCommit));
}

#[tokio::test]
async fn time_trigger_bypasses_same_commit_check() {
    let prev_eval_id = EvaluationId::now_v7();
    let task = make_task_with_last_eval(Some(prev_eval_id));
    let same_hash = vec![1u8; 20];
    let new_eval_id = EvaluationId::now_v7();
    let new_commit_id = CommitId::now_v7();
    let trig = TaskTriggerId::now_v7();

    let db = mock_database_returning_task_row_for_lock(&task)
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()]);
    let db = with_eval_worker(with_writable_cache(db))
        .append_query_results([vec![make_eval(
            prev_eval_id,
            task.id,
            CommitId::nil(),
            EvaluationStatus::Completed,
        )]])
        .append_query_results([vec![make_commit(new_commit_id, same_hash.clone())]])
        .append_query_results([vec![{
            let mut m = make_eval(
                new_eval_id,
                task.id,
                new_commit_id,
                EvaluationStatus::Queued,
            );
            m.trigger = Some(trig);
            m
        }]])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .append_query_results([vec![task.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();

    let res = apply_trigger(
        &db,
        &EventBus::default(),
        &task,
        input(trig, TriggerType::Time, same_hash, false),
    )
    .await
    .unwrap();
    assert!(matches!(res, ApplyOutcome::Created { .. }));
}

#[tokio::test]
async fn skip_concurrency_with_running_eval() {
    let task = make_task_with_last_eval(None);
    let running_eval_id = EvaluationId::now_v7();
    let running_eval = make_eval(
        running_eval_id,
        task.id,
        CommitId::nil(),
        EvaluationStatus::Building,
    );

    let db = mock_database_returning_task_row_for_lock(&task)
        .append_query_results([vec![running_eval.clone()]])
        .append_query_results([Vec::<gradient_entity::commit::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .into_connection();

    let trig = TaskTriggerId::now_v7();
    let res = apply_trigger(
        &db,
        &EventBus::default(),
        &task,
        input(trig, TriggerType::Polling, vec![9u8; 20], false),
    )
    .await
    .unwrap();
    assert!(matches!(res, ApplyOutcome::SkippedConcurrency));
}

#[tokio::test]
async fn polling_with_in_flight_same_commit_skips_without_aborting() {
    // A poll seeing the commit being built must not abort the running evaluation. Dedup against
    // the in-flight evaluation's commit must catch it ahead of the concurrency policy, even with a
    // dangling `last_evaluation`.
    let task = make_task_with_concurrency(None, ConcurrencyPolicy::SoftAbort);
    let running_eval_id = EvaluationId::now_v7();
    let running_commit_id = CommitId::now_v7();
    let same_hash = vec![3u8; 20];
    let running_eval = make_eval(
        running_eval_id,
        task.id,
        running_commit_id,
        EvaluationStatus::Building,
    );

    let db = mock_database_returning_task_row_for_lock(&task)
        .append_query_results([vec![running_eval.clone()]])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([vec![make_commit(running_commit_id, same_hash.clone())]])
        .into_connection();

    let trig = TaskTriggerId::now_v7();
    let res = apply_trigger(
        &db,
        &EventBus::default(),
        &task,
        input(trig, TriggerType::Polling, same_hash, false),
    )
    .await
    .unwrap();
    assert!(
        matches!(res, ApplyOutcome::SkippedSameCommit),
        "expected SkippedSameCommit, got {res:?}"
    );
}

#[tokio::test]
async fn all_concurrency_creates_evaluation_alongside_running() {
    let task = make_task_with_concurrency(None, ConcurrencyPolicy::All);
    let new_eval_id = EvaluationId::now_v7();
    let new_commit_id = CommitId::now_v7();
    let trig = TaskTriggerId::now_v7();
    let new_hash = vec![9u8; 20];

    let db = mock_database_returning_task_row_for_lock(&task)
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()]);
    let db = with_eval_worker(with_writable_cache(db))
        .append_query_results([vec![make_commit(new_commit_id, new_hash.clone())]])
        .append_query_results([vec![{
            let mut m = make_eval(
                new_eval_id,
                task.id,
                new_commit_id,
                EvaluationStatus::Queued,
            );
            m.trigger = Some(trig);
            m.concurrent = true;
            m
        }]])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .append_query_results([vec![task.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();

    let res = apply_trigger(
        &db,
        &EventBus::default(),
        &task,
        input(trig, TriggerType::Polling, new_hash, false),
    )
    .await
    .unwrap();

    let ApplyOutcome::Created {
        evaluation,
        aborted_evaluations,
    } = res
    else {
        panic!("expected Created, got {res:?}");
    };
    assert_eq!(evaluation.id, new_eval_id);
    assert!(evaluation.concurrent, "new eval must carry concurrent=true");
    assert!(aborted_evaluations.is_empty());
}

#[tokio::test]
async fn unique_constraint_violation_returns_skipped_concurrency() {
    let task = make_task_with_last_eval(None);
    let new_commit_id = CommitId::now_v7();
    let trig = TaskTriggerId::now_v7();

    let db = mock_database_returning_task_row_for_lock(&task)
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()]);
    let db = with_eval_worker(with_writable_cache(db))
        .append_query_results([vec![make_commit(new_commit_id, vec![1u8; 20])]])
        .append_query_errors([one_active_per_branch_violation()])
        .into_connection();

    let res = apply_trigger(
        &db,
        &EventBus::default(),
        &task,
        input(trig, TriggerType::Polling, vec![1u8; 20], false),
    )
    .await
    .unwrap();
    assert!(
        matches!(res, ApplyOutcome::SkippedConcurrency),
        "expected SkippedConcurrency, got {res:?}"
    );
}

#[tokio::test]
async fn manual_bypasses_same_commit_check() {
    let prev_eval_id = EvaluationId::now_v7();
    let task = make_task_with_last_eval(Some(prev_eval_id));
    let same_hash = vec![1u8; 20];
    let new_eval_id = EvaluationId::now_v7();
    let new_commit_id = CommitId::now_v7();
    let trig = TaskTriggerId::now_v7();

    let db = mock_database_returning_task_row_for_lock(&task)
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()]);
    let db = with_eval_worker(with_writable_cache(db))
        .append_query_results([vec![make_eval(
            prev_eval_id,
            task.id,
            CommitId::nil(),
            EvaluationStatus::Completed,
        )]])
        .append_query_results([vec![make_commit(new_commit_id, same_hash.clone())]])
        .append_query_results([vec![make_eval(
            new_eval_id,
            task.id,
            new_commit_id,
            EvaluationStatus::Queued,
        )]])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .append_query_results([vec![task.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();

    let res = apply_trigger(
        &db,
        &EventBus::default(),
        &task,
        input(trig, TriggerType::Polling, same_hash, true),
    )
    .await
    .unwrap();
    assert!(matches!(res, ApplyOutcome::Created { .. }));
}

#[tokio::test]
async fn hard_abort_populates_aborted_fields() {
    let task = make_task_with_concurrency(None, ConcurrencyPolicy::HardAbort);
    let running_eval_id = EvaluationId::now_v7();
    let running_eval = make_eval(
        running_eval_id,
        task.id,
        CommitId::nil(),
        EvaluationStatus::Building,
    );
    let new_eval_id = EvaluationId::now_v7();
    let new_commit_id = CommitId::now_v7();
    let trig = TaskTriggerId::now_v7();
    let new_hash = vec![7u8; 20];

    let db = mock_database_returning_task_row_for_lock(&task)
        .append_query_results([vec![running_eval.clone()]])
        .append_query_results([Vec::<gradient_entity::commit::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([vec![running_eval.clone()]])
        .append_query_results([vec![running_eval.clone()]])
        .append_query_results([vec![gradient_entity::phase_event::Model::default()]])
        .append_exec_results([
            MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            },
            MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            },
        ])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()]);
    let db = with_eval_worker(with_writable_cache(db))
        .append_query_results([vec![make_commit(new_commit_id, new_hash.clone())]])
        .append_query_results([vec![{
            let mut m = make_eval(
                new_eval_id,
                task.id,
                new_commit_id,
                EvaluationStatus::Queued,
            );
            m.trigger = Some(trig);
            m
        }]])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .append_query_results([vec![task.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();

    let res = apply_trigger(
        &db,
        &EventBus::default(),
        &task,
        input(trig, TriggerType::Polling, new_hash, false),
    )
    .await
    .unwrap();

    let ApplyOutcome::Created {
        evaluation,
        aborted_evaluations,
    } = res
    else {
        panic!("expected Created, got {res:?}");
    };
    assert_eq!(evaluation.id, new_eval_id);
    assert_eq!(
        aborted_evaluations,
        [(running_eval_id, true)],
        "the caller must abort the eval's shared builds"
    );
}

#[tokio::test]
async fn apply_trigger_rolls_back_evaluation_insert_when_later_statement_fails() {
    let task = make_task_with_last_eval(None);
    let new_eval_id = EvaluationId::now_v7();
    let new_commit_id = CommitId::now_v7();
    let trig = TaskTriggerId::now_v7();
    let new_hash = vec![1u8; 20];

    let db = mock_database_returning_task_row_for_lock(&task)
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()]);
    let db = with_eval_worker(with_writable_cache(db))
        .append_query_results([vec![make_commit(new_commit_id, new_hash.clone())]])
        .append_query_results([vec![{
            let mut m = make_eval(
                new_eval_id,
                task.id,
                new_commit_id,
                EvaluationStatus::Queued,
            );
            m.trigger = Some(trig);
            m
        }]])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .append_query_errors([sea_orm::DbErr::Custom("task update failed".into())])
        .into_connection();

    let res = apply_trigger(
        &db,
        &EventBus::default(),
        &task,
        input(trig, TriggerType::Polling, new_hash, false),
    )
    .await;
    assert!(res.is_err(), "expected an error, got {res:?}");

    let statements: Vec<String> = db
        .into_transaction_log()
        .iter()
        .flat_map(|t| t.statements().iter().map(|s| s.to_string()))
        .collect();
    assert!(
        statements
            .iter()
            .any(|s| s.starts_with(r#"INSERT INTO "evaluation""#)),
        "{statements:?}"
    );
    assert!(!statements.iter().any(|s| s == "COMMIT"), "{statements:?}");
    assert_eq!(statements.last().map(String::as_str), Some("ROLLBACK"));
}

#[tokio::test]
async fn no_writable_cache_parks_evaluation_in_waiting_no_cache() {
    use gradient_types::waiting_reason::WaitingReason;
    let task = make_task_with_last_eval(None);
    let new_eval_id = EvaluationId::now_v7();
    let new_commit_id = CommitId::now_v7();
    let trig = TaskTriggerId::now_v7();
    let new_hash = vec![1u8; 20];

    let parked_eval = {
        let mut m = make_eval(
            new_eval_id,
            task.id,
            new_commit_id,
            EvaluationStatus::Waiting,
        );
        m.trigger = Some(trig);
        m.waiting_reason = Some(WaitingReason::NoCache.to_json());
        m
    };

    let db = mock_database_returning_task_row_for_lock(&task)
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
        .append_query_results([vec![make_commit(new_commit_id, new_hash.clone())]])
        .append_query_results([vec![parked_eval.clone()]])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .append_query_results([vec![task.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();

    let res = apply_trigger(
        &db,
        &EventBus::default(),
        &task,
        input(trig, TriggerType::Polling, new_hash, false),
    )
    .await
    .unwrap();

    let ApplyOutcome::Created { evaluation, .. } = res else {
        panic!("expected Created, got {res:?}");
    };
    assert_eq!(evaluation.status, EvaluationStatus::Waiting);
    let reason = evaluation
        .waiting_reason
        .as_ref()
        .and_then(WaitingReason::from_json)
        .expect("waiting_reason must be set");
    assert!(matches!(reason, WaitingReason::NoCache));
}

/// The build-dispatch repair pass is stalling `Queued` evaluations only when zero workers are
/// connected. Connected workers without `eval` would leave the evaluation `Queued` forever without
/// this gate.
#[tokio::test]
async fn no_eval_capable_worker_parks_evaluation_in_waiting_workers() {
    use gradient_types::waiting_reason::WaitingReason;
    let task = make_task_with_last_eval(None);
    let new_eval_id = EvaluationId::now_v7();
    let new_commit_id = CommitId::now_v7();
    let trig = TaskTriggerId::now_v7();
    let new_hash = vec![1u8; 20];

    let parked_eval = {
        let mut m = make_eval(
            new_eval_id,
            task.id,
            new_commit_id,
            EvaluationStatus::Waiting,
        );
        m.trigger = Some(trig);
        m.waiting_reason = Some(WaitingReason::workers(Vec::new(), 0, Vec::new()).to_json());
        m
    };

    let db = mock_database_returning_task_row_for_lock(&task)
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()]);
    let db = with_writable_cache(db)
        .append_query_results([Vec::<gradient_entity::worker_registration::Model>::new()])
        .append_query_results([Vec::<gradient_entity::team_project::Model>::new()])
        .append_query_results([vec![make_commit(new_commit_id, new_hash.clone())]])
        .append_query_results([vec![parked_eval.clone()]])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .append_query_results([vec![task.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();

    let res = apply_trigger(
        &db,
        &EventBus::default(),
        &task,
        input(trig, TriggerType::Polling, new_hash, false),
    )
    .await
    .unwrap();

    let ApplyOutcome::Created { evaluation, .. } = res else {
        panic!("expected Created, got {res:?}");
    };
    assert_eq!(evaluation.status, EvaluationStatus::Waiting);
    let reason = evaluation
        .waiting_reason
        .as_ref()
        .and_then(WaitingReason::from_json)
        .expect("waiting_reason must be set");
    match reason {
        WaitingReason::Workers {
            connected_workers,
            unmet,
            available_architectures,
        } => {
            assert_eq!(connected_workers, 0);
            assert!(unmet.is_empty());
            assert!(available_architectures.is_empty());
        }
        other => panic!("expected Workers, got {other:?}"),
    }
}

#[tokio::test]
async fn a_head_commit_asking_to_skip_creates_no_evaluation() {
    let task = make_task_with_last_eval(None);
    let applied = ApplyInput {
        commit_message: Some("docs: fix typo [skip ci]".into()),
        honors_skip_marker: true,
        ..input(
            TaskTriggerId::now_v7(),
            TriggerType::ReporterPush,
            vec![3u8; 20],
            false,
        )
    };

    let res = apply_trigger(&empty_db(), &EventBus::default(), &task, applied)
        .await
        .unwrap();
    assert!(
        matches!(res, ApplyOutcome::SkippedByCommitMessage),
        "expected SkippedByCommitMessage, got {res:?}"
    );
}

#[tokio::test]
async fn a_trigger_not_honoring_the_skip_marker_still_creates_the_evaluation() {
    let prev_eval_id = EvaluationId::now_v7();
    let task = make_task_with_last_eval(Some(prev_eval_id));
    let hash = vec![4u8; 20];
    let new_eval_id = EvaluationId::now_v7();
    let new_commit_id = CommitId::now_v7();
    let trig = TaskTriggerId::now_v7();

    let db = mock_database_returning_task_row_for_lock(&task)
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()]);
    let db = with_eval_worker(with_writable_cache(db))
        .append_query_results([vec![make_eval(
            prev_eval_id,
            task.id,
            CommitId::nil(),
            EvaluationStatus::Completed,
        )]])
        .append_query_results([vec![make_commit(new_commit_id, hash.clone())]])
        .append_query_results([vec![make_eval(
            new_eval_id,
            task.id,
            new_commit_id,
            EvaluationStatus::Queued,
        )]])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .append_query_results([vec![task.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();

    let applied = ApplyInput {
        commit_message: Some("docs: fix typo [skip ci]".into()),
        honors_skip_marker: false,
        ..input(trig, TriggerType::Polling, hash, true)
    };
    let res = apply_trigger(&db, &EventBus::default(), &task, applied)
        .await
        .unwrap();
    assert!(
        matches!(res, ApplyOutcome::Created { .. }),
        "expected Created, got {res:?}"
    );
}

fn add_evaluation_same_task(
    shape: Shape,
    id: EvaluationId,
    of: EvaluationId,
    branch: &str,
    status: EvaluationStatus,
    concurrent: bool,
) -> Shape {
    shape
        .evaluation(id)
        .same_task_as(of)
        .branch(branch)
        .evaluation_status(status)
        .evaluation_option(|e| e.concurrent = concurrent)
}

fn setup_evaluation_with_concurrency_policy(
    first: EvaluationId,
    policy: ConcurrencyPolicy,
) -> Shape {
    shape()
        .evaluation(first)
        .task_option(|t| t.concurrency = policy)
        .into_cache(CacheId::now_v7())
        .worker_registration("w-reg")
}

fn apply_input_for_push(branch: &str, hash: u8, manual: bool) -> ApplyInput {
    ApplyInput {
        trigger_id: None,
        branch: branch.to_owned(),
        ..input(
            TaskTriggerId::now_v7(),
            TriggerType::ReporterPush,
            vec![hash; 20],
            manual,
        )
    }
}

async fn apply_input_to_seeded_evaluation_task(
    db: &TestDatabase,
    seeded: EvaluationId,
    applied: ApplyInput,
) -> ApplyOutcome {
    let evaluation = db
        .find::<EEvaluation>(seeded)
        .await
        .expect("the seeded evaluation");
    let task = db
        .find::<ETask>(evaluation.task.expect("the seeded evaluation has a task"))
        .await
        .expect("the task of the seeded evaluation");
    apply_trigger(&db.connection(), &EventBus::default(), &task, applied)
        .await
        .expect("the trigger applies")
}

async fn apply_trigger_to_seeded_evaluation(
    db: &TestDatabase,
    seeded: EvaluationId,
    branch: &str,
    hash: u8,
) -> (MEvaluation, Vec<EvaluationId>) {
    match apply_input_to_seeded_evaluation_task(
        db,
        seeded,
        apply_input_for_push(branch, hash, false),
    )
    .await
    {
        ApplyOutcome::Created {
            evaluation,
            aborted_evaluations,
        } => (
            evaluation,
            aborted_evaluations.into_iter().map(|(id, _)| id).collect(),
        ),
        other => panic!("expected Created, got {other:?}"),
    }
}

async fn read_evaluation_status_and_superseded(
    db: &TestDatabase,
    id: EvaluationId,
) -> (EvaluationStatus, Option<EvaluationId>) {
    let evaluation = db.find::<EEvaluation>(id).await.expect("the evaluation");
    (evaluation.status, evaluation.superseded_by)
}

#[tokio::test]
async fn auto_policy_new_trigger_aborts_queued_evaluations_of_same_pull_request() {
    let (running, earlier_queued_evaluation_id, later_queued_evaluation_id) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let (other_pull_request, no_branch) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let pull_request = branch_key::pull_request(1);
    let shape = setup_evaluation_with_concurrency_policy(running, ConcurrencyPolicy::Auto)
        .branch(&pull_request)
        .evaluation_status(EvaluationStatus::Building);
    let shape = add_evaluation_same_task(
        shape,
        earlier_queued_evaluation_id,
        running,
        &pull_request,
        EvaluationStatus::Queued,
        true,
    );
    let shape = add_evaluation_same_task(
        shape,
        later_queued_evaluation_id,
        running,
        &pull_request,
        EvaluationStatus::Queued,
        true,
    );
    let shape = add_evaluation_same_task(
        shape,
        other_pull_request,
        running,
        &branch_key::pull_request(2),
        EvaluationStatus::Queued,
        false,
    );
    let shape = add_evaluation_same_task(
        shape,
        no_branch,
        running,
        branch_key::NO_BRANCH,
        EvaluationStatus::Queued,
        false,
    );
    let db = shape.into_database().await;

    let (newest, mut aborted) =
        apply_trigger_to_seeded_evaluation(&db, running, &pull_request, 0xA1).await;

    aborted.sort();
    let mut expected = vec![earlier_queued_evaluation_id, later_queued_evaluation_id];
    expected.sort();
    assert_eq!(aborted, expected);
    assert_eq!(
        (newest.status, newest.concurrent),
        (EvaluationStatus::Queued, true)
    );
    for id in [earlier_queued_evaluation_id, later_queued_evaluation_id] {
        assert_eq!(
            read_evaluation_status_and_superseded(&db, id).await,
            (EvaluationStatus::Aborted, Some(newest.id)),
            "{id}"
        );
        let row = db.find::<EEvaluation>(id).await.expect("the evaluation");
        assert_eq!(row.abort_reason, Some(AbortReason::Superseded), "{id}");
    }
    for (id, status) in [
        (running, EvaluationStatus::Building),
        (other_pull_request, EvaluationStatus::Queued),
        (no_branch, EvaluationStatus::Queued),
    ] {
        assert_eq!(
            read_evaluation_status_and_superseded(&db, id).await,
            (status, None),
            "{id}"
        );
    }
    db.finish().await;
}

#[tokio::test]
async fn auto_policy_aborts_queued_evaluation() {
    let queued = EvaluationId::now_v7();
    let main = branch_key::branch("main");
    let db = setup_evaluation_with_concurrency_policy(queued, ConcurrencyPolicy::Auto)
        .branch(&main)
        .evaluation_status(EvaluationStatus::Queued)
        .into_database()
        .await;

    let (newest, aborted) = apply_trigger_to_seeded_evaluation(&db, queued, &main, 0xA2).await;

    assert_eq!(aborted, [queued]);
    assert_eq!(
        (newest.status, newest.concurrent),
        (EvaluationStatus::Queued, false)
    );
    assert_eq!(
        read_evaluation_status_and_superseded(&db, queued).await,
        (EvaluationStatus::Aborted, Some(newest.id))
    );
    db.finish().await;
}

#[tokio::test]
async fn auto_policy_none_branch_does_not_abort_queued_none_branch() {
    let queued = EvaluationId::now_v7();
    let db = setup_evaluation_with_concurrency_policy(queued, ConcurrencyPolicy::Auto)
        .branch(branch_key::NO_BRANCH)
        .evaluation_status(EvaluationStatus::Queued)
        .into_database()
        .await;

    let (newest, aborted) =
        apply_trigger_to_seeded_evaluation(&db, queued, branch_key::NO_BRANCH, 0xA3).await;

    assert_eq!(aborted, []);
    assert!(newest.concurrent);
    assert_eq!(
        read_evaluation_status_and_superseded(&db, queued).await,
        (EvaluationStatus::Queued, None)
    );
    db.finish().await;
}

#[tokio::test]
async fn all_policy_trigger_keeps_queued_evaluations() {
    let (queued, later_queued_evaluation_id) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let main = branch_key::branch("main");
    let shape = setup_evaluation_with_concurrency_policy(queued, ConcurrencyPolicy::All)
        .branch(&main)
        .evaluation_status(EvaluationStatus::Queued);
    let db = add_evaluation_same_task(
        shape,
        later_queued_evaluation_id,
        queued,
        &main,
        EvaluationStatus::Queued,
        true,
    )
    .into_database()
    .await;

    let (_, aborted) = apply_trigger_to_seeded_evaluation(&db, queued, &main, 0xA4).await;

    assert_eq!(aborted, []);
    for id in [queued, later_queued_evaluation_id] {
        assert_eq!(
            read_evaluation_status_and_superseded(&db, id).await,
            (EvaluationStatus::Queued, None),
            "{id}"
        );
    }
    db.finish().await;
}

#[tokio::test]
async fn auto_policy_skips_redelivery_without_aborting_newer_evaluation() {
    let (older, newer) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let main = branch_key::branch("main");
    let shape = setup_evaluation_with_concurrency_policy(older, ConcurrencyPolicy::Auto)
        .branch(&main)
        .evaluation_status(EvaluationStatus::Completed)
        .commit_hash(&[0xB1; 20]);
    let db = add_evaluation_same_task(shape, newer, older, &main, EvaluationStatus::Queued, false)
        .commit_hash(&[0xB2; 20])
        .into_database()
        .await;

    let redelivered =
        apply_input_to_seeded_evaluation_task(&db, older, apply_input_for_push(&main, 0xB2, false))
            .await;
    assert!(
        matches!(redelivered, ApplyOutcome::SkippedSameCommit),
        "expected SkippedSameCommit, got {redelivered:?}"
    );

    let (late, aborted) = apply_trigger_to_seeded_evaluation(&db, older, &main, 0xB1).await;

    assert_eq!(aborted, []);
    assert!(late.concurrent);
    assert_eq!(
        read_evaluation_status_and_superseded(&db, newer).await,
        (EvaluationStatus::Queued, None)
    );
    db.finish().await;
}

#[tokio::test]
async fn auto_policy_creates_evaluation_after_superseding_evaluation_finishes() {
    let (aborted_evaluation, replacement) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let main = branch_key::branch("main");
    let shape =
        setup_evaluation_with_concurrency_policy(aborted_evaluation, ConcurrencyPolicy::Auto)
            .branch(&main)
            .evaluation_status(EvaluationStatus::Aborted)
            .evaluation_option(|e| e.superseded_by = Some(replacement))
            .commit_hash(&[0xE1; 20]);
    let db = add_evaluation_same_task(
        shape,
        replacement,
        aborted_evaluation,
        &main,
        EvaluationStatus::Completed,
        false,
    )
    .commit_hash(&[0xE2; 20])
    .into_database()
    .await;

    let (evaluation, aborted) =
        apply_trigger_to_seeded_evaluation(&db, aborted_evaluation, &main, 0xE1).await;

    assert_eq!(aborted, []);
    assert_eq!(
        (evaluation.status, evaluation.concurrent),
        (EvaluationStatus::Queued, false)
    );
    db.finish().await;
}

#[tokio::test]
async fn a_force_push_back_to_a_commit_with_a_replaced_sbom_evaluation_is_built() {
    let (built, replaced_sbom, running_sbom, newest) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let main = branch_key::branch("main");
    let mut shape = setup_evaluation_with_concurrency_policy(built, ConcurrencyPolicy::Auto)
        .branch(&main)
        .evaluation_status(EvaluationStatus::Completed)
        .commit_hash(&[0xE1; 20]);
    for (sbom, status, superseded_by) in [
        (replaced_sbom, EvaluationStatus::Aborted, Some(running_sbom)),
        (running_sbom, EvaluationStatus::Building, None),
    ] {
        shape = add_evaluation_same_task(shape, sbom, built, &main, status, true)
            .commit_hash(&[0xE1; 20])
            .evaluation_kind(EvaluationKind::Sbom)
            .evaluation_option(|e| {
                e.excluded_from_task_status = true;
                e.superseded_by = superseded_by;
            });
    }
    let db = add_evaluation_same_task(
        shape,
        newest,
        built,
        &main,
        EvaluationStatus::Completed,
        false,
    )
    .commit_hash(&[0xE2; 20])
    .evaluation_option(|e| e.created_at += chrono::TimeDelta::minutes(1))
    .into_database()
    .await;

    let (evaluation, aborted) = apply_trigger_to_seeded_evaluation(&db, built, &main, 0xE1).await;

    assert_eq!(aborted, []);
    assert_eq!(evaluation.status, EvaluationStatus::Queued);
    db.finish().await;
}

#[tokio::test]
async fn auto_policy_skips_late_webhook_for_aborted_commit() {
    let (aborted_evaluation, replacement, queued) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let main = branch_key::branch("main");
    let shape =
        setup_evaluation_with_concurrency_policy(aborted_evaluation, ConcurrencyPolicy::Auto)
            .branch(&main)
            .evaluation_status(EvaluationStatus::Aborted)
            .evaluation_option(|e| e.superseded_by = Some(replacement))
            .commit_hash(&[0xE1; 20]);
    let shape = add_evaluation_same_task(
        shape,
        replacement,
        aborted_evaluation,
        &main,
        EvaluationStatus::Building,
        false,
    )
    .commit_hash(&[0xE2; 20]);
    let db = add_evaluation_same_task(
        shape,
        queued,
        aborted_evaluation,
        &main,
        EvaluationStatus::Queued,
        true,
    )
    .commit_hash(&[0xE3; 20])
    .into_database()
    .await;

    let outcome = apply_input_to_seeded_evaluation_task(
        &db,
        aborted_evaluation,
        apply_input_for_push(&main, 0xE1, false),
    )
    .await;

    assert!(
        matches!(outcome, ApplyOutcome::SkippedSameCommit),
        "expected SkippedSameCommit, got {outcome:?}"
    );
    assert_eq!(
        read_evaluation_status_and_superseded(&db, replacement).await,
        (EvaluationStatus::Building, None)
    );
    assert_eq!(
        read_evaluation_status_and_superseded(&db, queued).await,
        (EvaluationStatus::Queued, None)
    );
    db.finish().await;
}

#[tokio::test]
async fn auto_policy_manual_run_keeps_queued_evaluations() {
    let (older, queued) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let main = branch_key::branch("main");
    let shape = setup_evaluation_with_concurrency_policy(older, ConcurrencyPolicy::Auto)
        .branch(&main)
        .evaluation_status(EvaluationStatus::Completed)
        .commit_hash(&[0xC1; 20]);
    let db = add_evaluation_same_task(shape, queued, older, &main, EvaluationStatus::Queued, false)
        .commit_hash(&[0xC2; 20])
        .into_database()
        .await;

    for hash in [0xC3, 0xC1] {
        let outcome = apply_input_to_seeded_evaluation_task(
            &db,
            older,
            apply_input_for_push(&main, hash, true),
        )
        .await;
        let ApplyOutcome::Created {
            aborted_evaluations,
            ..
        } = outcome
        else {
            panic!("{hash:#x}: expected Created, got {outcome:?}");
        };
        assert_eq!(aborted_evaluations, [], "{hash:#x}");
    }

    assert_eq!(
        read_evaluation_status_and_superseded(&db, queued).await,
        (EvaluationStatus::Queued, None)
    );
    db.finish().await;
}

#[tokio::test]
async fn auto_policy_aborts_manual_queued_evaluation() {
    let older = EvaluationId::now_v7();
    let main = branch_key::branch("main");
    let db = setup_evaluation_with_concurrency_policy(older, ConcurrencyPolicy::Auto)
        .branch(&main)
        .evaluation_status(EvaluationStatus::Completed)
        .commit_hash(&[0xD1; 20])
        .into_database()
        .await;

    let ApplyOutcome::Created {
        evaluation: manual, ..
    } = apply_input_to_seeded_evaluation_task(&db, older, apply_input_for_push(&main, 0xD2, true))
        .await
    else {
        panic!("expected the manual start to create an evaluation");
    };
    assert_eq!(manual.status, EvaluationStatus::Queued);

    let (newest, aborted) = apply_trigger_to_seeded_evaluation(&db, older, &main, 0xD3).await;

    assert_eq!(aborted, [manual.id]);
    assert_eq!(
        read_evaluation_status_and_superseded(&db, manual.id).await,
        (EvaluationStatus::Aborted, Some(newest.id))
    );
    db.finish().await;
}
