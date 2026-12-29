/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::TriggerError;
use super::flake_snapshot::snapshot_flake_input_overrides;
use crate::apply::EvaluationCodeTrust;
use gradient_db::lookup::by_id;
use gradient_db::projects::caches::project_has_writable_cache;
use gradient_db::projects::workers::project_has_eval_capable_worker_registration;
use gradient_entity::evaluation::{EvaluationStatus, WalkMode};
use gradient_types::consts::NULL_TIME;
use gradient_types::input::redact_credentials;
use gradient_types::waiting_reason::WaitingReason;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel,
    QueryFilter, RuntimeErr, sqlx,
};

pub(super) async fn ensure_no_active_evaluation<C: ConnectionTrait>(
    db: &C,
    task_id: TaskId,
    branch: &str,
) -> Result<(), TriggerError> {
    if gradient_db::evaluations::branch::in_flight_on_branch(db, task_id, branch)
        .await?
        .is_some()
    {
        return Err(TriggerError::AlreadyInProgress);
    }

    Ok(())
}

pub(super) async fn link_to_previous<C: ConnectionTrait>(
    db: &C,
    evaluation: &MEvaluation,
) -> Result<(), DbErr> {
    let Some(previous) = evaluation.previous else {
        return Ok(());
    };

    EEvaluation::update_many()
        .col_expr(CEvaluation::Next, Expr::value(evaluation.id))
        .filter(CEvaluation::Id.eq(previous))
        .exec(db)
        .await?;

    Ok(())
}

pub(super) async fn copy_channel_pins<C: ConnectionTrait>(
    db: &C,
    from: EvaluationId,
    to: EvaluationId,
) -> Result<(), DbErr> {
    let pins: Vec<AEvaluationChannelPin> = EEvaluationChannelPin::find()
        .filter(CEvaluationChannelPin::Evaluation.eq(from))
        .all(db)
        .await?
        .into_iter()
        .map(|pin| {
            MEvaluationChannelPin {
                evaluation: to,
                ..pin
            }
            .into_active_model()
        })
        .collect();
    if pins.is_empty() {
        return Ok(());
    }

    EEvaluationChannelPin::insert_many(pins).exec(db).await?;
    Ok(())
}

pub(super) fn fork_repository_url_if_same_host_and_port(
    task: &MTask,
    fork: Option<RepositoryUrl>,
) -> Option<String> {
    let fork = fork?;
    let on_task_host = task
        .repository
        .parse::<RepositoryUrl>()
        .is_ok_and(|repository| {
            repository
                .git_server_host_name()
                .eq_ignore_ascii_case(fork.git_server_host_name())
                && repository.git_server_port() == fork.git_server_port()
        });
    if on_task_host {
        let fork_url = redact_credentials(fork.git_connection_url()).into_owned();
        return Some(match task.repository.split_once('?') {
            Some((_, task_options)) => format!("{fork_url}?{task_options}"),
            None => fork_url,
        });
    }
    tracing::warn!(
        task_id = %task.id,
        fork_host = fork.git_server_host_name(),
        "Ignore the clone URL of a fork on a different host than the task repository."
    );
    None
}

pub(super) fn evaluation_repository_url(
    task: &MTask,
    fork: Option<RepositoryUrl>,
    code_trust: &EvaluationCodeTrust,
) -> String {
    match fork_repository_url_if_same_host_and_port(task, fork) {
        Some(fork_url) => fork_url,
        None if code_trust.allows_project_credentials_and_privileged_actions() => {
            task.repository.clone()
        }
        None => redact_credentials(&task.repository).into_owned(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartedBy {
    User(UserId),
    ApiKey(ApiId),
}

impl StartedBy {
    pub fn from_evaluation(evaluation: &MEvaluation) -> Option<Self> {
        evaluation
            .started_by
            .map(Self::User)
            .or(evaluation.started_by_api_key_id.map(Self::ApiKey))
    }

    pub fn split_started_by(started_by: Option<Self>) -> (Option<UserId>, Option<ApiId>) {
        match started_by {
            Some(Self::User(user)) => (Some(user), None),
            Some(Self::ApiKey(key)) => (None, Some(key)),
            None => (None, None),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullRequestContext {
    pub is_from_fork: bool,
    pub base_branch_name: Option<String>,
    pub skipped_attributes: Vec<String>,
}

#[allow(
    clippy::too_many_arguments,
    reason = "arg-heavy; refactor tracked in #503"
)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn trigger_evaluation<C: ConnectionTrait>(
    db: &C,
    task: &MTask,
    commit_hash: Vec<u8>,
    commit_message: Option<String>,
    author_name: Option<String>,
    trigger: Option<gradient_types::ids::TaskTriggerId>,
    concurrent: bool,
    branch: String,
    repository_override: Option<RepositoryUrl>,
    wildcard_override: Option<String>,
    source_comment: Option<serde_json::Value>,
    started_by: Option<StartedBy>,
    walk_mode: WalkMode,
    commit_was_branch_head: bool,
    code_trust: &EvaluationCodeTrust,
    pull_request: PullRequestContext,
) -> Result<MEvaluation, TriggerError> {
    if !concurrent {
        ensure_no_active_evaluation(db, task.id, &branch).await?;
    }

    let (status, waiting_reason) =
        compute_new_evaluation_initial_status_and_waiting_reason(db, task.project).await?;

    // A dangling `task.last_evaluation` must resolve to `None` before the insert. The
    // `fk-evaluation-previous` foreign key would trip otherwise.
    let previous = match task.last_evaluation {
        Some(prev_id) => by_id::<EEvaluation, _>(db, prev_id).await?.map(|e| e.id),
        None => None,
    };

    let now = gradient_types::now();
    let (started_by, started_by_api_key_id) = StartedBy::split_started_by(started_by);

    let message = commit_message.unwrap_or_default();
    let commit =
        gradient_db::commits::insert_or_update_commit_row_keep_existing_message_if_new_empty(
            db,
            MCommit {
                id: CommitId::now_v7(),
                fetched_at: (!message.is_empty()).then_some(now),
                message,
                hash: commit_hash,
                author_name: author_name.unwrap_or_default(),
                project: Some(task.project),
                ..Default::default()
            },
        )
        .await?;

    let excluded_from_task_status = wildcard_override.is_some()
        || !commit_was_branch_head
        || branch_key::is_unmerged_branch(&branch);
    let aevaluation = MEvaluation {
        id: EvaluationId::now_v7(),
        task: Some(task.id),
        repository: evaluation_repository_url(task, repository_override, code_trust),
        commit: commit.id,
        wildcard: wildcard_override.unwrap_or_else(|| task.wildcard.clone()),
        status,
        waiting_reason: waiting_reason.map(|reason| reason.to_json()),
        allows_project_credentials_and_privileged_actions: code_trust
            .allows_project_credentials_and_privileged_actions(),
        is_from_fork_pull_request: pull_request.is_from_fork,
        pr_base_branch_name: pull_request.base_branch_name,
        skipped_attributes: pull_request.skipped_attributes,
        original_created_at: Some(now),
        previous,
        created_at: now,
        updated_at: now,
        trigger,
        concurrent,
        branch,
        source_comment,
        started_by,
        started_by_api_key_id,
        walk_mode,
        only_evaluate: task.only_evaluate,
        commit_was_branch_head,
        excluded_from_task_status,
        ..Default::default()
    }
    .into_active_model();

    let evaluation = aevaluation
        .insert(db)
        .await
        .map_err(active_evaluation_conflict)?;
    link_to_previous(db, &evaluation).await?;

    snapshot_flake_input_overrides(db, task.id, evaluation.id).await?;

    let mut atask: ATask = task.clone().into();
    atask.last_check_at = Set(*NULL_TIME);
    atask.last_evaluation = Set(Some(evaluation.id));
    if task.force_evaluation && !excluded_from_task_status {
        atask.force_evaluation = Set(false);
    }
    atask.update(db).await?;

    Ok(evaluation)
}

async fn compute_new_evaluation_initial_status_and_waiting_reason<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<(EvaluationStatus, Option<WaitingReason>), DbErr> {
    let waiting_reason = if !project_has_writable_cache(db, project).await? {
        Some(WaitingReason::NoCache)
    } else if !project_has_eval_capable_worker_registration(db, project).await? {
        Some(WaitingReason::workers(Vec::new(), 0, Vec::new()))
    } else {
        None
    };
    let status = match waiting_reason {
        Some(_) => EvaluationStatus::Waiting,
        None => EvaluationStatus::Queued,
    };
    Ok((status, waiting_reason))
}

const ONE_ACTIVE_PER_BRANCH: &str = "uq_evaluation_one_active_per_branch";

pub(super) fn active_evaluation_conflict(err: DbErr) -> TriggerError {
    if violates_one_active_per_branch(&err) {
        TriggerError::AlreadyInProgress
    } else {
        TriggerError::Db(err)
    }
}

fn violates_one_active_per_branch(err: &DbErr) -> bool {
    let (DbErr::Query(RuntimeErr::SqlxError(sqlx_err))
    | DbErr::Exec(RuntimeErr::SqlxError(sqlx_err))) = err
    else {
        return false;
    };
    matches!(
        sqlx_err.as_ref(),
        sqlx::Error::Database(db_err)
            if db_err.is_unique_violation() && db_err.constraint() == Some(ONE_ACTIVE_PER_BRANCH)
    )
}
