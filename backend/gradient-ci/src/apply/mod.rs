/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod changed_paths;
mod concurrency;
mod dedup;
mod gates;
mod skip_marker;
mod skipped_attributes;

use super::trigger::{PullRequestContext, TriggerError, trigger_evaluation};
use gradient_entity::evaluation::WalkMode;
use gradient_types::events::EventBus;
use gradient_types::*;
use sea_orm::{
    ConnectionTrait, EntityTrait, QuerySelect, TransactionSession, TransactionTrait,
    sea_query::LockType,
};

pub(crate) use changed_paths::changed_paths_with_timeout;
pub use changed_paths::{
    PathFilterBaseCommit, PathFilterCommitComparison, changed_paths_match_trigger_path_filter,
    should_fire_trigger_for_path_filter,
};
pub use gates::park_storage_full;
pub use skipped_attributes::{PullRequestBranches, skipped_attributes_for_pull_request};

#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "Created is the hot, immediately-matched happy path; boxing MEvaluation would churn every call/match site for a short-lived return value"
)]
pub enum ApplyOutcome {
    Created {
        evaluation: MEvaluation,
        /// The caller must call `Scheduler::stop_aborted_evaluation` for each evaluation to purge
        /// its `JobTracker` entries, passing the hard-abort flag paired with it.
        aborted_evaluations: Vec<(EvaluationId, bool)>,
    },
    SkippedSameCommit,
    SkippedConcurrency,
    SkippedByCommitMessage,
}

#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error(transparent)]
    Db(#[from] sea_orm::DbErr),
    #[error(transparent)]
    Trigger(#[from] TriggerError),
}

pub struct ApplyInput {
    pub trigger_id: Option<TaskTriggerId>,
    pub trigger_type: TriggerType,
    pub branch: String,
    pub commit_hash: Vec<u8>,
    pub commit_message: Option<String>,
    pub author_name: Option<String>,
    pub manual: bool,
    pub honors_skip_marker: bool,
    pub code_trust: EvaluationCodeTrust,
    pub pull_request: PullRequestContext,
    pub repository_override: Option<RepositoryUrl>,
    pub wildcard_override: Option<String>,
    pub source_comment: Option<serde_json::Value>,
    pub started_by: Option<gradient_types::UserOrApiKey>,
    pub walk_mode: WalkMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvaluationCodeTrust {
    CodeWithProjectCredentials,
    ForkPullRequestCodeApprovedForHeadCommit,
    UntrustedForkPullRequestCodeWithoutApproval,
}

impl EvaluationCodeTrust {
    pub fn allows_project_credentials_and_privileged_actions(&self) -> bool {
        matches!(
            self,
            Self::CodeWithProjectCredentials | Self::ForkPullRequestCodeApprovedForHeadCommit
        )
    }
}

pub async fn apply_trigger<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    bus: &EventBus,
    task: &MTask,
    input: ApplyInput,
) -> Result<ApplyOutcome, ApplyError> {
    if head_commit_asks_to_skip(&input) {
        return Ok(ApplyOutcome::SkippedByCommitMessage);
    }

    let txn = db.begin().await?;
    let outcome = apply_trigger_in_transaction(&txn, bus, task, input).await?;
    txn.commit().await?;
    Ok(outcome)
}

async fn apply_trigger_in_transaction<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    bus: &EventBus,
    task: &MTask,
    input: ApplyInput,
) -> Result<ApplyOutcome, ApplyError> {
    let locked = lock_task_row_for_trigger_apply(db, task.id).await?;
    let task = locked.as_ref().unwrap_or(task);

    let mut in_flight =
        gradient_db::evaluations::branch::in_flight_on_branch(db, task.id, &input.branch).await?;

    let newest =
        gradient_db::evaluations::branch::newest_on_branch(db, task.id, &input.branch).await?;

    if dedup::skip_for_same_commit(db, task, &input, in_flight.as_ref(), newest.as_ref()).await? {
        return Ok(ApplyOutcome::SkippedSameCommit);
    }

    let replaceable_waiting =
        concurrency::find_newest_waiting_evaluation_that_newer_trigger_can_replace(newest.as_ref());
    if replaceable_waiting.is_some() && in_flight.as_ref().map(|e| e.id) == replaceable_waiting {
        in_flight = None;
    }

    let Some(decision) = concurrency::resolve_concurrency(db, bus, task, &input, in_flight).await?
    else {
        return Ok(ApplyOutcome::SkippedConcurrency);
    };
    let mut aborted_evaluations: Vec<(EvaluationId, bool)> = Vec::new();
    if let Some(waiting) = replaceable_waiting
        && concurrency::abort_superseded_waiting_evaluation(db, bus, waiting).await?
    {
        aborted_evaluations.push((waiting, true));
    }
    aborted_evaluations.extend(decision.aborted_evaluations);

    let eval = match trigger_evaluation(
        db,
        task,
        input.commit_hash,
        input.commit_message,
        input.author_name,
        input.trigger_id,
        decision.concurrent_flag,
        input.branch,
        input.repository_override,
        input.wildcard_override,
        input.source_comment,
        input.started_by,
        input.walk_mode,
        true,
        &input.code_trust,
        input.pull_request,
    )
    .await
    {
        Ok(e) => e,
        Err(TriggerError::AlreadyInProgress) => return Ok(ApplyOutcome::SkippedConcurrency),
        Err(e) => return Err(e.into()),
    };

    let aborted: Vec<EvaluationId> = aborted_evaluations.iter().map(|(id, _)| *id).collect();
    gradient_db::status::stamp_superseded_by_on_aborted_evaluations(db, &aborted, eval.id).await?;

    Ok(ApplyOutcome::Created {
        evaluation: eval,
        aborted_evaluations,
    })
}

/// Lock the task row first. Two triggers for the same task then apply one after the other. The
/// duplicate check and the concurrency check see the evaluation that the other trigger created.
pub async fn lock_task_row_for_trigger_apply<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<Option<MTask>, sea_orm::DbErr> {
    ETask::find_by_id(task)
        .lock(LockType::NoKeyUpdate)
        .one(db)
        .await
}

fn head_commit_asks_to_skip(input: &ApplyInput) -> bool {
    input.honors_skip_marker
        && input
            .commit_message
            .as_deref()
            .is_some_and(skip_marker::commit_requests_skip)
}

#[cfg(test)]
pub(crate) mod tests;
