/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::CiContext;
use crate::apply::{PathFilterBaseCommit, PathFilterCommitComparison, changed_paths_with_timeout};
use anyhow::{Context, Result, ensure};
use chrono::NaiveDateTime;
use gradient_db::attribute_build_learning::{
    AttributeLearningWithPaths, AttributeSkipPatterns, TEST_FAILURE_REASONS, load_target_learning,
    repository_key_with_flake_dir, save_target_learning,
};
use gradient_db::evaluations::branch::has_pr_evaluation_targeting_branch;
use gradient_db::evaluations::failed_attributes::failed_attributes;
use gradient_db::evaluations::flake_input_overrides::has_url_override;
use gradient_db::lookup::{by_id, by_ids};
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::AttemptOutcome;
use gradient_entity::evaluation::EvaluationKind;
use gradient_types::*;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

const CHANGED_FILES_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EvaluationUpdateKind {
    Branch,
    PullRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttributeBuildOutcome {
    Built,
    BuiltOnSecondAttempt { finished_at: Option<NaiveDateTime> },
    Failed,
}

impl AttributeBuildOutcome {
    fn from_status_and_attempts(status: BuildStatus, attempts: &[MBuildAttempt]) -> Option<Self> {
        let is_test_failure = |attempt: &MBuildAttempt| {
            attempt.outcome == AttemptOutcome::Failed
                && attempt
                    .reason
                    .is_some_and(|reason| TEST_FAILURE_REASONS.contains(&reason))
        };
        match status {
            BuildStatus::Completed | BuildStatus::Substituted => {
                if !attempts.iter().any(is_test_failure) {
                    return Some(Self::Built);
                }
                Some(Self::BuiltOnSecondAttempt {
                    finished_at: attempts
                        .iter()
                        .rfind(|attempt| attempt.outcome == AttemptOutcome::Built)
                        .and_then(|attempt| attempt.build_finished_at),
                })
            }
            BuildStatus::FailedPermanent | BuildStatus::FailedTimeout => attempts
                .iter()
                .rfind(|attempt| attempt.outcome == AttemptOutcome::Failed)
                .is_some_and(is_test_failure)
                .then_some(Self::Failed),
            BuildStatus::DependencyFailed => Some(Self::Failed),
            _ => None,
        }
    }
}

pub async fn apply_build_results(
    ci: &CiContext,
    task: TaskId,
    evaluation: EvaluationId,
) -> Result<()> {
    let db = &ci.db.worker_db;
    let (Some(task), Some(evaluation)) = (
        by_id::<ETask, _>(db, task).await?,
        by_id::<EEvaluation, _>(db, evaluation).await?,
    ) else {
        return Ok(());
    };
    let (Some((kind, branch_name)), Some(repository_key)) = (
        counted_update_from_evaluation(&evaluation),
        repository_key_with_flake_dir(&evaluation.repository),
    ) else {
        return Ok(());
    };
    let patterns =
        AttributeSkipPatterns::load_for_repository(db, task.project, &repository_key).await?;
    if patterns.is_empty() || has_url_override(db, evaluation.id).await? {
        return Ok(());
    }

    let outcomes = load_attribute_build_outcomes(db, evaluation.id, &patterns).await?;
    let commit = by_id::<ECommit, _>(db, evaluation.commit)
        .await?
        .context("look up the commit of an evaluation")?
        .hash;
    let branch = branch_key::branch(&branch_name);
    let mut learnings: HashMap<String, MAttributeBuildLearning> =
        load_target_learning(db, task.project, &repository_key, Some(&branch))
            .await?
            .into_iter()
            .map(|learning| (learning.attribute.clone(), learning))
            .collect();
    let may_add_attributes = kind == EvaluationUpdateKind::Branch
        && has_pr_evaluation_targeting_branch(db, task.project, &branch_name).await?;
    let mut changed_files_by_base: HashMap<PathFilterBaseCommit, Option<Vec<String>>> =
        HashMap::new();
    let mut failures_without_changed_files = Vec::new();

    for (attribute, outcome) in outcomes {
        let stored = learnings.remove(&attribute);
        let is_stored = stored.is_some();
        let is_pull_request_success =
            kind == EvaluationUpdateKind::PullRequest && outcome != AttributeBuildOutcome::Failed;
        if is_pull_request_success || !(is_stored || may_add_attributes) {
            continue;
        }
        let before = stored.unwrap_or_else(|| MAttributeBuildLearning {
            id: AttributeBuildLearningId::now_v7(),
            project: task.project,
            repository: repository_key.clone(),
            branch: branch.clone(),
            attribute: attribute.clone(),
            created_at: now(),
            ..Default::default()
        });
        if kind == EvaluationUpdateKind::Branch
            && before.last_evaluation_created_at > evaluation.original_created_at
        {
            continue;
        }

        let changed_files =
            match comparison_base_commit(kind, &branch_name, &before, outcome, &commit) {
                None => Some([].as_slice()),
                Some(base) => {
                    if !changed_files_by_base.contains_key(&base) {
                        let comparison = PathFilterCommitComparison {
                            base: &base,
                            head: &commit,
                            head_repository: None,
                        };
                        let changed = changed_paths_with_timeout(
                            db,
                            &ci.db,
                            &task,
                            comparison,
                            CHANGED_FILES_TIMEOUT,
                        )
                        .await;
                        changed_files_by_base.insert(base.clone(), changed);
                    }
                    changed_files_by_base[&base].as_deref()
                }
            };
        if kind == EvaluationUpdateKind::PullRequest && changed_files.is_none() {
            failures_without_changed_files.push(attribute);
            continue;
        }

        let is_saved = save_target_learning(db, &before, is_stored, |stored| {
            apply_attribute_outcome(
                stored,
                outcome,
                kind,
                changed_files,
                evaluation.original_created_at,
                &commit,
                now(),
            )
        })
        .await?;
        ensure!(
            is_saved,
            "learned build results of {attribute} changed during the update"
        );
    }
    ensure!(
        failures_without_changed_files.is_empty(),
        "failed to load the changed files for the failed attributes {}",
        failures_without_changed_files.join(", ")
    );
    Ok(())
}

fn counted_update_from_evaluation(
    evaluation: &MEvaluation,
) -> Option<(EvaluationUpdateKind, String)> {
    let is_counted = matches!(
        evaluation.kind,
        EvaluationKind::Normal | EvaluationKind::Retry | EvaluationKind::DrvRecovery
    ) && !evaluation.only_evaluate
        && !evaluation.is_from_fork_pull_request;
    if !is_counted {
        return None;
    }
    if branch_key::pull_request_number(&evaluation.branch).is_some() {
        let base_branch_name = evaluation.pr_base_branch_name.clone()?;
        return Some((EvaluationUpdateKind::PullRequest, base_branch_name));
    }
    if evaluation.excluded_from_task_status {
        return None;
    }
    let branch_name = branch_key::branch_name(&evaluation.branch)?.to_owned();
    Some((EvaluationUpdateKind::Branch, branch_name))
}

async fn load_attribute_build_outcomes<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    patterns: &AttributeSkipPatterns,
) -> Result<BTreeMap<String, AttributeBuildOutcome>, DbErr> {
    let mut entry_points = gradient_db::entry_points::of_evaluation(db, evaluation).await?;
    entry_points.retain(|entry| entry.exec.is_none() && patterns.matches(&entry.eval));
    let derivations: Vec<DerivationId> =
        entry_points.iter().map(|entry| entry.derivation).collect();
    let jobs: HashMap<DerivationId, MBuildJob> =
        gradient_db::build_jobs::of_derivations_in_evaluation(db, evaluation, &derivations)
            .await?
            .into_iter()
            .map(|job| (job.derivation, job))
            .collect();
    let shared_build_ids: Vec<DerivationBuildId> =
        jobs.values().map(|job| job.derivation_build).collect();
    let shared_builds = by_ids::<EDerivationBuild, _>(db, &shared_build_ids).await?;
    let mut attempts: HashMap<DerivationBuildId, Vec<MBuildAttempt>> = HashMap::new();
    for attempt in gradient_db::fetch_in_chunks(&shared_build_ids, |chunk| {
        EBuildAttempt::find()
            .filter(CBuildAttempt::DerivationBuild.is_in(chunk))
            .order_by_asc(CBuildAttempt::CreatedAt)
            .order_by_asc(CBuildAttempt::Id)
            .all(db)
    })
    .await?
    {
        attempts
            .entry(attempt.derivation_build)
            .or_default()
            .push(attempt);
    }

    let built = entry_points.into_iter().filter_map(|entry| {
        let job = jobs.get(&entry.derivation)?;
        let shared_build = shared_builds.get(&job.derivation_build)?;
        let status = gradient_db::build_jobs::build_status(job, shared_build);
        let attempts = attempts
            .get(&shared_build.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let outcome = AttributeBuildOutcome::from_status_and_attempts(status, attempts)?;
        Some((entry.eval, outcome))
    });
    let failed = failed_attributes(db, evaluation)
        .await?
        .into_iter()
        .filter(|failed| patterns.matches(&failed.attr))
        .map(|failed| (failed.attr, AttributeBuildOutcome::Failed));
    Ok(built.chain(failed).collect())
}

fn comparison_base_commit(
    kind: EvaluationUpdateKind,
    branch_name: &str,
    learning: &MAttributeBuildLearning,
    outcome: AttributeBuildOutcome,
    commit: &[u8],
) -> Option<PathFilterBaseCommit> {
    let failed = outcome == AttributeBuildOutcome::Failed;
    if failed && learning.latest_is_failure {
        return None;
    }
    match kind {
        EvaluationUpdateKind::PullRequest => {
            failed.then(|| PathFilterBaseCommit::TargetBranchTip(branch_name.to_owned()))
        }
        EvaluationUpdateKind::Branch => learning
            .latest_build_commit_hash
            .clone()
            .filter(|hash| hash != commit)
            .map(PathFilterBaseCommit::CommitHashBytes),
    }
}

fn apply_attribute_outcome(
    before: &AttributeLearningWithPaths,
    outcome: AttributeBuildOutcome,
    kind: EvaluationUpdateKind,
    changed_files: Option<&[String]>,
    original_created_at: Option<NaiveDateTime>,
    commit: &[u8],
    now: NaiveDateTime,
) -> Option<(MAttributeBuildLearning, Vec<MAttributePathResult>)> {
    let AttributeLearningWithPaths { learning, paths } = before;
    let changed_paths = match outcome {
        AttributeBuildOutcome::Failed if learning.latest_is_failure => Vec::new(),
        AttributeBuildOutcome::Failed => match changed_files {
            Some(changed_files) => paths.changed_rows_after_build_failure(changed_files, now),
            None => paths.all_rows_with_successful_builds_cleared(),
        },
        _ => paths.new_and_changed_rows(changed_files.unwrap_or_default()),
    };
    if kind == EvaluationUpdateKind::PullRequest {
        let teaches = outcome == AttributeBuildOutcome::Failed && !changed_paths.is_empty();
        return teaches.then(|| (learning.clone(), changed_paths));
    }

    let mut after = MAttributeBuildLearning {
        last_evaluation_created_at: original_created_at,
        gradient_last_counted_at: Some(now),
        latest_is_failure: outcome == AttributeBuildOutcome::Failed,
        ..learning.clone()
    };
    match outcome {
        AttributeBuildOutcome::Failed => {
            let would_have_been_skipped = !learning.latest_is_failure
                && changed_files.is_some_and(|changed_files| {
                    paths.all_changed_files_have_enough_builds_or_ignore_rule(changed_files)
                });
            after.skippable_target_failures += i32::from(would_have_been_skipped);
        }
        AttributeBuildOutcome::Built => after.latest_build_commit_hash = Some(commit.to_vec()),
        AttributeBuildOutcome::BuiltOnSecondAttempt { finished_at } => {
            after.latest_build_commit_hash = Some(commit.to_vec());
            let is_new_build = finished_at.is_some_and(|finished_at| {
                learning
                    .gradient_last_counted_at
                    .is_none_or(|counted_at| finished_at > counted_at)
            });
            after.retry_passed_count += i32::from(is_new_build);
        }
    }
    Some((after, changed_paths))
}

#[cfg(test)]
mod tests;
