/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::WebError;
use gradient_types::MTask;
use gradient_types::ids::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct IncomingWebhookResponse {
    pub event: String,
    pub repository_urls: Vec<String>,
    pub tasks_scanned: u32,
    pub queued: Vec<QueuedEvaluation>,
    pub skipped: Vec<SkippedTask>,
    #[serde(skip)]
    pub evaluation_start_failed: bool,
}

impl IncomingWebhookResponse {
    pub fn new(event: &str, repository_urls: Vec<String>, outcome: WebhookTriggerOutcome) -> Self {
        Self {
            event: event.to_string(),
            repository_urls,
            tasks_scanned: outcome.tasks_scanned,
            queued: outcome.queued,
            skipped: outcome.skipped,
            evaluation_start_failed: outcome.evaluation_start_failed,
        }
    }

    pub fn empty(event: &str) -> Self {
        Self::new(event, Vec::new(), WebhookTriggerOutcome::default())
    }
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct TriggerFiringQueuedResponse {
    pub trigger: TaskTriggerId,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct QueuedEvaluation {
    pub task_id: TaskId,
    pub task_name: String,
    pub project: String,
    pub evaluation_id: EvaluationId,
}

impl QueuedEvaluation {
    pub fn new(task: &MTask, project: String, evaluation_id: EvaluationId) -> Self {
        Self {
            task_id: task.id,
            task_name: task.name.clone(),
            project,
            evaluation_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskEvaluationNotStartedReason {
    SameCommit,
    Filter,
    PullRequestActionNotInTrigger,
    NoChangedFileMatchesPathFilter,
    TagNotFound,
    Concurrency,
    CommitMessage,
    Error,
    InputUpdateRunning,
    InputUpdateNotConfigured,
    ForkPullRequestCommitWaitsForMaintainerApproval,
    CommitIsNotCurrentHead,
    NoActiveAccountCanStart,
}

impl TaskEvaluationNotStartedReason {
    pub fn text(self) -> &'static str {
        match self {
            Self::SameCommit => "The task already evaluated this commit.",
            Self::Filter => "The branch or tag doesn't match any of the trigger patterns.",
            Self::PullRequestActionNotInTrigger => {
                "The trigger does not fire on this pull request action. Only the actions in the list start an evaluation."
            }
            Self::NoChangedFileMatchesPathFilter => {
                "Changed files don't match the trigger's path filter."
            }
            Self::TagNotFound => "Tag not found in repository",
            Self::Concurrency => {
                "The concurrency rules of the task skip a new evaluation because an evaluation is already active."
            }
            Self::CommitMessage => "Skip request for CI in the commit message",
            Self::Error => {
                "Gradient failed to start the evaluation. Details are in the server log."
            }
            Self::InputUpdateRunning => {
                "An update of the flake.lock inputs is already in progress."
            }
            Self::InputUpdateNotConfigured => "This task has no setup for updating flake inputs.",
            Self::ForkPullRequestCommitWaitsForMaintainerApproval => {
                "The commits of the pull request from a fork await approval from a maintainer."
            }
            Self::CommitIsNotCurrentHead => "The pull request already has a newer commit.",
            Self::NoActiveAccountCanStart => {
                "Nobody with an active account can start evaluations in this project."
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SkippedTask {
    pub task_id: TaskId,
    pub task_name: String,
    pub project: String,
    pub reason: TaskEvaluationNotStartedReason,
    pub reason_text: String,
}

impl SkippedTask {
    pub fn new(task: &MTask, project: String, reason: TaskEvaluationNotStartedReason) -> Self {
        Self {
            task_id: task.id,
            task_name: task.name.clone(),
            project,
            reason,
            reason_text: reason.text().into(),
        }
    }
}

pub(super) fn evaluation_start_error() -> WebError {
    anyhow::anyhow!("Database error while a webhook event started an evaluation").into()
}

#[derive(Debug, Clone, Default)]
pub struct WebhookTriggerOutcome {
    pub tasks_scanned: u32,
    pub queued: Vec<QueuedEvaluation>,
    pub skipped: Vec<SkippedTask>,
    pub evaluation_start_failed: bool,
}

impl WebhookTriggerOutcome {
    pub(super) fn merge(&mut self, other: Self) {
        self.tasks_scanned += other.tasks_scanned;
        self.queued.extend(other.queued);
        self.skipped.extend(other.skipped);
        self.evaluation_start_failed |= other.evaluation_start_failed;
    }
}
