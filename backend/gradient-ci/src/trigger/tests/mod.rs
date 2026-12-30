/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod fixtures;

use super::*;
use crate::EvaluationCodeTrust;
use crate::apply::tests::fixtures::{with_eval_worker, with_writable_cache};
use fixtures::{make_entry_point, make_eval, make_shared_build, make_task, no_evaluation_errors};
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::{self, EvaluationKind, EvaluationStatus, RunOptions, WalkMode};
use gradient_fixtures::mock::{mock_db, raw_statements};
use gradient_types::*;
use sea_orm::MockExecResult;

const EXEC_LIMITS: ExecArgs = ExecArgs {
    enable: true,
    max_output_bytes_per_job: 0,
    max_jobs: 10,
    max_depends_on_patterns: 10,
    max_spec_bytes: 10_000,
};

#[tokio::test]
async fn trigger_records_the_requested_walk_mode() {
    let task = make_task();
    let db = with_eval_worker(with_writable_cache(
        mock_db().append_query_results([Vec::<evaluation::Model>::new()]),
    ))
    .append_query_results([vec![gradient_entity::commit::Model {
        id: CommitId::now_v7(),
        hash: vec![0u8; 20],
        ..Default::default()
    }]])
    .append_query_results([vec![make_eval(
        EvaluationId::now_v7(),
        EvaluationStatus::Queued,
    )]])
    .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
    .append_query_results([vec![task.clone()]])
    .append_exec_results([MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }])
    .into_connection();

    trigger_evaluation(
        &db,
        &task,
        vec![0u8; 20],
        None,
        None,
        None,
        false,
        String::new(),
        None,
        None,
        None,
        None,
        WalkMode::Full,
        true,
        &EvaluationCodeTrust::CodeWithProjectCredentials,
        PullRequestContext::default(),
    )
    .await
    .unwrap();

    let log = raw_statements(db.into_transaction_log());
    assert_eq!(
        find_evaluation_insert_value_for_column(&log, "walk_mode"),
        sea_orm::Value::Int(Some(i32::from(WalkMode::Full)))
    );
    assert_eq!(
        find_evaluation_insert_value_for_column(&log, "commit_was_branch_head"),
        sea_orm::Value::Bool(Some(true))
    );
}

#[tokio::test]
async fn trigger_evaluation_explicit_commit_sets_commit_was_branch_head_false() {
    let task = make_task();
    let db = with_eval_worker(with_writable_cache(
        mock_db().append_query_results([Vec::<evaluation::Model>::new()]),
    ))
    .append_query_results([vec![gradient_entity::commit::Model {
        id: CommitId::now_v7(),
        hash: vec![0u8; 20],
        ..Default::default()
    }]])
    .append_query_results([vec![make_eval(
        EvaluationId::now_v7(),
        EvaluationStatus::Queued,
    )]])
    .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
    .append_query_results([vec![task.clone()]])
    .append_exec_results([MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }])
    .into_connection();

    trigger_evaluation(
        &db,
        &task,
        vec![0u8; 20],
        None,
        None,
        None,
        false,
        String::new(),
        None,
        None,
        None,
        None,
        WalkMode::Pruned,
        false,
        &EvaluationCodeTrust::CodeWithProjectCredentials,
        PullRequestContext::default(),
    )
    .await
    .unwrap();

    assert_eq!(
        find_evaluation_insert_value_for_column(
            &raw_statements(db.into_transaction_log()),
            "commit_was_branch_head"
        ),
        sea_orm::Value::Bool(Some(false))
    );
}

#[tokio::test]
async fn only_branch_head_run_sets_task_status() {
    for (branch, wildcard, commit_was_branch_head, excluded) in [
        ("main", None, true, false),
        ("main", None, false, true),
        ("main", Some("packages.*.hello"), true, true),
        ("pull/7", None, true, true),
    ] {
        let task = make_task();
        let db = with_eval_worker(with_writable_cache(
            mock_db().append_query_results([Vec::<evaluation::Model>::new()]),
        ))
        .append_query_results([vec![gradient_entity::commit::Model {
            id: CommitId::now_v7(),
            hash: vec![0u8; 20],
            ..Default::default()
        }]])
        .append_query_results([vec![make_eval(
            EvaluationId::now_v7(),
            EvaluationStatus::Queued,
        )]])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .append_query_results([vec![task.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();

        trigger_evaluation(
            &db,
            &task,
            vec![0u8; 20],
            None,
            None,
            None,
            false,
            branch.to_owned(),
            None,
            wildcard.map(str::to_owned),
            None,
            None,
            WalkMode::Full,
            commit_was_branch_head,
            &EvaluationCodeTrust::CodeWithProjectCredentials,
            PullRequestContext::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            find_evaluation_insert_value_for_column(
                &raw_statements(db.into_transaction_log()),
                "excluded_from_task_status"
            ),
            sea_orm::Value::Bool(Some(excluded)),
            "{branch} {wildcard:?} {commit_was_branch_head}"
        );
    }
}

fn find_evaluation_insert_value_for_column(
    log: &[sea_orm::Statement],
    column: &str,
) -> sea_orm::Value {
    let insert = log
        .iter()
        .find(|s| s.sql.starts_with(r#"INSERT INTO "evaluation""#))
        .expect("the evaluation is inserted");
    let columns: Vec<&str> = insert.sql
        [insert.sql.find('(').unwrap() + 1..insert.sql.find(')').unwrap()]
        .split(", ")
        .collect();
    let at = columns
        .iter()
        .position(|c| *c == format!("\"{column}\""))
        .expect("the insert names the column");

    insert.values.as_ref().unwrap().0[at].clone()
}

#[tokio::test]
async fn trigger_drops_dangling_last_evaluation_pointer() {
    // The resolved `previous` must fall back to `None` for a task pointing at a deleted evaluation.
    // The FK would fire otherwise.
    let stale_eval_id = EvaluationId::now_v7();
    let mut task = make_task();
    task.last_evaluation = Some(stale_eval_id);

    let new_eval_id = EvaluationId::now_v7();
    let commit_id = CommitId::now_v7();
    let db = with_eval_worker(with_writable_cache(
        mock_db().append_query_results([Vec::<evaluation::Model>::new()]),
    ))
    .append_query_results([Vec::<evaluation::Model>::new()])
    .append_query_results([vec![gradient_entity::commit::Model {
        id: commit_id,
        hash: vec![0u8; 20],
        ..Default::default()
    }]])
    .append_query_results([vec![make_eval(new_eval_id, EvaluationStatus::Queued)]])
    .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
    .append_query_results([vec![task.clone()]])
    .append_exec_results([MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }])
    .into_connection();

    let result = trigger_evaluation(
        &db,
        &task,
        vec![0u8; 20],
        None,
        None,
        None,
        false,
        String::new(),
        None,
        None,
        None,
        None,
        WalkMode::Pruned,
        true,
        &EvaluationCodeTrust::CodeWithProjectCredentials,
        PullRequestContext::default(),
    )
    .await;
    assert!(result.is_ok(), "expected Ok, got: {:?}", result.err());
}

#[tokio::test]
async fn trigger_already_in_progress() {
    let task = make_task();
    let existing_eval = make_eval(EvaluationId::now_v7(), EvaluationStatus::Queued);

    let db = mock_db()
        .append_query_results([vec![existing_eval]])
        .into_connection();

    let result = trigger_evaluation(
        &db,
        &task,
        vec![0u8; 20],
        None,
        None,
        None,
        false,
        String::new(),
        None,
        None,
        None,
        None,
        WalkMode::Pruned,
        true,
        &EvaluationCodeTrust::CodeWithProjectCredentials,
        PullRequestContext::default(),
    )
    .await;
    assert!(matches!(result, Err(TriggerError::AlreadyInProgress)));
}

/// Nothing is left to rebuild once every entry-point shared build is terminal-success. The new
/// evaluation must start `Completed` because nothing would fire `check_evaluation_done` from
/// `Building`.
#[tokio::test]
async fn restart_with_all_cached_inserts_completed_eval() {
    let task = make_task();
    let prev_eval_id = EvaluationId::now_v7();
    let prev_eval = evaluation::Model {
        building_started_at: Some(gradient_types::now()),
        ..make_eval(prev_eval_id, EvaluationStatus::Completed)
    };
    let new_eval_id = EvaluationId::now_v7();

    let drv_a = DerivationId::now_v7();
    let drv_b = DerivationId::now_v7();
    let prev_entry_points = vec![
        make_entry_point(prev_eval_id, drv_a),
        make_entry_point(prev_eval_id, drv_b),
    ];
    let shared_builds = vec![
        make_shared_build(drv_a, BuildStatus::Completed),
        make_shared_build(drv_b, BuildStatus::Substituted),
    ];

    let inserted_eval = {
        let mut e = make_eval(new_eval_id, EvaluationStatus::Completed);
        e.previous = Some(prev_eval_id);
        e
    };

    let db = mock_db()
        .append_query_results([Vec::<evaluation::Model>::new()])
        .append_query_results([no_evaluation_errors()])
        .append_query_results([prev_entry_points])
        .append_query_results([shared_builds])
        .append_query_results([vec![inserted_eval]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .append_query_results([Vec::<gradient_entity::evaluation_channel_pin::Model>::new()])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .append_query_results([vec![make_entry_point(new_eval_id, drv_a)]])
        .append_query_results([vec![make_entry_point(new_eval_id, drv_b)]])
        .append_query_results([vec![task.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();

    let result = trigger_evaluation_retry(
        &db,
        &task,
        &prev_eval,
        UserId::now_v7(),
        EvaluationId::now_v7(),
        &EXEC_LIMITS,
    )
    .await;
    assert!(result.is_ok(), "expected Ok, got: {:?}", result.err());
    assert_eq!(
        result.unwrap().status,
        EvaluationStatus::Completed,
        "all-cached restart must start the new eval as Completed, not Building",
    );
}

#[tokio::test]
async fn a_retry_of_a_concurrent_evaluation_stays_concurrent() {
    let task = make_task();
    let prev_eval = evaluation::Model {
        concurrent: true,
        building_started_at: Some(gradient_types::now()),
        ..make_eval(EvaluationId::now_v7(), EvaluationStatus::Failed)
    };
    let db = mock_db()
        .append_query_results([no_evaluation_errors()])
        .append_query_results([Vec::<gradient_entity::entry_point::Model>::new()])
        .append_query_errors([sea_orm::DbErr::Custom("stop at the insert".into())])
        .into_connection();

    let result = trigger_evaluation_retry(
        &db,
        &task,
        &prev_eval,
        UserId::now_v7(),
        EvaluationId::now_v7(),
        &Default::default(),
    )
    .await;

    assert!(matches!(result, Err(TriggerError::Db(_))), "{result:?}");
    assert_eq!(
        find_evaluation_insert_value_for_column(
            &raw_statements(db.into_transaction_log()),
            "concurrent"
        ),
        sea_orm::Value::Bool(Some(true))
    );
}

#[tokio::test]
async fn restart_with_one_failed_inserts_a_manual_retry_eval_and_inherits_the_names() {
    let task = make_task();
    let prev_eval_id = EvaluationId::now_v7();
    let trigger = TaskTriggerId::now_v7();
    let prev_eval = evaluation::Model {
        trigger: Some(trigger),
        building_started_at: Some(gradient_types::now()),
        ..make_eval(prev_eval_id, EvaluationStatus::Failed)
    };
    let retried_by = UserId::now_v7();
    let new_eval_id = EvaluationId::now_v7();

    let drv_a = DerivationId::now_v7();
    let drv_b = DerivationId::now_v7();
    let prev_entry_points = vec![
        make_entry_point(prev_eval_id, drv_a),
        make_entry_point(prev_eval_id, drv_b),
    ];
    let shared_builds = vec![
        make_shared_build(drv_a, BuildStatus::Completed),
        make_shared_build(drv_b, BuildStatus::FailedPermanent),
    ];

    let inserted_eval = {
        let mut e = make_eval(new_eval_id, EvaluationStatus::Building);
        e.previous = Some(prev_eval_id);
        e
    };

    let db = mock_db()
        .append_query_results([Vec::<evaluation::Model>::new()])
        .append_query_results([no_evaluation_errors()])
        .append_query_results([prev_entry_points])
        .append_query_results([shared_builds])
        .append_query_results([vec![inserted_eval]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .append_query_results([Vec::<gradient_entity::evaluation_channel_pin::Model>::new()])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .append_query_results([vec![make_entry_point(new_eval_id, drv_a)]])
        .append_query_results([vec![make_entry_point(new_eval_id, drv_b)]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 2,
        }])
        .append_query_results([vec![task.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();

    let result = trigger_evaluation_retry(
        &db,
        &task,
        &prev_eval,
        retried_by,
        EvaluationId::now_v7(),
        &EXEC_LIMITS,
    )
    .await;
    assert!(result.is_ok(), "expected Ok, got: {:?}", result.err());
    assert_eq!(result.unwrap().status, EvaluationStatus::Building);
    let log = raw_statements(db.into_transaction_log());
    assert_eq!(
        find_evaluation_insert_value_for_column(&log, "trigger"),
        sea_orm::Value::Uuid(None),
        "a retry is a manual run, not another run of the trigger"
    );
    assert_eq!(
        find_evaluation_insert_value_for_column(&log, "kind"),
        sea_orm::Value::Int(Some(i32::from(evaluation::EvaluationKind::Retry)))
    );
    assert_eq!(
        find_evaluation_insert_value_for_column(&log, "started_by"),
        sea_orm::Value::Uuid(Some(retried_by.into_inner()))
    );
    assert!(matches!(
        find_evaluation_insert_value_for_column(&log, "building_started_at"),
        sea_orm::Value::ChronoDateTime(Some(_))
    ));
    let link = log
        .iter()
        .find(|s| s.sql.starts_with(r#"UPDATE "evaluation" SET "next""#))
        .expect("the previous evaluation points at the restart");
    assert_eq!(
        link.values.as_ref().unwrap().0,
        vec![
            sea_orm::Value::Uuid(Some(new_eval_id.into_inner())),
            sea_orm::Value::Uuid(Some(prev_eval_id.into_inner())),
        ]
    );
}

fn open_pr_action(task_id: TaskId) -> MTaskAction {
    MTaskAction {
        id: TaskActionId::now_v7(),
        task: task_id,
        name: "updater".into(),
        action_type: ActionType::OpenPr,
        config: serde_json::to_value(ActionConfig::OpenPr {
            generator: PatchGeneratorKind::FlakeLock,
            granularity: PrGranularity::PerRun,
            verify_gate: VerifyGate::Build,
            branch_pattern: "gradient/flake-lock-update".into(),
            title_template: None,
            body_template: None,
            update_existing: true,
        })
        .unwrap(),
        events: serde_json::json!([]),
        active: true,
        ..Default::default()
    }
}

fn tracked_override(task_id: TaskId, name: &str, url: Option<String>) -> MTaskFlakeInputOverride {
    MTaskFlakeInputOverride {
        id: FlakeInputOverrideId::now_v7(),
        task: task_id,
        input_name: name.into(),
        url,
        ..Default::default()
    }
}

#[tokio::test]
async fn input_update_noop_without_open_pr_action() {
    let task = make_task();
    let db = mock_db()
        .append_query_results([Vec::<gradient_entity::task_action::Model>::new()])
        .into_connection();

    let created = maybe_trigger_input_update(&db, &task, "branch:main", vec![0u8; 20], None, None)
        .await
        .unwrap();
    assert_eq!(created, InputUpdateOutcome::NotConfigured);
}

#[tokio::test]
async fn an_exec_tree_action_starts_no_input_update_and_the_lock_update_targets_the_followed_branch()
 {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, IntoActiveModel};

    let newest = EvaluationId::now_v7();
    let (db, task) = task_with_open_pr_action_and_tracked_input(
        newest_main_evaluation_with_fetched_flake(newest, &[1; 20]),
        newest,
        false,
    )
    .await;
    let action = db.rows::<gradient_entity::task_action::Entity>().await[0].clone();
    let with_generator = |generator: PatchGeneratorKind| {
        let mut config = action.config.clone();
        config["generator"] = serde_json::to_value(generator).unwrap();
        let mut row = action.clone().into_active_model();
        row.config = Set(config);
        row
    };
    let conn = db.connection();

    with_generator(PatchGeneratorKind::ExecTree)
        .update(&conn)
        .await
        .expect("exec tree generator");
    assert_eq!(
        fire_input_update(&db, &task, &[2; 20]).await,
        InputUpdateOutcome::NotConfigured
    );

    with_generator(PatchGeneratorKind::FlakeLock)
        .update(&conn)
        .await
        .expect("flake lock generator");
    assert!(matches!(
        fire_input_update(&db, &task, &[2; 20]).await,
        InputUpdateOutcome::Started(_)
    ));
    let updates = db
        .rows::<gradient_entity::evaluation_input_update::Entity>()
        .await;
    assert_eq!(updates[0].base_branch.as_deref(), Some("main"));
    assert_eq!(updates[0].base_commit, "02".repeat(20));
    db.finish().await;
}

#[tokio::test]
async fn input_update_noop_without_tracked_inputs() {
    let task = make_task();
    let db = mock_db()
        .append_query_results([vec![open_pr_action(task.id)]])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .into_connection();

    let created = maybe_trigger_input_update(&db, &task, "branch:main", vec![0u8; 20], None, None)
        .await
        .unwrap();
    assert_eq!(created, InputUpdateOutcome::NotConfigured);
}

#[tokio::test]
async fn input_update_pinned_override_blocks_run() {
    let task = make_task();
    let db = mock_db()
        .append_query_results([vec![open_pr_action(task.id)]])
        .append_query_results([vec![tracked_override(
            task.id,
            "nixpkgs",
            Some("github:NixOS/nixpkgs".into()),
        )]])
        .into_connection();

    let created = maybe_trigger_input_update(&db, &task, "branch:main", vec![0u8; 20], None, None)
        .await
        .unwrap();
    assert_eq!(created, InputUpdateOutcome::NotConfigured);
}

#[tokio::test]
async fn input_update_creates_eval_for_tracked_input() {
    let task = make_task();
    let eval_id = EvaluationId::now_v7();
    let commit_id = CommitId::now_v7();
    let db = mock_db()
        .append_query_results([vec![open_pr_action(task.id)]])
        .append_query_results([vec![tracked_override(task.id, "nixpkgs", None)]])
        .append_query_results([Vec::<evaluation::Model>::new()])
        .append_query_results([Vec::<gradient_entity::project::Model>::new()])
        .append_query_results([vec![task.clone()]])
        .append_query_results([Vec::<evaluation::Model>::new()])
        .append_query_results([vec![gradient_entity::commit::Model {
            id: commit_id,
            hash: vec![0u8; 20],
            ..Default::default()
        }]])
        .append_query_results([vec![make_eval(eval_id, EvaluationStatus::Queued)]])
        .append_query_results([vec![MEvaluationInputUpdate {
            id: EvaluationInputUpdateId::now_v7(),
            evaluation: eval_id,
            ..Default::default()
        }]])
        .into_connection();

    let created = maybe_trigger_input_update(&db, &task, "branch:main", vec![0u8; 20], None, None)
        .await
        .unwrap();
    assert_eq!(created, InputUpdateOutcome::Started(vec![eval_id]));
}

#[tokio::test]
async fn input_update_is_not_configured_when_the_newest_branch_evaluation_generated_its_flake() {
    let task = make_task();
    let newest = evaluation::Model {
        flake_generated: true,
        ..make_eval(EvaluationId::now_v7(), EvaluationStatus::Completed)
    };
    let db = mock_db()
        .append_query_results([vec![open_pr_action(task.id)]])
        .append_query_results([vec![tracked_override(task.id, "nixpkgs", None)]])
        .append_query_results([vec![newest]])
        .into_connection();

    let created = maybe_trigger_input_update(&db, &task, "branch:main", vec![0u8; 20], None, None)
        .await
        .unwrap();
    assert_eq!(created, InputUpdateOutcome::NotConfigured);
    let log = raw_statements(db.into_transaction_log());
    assert!(
        log.iter()
            .all(|s| !s.sql.starts_with(r#"INSERT INTO "evaluation""#)),
        "no input-update evaluation is created"
    );
}

async fn task_with_open_pr_action_and_tracked_input(
    shape: gradient_fixtures::shape::Shape,
    evaluation: EvaluationId,
    enable_nix_channels: bool,
) -> (gradient_fixtures::database::TestDatabase, MTask) {
    use sea_orm::{ActiveModelTrait, IntoActiveModel};

    let db = shape.into_database().await;
    let conn = db.connection();
    let task = db
        .find::<gradient_entity::task::Entity>(db.task_of(evaluation).await)
        .await
        .expect("the task");
    MTaskAction {
        created_by: Some(gradient_fixtures::rows::user().id),
        ..open_pr_action(task.id)
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("the open-PR action");
    tracked_override(task.id, "nixpkgs", None)
        .into_active_model()
        .insert(&conn)
        .await
        .expect("the tracked input");
    db.execute(&format!(
        "UPDATE project SET enable_nix_channels = {enable_nix_channels} WHERE id = '{}'",
        task.project
    ))
    .await;
    (db, task)
}

fn newest_main_evaluation_with_fetched_flake(
    evaluation: EvaluationId,
    commit_hash: &[u8],
) -> gradient_fixtures::shape::Shape {
    gradient_fixtures::shape::shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Completed)
        .branch(&gradient_types::branch_key::branch("main"))
        .commit_hash(commit_hash)
        .evaluation_option(|e| e.flake_source = Some("/nix/store/source".into()))
}

async fn fire_input_update(
    db: &gradient_fixtures::database::TestDatabase,
    task: &MTask,
    head: &[u8],
) -> InputUpdateOutcome {
    maybe_trigger_input_update(
        &db.connection(),
        task,
        &gradient_types::branch_key::branch("main"),
        head.to_vec(),
        None,
        None,
    )
    .await
    .expect("the input-update check runs")
}

#[tokio::test]
async fn input_update_waits_for_a_branch_evaluation_in_a_nix_channel_project() {
    let failed_input_update = EvaluationId::now_v7();
    let shape = gradient_fixtures::shape::shape()
        .evaluation(failed_input_update)
        .evaluation_status(EvaluationStatus::Failed)
        .evaluation_kind(evaluation::EvaluationKind::InputUpdate)
        .branch(gradient_types::branch_key::NO_BRANCH);
    let (db, task) =
        task_with_open_pr_action_and_tracked_input(shape, failed_input_update, true).await;

    assert_eq!(
        fire_input_update(&db, &task, &[1; 20]).await,
        InputUpdateOutcome::NotConfigured
    );
    db.finish().await;
}

#[tokio::test]
async fn input_update_waits_when_the_newest_branch_evaluation_is_of_an_older_commit() {
    let newest = EvaluationId::now_v7();
    let (db, task) = task_with_open_pr_action_and_tracked_input(
        newest_main_evaluation_with_fetched_flake(newest, &[1; 20]),
        newest,
        true,
    )
    .await;

    assert_eq!(
        fire_input_update(&db, &task, &[2; 20]).await,
        InputUpdateOutcome::NotConfigured
    );
    assert!(matches!(
        fire_input_update(&db, &task, &[1; 20]).await,
        InputUpdateOutcome::Started(_)
    ));
    db.finish().await;
}

#[tokio::test]
async fn input_update_ignores_older_branch_evaluations_without_nix_channels() {
    let newest = EvaluationId::now_v7();
    let (db, task) = task_with_open_pr_action_and_tracked_input(
        newest_main_evaluation_with_fetched_flake(newest, &[1; 20]),
        newest,
        false,
    )
    .await;

    assert!(matches!(
        fire_input_update(&db, &task, &[2; 20]).await,
        InputUpdateOutcome::Started(_)
    ));
    db.finish().await;
}

#[tokio::test]
async fn a_retry_whose_channel_pin_copy_fails_leaves_no_retry_behind() {
    use gradient_fixtures::shape::shape;
    use sea_orm::{ActiveModelTrait, IntoActiveModel};

    let previous = EvaluationId::now_v7();
    let db = shape()
        .evaluation(previous)
        .evaluation_status(EvaluationStatus::Failed)
        .evaluation_option(|e| e.flake_generated = true)
        .into_database()
        .await;
    let conn = db.connection();
    MEvaluationChannelPin {
        evaluation: previous,
        name: "nixpkgs".into(),
        url: "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz".into(),
        locked_url: "https://releases.nixos.org/nixos/unstable/nixexprs.tar.xz".into(),
        nar_hash: "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
        last_modified: 1_700_000_000,
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("the pin of the previous evaluation");
    db.execute(
        "CREATE FUNCTION refuse_channel_pin() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'channel pin refused'; END $$; \
         CREATE TRIGGER refuse_channel_pin BEFORE INSERT ON evaluation_channel_pin \
         FOR EACH ROW EXECUTE FUNCTION refuse_channel_pin();",
    )
    .await;
    let task = db
        .find::<gradient_entity::task::Entity>(db.task_of(previous).await)
        .await
        .expect("the task");
    let previous_evaluation = db
        .find::<evaluation::Entity>(previous)
        .await
        .expect("the previous evaluation");

    let retry = trigger_evaluation_retry(
        &conn,
        &task,
        &previous_evaluation,
        gradient_fixtures::rows::user().id,
        EvaluationId::now_v7(),
        &EXEC_LIMITS,
    )
    .await;

    assert!(retry.is_err(), "{retry:?}");
    let evaluations: Vec<EvaluationId> = db
        .rows::<evaluation::Entity>()
        .await
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(evaluations, [previous]);
    db.finish().await;
}

#[test]
fn fork_clone_url_with_backslash_and_host_before_at_sign_is_not_on_task_host() {
    let mut task = make_task();
    task.repository = "https://gitea.example.com/o/r".into();
    for fork in [
        "https://evil.example#@gitea.example.com/o/r",
        "https://evil.example\\@gitea.example.com/o/r",
    ] {
        assert_eq!(
            new_evaluation::fork_repository_url_if_same_host_and_port(&task, fork.parse().ok()),
            None,
            "{fork}"
        );
    }
}

#[test]
fn fork_repository_url_kept_only_if_host_and_port_match() {
    let mut task = make_task();
    task.repository = "https://gitea.example.com/o/r".into();
    let fork = |url: &str| {
        new_evaluation::fork_repository_url_if_same_host_and_port(&task, url.parse().ok())
    };
    assert_eq!(fork("https://gitea.example.com:8443/f/r"), None);
    assert_eq!(
        fork("https://GITEA.example.com/f/r"),
        Some("https://GITEA.example.com/f/r".to_owned())
    );
}

#[test]
fn a_fork_is_evaluated_with_the_directory_and_submodules_of_the_task() {
    let mut task = make_task();
    task.repository = "https://gitea.example.com/o/r?dir=nix&submodules=1".into();
    let fork = "https://gitea.example.com/f/r?dir=other".parse().ok();

    assert_eq!(
        new_evaluation::fork_repository_url_if_same_host_and_port(&task, fork).as_deref(),
        Some("https://gitea.example.com/f/r?dir=nix&submodules=1")
    );
}

#[test]
fn unapproved_fork_code_never_gets_the_login_of_the_task_url() {
    let mut task = make_task();
    task.repository = "https://ci:s3cret@git.example.com/o/r?dir=nix&submodules=1".into();
    let url = |fork: Option<&str>, code_trust| {
        new_evaluation::evaluation_repository_url(
            &task,
            fork.map(|url| url.parse().unwrap()),
            &code_trust,
        )
    };
    let unapproved = EvaluationCodeTrust::UntrustedForkPullRequestCodeWithoutApproval;
    assert_eq!(
        url(None, unapproved.clone()),
        "https://git.example.com/o/r?dir=nix&submodules=1"
    );
    assert_eq!(
        url(Some("https://other.example.com/f/r"), unapproved.clone()),
        "https://git.example.com/o/r?dir=nix&submodules=1"
    );
    assert_eq!(
        url(Some("https://x:y@git.example.com/f/r"), unapproved),
        "https://git.example.com/f/r?dir=nix&submodules=1"
    );
    assert_eq!(
        url(None, EvaluationCodeTrust::CodeWithProjectCredentials),
        task.repository
    );
}

#[tokio::test]
async fn retry_evaluation_after_walk_completed_takes_over_only_previous_evaluation_build_jobs() {
    use gradient_fixtures::shape::shape;

    let drv = |letter: &str| format!("/nix/store/{}-{letter}.drv", letter.repeat(32));
    let (previous, unrelated) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let db = shape()
        .evaluation(previous)
        .evaluation_status(EvaluationStatus::Failed)
        .derivation(&drv("a"))
        .job()
        .entry_point("packages.x86_64-linux.a")
        .derivation(&drv("b"))
        .job()
        .evaluation(unrelated)
        .derivation(&drv("c"))
        .job()
        .into_database()
        .await;
    let conn = db.connection();
    let task = db
        .find::<gradient_entity::task::Entity>(db.task_of(previous).await)
        .await
        .expect("the task");
    let previous_evaluation = db
        .find::<evaluation::Entity>(previous)
        .await
        .expect("the previous evaluation");

    let retry = trigger_evaluation_retry(
        &conn,
        &task,
        &previous_evaluation,
        gradient_fixtures::rows::user().id,
        EvaluationId::now_v7(),
        &EXEC_LIMITS,
    )
    .await
    .expect("the retry is created");

    assert_eq!(retry.status, EvaluationStatus::Building);
    let mut inherited: Vec<DerivationId> = db
        .jobs(retry.id)
        .await
        .into_iter()
        .map(|job| job.derivation)
        .collect();
    inherited.sort();
    let mut expected = vec![db.id_of(&drv("a")).await, db.id_of(&drv("b")).await];
    expected.sort();
    assert_eq!(inherited, expected);
    assert_eq!(db.entry_points(retry.id).await.len(), 1);
    db.finish().await;
}

#[tokio::test]
async fn a_retry_after_evaluation_errors_evaluates_again_and_keeps_the_input_update() {
    use gradient_entity::evaluation::EvaluationKind;
    use gradient_entity::evaluation_message::{self, MessageLevel};
    use gradient_fixtures::shape::shape;
    use sea_orm::{ActiveModelTrait, IntoActiveModel};

    for previous_kind in [EvaluationKind::Normal, EvaluationKind::InputUpdate] {
        let previous = EvaluationId::now_v7();
        let db = shape()
            .evaluation(previous)
            .evaluation_status(EvaluationStatus::Failed)
            .evaluation_kind(previous_kind)
            .input_update("c0", "flake_lock", &["nixpkgs"], false)
            .derivation("/nix/store/ha0saq7jii2jnvfl38w79v0qy21chwgh-a.drv")
            .job()
            .entry_point("packages.x86_64-linux.a")
            .into_database()
            .await;
        let conn = db.connection();
        evaluation_message::Model {
            id: EvaluationMessageId::now_v7(),
            evaluation: previous,
            level: MessageLevel::Error,
            message: "attribute 'b' missing".into(),
            ..Default::default()
        }
        .into_active_model()
        .insert(&conn)
        .await
        .expect("an error message of the previous evaluation");
        let task = db
            .find::<gradient_entity::task::Entity>(db.task_of(previous).await)
            .await
            .expect("the task");
        let previous_evaluation = db
            .find::<evaluation::Entity>(previous)
            .await
            .expect("the previous evaluation");

        let retry = trigger_evaluation_retry(
            &conn,
            &task,
            &previous_evaluation,
            gradient_fixtures::rows::user().id,
            EvaluationId::now_v7(),
            &EXEC_LIMITS,
        )
        .await
        .expect("the retry is created");

        assert_eq!(retry.status, EvaluationStatus::Queued, "{previous_kind:?}");
        assert!(db.entry_points(retry.id).await.is_empty());
        let updated_inputs: Vec<_> = db
            .rows::<gradient_entity::evaluation_input_update::Entity>()
            .await
            .into_iter()
            .filter(|update| update.evaluation == retry.id)
            .map(|update| (update.base_commit, update.target_inputs))
            .collect();
        match previous_kind {
            EvaluationKind::InputUpdate => {
                assert_eq!(retry.kind, EvaluationKind::InputUpdate);
                assert_eq!(
                    updated_inputs,
                    [("c0".to_owned(), serde_json::json!(["nixpkgs"]))]
                );
            }
            _ => {
                assert_eq!(retry.kind, EvaluationKind::Retry);
                assert!(updated_inputs.is_empty(), "{updated_inputs:?}");
            }
        }
        db.finish().await;
    }
}

#[tokio::test]
async fn retry_and_drv_recovery_keep_the_generated_flake_and_its_channel_pins() {
    use gradient_fixtures::shape::shape;
    use sea_orm::{ActiveModelTrait, IntoActiveModel};

    let previous = EvaluationId::now_v7();
    let db = shape()
        .evaluation(previous)
        .evaluation_status(EvaluationStatus::Failed)
        .evaluation_option(|e| {
            e.flake_generated = true;
            e.commit_was_branch_head = true;
            e.is_from_fork_pull_request = true;
            e.run_options = Some(RunOptions {
                interactive: true,
                cpus: Some(4),
                ..Default::default()
            });
        })
        .into_database()
        .await;
    let conn = db.connection();
    let input_override = MEvaluationFlakeInputOverride {
        id: EvaluationFlakeInputOverrideId::now_v7(),
        evaluation: previous,
        input_name: "nixpkgs".into(),
        url: Some("github:NixOS/nixpkgs/nixos-unstable".into()),
    };
    input_override
        .clone()
        .into_active_model()
        .insert(&conn)
        .await
        .expect("the input override of the previous evaluation");
    let pin = MEvaluationChannelPin {
        evaluation: previous,
        name: "nixpkgs".into(),
        url: "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz".into(),
        locked_url: "https://releases.nixos.org/nixos/unstable/nixexprs.tar.xz".into(),
        nar_hash: "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
        last_modified: 1_700_000_000,
    };
    pin.clone()
        .into_active_model()
        .insert(&conn)
        .await
        .expect("the pin of the previous evaluation");
    let task = db
        .find::<gradient_entity::task::Entity>(db.task_of(previous).await)
        .await
        .expect("the task");
    let previous_evaluation = db
        .find::<evaluation::Entity>(previous)
        .await
        .expect("the previous evaluation");

    let retry = trigger_evaluation_retry(
        &conn,
        &task,
        &previous_evaluation,
        gradient_fixtures::rows::user().id,
        EvaluationId::now_v7(),
        &EXEC_LIMITS,
    )
    .await
    .expect("the retry is created");
    let recovery = trigger_drv_recovery(&conn, &task, &previous_evaluation)
        .await
        .expect("the recovery is created");

    let pins = db.rows::<EEvaluationChannelPin>().await;
    let overrides = db.rows::<EEvaluationFlakeInputOverride>().await;
    for copy in [&retry, &recovery] {
        assert!(copy.is_from_fork_pull_request);
        let copied: Vec<_> = overrides
            .iter()
            .filter(|o| o.evaluation == copy.id)
            .map(|o| (&o.input_name, &o.url))
            .collect();
        assert_eq!(
            copied,
            [(&input_override.input_name, &input_override.url)],
            "{:?}",
            copy.kind
        );
        let options = copy.run_options.as_ref().expect("the run options");
        assert_eq!((options.interactive, options.cpus), (false, Some(4)));
        assert!(copy.flake_generated, "{:?}", copy.kind);
        assert!(copy.commit_was_branch_head, "{:?}", copy.kind);
        let copied: Vec<&MEvaluationChannelPin> =
            pins.iter().filter(|p| p.evaluation == copy.id).collect();
        assert_eq!(
            copied,
            [&MEvaluationChannelPin {
                evaluation: copy.id,
                ..pin.clone()
            }],
            "{:?}",
            copy.kind
        );
    }
    db.finish().await;
}

#[tokio::test]
async fn two_build_requests_of_one_task_can_be_retried_at_the_same_time() {
    use gradient_fixtures::shape::shape;

    let first = EvaluationId::now_v7();
    let second = EvaluationId::now_v7();
    let db = shape()
        .evaluation(first)
        .evaluation_status(EvaluationStatus::Failed)
        .evaluation_option(|e| (e.concurrent, e.building_started_at) = (true, None))
        .evaluation(second)
        .same_task_as(first)
        .evaluation_status(EvaluationStatus::Failed)
        .evaluation_option(|e| (e.concurrent, e.building_started_at) = (true, None))
        .into_database()
        .await;
    let conn = db.connection();
    let task = db
        .find::<gradient_entity::task::Entity>(db.task_of(first).await)
        .await
        .expect("the task");

    for previous in [first, second] {
        let previous = db
            .find::<evaluation::Entity>(previous)
            .await
            .expect("the previous evaluation");
        let retry = trigger_evaluation_retry(
            &conn,
            &task,
            &previous,
            gradient_fixtures::rows::user().id,
            EvaluationId::now_v7(),
            &Default::default(),
        )
        .await
        .expect("the retry is created");
        assert!(retry.concurrent);
        assert_eq!(retry.status, EvaluationStatus::Queued);
    }
    db.finish().await;
}

#[tokio::test]
async fn drv_recovery_skips_aborted_report() {
    use gradient_fixtures::shape::shape;

    let stuck = EvaluationId::now_v7();
    let db = shape()
        .evaluation(stuck)
        .evaluation_status(EvaluationStatus::Building)
        .into_database()
        .await;
    let task = db
        .find::<gradient_entity::task::Entity>(db.task_of(stuck).await)
        .await
        .expect("the task");
    let stuck_evaluation = db
        .find::<evaluation::Entity>(stuck)
        .await
        .expect("the stuck evaluation");

    let recovery = trigger_drv_recovery(&db.connection(), &task, &stuck_evaluation)
        .await
        .expect("the recovery is created");

    let aborted = db
        .find::<evaluation::Entity>(stuck)
        .await
        .expect("the stuck evaluation");
    let deliveries = db.rows::<gradient_entity::pending_delivery::Entity>().await;
    let aborted_phase_events = db
        .rows::<gradient_entity::phase_event::Entity>()
        .await
        .into_iter()
        .filter(|row| row.phase == i16::from(EvaluationStatus::Aborted))
        .count();
    db.finish().await;

    assert_eq!(
        (aborted.status, aborted.superseded_by),
        (EvaluationStatus::Aborted, Some(recovery.id))
    );
    assert!(deliveries.is_empty(), "{deliveries:?}");
    assert_eq!(aborted_phase_events, 0);
}

#[tokio::test]
async fn retries_and_recoveries_keep_the_creation_time_of_the_original_evaluation() {
    let seed = EvaluationId::now_v7();
    let db = gradient_fixtures::shape::shape()
        .evaluation(seed)
        .evaluation_status(EvaluationStatus::Completed)
        .into_database()
        .await;
    let conn = db.connection();
    let task = db
        .find::<gradient_entity::task::Entity>(db.task_of(seed).await)
        .await
        .expect("the task");
    let first = trigger_evaluation(
        &conn,
        &task,
        vec![1; 20],
        None,
        None,
        None,
        false,
        branch_key::branch("main"),
        None,
        None,
        None,
        None,
        WalkMode::Pruned,
        true,
        &EvaluationCodeTrust::CodeWithProjectCredentials,
        PullRequestContext::default(),
    )
    .await
    .expect("the evaluation is created");
    let first_time = Some(first.created_at);
    assert_eq!(first.original_created_at, first_time);

    db.execute("UPDATE evaluation SET status = 6").await;
    let recovery = trigger_drv_recovery(&conn, &task, &first)
        .await
        .expect("the recovery is created");
    assert_eq!(recovery.original_created_at, first_time);

    db.execute("UPDATE evaluation SET status = 6").await;
    let retry = trigger_evaluation_retry(
        &conn,
        &task,
        &recovery,
        gradient_fixtures::rows::user().id,
        EvaluationId::now_v7(),
        &EXEC_LIMITS,
    )
    .await
    .expect("the retry is created");
    assert_eq!(retry.original_created_at, first_time);

    db.execute("UPDATE evaluation SET status = 6").await;
    let evaluation_before_the_migration = MEvaluation {
        original_created_at: None,
        ..retry
    };
    let later_retry = trigger_evaluation_retry(
        &conn,
        &task,
        &evaluation_before_the_migration,
        gradient_fixtures::rows::user().id,
        EvaluationId::now_v7(),
        &EXEC_LIMITS,
    )
    .await
    .expect("the later retry is created");
    assert_eq!(
        later_retry.original_created_at,
        Some(evaluation_before_the_migration.created_at)
    );
    db.finish().await;
}

#[tokio::test]
async fn recovery_evaluation_keeps_the_fields_of_its_original() {
    use gradient_fixtures::shape::shape;

    let stuck = EvaluationId::now_v7();
    let db = shape()
        .evaluation(stuck)
        .evaluation_status(EvaluationStatus::Building)
        .into_database()
        .await;
    let task = db
        .find::<gradient_entity::task::Entity>(db.task_of(stuck).await)
        .await
        .expect("the task");
    let stuck_evaluation = MEvaluation {
        gitlab_pipeline_id: Some(42),
        check_run_ids: Some(serde_json::json!({ "gradient/hosts: Build a010": 7 })),
        source_comment: Some(serde_json::json!({ "id": 9 })),
        walk_mode: WalkMode::Full,
        prioritized: true,
        waiting_reason: Some(serde_json::json!({ "kind": "eval_workers" })),
        ..db.find::<evaluation::Entity>(stuck)
            .await
            .expect("the stuck evaluation")
    };

    let recovery = trigger_drv_recovery(&db.connection(), &task, &stuck_evaluation)
        .await
        .expect("the recovery is created");
    db.finish().await;

    assert_eq!(recovery.gitlab_pipeline_id, Some(42));
    assert_eq!(recovery.check_run_ids, stuck_evaluation.check_run_ids);
    assert_eq!(recovery.source_comment, stuck_evaluation.source_comment);
    assert_eq!(recovery.walk_mode, WalkMode::Full);
    assert!(recovery.prioritized);
    assert_eq!(recovery.waiting_reason, None);
    assert_eq!(recovery.building_started_at, None);
}

#[tokio::test]
async fn an_older_evaluation_of_a_commit_only_finishes_its_own_check_runs() {
    use crate::actions::report::build_ci_reports_from_commit_status_check_rows;
    use crate::reporting::CommitStatusCheckWithIds;
    use gradient_entity::evaluation::EvaluationStatus;

    let first = EvaluationId::now_v7();
    let db = gradient_fixtures::shape::shape()
        .evaluation(first)
        .evaluation_status(EvaluationStatus::Aborted)
        .branch(&gradient_types::branch_key::branch("main"))
        .commit_hash(&[7; 20])
        .into_database()
        .await;
    let conn = db.connection();
    let task = db
        .find::<gradient_entity::task::Entity>(db.task_of(first).await)
        .await
        .expect("the task");
    let older = db
        .find::<evaluation::Entity>(first)
        .await
        .expect("the oldest evaluation");
    let check_run = serde_json::json!({ format!("gradient/{}: Evaluation", task.name): 7 });
    let evaluation = |status, wildcard: &str, check_run_ids| MEvaluation {
        id: EvaluationId::now_v7(),
        status,
        wildcard: wildcard.into(),
        check_run_ids,
        ..older.clone()
    };
    let older_with_check_run =
        evaluation(EvaluationStatus::Aborted, &older.wildcard, Some(check_run));
    let other_wildcard = evaluation(EvaluationStatus::Completed, "packages.*.other", None);
    let newest = evaluation(EvaluationStatus::Completed, &older.wildcard, None);
    let aborted = evaluation(EvaluationStatus::Aborted, &older.wildcard, None);
    for row in [&older_with_check_run, &other_wildcard, &newest, &aborted] {
        gradient_db::rows::insert::<evaluation::Entity, _>(&conn, row.clone())
            .await
            .expect("evaluation");
    }
    let ctx = crate::actions::tests::fixtures::make_ci_context_from_worker_and_web_databases(
        conn.clone(),
        conn.clone(),
    );

    for (row, reported) in [
        (older, false),
        (older_with_check_run, true),
        (other_wildcard, true),
        (newest, true),
        (aborted, true),
    ] {
        let reports = build_ci_reports_from_commit_status_check_rows(
            &ctx,
            &CommitStatusCheckWithIds::Evaluation { evaluation: row.id },
        )
        .await
        .expect("reports");
        assert_eq!(!reports.is_empty(), reported, "{row:?}");
    }
    db.finish().await;
}

#[tokio::test]
async fn a_retried_sbom_evaluation_reads_the_same_packages_again() {
    use gradient_db::evaluations::sbom::{read_evaluation_entry_point_ids, start_sbom_evaluation};
    use gradient_fixtures::shape::shape;

    let source = EvaluationId::now_v7();
    let db = shape()
        .evaluation(source)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv")
        .entry_point("a")
        .into_database()
        .await;
    let conn = db.connection();
    let entry_points = db.entry_point_ids_of(source).await;
    let failed = start_sbom_evaluation(&conn, source, &entry_points)
        .await
        .expect("the sbom evaluation");
    db.execute(&format!(
        "UPDATE evaluation SET status = {} WHERE id = '{failed}'",
        i32::from(EvaluationStatus::Failed)
    ))
    .await;
    let failed = db
        .find::<evaluation::Entity>(failed)
        .await
        .expect("the failed sbom evaluation");
    let task = db
        .find::<gradient_entity::task::Entity>(db.task_of(source).await)
        .await
        .expect("the task");

    let started_by = gradient_fixtures::rows::user().id;
    let retry = trigger_evaluation_retry(
        &conn,
        &task,
        &failed,
        started_by,
        EvaluationId::now_v7(),
        &Default::default(),
    )
    .await
    .expect("the retry is created");

    assert_ne!(retry.id, failed.id);
    assert_eq!(
        (retry.kind, retry.status, retry.previous),
        (EvaluationKind::Sbom, EvaluationStatus::Queued, Some(source))
    );
    assert_eq!(retry.started_by, Some(started_by));
    let covered = read_evaluation_entry_point_ids(&conn, retry.id)
        .await
        .expect("the entry points of the retry");
    assert_eq!(covered.into_iter().collect::<Vec<_>>(), entry_points);
    let unchanged = db
        .find::<gradient_entity::task::Entity>(task.id)
        .await
        .expect("the task");
    assert_eq!(unchanged.last_evaluation, task.last_evaluation);

    let without_source = MEvaluation {
        previous: None,
        ..failed
    };
    let refused = trigger_evaluation_retry(
        &conn,
        &task,
        &without_source,
        started_by,
        EvaluationId::now_v7(),
        &Default::default(),
    )
    .await
    .expect_err("the source is deleted");
    assert!(
        matches!(refused, TriggerError::BuildEvaluationMissing),
        "{refused:?}"
    );
    db.finish().await;
}
