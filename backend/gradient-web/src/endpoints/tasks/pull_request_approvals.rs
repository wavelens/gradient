/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::api_spec::{ApprovalPath, TaskPath};
use crate::audit::Audit;
use crate::endpoints::git_host_hooks::approve_approval_and_start_approved_commit_evaluation;
use crate::error::{WebError, WebResult};
use crate::helpers::ok_json;
use crate::refusal::{Refusal, RefusalStatus};
use crate::scope::{Requires, TaskScope, can};
use axum::extract::State;
use axum::{Extension, Json};
pub use gradient_api_types::PendingForkCommit;
use gradient_core::ServerState;
use gradient_db::fork_pull_request_approvals::list_waiting_approvals;
use gradient_db::lookup::by_id;
use gradient_scheduler::Scheduler;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
enum CommitApprovalRefusal {
    #[error("This commit no longer waits for approval.")]
    CommitNotAwaitingApproval,
    #[error("No evaluation started. Approval for the commit is still pending.")]
    ApprovalPending,
}

impl Refusal for CommitApprovalRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::CommitNotAwaitingApproval => RefusalStatus::NotFound,
            Self::ApprovalPending => RefusalStatus::Conflict,
        }
    }
}

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/pull-request-approvals",
    operation_id = "listCommitsWaitingForApproval",
    tag = "tasks",
    summary = "Commit List for Pending Approval",
    description = "List the commits of fork pull requests that wait for maintainer approval before an evaluation can start. Order the results with the latest commit first.\n\n**Access:** Members with the `triggerEvaluation` permission.",
    params(TaskPath),
    responses((status = OK, description = "Commits that wait for approval", body = Vec<PendingForkCommit>), WebError)
)]
pub async fn list_commits_waiting_for_approval(
    TaskScope { task, db, .. }: TaskScope<Requires<can::TriggerEvaluation>>,
) -> WebResult<Json<BaseResponse<Vec<PendingForkCommit>>>> {
    let commits = list_waiting_approvals(&db.web_db, task.id)
        .await?
        .into_iter()
        .map(|row| PendingForkCommit {
            id: row.id,
            pr_number: row.pr_number,
            author: row.pr_author,
            commit: hex::encode(row.commit_hash),
            commit_message: row.commit_message,
            created_at: row.created_at,
        })
        .collect();
    Ok(ok_json(commits))
}

#[utoipa::path(
    post,
    path = "/tasks/{project}/{task}/pull-request-approvals/{approval}/approve",
    operation_id = "approvePullRequestCommit",
    tag = "tasks",
    summary = "Approve a commit of a fork pull request",
    description = "Approve one pending commit on a fork pull request and start its evaluation. The evaluation can use the project's credentials. Approval is valid for this commit only.\n\n**Access:** Members with the `triggerEvaluation` permission.",
    params(ApprovalPath),
    responses((status = OK, description = "Commit approved", body = String), WebError)
)]
pub async fn approve_pull_request_commit(
    State(state): State<Arc<ServerState>>,
    TaskScope {
        task,
        user,
        db,
        params,
        ..
    }: TaskScope<Requires<can::TriggerEvaluation>>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    let approval: PullRequestApprovalId = params.param("approval")?;
    let waiting = by_id::<EForkPullRequestApproval, _>(&db.web_db, approval)
        .await?
        .filter(|row| row.task == task.id && row.approved_at.is_none())
        .ok_or(CommitApprovalRefusal::CommitNotAwaitingApproval)?;
    let started = approve_approval_and_start_approved_commit_evaluation(
        &state.ci(),
        &scheduler,
        waiting.id,
        &user.username,
        None,
        None,
    )
    .await?;
    if !started {
        return Err(CommitApprovalRefusal::ApprovalPending.into());
    }
    audit
        .write(
            Action::PullRequestForkCommitApprove,
            EventOwner::task(task.project, task.id),
            serde_json::json!({
                "number": waiting.pr_number,
                "commit": hex::encode(waiting.commit_hash),
            }),
        )
        .await;
    Ok(ok_json("Success".to_string()))
}
