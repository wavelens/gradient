/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod fixtures;

use super::*;
use crate::EvaluationCodeTrust;
use crate::apply::tests::fixtures::{with_eval_worker, with_writable_cache};
use fixtures::{make_entry_point, make_eval, make_shared_build, make_task};
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::{self, EvaluationStatus, WalkMode};
use gradient_fixtures::mock::{mock_db, raw_statements};
use gradient_types::*;
use sea_orm::MockExecResult;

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

    let result = trigger_evaluation_retry(&db, &task, &prev_eval, UserId::now_v7()).await;
    assert!(result.is_ok(), "expected Ok, got: {:?}", result.err());
    assert_eq!(
        result.unwrap().status,
        EvaluationStatus::Completed,
        "all-cached restart must start the new eval as Completed, not Building",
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

    let result = trigger_evaluation_retry(&db, &task, &prev_eval, retried_by).await;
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

    let created = maybe_trigger_input_update(&db, &task, "branch:main", vec![0u8; 20], None)
        .await
        .unwrap();
    assert_eq!(created, InputUpdateOutcome::NotConfigured);
}

#[tokio::test]
async fn input_update_noop_without_tracked_inputs() {
    let task = make_task();
    let db = mock_db()
        .append_query_results([vec![open_pr_action(task.id)]])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .into_connection();

    let created = maybe_trigger_input_update(&db, &task, "branch:main", vec![0u8; 20], None)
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

    let created = maybe_trigger_input_update(&db, &task, "branch:main", vec![0u8; 20], None)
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

    let created = maybe_trigger_input_update(&db, &task, "branch:main", vec![0u8; 20], None)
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

    let created = maybe_trigger_input_update(&db, &task, "branch:main", vec![0u8; 20], None)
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
        })
        .into_database()
        .await;
    let conn = db.connection();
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
    )
    .await
    .expect("the retry is created");
    let recovery = trigger_drv_recovery(&conn, &task, &retry)
        .await
        .expect("the recovery is created");

    let pins = db.rows::<EEvaluationChannelPin>().await;
    for copy in [&retry, &recovery] {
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
