/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::actions::evaluation_rows::load_project_name;
use crate::actions::summary::escape_html;
use crate::context::CiContext;
use crate::pull_request_comment::PullRequestComment;
use crate::task_commit_status_posting::git_host_client_for_task;
use crate::{ActionError, parse_owner_repo};
use anyhow::{Context, Result, anyhow};
use gradient_db::deliveries::pending::{
    NewPendingDelivery, PendingDeliveryKind, enqueue_or_increment_revision_many,
};
use gradient_db::exec_app_comments;
use gradient_db::exec_jobs::comments;
use gradient_db::exec_jobs::reads::{ExecJobDetail, evaluation_of_job};
use gradient_db::lookup::by_id;
use gradient_types::frontend_page_urls::exec_job_page_url;
use gradient_types::{ETask, MExecAppComment, TaskId, branch_key, now};
use sea_orm::TransactionTrait;
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const MAX_EXEC_JOB_COMMENT_BYTES: usize = 40_000;
const COMMENT_EDIT_DELAY: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
#[error(
    "Someone edited the pull request comment a few seconds ago. Wait {0:?} before the next edit."
)]
pub struct CommentEditedTooSoon(pub Duration);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecAppCommentKey {
    pub task: TaskId,
    pub pr_number: u64,
    pub entry_point_name: String,
}

pub async fn save_and_queue_comment(
    ctx: &CiContext,
    detail: &ExecJobDetail,
    text: &str,
) -> Result<()> {
    let db = &ctx.db.worker_db;
    let job = detail.job.id;
    let branch = evaluation_of_job(db, job)
        .await
        .context("load the evaluation of the exec job")?
        .map(|evaluation| evaluation.branch);

    let tx = db.begin().await?;
    comments::save_latest(&tx, job, text).await?;
    if let (Some(task), Some(project), Some(pr_number)) = (
        detail.task,
        detail.project,
        branch.as_deref().and_then(branch_key::pull_request_number),
    ) {
        let key = ExecAppCommentKey {
            task,
            pr_number,
            entry_point_name: detail.entry_point.clone(),
        };
        let delivery = NewPendingDelivery {
            key: format!("{task}:{pr_number}:{}", key.entry_point_name),
            payload: serde_json::to_value(key)?,
            event_owner_id: Some(project.into_inner()),
        };
        enqueue_or_increment_revision_many(
            &tx,
            PendingDeliveryKind::PullRequestCommentDelivery,
            vec![delivery],
        )
        .await?;
    }
    tx.commit().await?;

    Ok(())
}

pub async fn post_or_edit_exec_job_comment(ctx: &CiContext, key: &ExecAppCommentKey) -> Result<()> {
    let db = &ctx.db.worker_db;
    let ExecAppCommentKey {
        task,
        pr_number,
        entry_point_name,
    } = key;
    let posted =
        exec_app_comments::of_pull_request(db, *task, *pr_number, entry_point_name).await?;
    if let Some(wait) = posted.as_ref().and_then(wait_before_next_edit) {
        return Err(CommentEditedTooSoon(wait).into());
    }
    let branch = branch_key::pull_request(*pr_number);
    let Some(newest) = comments::newest_on_branch(db, *task, &branch, entry_point_name).await?
    else {
        return Ok(());
    };
    let Some(client) = git_host_client_for_task(ctx, *task).await? else {
        return Ok(());
    };

    let task_row = by_id::<ETask, _>(db, *task)
        .await?
        .ok_or(ActionError::TaskNotFound { id: *task })?;
    let (owner, repo) = parse_owner_repo(&task_row.repository).ok_or_else(|| {
        ActionError::RepositoryUnparsable {
            repository: task_row.repository.clone(),
        }
    })?;
    let project = load_project_name(ctx, task_row.project)
        .await
        .ok_or_else(|| anyhow!("project {} not found", task_row.project))?;
    let url = exec_job_page_url(
        &ctx.db.config.server.frontend_url,
        &project,
        &task_row.name,
        newest.exec_job,
    );
    let comment = PullRequestComment {
        reporter: client.as_ref(),
        owner: &owner,
        repo: &repo,
        pr_number: *pr_number,
    };
    let comment_id = posted.and_then(|comment| comment.comment_id);
    let body = build_markdown_body(entry_point_name, &url, &newest.text);
    let row = exec_app_comments::start_request(db, *task, *pr_number, entry_point_name).await?;
    if let Some(comment_id) = comment.post_or_edit(comment_id, &body).await? {
        exec_app_comments::set_comment(db, row, comment_id).await?;
    }

    Ok(())
}

fn wait_before_next_edit(comment: &MExecAppComment) -> Option<Duration> {
    let elapsed = (now() - comment.last_request_at).num_seconds().max(0) as u64;
    COMMENT_EDIT_DELAY
        .checked_sub(Duration::from_secs(elapsed))
        .filter(|wait| !wait.is_zero())
}

fn build_markdown_body(entry_point: &str, url: &str, text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<String> = text.lines().map(escape_slash_command).collect();
    format!(
        "<a href=\"{}\"><code>{}</code></a>\n\n{}",
        escape_html(url),
        escape_html(entry_point),
        lines.join("\n")
    )
}

/// GitLab can execute lines like `/merge` inside comments as commands with the permissions of the comment author.
fn escape_slash_command(line: &str) -> String {
    let command = line.trim_start();
    let is_command = command.strip_prefix('/').is_some_and(|rest| {
        let name = rest.split_whitespace().next().unwrap_or_default();
        !name.is_empty()
            && rest.starts_with(name)
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    });
    if is_command {
        let indent = &line[..line.len() - command.len()];
        format!("{indent}\\{command}")
    } else {
        line.to_owned()
    }
}

#[cfg(test)]
mod git_host_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn comment_edited_seconds_ago(seconds: i64) -> MExecAppComment {
        MExecAppComment {
            last_request_at: now() - chrono::Duration::seconds(seconds),
            ..Default::default()
        }
    }

    #[test]
    fn a_comment_waits_for_the_rest_of_the_edit_delay() {
        assert_eq!(
            wait_before_next_edit(&comment_edited_seconds_ago(4)),
            Some(Duration::from_secs(6))
        );
        assert_eq!(
            wait_before_next_edit(&comment_edited_seconds_ago(-30)),
            Some(COMMENT_EDIT_DELAY)
        );
        assert_eq!(wait_before_next_edit(&comment_edited_seconds_ago(10)), None);
    }

    #[test]
    fn the_body_names_the_app_and_links_its_job() {
        assert_eq!(
            build_markdown_body(
                "apps.x86_64-linux.\"a<b\"",
                "https://ci.example.com/exec/1",
                "# Result\n\n3 of 5 done"
            ),
            "<a href=\"https://ci.example.com/exec/1\"><code>apps.x86_64-linux.&quot;a&lt;b&quot;</code></a>\n\n# Result\n\n3 of 5 done"
        );
    }

    #[test]
    fn a_carriage_return_inside_a_command_ends_the_line() {
        let body = build_markdown_body("app", "https://ci.example.com", "a\r\n/\rmerge\r/close");

        assert!(body.ends_with("\n\na\n/\nmerge\n\\/close"), "{body:?}");
    }

    #[test]
    fn slash_commands_of_the_git_host_become_plain_text() {
        for (line, expected) in [
            ("/merge", "\\/merge"),
            ("  /assign @me", "  \\/assign @me"),
            ("/gradient run", "\\/gradient run"),
            ("/ok-to-test", "\\/ok-to-test"),
            ("/nix/store/abc-hello", "/nix/store/abc-hello"),
            ("/ is full", "/ is full"),
            ("see /merge", "see /merge"),
            ("", ""),
        ] {
            assert_eq!(escape_slash_command(line), expected, "{line}");
        }
    }
}
