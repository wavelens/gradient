/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod load;
mod render;

use crate::actions::evaluation_rows::load_evaluation_rows;
use crate::context::CiContext;
use crate::pull_request_comment::PullRequestComment;
use crate::task_commit_status_posting::reporter_for_task;
use crate::{ActionError, parse_owner_repo};
use anyhow::{Context, Result};
use gradient_db::deliveries::pending::{
    NewPendingDelivery, PendingDeliveryKind, enqueue_or_increment_revision_many,
};
use gradient_db::evaluations::branch::newest_on_branch;
use gradient_db::lookup::by_id;
use gradient_db::pull_request_summaries;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::branch_key;
use gradient_types::*;

const fn summarized(status: EvaluationStatus) -> bool {
    matches!(
        status,
        EvaluationStatus::Completed | EvaluationStatus::Failed
    )
}

pub async fn enable_pull_request_summary(
    ctx: &CiContext,
    task: TaskId,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> Result<bool> {
    let db = &ctx.db.worker_db;
    let Some(row) = by_id::<ETask, _>(db, task).await? else {
        return Ok(false);
    };
    if !parse_owner_repo(&row.repository)
        .is_some_and(|(o, r)| same_repository(&format!("{o}/{r}"), owner, repo))
    {
        return Ok(false);
    }

    pull_request_summaries::enable(db, task, pr_number)
        .await
        .context("enable the pull request summary")?;
    enqueue_or_increment_revision_many(
        db,
        PendingDeliveryKind::PullRequestSummaryDelivery,
        vec![new_pr_summary_delivery(row.project, task, pr_number)],
    )
    .await
    .context("queue the pull request summary")?;

    Ok(true)
}

fn same_repository(task_path: &str, owner: &str, repo: &str) -> bool {
    task_path.eq_ignore_ascii_case(&format!("{owner}/{repo}"))
}

pub fn new_pr_summary_delivery(
    project: ProjectId,
    task: TaskId,
    pr_number: u64,
) -> NewPendingDelivery {
    NewPendingDelivery {
        key: format!("{task}:{}", branch_key::pull_request(pr_number)),
        payload: serde_json::json!({ "task": task, "pr_number": pr_number }),
        event_owner_id: Some(project.into_inner()),
    }
}

pub async fn sync_pull_request_summary(
    ctx: &CiContext,
    task: TaskId,
    pr_number: u64,
) -> Result<()> {
    let branch = branch_key::pull_request(pr_number);
    match newest_on_branch(&ctx.db.worker_db, task, &branch).await? {
        Some(newest) if summarized(newest.status) => publish(ctx, task, pr_number, &newest).await,
        _ => Ok(()),
    }
}

async fn publish(
    ctx: &CiContext,
    task: TaskId,
    pr_number: u64,
    evaluation: &MEvaluation,
) -> Result<()> {
    let db = &ctx.db.worker_db;
    let Some(row) = pull_request_summaries::of_pull_request(db, task, pr_number).await? else {
        return Ok(());
    };
    let Some(reporter) = reporter_for_task(ctx, task).await? else {
        return Ok(());
    };

    let rows = load_evaluation_rows(ctx, evaluation).await?;
    let (owner, repo) = parse_owner_repo(&rows.task.repository).ok_or_else(|| {
        ActionError::RepositoryUnparsable {
            repository: rows.task.repository.clone(),
        }
    })?;
    let body = load::load_summary(ctx, evaluation, &rows).await?.render();
    let comment = PullRequestComment {
        reporter: reporter.as_ref(),
        owner: &owner,
        repo: &repo,
        pr_number,
    };
    if let Some(comment_id) = comment.post_or_edit(row.comment_id, &body).await? {
        pull_request_summaries::set_comment(db, row.id, comment_id).await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_command_only_enrolls_tasks_of_the_commented_repository() {
        let (owner, repo) = parse_owner_repo("git@gitlab.example.com:group/sub/repo.git").unwrap();
        assert!(same_repository(
            &format!("{owner}/{repo}"),
            "group/sub",
            "repo"
        ));
        assert!(same_repository("Acme/Widgets", "acme", "widgets"));
        assert!(!same_repository("acme/widgets", "acme", "gadgets"));
    }
}
