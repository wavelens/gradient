/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::ActionError;
use crate::actions::ExecutorOk;
use crate::context::CiContext;
use crate::task_commit_status_posting::build_task_git_host_client;
use anyhow::{Context, Result, anyhow};
use gradient_db::lookup::by_id;
use gradient_git_host::reporter::parse_owner_repo;
use gradient_git_host::{BranchCommit, CommitFile, CommitIdent};
use gradient_sources::git::is_valid_branch_name;
use gradient_types::{
    AOpenPrState, CEvaluationInputUpdate, COpenPrState, ECommit, EEvaluation,
    EEvaluationInputUpdate, EOpenPrState, ETask, EvaluationId, OpenPrStateId, RepositoryLocation,
    TaskActionId, TaskId,
};
use sea_orm::ActiveValue::Set;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter};
use serde::Deserialize;
use serde_json::Value as JsonValue;

#[derive(Deserialize)]
struct BumpRow {
    name: String,
    old_rev: Option<String>,
    new_rev: String,
}

#[allow(
    clippy::too_many_arguments,
    reason = "arg-heavy; refactor tracked in #503"
)]
pub(crate) async fn execute_open_pr(
    ctx: &CiContext,
    _event: &str,
    payload: &JsonValue,
    action_id: TaskActionId,
    task_id: TaskId,
    branch_pattern: &str,
    title_template: Option<&str>,
    body_template: Option<&str>,
    update_existing: bool,
) -> Result<ExecutorOk> {
    let evaluation_id: EvaluationId = payload
        .get("evaluation_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("open_pr payload missing evaluation_id"))?
        .parse()
        .map_err(|_| ActionError::InvalidEvaluationId)?;

    let flake_generated = by_id::<EEvaluation, _>(&ctx.db.worker_db, evaluation_id)
        .await
        .context("load evaluation")?
        .is_some_and(|evaluation| evaluation.flake_generated);
    if flake_generated {
        return Ok(no_op());
    }

    let sidecar = EEvaluationInputUpdate::find()
        .filter(CEvaluationInputUpdate::Evaluation.eq(evaluation_id))
        .one(&ctx.db.worker_db)
        .await
        .context("load input_update sidecar")?;
    let Some(sidecar) = sidecar else {
        return Ok(no_op());
    };
    let Some(candidate_lock) = sidecar.candidate_lock else {
        return Ok(no_op());
    };

    let bumps: Vec<BumpRow> = sidecar
        .bumped_inputs
        .as_ref()
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .context("decode bumped_inputs")?
        .unwrap_or_default();
    if bumps.is_empty() {
        return Ok(no_op());
    }

    let task = by_id::<ETask, _>(&ctx.db.worker_db, task_id)
        .await
        .context("load task")?
        .ok_or(ActionError::TaskNotFound { id: task_id })?;
    let (owner, repo) =
        parse_owner_repo(&task.repository).ok_or_else(|| ActionError::RepositoryUnparsable {
            repository: task.repository.clone(),
        })?;

    let primary_input = bumps.first().map(|b| b.name.as_str()).unwrap_or("inputs");
    let branch = branch_pattern.replace("{input}", primary_input);
    if !is_valid_branch_name(&branch) {
        return Err(ActionError::InvalidPullRequestBranchName { branch }.into());
    }

    let reporter = build_task_git_host_client(ctx, &task).await??;
    let base_branch = reporter
        .default_branch(&owner, &repo)
        .await
        .context("resolve repository default branch")?;

    let title = render_template(title_template, &bumps).unwrap_or_else(|| default_title(&bumps));
    let body = render_template(body_template, &bumps).unwrap_or_else(|| default_body(&bumps));

    if !update_existing && has_open_pr(ctx, action_id, &branch).await? {
        return Ok(no_op());
    }

    let commit = BranchCommit {
        message: title.clone(),
        author: configured_commit_ident(
            &ctx.db.config.pull_requests.commit_name,
            &ctx.db.config.pull_requests.commit_email,
        ),
        files: vec![CommitFile {
            path: lock_file_path(&task.repository),
            contents: candidate_lock.into_bytes(),
        }],
    };

    let head_commit = reporter
        .upsert_branch(&owner, &repo, &branch, &base_branch, &commit)
        .await
        .context("commit candidate lock to branch")?;

    let pr = reporter
        .open_or_update_pr(&owner, &repo, &branch, &base_branch, &title, &body)
        .await
        .context("open pull request")?;

    upsert_open_pr_state(
        ctx,
        task_id,
        action_id,
        &branch,
        pr.number,
        Some(&head_commit),
    )
    .await?;
    point_eval_at_pushed_commit(ctx, evaluation_id, &head_commit, &title).await?;

    Ok(ExecutorOk {
        status_code: Some(200),
        response_body: Some(format!(
            "{{\"pr_number\":{},\"branch\":\"{}\"}}",
            pr.number, branch
        )),
    })
}

pub(crate) fn no_op() -> ExecutorOk {
    ExecutorOk {
        status_code: Some(204),
        response_body: None,
    }
}

pub(crate) fn configured_commit_ident(
    name: &Option<String>,
    email: &Option<String>,
) -> Option<CommitIdent> {
    match (name.as_deref(), email.as_deref()) {
        (Some(n), Some(e)) if !n.is_empty() && !e.is_empty() => Some(CommitIdent {
            name: n.to_owned(),
            email: e.to_owned(),
        }),
        _ => None,
    }
}

pub(crate) async fn upsert_open_pr_state(
    ctx: &CiContext,
    task_id: TaskId,
    action_id: TaskActionId,
    branch: &str,
    pr_number: i64,
    head_commit: Option<&str>,
) -> Result<()> {
    let now = gradient_types::now();
    let existing = EOpenPrState::find()
        .filter(COpenPrState::Action.eq(action_id))
        .filter(COpenPrState::Branch.eq(branch))
        .one(&ctx.db.worker_db)
        .await
        .context("load open_pr_state")?;

    if let Some(row) = existing {
        let mut am = row.into_active_model();
        am.git_host_pr_number = Set(Some(pr_number));
        am.head_commit = Set(head_commit.map(str::to_owned));
        am.status = Set("open".to_owned());
        am.updated_at = Set(now);
        am.update(&ctx.db.worker_db)
            .await
            .context("update open_pr_state")?;
    } else {
        AOpenPrState {
            id: Set(OpenPrStateId::now_v7()),
            task: Set(task_id),
            action: Set(action_id),
            branch: Set(branch.to_owned()),
            git_host_pr_number: Set(Some(pr_number)),
            head_commit: Set(head_commit.map(str::to_owned)),
            status: Set("open".to_owned()),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&ctx.db.worker_db)
        .await
        .context("insert open_pr_state")?;
    }

    Ok(())
}

pub(crate) async fn has_open_pr(
    ctx: &CiContext,
    action_id: TaskActionId,
    branch: &str,
) -> Result<bool> {
    let existing = EOpenPrState::find()
        .filter(COpenPrState::Action.eq(action_id))
        .filter(COpenPrState::Branch.eq(branch))
        .one(&ctx.db.worker_db)
        .await
        .context("check existing open_pr_state")?;
    Ok(existing.and_then(|s| s.git_host_pr_number).is_some())
}

async fn point_eval_at_pushed_commit(
    ctx: &CiContext,
    evaluation_id: EvaluationId,
    head_commit: &str,
    message: &str,
) -> Result<()> {
    let Ok(hash) = hex::decode(head_commit) else {
        return Ok(());
    };

    let Some(eval) = by_id::<EEvaluation, _>(&ctx.db.worker_db, evaluation_id)
        .await
        .context("load evaluation")?
    else {
        return Ok(());
    };
    let Some(commit) = by_id::<ECommit, _>(&ctx.db.worker_db, eval.commit)
        .await
        .context("load evaluation commit")?
    else {
        return Ok(());
    };

    let mut am = commit.into_active_model();
    am.hash = Set(hash);
    am.message = Set(message.to_owned());
    am.author_name = Set(ctx
        .db
        .config
        .pull_requests
        .commit_name
        .clone()
        .unwrap_or_else(|| "Gradient".to_owned()));
    am.update(&ctx.db.worker_db)
        .await
        .context("update evaluation commit")?;

    Ok(())
}

fn input_summary(bumps: &[BumpRow]) -> String {
    bumps
        .iter()
        .map(|b| b.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn default_title(bumps: &[BumpRow]) -> String {
    format!("flake.lock: update {}", input_summary(bumps))
}

fn default_body(bumps: &[BumpRow]) -> String {
    let mut body = String::from("Automated flake.lock update.\n\n");
    for b in bumps {
        let from = b.old_rev.as_deref().map(short_rev).unwrap_or("(new)");
        body.push_str(&format!(
            "- `{}`: {} -> {}\n",
            b.name,
            from,
            short_rev(&b.new_rev)
        ));
    }

    body
}

fn render_template(template: Option<&str>, bumps: &[BumpRow]) -> Option<String> {
    let t = template?;
    let primary = bumps.first().map(|b| b.name.as_str()).unwrap_or("");

    Some(
        t.replace("{input}", primary)
            .replace("{inputs}", &input_summary(bumps))
            .replace("{count}", &bumps.len().to_string()),
    )
}

fn lock_file_path(task_repository: &str) -> String {
    match RepositoryLocation::of(task_repository).flake_dir {
        Some(dir) => format!("{dir}/flake.lock"),
        None => "flake.lock".to_owned(),
    }
}

fn short_rev(rev: &str) -> &str {
    &rev[..rev.len().min(12)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_ident_needs_both_fields() {
        assert_eq!(configured_commit_ident(&None, &None), None);
        assert_eq!(configured_commit_ident(&Some("Bot".into()), &None), None);
        assert_eq!(configured_commit_ident(&None, &Some("b@x".into())), None);
        assert_eq!(
            configured_commit_ident(&Some(String::new()), &Some("b@x".into())),
            None
        );
    }

    #[test]
    fn commit_ident_set_when_both_present() {
        assert_eq!(
            configured_commit_ident(&Some("Bot".into()), &Some("b@x".into())),
            Some(CommitIdent {
                name: "Bot".into(),
                email: "b@x".into()
            })
        );
    }

    #[test]
    fn a_subdirectory_flake_gets_its_lock_committed_there() {
        assert_eq!(lock_file_path("https://h/o/r?dir=nix"), "nix/flake.lock");
        assert_eq!(lock_file_path("https://h/o/r"), "flake.lock");
    }
}
