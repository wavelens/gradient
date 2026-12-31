/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::rows;
use chrono::{NaiveDateTime, TimeDelta};
use gradient_entity::attribute_path_result::PathChangeRule;
use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::task_attribute_missed_failures;
use gradient_types::path_tracking::{
    AttributePathResults, MAX_PATH_ROWS_PER_ATTRIBUTE, skipped_attribute_wildcards,
};
use gradient_types::wildcard::{OutputPathParts, SplitWildcard};
use gradient_types::*;
use sea_orm::sea_query::{Expr, ExprTrait, LockType, OnConflict, Query};
use sea_orm::{
    ActiveValue::{Set, Unchanged},
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, IntoActiveModel,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use std::collections::{HashMap, HashSet};

const PATH_ROWS_PER_INSERT: usize = 1000;
pub const SKIP_ATTRIBUTE_MAX_AGE: TimeDelta = TimeDelta::days(14);

pub const TEST_FAILURE_REASONS: [AttemptFailureReason; 3] = [
    AttemptFailureReason::BuilderNonzero,
    AttemptFailureReason::WallClockTimeout,
    AttemptFailureReason::SilentTimeout,
];

pub fn repository_key_with_flake_dir(url: &str) -> Option<String> {
    let key = repository_url_key(url)?;
    Some(match RepositoryLocation::of(url).flake_dir {
        Some(dir) => format!("{key}?dir={dir}"),
        None => key,
    })
}

pub async fn pull_requests_may_skip_attributes<C: ConnectionTrait>(
    db: &C,
    task: &MTask,
) -> Result<bool, DbErr> {
    if task.only_evaluate
        || skipped_attribute_wildcards(&task.auto_learn_wildcards, &task.skip_path_rules.0)
            .is_empty()
    {
        return Ok(false);
    }
    let overrides = crate::flake_input_overrides::of_task(db, task.id).await?;
    Ok(overrides.iter().all(|replaced| replaced.url.is_none()))
}

pub fn attribute_matches_auto_learn_wildcards(task: &MTask, attribute: &str) -> bool {
    task.auto_learn_wildcards
        .join(",")
        .parse::<Wildcard>()
        .is_ok_and(|wildcard| wildcard.matches(attribute))
}

pub fn attribute_matches_evaluated_and_auto_learn_wildcards(task: &MTask, attribute: &str) -> bool {
    task.wildcard
        .parse::<Wildcard>()
        .is_ok_and(|evaluated| evaluated.matches(attribute))
        && attribute_matches_auto_learn_wildcards(task, attribute)
}

#[derive(Default)]
pub struct AttributeSkipPatterns {
    tasks: Vec<MTask>,
    patterns: Vec<SplitWildcard>,
}

impl From<Vec<MTask>> for AttributeSkipPatterns {
    fn from(tasks: Vec<MTask>) -> Self {
        let patterns = tasks
            .iter()
            .flat_map(|task| {
                skipped_attribute_wildcards(&task.auto_learn_wildcards, &task.skip_path_rules.0)
            })
            .map(|patterns| patterns.split())
            .collect();
        Self { tasks, patterns }
    }
}

impl AttributeSkipPatterns {
    pub async fn load_for_repository<C: ConnectionTrait>(
        db: &C,
        project: ProjectId,
        repository_key: &str,
    ) -> Result<Self, DbErr> {
        let tasks = ETask::find()
            .filter(CTask::Project.eq(project))
            .filter(Expr::cust(
                "(cardinality(\"task\".\"auto_learn_wildcards\") > 0 OR \"task\".\"skip_path_rules\" <> '[]')",
            ))
            .all(db)
            .await?;
        Ok(tasks
            .into_iter()
            .filter(|task| {
                repository_key_with_flake_dir(&task.repository).as_deref() == Some(repository_key)
            })
            .collect::<Vec<_>>()
            .into())
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    pub fn matches(&self, attribute: &str) -> bool {
        let attribute = OutputPathParts::new(attribute);
        self.patterns
            .iter()
            .any(|patterns| patterns.matches(&attribute))
    }

    pub async fn tasks_that_may_skip_attributes<C: ConnectionTrait>(
        &self,
        db: &C,
    ) -> Result<Vec<&MTask>, DbErr> {
        let mut tasks = Vec::new();
        for task in &self.tasks {
            if pull_requests_may_skip_attributes(db, task).await? {
                tasks.push(task);
            }
        }
        Ok(tasks)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AttributeLearningWithPaths {
    pub learning: MAttributeBuildLearning,
    pub paths: AttributePathResults,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AttributeLearningChange {
    pub learning: MAttributeBuildLearning,
    pub changed_paths: Vec<MAttributePathResult>,
    pub tasks_missed_by_skip_rules: Vec<TaskId>,
}

pub fn last_target_build_passed_recently(
    learning: &MAttributeBuildLearning,
    now: NaiveDateTime,
) -> bool {
    !learning.latest_is_failure
        && learning
            .gradient_last_counted_at
            .is_some_and(|counted_at| now - counted_at < SKIP_ATTRIBUTE_MAX_AGE)
}

pub async fn load_target_learning<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    repository_key: &str,
    branch: Option<&str>,
) -> Result<Vec<MAttributeBuildLearning>, DbErr> {
    let mut query = EAttributeBuildLearning::find()
        .filter(CAttributeBuildLearning::Project.eq(project))
        .filter(CAttributeBuildLearning::Repository.eq(repository_key));
    if let Some(branch) = branch {
        query = query.filter(CAttributeBuildLearning::Branch.eq(branch));
    }
    query
        .order_by_asc(CAttributeBuildLearning::Branch)
        .order_by_asc(CAttributeBuildLearning::Attribute)
        .all(db)
        .await
}

pub async fn load_learning_rows_with_paths<C: ConnectionTrait>(
    db: &C,
    learnings: Vec<MAttributeBuildLearning>,
) -> Result<Vec<AttributeLearningWithPaths>, DbErr> {
    let ids: Vec<AttributeBuildLearningId> = learnings.iter().map(|row| row.id).collect();
    let rows = crate::fetch_in_chunks(&ids, |chunk| {
        EAttributePathResult::find()
            .filter(CAttributePathResult::AttributeBuildLearning.is_in(chunk))
            .all(db)
    })
    .await?;
    let mut rows_by_learning: HashMap<_, Vec<MAttributePathResult>> = HashMap::new();
    for row in rows {
        rows_by_learning
            .entry(row.attribute_build_learning)
            .or_default()
            .push(row);
    }

    Ok(learnings
        .into_iter()
        .map(|learning| AttributeLearningWithPaths {
            paths: AttributePathResults::new(
                learning.id,
                rows_by_learning.remove(&learning.id).unwrap_or_default(),
            ),
            learning,
        })
        .collect())
}

pub async fn load_missed_failure_counts<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<HashMap<AttributeBuildLearningId, i32>, DbErr> {
    Ok(ETaskAttributeMissedFailures::find()
        .filter(CTaskAttributeMissedFailures::Task.eq(task))
        .all(db)
        .await?
        .into_iter()
        .map(|missed| {
            (
                missed.attribute_build_learning,
                missed.skipped_failed_builds,
            )
        })
        .collect())
}

pub async fn save_target_learning<C>(
    db: &C,
    before: &MAttributeBuildLearning,
    is_stored: bool,
    apply_outcome: impl FnOnce(&AttributeLearningWithPaths) -> Option<AttributeLearningChange>,
) -> Result<bool, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    let stored = EAttributeBuildLearning::find_by_id(before.id)
        .lock(LockType::NoKeyUpdate)
        .one(&txn)
        .await?;
    if stored.as_ref() != is_stored.then_some(before) {
        txn.rollback().await?;
        return Ok(false);
    }
    let updated = load_learning_rows_with_paths(&txn, vec![before.clone()])
        .await?
        .first()
        .and_then(apply_outcome);
    let Some(AttributeLearningChange {
        learning: after,
        changed_paths,
        tasks_missed_by_skip_rules,
    }) = updated
    else {
        txn.rollback().await?;
        return Ok(true);
    };

    if is_stored {
        let changed = AAttributeBuildLearning {
            id: Unchanged(after.id),
            last_evaluation_created_at: Set(after.last_evaluation_created_at),
            latest_is_failure: Set(after.latest_is_failure),
            latest_build_commit_hash: Set(after.latest_build_commit_hash),
            gradient_last_counted_at: Set(after.gradient_last_counted_at),
            ..Default::default()
        };
        rows::update::<EAttributeBuildLearning, _>(&txn, changed).await?;
    } else {
        rows::insert::<EAttributeBuildLearning, _>(&txn, after).await?;
    }
    for rows in changed_paths.chunks(PATH_ROWS_PER_INSERT) {
        EAttributePathResult::insert_many(rows.iter().cloned().map(|row| row.into_active_model()))
            .on_conflict(
                OnConflict::columns([
                    CAttributePathResult::AttributeBuildLearning,
                    CAttributePathResult::Path,
                ])
                .update_columns([
                    CAttributePathResult::CountChildrenSeparately,
                    CAttributePathResult::SuccessfulChangesSinceFailure,
                    CAttributePathResult::PathBuildBreakCount,
                    CAttributePathResult::LastBuildFailureTime,
                ])
                .to_owned(),
            )
            .exec_without_returning(&txn)
            .await?;
    }
    if !tasks_missed_by_skip_rules.is_empty() {
        let counts =
            tasks_missed_by_skip_rules
                .into_iter()
                .map(|task| ATaskAttributeMissedFailures {
                    attribute_build_learning: Set(before.id),
                    task: Set(task),
                    skipped_failed_builds: Set(1),
                });
        ETaskAttributeMissedFailures::insert_many(counts)
            .on_conflict(
                OnConflict::columns([
                    CTaskAttributeMissedFailures::AttributeBuildLearning,
                    CTaskAttributeMissedFailures::Task,
                ])
                .value(
                    CTaskAttributeMissedFailures::SkippedFailedBuilds,
                    Expr::col((
                        task_attribute_missed_failures::Entity,
                        CTaskAttributeMissedFailures::SkippedFailedBuilds,
                    ))
                    .add(1),
                )
                .to_owned(),
            )
            .exec_without_returning(&txn)
            .await?;
    }
    txn.commit().await?;
    Ok(true)
}

pub async fn set_path_rule<C: ConnectionTrait>(
    db: &C,
    learning: AttributeBuildLearningId,
    path: &str,
    rule: PathChangeRule,
) -> Result<bool, DbErr> {
    let of_learning = CAttributePathResult::AttributeBuildLearning.eq(learning);
    if rule == PathChangeRule::DecideFromLearnedResults {
        EAttributePathResult::update_many()
            .col_expr(CAttributePathResult::Rule, Expr::value(rule))
            .filter(of_learning.clone())
            .filter(CAttributePathResult::Path.eq(path))
            .exec(db)
            .await?;
        EAttributePathResult::delete_many()
            .filter(of_learning)
            .filter(CAttributePathResult::Path.eq(path))
            .filter(CAttributePathResult::CountChildrenSeparately.eq(false))
            .filter(CAttributePathResult::SuccessfulChangesSinceFailure.eq(0))
            .filter(CAttributePathResult::PathBuildBreakCount.eq(0))
            .exec(db)
            .await?;
        return Ok(true);
    }

    let other_rows = EAttributePathResult::find()
        .filter(of_learning)
        .filter(CAttributePathResult::Path.ne(path))
        .count(db)
        .await?;
    if other_rows >= MAX_PATH_ROWS_PER_ATTRIBUTE as u64 {
        return Ok(false);
    }
    EAttributePathResult::insert(AAttributePathResult {
        attribute_build_learning: Set(learning),
        path: Set(path.to_owned()),
        rule: Set(rule),
        ..Default::default()
    })
    .on_conflict(
        OnConflict::columns([
            CAttributePathResult::AttributeBuildLearning,
            CAttributePathResult::Path,
        ])
        .update_column(CAttributePathResult::Rule)
        .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    Ok(true)
}

pub async fn is_skippable_first_failure<C: ConnectionTrait>(
    db: &C,
    shared_build: &MDerivationBuild,
) -> Result<bool, DbErr> {
    let active_evaluations = Query::select()
        .column(CEvaluation::Id)
        .from(gradient_entity::evaluation::Entity)
        .and_where(CEvaluation::Status.is_in(EvaluationStatus::ACTIVE))
        .and_where(CEvaluation::IsFromForkPullRequest.eq(false))
        .to_owned();
    let entry_points = EEntryPoint::find()
        .filter(CEntryPoint::Derivation.eq(shared_build.derivation))
        .filter(CEntryPoint::Evaluation.in_subquery(active_evaluations))
        .all(db)
        .await?;
    if entry_points.is_empty() {
        return Ok(false);
    }

    let tasks: HashSet<TaskId> = entry_points.iter().map(|entry| entry.task).collect();
    let tasks =
        crate::lookup::by_ids::<ETask, _>(db, &tasks.into_iter().collect::<Vec<_>>()).await?;
    let mut patterns_by_repository: HashMap<(ProjectId, String), AttributeSkipPatterns> =
        HashMap::new();
    let mut is_skippable = false;
    for entry in &entry_points {
        let Some(task) = tasks.get(&entry.task) else {
            continue;
        };
        let Some(repository_key) = repository_key_with_flake_dir(&task.repository) else {
            continue;
        };
        let key = (task.project, repository_key);
        if !patterns_by_repository.contains_key(&key) {
            let patterns = AttributeSkipPatterns::load_for_repository(db, key.0, &key.1).await?;
            patterns_by_repository.insert(key.clone(), patterns);
        }
        if patterns_by_repository[&key].matches(&entry.eval) {
            is_skippable = true;
            break;
        }
    }

    Ok(is_skippable
        && EBuildAttempt::find()
            .filter(CBuildAttempt::DerivationBuild.eq(shared_build.id))
            .filter(CBuildAttempt::Outcome.eq(AttemptOutcome::Failed))
            .filter(CBuildAttempt::Reason.is_in(TEST_FAILURE_REASONS))
            .count(db)
            .await?
            == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::shape::shape;
    use gradient_fixtures::test_date;

    #[test]
    fn flakes_in_different_directories_of_a_repository_have_different_keys() {
        let key = |url: &str| repository_key_with_flake_dir(url).unwrap();
        assert_eq!(
            key("https://github.com/acme/app"),
            key("git@github.com:acme/app.git")
        );
        assert_ne!(
            key("https://github.com/acme/app"),
            key("https://github.com/acme/app?dir=nix")
        );
    }

    fn task_with_wildcards(evaluated: &str, auto_learn: &[&str]) -> MTask {
        MTask {
            wildcard: evaluated.into(),
            auto_learn_wildcards: auto_learn.iter().map(|w| (*w).into()).collect(),
            ..gradient_fixtures::rows::task()
        }
    }

    #[test]
    fn a_task_skips_only_attributes_that_the_task_evaluates_and_learns() {
        let task = task_with_wildcards("checks.*.*", &["*.*.*", "!checks.x86_64-linux.lint"]);
        let matches =
            |attribute| attribute_matches_evaluated_and_auto_learn_wildcards(&task, attribute);
        assert!(matches("checks.x86_64-linux.vm"));
        assert!(!matches("checks.x86_64-linux.lint"));
        assert!(!matches("packages.x86_64-linux.app"));
    }

    #[test]
    fn a_pattern_of_any_task_matches_an_attribute() {
        let patterns = AttributeSkipPatterns::from(vec![
            task_with_wildcards("**.*", &["checks.x86_64-linux.vm-*"]),
            task_with_wildcards("**.*", &["hydraJobs.*", "!hydraJobs.lint"]),
        ]);
        assert!(patterns.matches("checks.x86_64-linux.vm-api"));
        assert!(patterns.matches("hydraJobs.\"test\""));
        assert!(!patterns.matches("hydraJobs.lint"));
        assert!(!patterns.matches("packages.x86_64-linux.default"));
    }

    fn learning(project: ProjectId, attribute: &str) -> MAttributeBuildLearning {
        MAttributeBuildLearning {
            id: AttributeBuildLearningId::now_v7(),
            project,
            repository: "github.com/acme/app".into(),
            branch: "refs/heads/main".into(),
            attribute: attribute.into(),
            created_at: test_date(),
            ..Default::default()
        }
    }

    fn path_row(
        learning: &MAttributeBuildLearning,
        path: &str,
        successes: i32,
    ) -> MAttributePathResult {
        MAttributePathResult {
            attribute_build_learning: learning.id,
            path: path.into(),
            successful_changes_since_failure: successes,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn saved_results_keep_user_rules_and_refuse_an_outdated_update() {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        let conn = db.connection();
        let project = db.project_of(evaluation).await;
        let first = learning(project, "checks.vm");
        assert!(
            save_target_learning(&conn, &first, false, |_| Some(AttributeLearningChange {
                learning: first.clone(),
                changed_paths: vec![path_row(&first, "docs", 1)],
                ..Default::default()
            }))
            .await
            .unwrap()
        );
        assert!(
            set_path_rule(&conn, first.id, "docs", PathChangeRule::IgnorePathChanges)
                .await
                .unwrap()
        );

        let second = MAttributeBuildLearning {
            latest_is_failure: true,
            ..first.clone()
        };
        assert!(
            save_target_learning(&conn, &first, true, |stored| Some(
                AttributeLearningChange {
                    learning: second.clone(),
                    changed_paths: stored
                        .paths
                        .new_and_changed_rows(&["docs/a".into(), "web/a".into()]),
                    ..Default::default()
                }
            ))
            .await
            .unwrap()
        );
        assert!(
            !save_target_learning(&conn, &first, true, |_| unreachable!())
                .await
                .unwrap()
        );

        let stored = load_target_learning(
            &conn,
            project,
            "github.com/acme/app",
            Some("refs/heads/main"),
        )
        .await
        .unwrap();
        let stored = load_learning_rows_with_paths(&conn, stored).await.unwrap();
        let expected_docs = MAttributePathResult {
            rule: PathChangeRule::IgnorePathChanges,
            ..path_row(&first, "docs", 2)
        };
        assert_eq!(
            stored,
            [AttributeLearningWithPaths {
                paths: AttributePathResults::new(
                    first.id,
                    [expected_docs, path_row(&first, "web", 1)]
                ),
                learning: second,
            }]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn missed_failures_are_counted_separately_for_each_task() {
        let [first, second] = [(); 2].map(|()| EvaluationId::now_v7());
        let db = shape()
            .evaluation(first)
            .evaluation(second)
            .into_database()
            .await;
        let conn = db.connection();
        let learning = learning(db.project_of(first).await, "checks.vm");
        let [first, second] = [db.task_of(first).await, db.task_of(second).await];
        assert_ne!(first, second);

        for (is_stored, tasks) in [
            (false, vec![second]),
            (true, vec![]),
            (true, vec![first, second]),
        ] {
            assert!(
                save_target_learning(&conn, &learning, is_stored, |_| Some(
                    AttributeLearningChange {
                        learning: learning.clone(),
                        tasks_missed_by_skip_rules: tasks,
                        ..Default::default()
                    }
                ))
                .await
                .unwrap()
            );
        }

        for (task, count) in [(first, 1), (second, 2)] {
            assert_eq!(
                load_missed_failure_counts(&conn, task).await.unwrap(),
                HashMap::from([(learning.id, count)])
            );
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn an_update_does_not_wait_for_a_new_path_rule() {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        let conn = db.connection();
        let learning = learning(db.project_of(evaluation).await, "checks.vm");
        save_target_learning(&conn, &learning, false, |_| {
            Some(AttributeLearningChange {
                learning: learning.clone(),
                changed_paths: vec![path_row(&learning, "docs", 1)],
                ..Default::default()
            })
        })
        .await
        .unwrap();
        let new_rule = conn.begin().await.unwrap();
        set_path_rule(
            &new_rule,
            learning.id,
            "web",
            PathChangeRule::IgnorePathChanges,
        )
        .await
        .unwrap();

        let update = save_target_learning(&conn, &learning, true, |stored| {
            Some(AttributeLearningChange {
                learning: stored.learning.clone(),
                changed_paths: vec![path_row(&learning, "docs", 2)],
                ..Default::default()
            })
        });
        let saved = tokio::time::timeout(std::time::Duration::from_secs(10), update)
            .await
            .expect("the update waits for the lock of the new rule");

        assert!(saved.unwrap());
        new_rule.commit().await.unwrap();
        db.finish().await;
    }

    #[tokio::test]
    async fn an_update_starts_from_the_path_rows_another_update_just_saved() {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        let conn = db.connection();
        let learning = learning(db.project_of(evaluation).await, "checks.vm");
        save_target_learning(&conn, &learning, false, |_| {
            Some(AttributeLearningChange {
                learning: learning.clone(),
                changed_paths: vec![path_row(&learning, "docs", 29)],
                ..Default::default()
            })
        })
        .await
        .unwrap();
        let changed_files = ["docs/a".to_owned()];

        for is_failure in [true, false] {
            assert!(
                save_target_learning(&conn, &learning, true, |stored| Some(
                    AttributeLearningChange {
                        learning: stored.learning.clone(),
                        changed_paths: if is_failure {
                            stored
                                .paths
                                .changed_rows_after_build_failure(&changed_files, test_date())
                        } else {
                            stored.paths.new_and_changed_rows(&changed_files)
                        },
                        ..Default::default()
                    }
                ))
                .await
                .unwrap()
            );
        }

        let stored = load_learning_rows_with_paths(&conn, vec![learning])
            .await
            .unwrap();
        assert!(!stored[0].paths.changed_file_allows_skip("docs/a"));
        let docs = stored[0]
            .paths
            .rows()
            .find(|row| row.path == "docs")
            .unwrap();
        assert!(docs.count_children_separately);
        assert_eq!(docs.path_build_break_count, 1);
        db.finish().await;
    }

    #[test]
    fn only_a_recent_successful_target_build_allows_skips() {
        let learned = |latest_is_failure, days: Option<i64>| MAttributeBuildLearning {
            latest_is_failure,
            gradient_last_counted_at: days.map(|days| test_date() - TimeDelta::days(days)),
            ..Default::default()
        };
        for (learning, expected) in [
            (learned(false, Some(13)), true),
            (learned(false, Some(14)), false),
            (learned(false, None), false),
            (learned(true, Some(0)), false),
        ] {
            assert_eq!(
                last_target_build_passed_recently(&learning, test_date()),
                expected,
                "{learning:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_removed_rule_deletes_only_a_path_without_learned_results() {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        let conn = db.connection();
        let learning = learning(db.project_of(evaluation).await, "checks.vm");
        let docs = path_row(&learning, "docs", 1);
        save_target_learning(&conn, &learning, false, |_| {
            Some(AttributeLearningChange {
                learning: learning.clone(),
                changed_paths: vec![docs.clone()],
                ..Default::default()
            })
        })
        .await
        .unwrap();

        for rule in [
            PathChangeRule::AlwaysBuildAttributeOnPathChange,
            PathChangeRule::DecideFromLearnedResults,
        ] {
            for path in ["docs", "web"] {
                assert!(set_path_rule(&conn, learning.id, path, rule).await.unwrap());
            }
        }

        assert_eq!(db.rows::<EAttributePathResult>().await, [docs]);
        db.finish().await;
    }

    #[tokio::test]
    async fn only_a_first_test_failure_of_a_skippable_attribute_gets_another_attempt() {
        const DRV: &str = "/nix/store/h3gw4zy8gryn820kjys1na70a9d6gy6r-vm.drv";
        for (attribute, reason, from_fork, expected) in [
            ("checks.vm", None, false, true),
            (
                "checks.vm",
                Some(AttemptFailureReason::BuilderCrash),
                false,
                true,
            ),
            (
                "checks.vm",
                Some(AttemptFailureReason::BuilderNonzero),
                false,
                false,
            ),
            ("packages.ignored", None, false, true),
            ("packages.app", None, false, false),
            ("checks.vm", None, true, false),
        ] {
            let evaluation = EvaluationId::now_v7();
            let mut seeded = shape()
                .evaluation(evaluation)
                .evaluation_status(EvaluationStatus::Building)
                .evaluation_option(|e| e.is_from_fork_pull_request = from_fork)
                .task_option(|task| {
                    task.auto_learn_wildcards = vec!["checks.*".into()];
                    task.skip_path_rules = SkipPathRules(vec![ConfiguredPathRule {
                        attributes: vec!["packages.ignored".into()],
                        path: "docs".into(),
                        rule: PathChangeRule::IgnorePathChanges,
                    }]);
                })
                .derivation(DRV)
                .entry_point(attribute)
                .job();
            if reason.is_some() {
                seeded = seeded.attempt(AttemptOutcome::Failed, reason);
            }
            let db = seeded.into_database().await;
            let shared_build = db.shared_build(DRV).await;

            assert_eq!(
                is_skippable_first_failure(&db.connection(), &shared_build)
                    .await
                    .unwrap(),
                expected,
                "{attribute} {reason:?} fork: {from_fork}"
            );
            db.finish().await;
        }
    }
}
