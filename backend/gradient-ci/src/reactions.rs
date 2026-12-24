/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::*;
use tracing::warn;

use crate::context::CiContext;
use crate::task_commit_status_posting::reporter_for_task;
use crate::{ReactionKind, ReactionTarget};

pub fn started_by_pr_comment(evaluation: &MEvaluation) -> bool {
    evaluation
        .source_comment
        .as_ref()
        .is_some_and(|comment| comment.get("comment_id").is_some())
}

pub async fn react_to_source_comment_on_terminal(
    ctx: &CiContext,
    task_id: TaskId,
    evaluation: &MEvaluation,
) -> Result<()> {
    let kind = match evaluation.status {
        EvaluationStatus::Completed => ReactionKind::ThumbsUp,
        EvaluationStatus::Failed | EvaluationStatus::Aborted => ReactionKind::ThumbsDown,
        _ => return Ok(()),
    };
    let Some(target) = evaluation
        .source_comment
        .as_ref()
        .and_then(parse_source_comment)
    else {
        warn!(
            evaluation_id = %evaluation.id,
            "evaluation.source_comment present but malformed; skipping reaction"
        );
        return Ok(());
    };
    let Some(reporter) = reporter_for_task(ctx, task_id).await? else {
        return Ok(());
    };
    reporter.add_reaction(&target, kind).await
}

fn parse_source_comment(value: &serde_json::Value) -> Option<ReactionTarget> {
    let owner = value.get("owner")?.as_str()?.to_string();
    let repo = value.get("repo")?.as_str()?.to_string();
    let pr_number = value.get("pr_number")?.as_u64()?;
    let comment_id = value.get("comment_id")?.as_i64()?;
    Some(ReactionTarget {
        owner,
        repo,
        pr_number,
        comment_id,
    })
}

#[cfg(test)]
mod tests {
    use super::parse_source_comment;

    #[test]
    fn a_stamp_without_a_comment_is_not_a_reaction_target() {
        assert!(
            parse_source_comment(&serde_json::json!({"pr_number": 42, "pr_author": "a"})).is_none()
        );
        assert!(
            parse_source_comment(&serde_json::json!({
                "owner": "wavelens", "repo": "gradient", "pr_number": 42, "comment_id": 7
            }))
            .is_some()
        );
    }
}
