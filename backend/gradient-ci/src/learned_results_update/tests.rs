/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;
use crate::actions::tests::fixtures::{make_ctx_with_database_connection, run};
use gradient_entity::build_attempt::AttemptFailureReason;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_fixtures::shape::{Shape, shape};
use gradient_fixtures::test_date;
use gradient_types::path_tracking::AttributePathResults;

const COMMIT: [u8; 20] = [7; 20];
const UNREACHABLE_REPOSITORY: &str = "http://127.0.0.1:1/org/repo";
const VM_TEST: &str = "checks.x86_64-linux.vm";
const PASSING_DRV: &str = "/nix/store/h3gw4zy8gryn820kjys1na70a9d6gy6r-vm.drv";
const FAILING_DRV: &str = "/nix/store/glvcf84qza4ivjdbykmrsqq5vrbrxrwi-vm.drv";

struct PushedEvaluation {
    commit: [u8; 20],
    original_creation_delay_seconds: u64,
    passes: bool,
}

impl PushedEvaluation {
    fn add_to(self, shape: Shape, id: EvaluationId) -> Shape {
        let (drv, status) = if self.passes {
            (PASSING_DRV, BuildStatus::Completed)
        } else {
            (FAILING_DRV, BuildStatus::DependencyFailed)
        };
        shape
            .evaluation(id)
            .evaluation_status(EvaluationStatus::Completed)
            .repository(UNREACHABLE_REPOSITORY)
            .branch(&branch_key::branch("main"))
            .commit_hash(&self.commit)
            .task_option(|task| task.auto_learn_wildcards = vec!["checks.*.*".into()])
            .evaluation_option(|e| {
                let delay = std::time::Duration::from_secs(self.original_creation_delay_seconds);
                e.original_created_at = Some(e.created_at + delay);
            })
            .derivation(drv)
            .job()
            .entry_point(VM_TEST)
            .build_status(status)
    }
}

fn attempt(outcome: AttemptOutcome, reason: Option<AttemptFailureReason>) -> MBuildAttempt {
    MBuildAttempt {
        outcome,
        reason,
        build_finished_at: Some(test_date()),
        ..Default::default()
    }
}

fn failed(reason: AttemptFailureReason) -> MBuildAttempt {
    attempt(AttemptOutcome::Failed, Some(reason))
}

fn learned(
    learning: MAttributeBuildLearning,
    rows: &[(&str, i32, i32)],
) -> AttributeLearningWithPaths {
    AttributeLearningWithPaths {
        paths: AttributePathResults::new(
            learning.id,
            rows.iter()
                .map(|(path, successes, failures)| MAttributePathResult {
                    attribute_build_learning: learning.id,
                    path: (*path).to_owned(),
                    successful_changes_since_failure: *successes,
                    path_build_break_count: *failures,
                    ..Default::default()
                }),
        ),
        learning,
    }
}

fn task_with_skip_rules(rules: &[ConfiguredPathRule]) -> MTask {
    MTask {
        id: TaskId::now_v7(),
        skip_path_rules: SkipPathRules(rules.to_vec()),
        ..gradient_fixtures::rows::task()
    }
}

fn apply(
    before: &AttributeLearningWithPaths,
    outcome: AttributeBuildOutcome,
    kind: EvaluationUpdateKind,
    changed_files: &[&str],
) -> Option<(MAttributeBuildLearning, Vec<String>, Vec<TaskId>)> {
    let changed_files: Vec<String> = changed_files.iter().map(|f| (*f).to_owned()).collect();
    let task = task_with_skip_rules(&[]);
    apply_with_optional_files(before, outcome, kind, Some(&changed_files), &[&task])
}

fn apply_with_optional_files(
    before: &AttributeLearningWithPaths,
    outcome: AttributeBuildOutcome,
    kind: EvaluationUpdateKind,
    changed_files: Option<&[String]>,
    tasks: &[&MTask],
) -> Option<(MAttributeBuildLearning, Vec<String>, Vec<TaskId>)> {
    let change = apply_attribute_outcome(
        before,
        outcome,
        FinishedEvaluation {
            kind,
            original_created_at: Some(test_date()),
            commit: &COMMIT,
        },
        changed_files,
        tasks,
        test_date(),
    )?;
    let rows = change
        .changed_paths
        .into_iter()
        .map(|row| {
            format!(
                "{} +{} -{}",
                row.path, row.successful_changes_since_failure, row.path_build_break_count
            )
        })
        .collect();
    Some((change.learning, rows, change.tasks_missed_by_skip_rules))
}

#[test]
fn only_test_failures_and_successes_are_build_outcomes() {
    let outcome = AttributeBuildOutcome::from_status_and_attempts;
    let built = attempt(AttemptOutcome::Built, None);
    let test_failure = failed(AttemptFailureReason::BuilderNonzero);
    let crash = failed(AttemptFailureReason::BuilderCrash);

    for status in [BuildStatus::Completed, BuildStatus::Substituted] {
        assert_eq!(outcome(status, &[]), Some(AttributeBuildOutcome::Built));
    }
    assert_eq!(
        outcome(BuildStatus::Completed, &[crash.clone(), built.clone()]),
        Some(AttributeBuildOutcome::Built)
    );
    assert_eq!(
        outcome(BuildStatus::Completed, &[test_failure.clone(), built]),
        Some(AttributeBuildOutcome::Built)
    );
    assert_eq!(
        outcome(
            BuildStatus::FailedPermanent,
            &[crash.clone(), test_failure.clone()]
        ),
        Some(AttributeBuildOutcome::Failed)
    );
    assert_eq!(
        outcome(BuildStatus::FailedPermanent, &[test_failure, crash]),
        None
    );
    assert_eq!(
        outcome(BuildStatus::DependencyFailed, &[]),
        Some(AttributeBuildOutcome::Failed)
    );
    for status in [BuildStatus::Queued, BuildStatus::Building] {
        assert_eq!(outcome(status, &[]), None);
    }
}

#[test]
fn a_target_branch_build_counts_the_changed_paths_and_stores_the_commit() {
    let before = learned(MAttributeBuildLearning::default(), &[("docs", 4, 1)]);

    let (after, rows, _) = apply(
        &before,
        AttributeBuildOutcome::Built,
        EvaluationUpdateKind::Branch,
        &["docs/a.md", "web/a.ts"],
    )
    .unwrap();

    assert_eq!(rows, ["docs +5 -1", "web +1 -0"]);
    assert_eq!(after.latest_build_commit_hash, Some(COMMIT.to_vec()));
    assert_eq!(after.gradient_last_counted_at, Some(test_date()));
    assert!(!after.latest_is_failure);
}

#[test]
fn a_failure_of_a_skippable_change_is_counted_once_until_the_next_successful_build() {
    let before = learned(MAttributeBuildLearning::default(), &[("docs", 30, 0)]);

    let (after, rows, missed) = apply(
        &before,
        AttributeBuildOutcome::Failed,
        EvaluationUpdateKind::Branch,
        &["docs/a.md"],
    )
    .unwrap();
    assert_eq!(missed.len(), 1);
    assert!(after.latest_is_failure);
    assert_eq!(after.latest_build_commit_hash, None);
    assert_eq!(rows, ["docs/a.md +0 -1", "docs +0 -1"]);

    let still_failing = learned(after, &[("docs", 30, 0)]);
    let (_, rows, missed) = apply(
        &still_failing,
        AttributeBuildOutcome::Failed,
        EvaluationUpdateKind::Branch,
        &["docs/a.md"],
    )
    .unwrap();
    assert!(missed.is_empty());
    assert!(rows.is_empty());
}

#[test]
fn a_target_branch_failure_with_unknown_changed_files_stops_skips() {
    let before = learned(
        MAttributeBuildLearning::default(),
        &[("docs", 30, 0), ("web", 0, 1)],
    );

    let (after, rows, missed) = apply_with_optional_files(
        &before,
        AttributeBuildOutcome::Failed,
        EvaluationUpdateKind::Branch,
        None,
        &[&task_with_skip_rules(&[])],
    )
    .unwrap();

    assert!(after.latest_is_failure);
    assert!(missed.is_empty());
    assert_eq!(rows, ["docs +0 -0"]);
}

#[test]
fn a_failure_is_missed_only_by_tasks_whose_rules_skip_it() {
    let before = learned(
        MAttributeBuildLearning {
            attribute: "checks.vm".into(),
            ..Default::default()
        },
        &[("docs", 3, 0)],
    );
    let ignored = |path: &str| ConfiguredPathRule {
        attributes: vec!["**".to_owned()],
        path: path.to_owned(),
        rule: PathChangeRule::IgnorePathChanges,
    };
    let without_rules = task_with_skip_rules(&[]);
    let ignores_docs = task_with_skip_rules(&[ignored("docs")]);
    let ignores_web = task_with_skip_rules(&[ignored("web")]);

    let (_, rows, missed) = apply_with_optional_files(
        &before,
        AttributeBuildOutcome::Failed,
        EvaluationUpdateKind::Branch,
        Some(&["docs/a.md".to_owned()]),
        &[&without_rules, &ignores_docs, &ignores_web],
    )
    .unwrap();

    assert_eq!(missed, [ignores_docs.id]);
    assert_eq!(rows, ["docs/a.md +0 -1", "docs +0 -1"]);
}

#[test]
fn only_branches_with_pull_requests_store_results() {
    run(async {
        let (pushed, pull_request) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let main = PushedEvaluation {
            commit: COMMIT,
            original_creation_delay_seconds: 0,
            passes: true,
        };
        let db = main
            .add_to(shape(), pushed)
            .evaluation(pull_request)
            .same_task_as(pushed)
            .branch(&branch_key::pull_request(7))
            .evaluation_option(|e| e.pr_base_branch_name = Some("release".into()))
            .into_database()
            .await;
        let ci = make_ctx_with_database_connection(db.connection());
        let task = db.task_of(pushed).await;

        apply_build_results(&ci, task, pushed).await.unwrap();
        assert!(db.rows::<EAttributeBuildLearning>().await.is_empty());

        db.execute("UPDATE evaluation SET pr_base_branch_name = 'main' WHERE branch = 'pull/7'")
            .await;
        apply_build_results(&ci, task, pushed).await.unwrap();
        let learned = db.rows::<EAttributeBuildLearning>().await;
        assert_eq!(learned.len(), 1);
        assert_eq!(learned[0].attribute, VM_TEST);
        assert!(!learned[0].latest_is_failure);
        db.finish().await;
    });
}

#[test]
fn a_failure_is_stored_when_the_repository_does_not_answer() {
    run(async {
        let pushed = EvaluationId::now_v7();
        let main = PushedEvaluation {
            commit: COMMIT,
            original_creation_delay_seconds: 0,
            passes: false,
        };
        let db = main.add_to(shape(), pushed).into_database().await;
        let conn = db.connection();
        let learning = MAttributeBuildLearning {
            id: AttributeBuildLearningId::now_v7(),
            project: db.project_of(pushed).await,
            repository: repository_key_with_flake_dir(UNREACHABLE_REPOSITORY).unwrap(),
            branch: branch_key::branch("main"),
            attribute: VM_TEST.into(),
            latest_build_commit_hash: Some(vec![1; 20]),
            created_at: test_date(),
            ..Default::default()
        };
        let docs = MAttributePathResult {
            attribute_build_learning: learning.id,
            path: "docs".into(),
            successful_changes_since_failure: 30,
            ..Default::default()
        };
        save_target_learning(&conn, &learning, false, |_| {
            Some(AttributeLearningChange {
                learning: learning.clone(),
                changed_paths: vec![docs],
                ..Default::default()
            })
        })
        .await
        .unwrap();
        let ci = make_ctx_with_database_connection(db.connection());

        apply_build_results(&ci, db.task_of(pushed).await, pushed)
            .await
            .unwrap();

        assert!(db.rows::<EAttributeBuildLearning>().await[0].latest_is_failure);
        let paths = db.rows::<EAttributePathResult>().await;
        assert_eq!(paths[0].successful_changes_since_failure, 0);
        db.finish().await;
    });
}

#[test]
fn retries_and_recoveries_count_only_for_the_newest_commit() {
    run(async {
        let ids = [(); 4].map(|()| EvaluationId::now_v7());
        let attempts = [
            ([1; 20], 0, true, EvaluationKind::Normal),
            (COMMIT, 60, false, EvaluationKind::DrvRecovery),
            ([1; 20], 0, true, EvaluationKind::Retry),
            (COMMIT, 60, true, EvaluationKind::Retry),
        ];
        let mut seeded = shape();
        for (id, (commit, original_creation_delay_seconds, passes, kind)) in
            ids.into_iter().zip(attempts)
        {
            let attempt = PushedEvaluation {
                commit,
                original_creation_delay_seconds,
                passes,
            };
            if id != ids[0] {
                seeded = seeded.evaluation(id).same_task_as(ids[0]);
            }
            seeded = attempt
                .add_to(seeded, id)
                .evaluation_option(|e| e.pr_base_branch_name = Some("main".into()))
                .evaluation_kind(kind);
        }
        let db = seeded.into_database().await;
        let ci = make_ctx_with_database_connection(db.connection());

        for (id, latest_is_failure) in ids.into_iter().zip([false, true, true, false]) {
            apply_build_results(&ci, db.task_of(id).await, id)
                .await
                .unwrap();
            let learned = db.rows::<EAttributeBuildLearning>().await;
            assert_eq!(learned[0].latest_is_failure, latest_is_failure);
        }
        db.finish().await;
    });
}

#[test]
fn an_evaluation_with_a_replaced_flake_input_stores_nothing() {
    run(async {
        let pushed = EvaluationId::now_v7();
        let main = PushedEvaluation {
            commit: COMMIT,
            original_creation_delay_seconds: 0,
            passes: true,
        };
        let db = main
            .add_to(shape(), pushed)
            .evaluation_option(|e| e.pr_base_branch_name = Some("main".into()))
            .input_override("nixpkgs", "github:NixOS/nixpkgs/master")
            .into_database()
            .await;
        let ci = make_ctx_with_database_connection(db.connection());

        apply_build_results(&ci, db.task_of(pushed).await, pushed)
            .await
            .unwrap();

        assert!(db.rows::<EAttributeBuildLearning>().await.is_empty());
        db.finish().await;
    });
}

#[test]
fn a_pull_request_changes_path_rows_only_on_failure() {
    let before = learned(MAttributeBuildLearning::default(), &[("web", 12, 0)]);
    let apply =
        |outcome, files: &[&str]| apply(&before, outcome, EvaluationUpdateKind::PullRequest, files);

    assert_eq!(apply(AttributeBuildOutcome::Built, &["web/a.ts"]), None);
    assert_eq!(apply(AttributeBuildOutcome::Failed, &["other/a"]), None);
    let (after, rows, missed) = apply(AttributeBuildOutcome::Failed, &["web/a.ts"]).unwrap();
    assert_eq!(after, before.learning);
    assert!(missed.is_empty());
    assert_eq!(rows, ["web/a.ts +0 -1", "web +0 -1"]);
}

#[test]
fn a_failure_after_a_failure_needs_no_changed_files() {
    let base = |kind, learning: &MAttributeBuildLearning, outcome| {
        comparison_base_commit(kind, "main", learning, outcome, &COMMIT)
    };
    let built = MAttributeBuildLearning {
        latest_build_commit_hash: Some(vec![1; 20]),
        ..Default::default()
    };
    let failing = MAttributeBuildLearning {
        latest_is_failure: true,
        ..built.clone()
    };
    let same_commit = MAttributeBuildLearning {
        latest_build_commit_hash: Some(COMMIT.to_vec()),
        ..Default::default()
    };
    let latest_build = Some(PathFilterBaseCommit::CommitHashBytes(vec![1; 20]));
    let target_branch = Some(PathFilterBaseCommit::TargetBranchTip("main".into()));

    use AttributeBuildOutcome::{Built, Failed};
    use EvaluationUpdateKind::{Branch, PullRequest};
    assert_eq!(base(Branch, &built, Built), latest_build);
    assert_eq!(base(Branch, &failing, Built), latest_build);
    assert_eq!(base(Branch, &built, Failed), latest_build);
    assert_eq!(base(Branch, &same_commit, Built), None);
    assert_eq!(base(PullRequest, &built, Failed), target_branch);
    for kind in [Branch, PullRequest] {
        assert_eq!(base(kind, &failing, Failed), None);
    }
}

#[test]
fn forks_partial_evaluations_flake_updates_and_nix_channels_teach_nothing() {
    let branch = MEvaluation {
        branch: branch_key::branch("main"),
        ..Default::default()
    };
    let pull_request = MEvaluation {
        branch: branch_key::pull_request(7),
        pr_base_branch_name: Some("release".into()),
        excluded_from_task_status: true,
        ..Default::default()
    };
    assert_eq!(
        counted_update_from_evaluation(&branch),
        Some((EvaluationUpdateKind::Branch, "main".into()))
    );
    assert_eq!(
        counted_update_from_evaluation(&pull_request),
        Some((EvaluationUpdateKind::PullRequest, "release".into()))
    );

    for evaluation in [
        MEvaluation {
            kind: EvaluationKind::InputUpdate,
            ..branch.clone()
        },
        MEvaluation {
            only_evaluate: true,
            ..branch.clone()
        },
        MEvaluation {
            flake_generated: true,
            ..branch.clone()
        },
        MEvaluation {
            excluded_from_task_status: true,
            ..branch
        },
        MEvaluation {
            is_from_fork_pull_request: true,
            ..pull_request.clone()
        },
        MEvaluation {
            pr_base_branch_name: None,
            ..pull_request
        },
    ] {
        assert_eq!(counted_update_from_evaluation(&evaluation), None);
    }
}
