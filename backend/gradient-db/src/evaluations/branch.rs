/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_types::*;
use sea_orm::sea_query::Query;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, JoinType, QueryFilter, QueryOrder,
    QuerySelect, RelationTrait, Select,
};

fn on_branch(task: TaskId, branch: &str) -> Condition {
    Condition::all()
        .add(CEvaluation::Task.eq(task))
        .add(CEvaluation::Branch.eq(branch))
}

pub(super) fn active() -> Condition {
    let codes: Vec<i32> = EvaluationStatus::ACTIVE
        .iter()
        .copied()
        .map(i32::from)
        .collect();
    Condition::all().add(CEvaluation::Status.is_in(codes))
}

/// Mirrors `uq_evaluation_one_active_per_branch`: active and not concurrent.
pub async fn in_flight_on_branch<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    branch: &str,
) -> Result<Option<MEvaluation>, DbErr> {
    EEvaluation::find()
        .filter(on_branch(task, branch))
        .filter(active())
        .filter(CEvaluation::Concurrent.eq(false))
        .one(db)
        .await
}

pub async fn newest_on_branch<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    branch: &str,
) -> Result<Option<MEvaluation>, DbErr> {
    EEvaluation::find()
        .filter(on_branch(task, branch))
        .order_by_desc(CEvaluation::CreatedAt)
        .order_by_desc(CEvaluation::Id)
        .one(db)
        .await
}

fn evaluations_for_commit_on_branch(
    task: TaskId,
    branch: &str,
    commit_hash: &[u8],
) -> Select<EEvaluation> {
    EEvaluation::find()
        .join(
            JoinType::InnerJoin,
            gradient_entity::evaluation::Relation::Commit.def(),
        )
        .filter(on_branch(task, branch))
        .filter(CCommit::Hash.eq(commit_hash.to_vec()))
}

pub async fn evaluation_for_commit_on_branch<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    branch: &str,
    commit_hash: &[u8],
) -> Result<Option<MEvaluation>, DbErr> {
    evaluations_for_commit_on_branch(task, branch, commit_hash)
        .one(db)
        .await
}

pub async fn is_superseded_by_active_evaluation<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    branch: &str,
    commit_hash: &[u8],
) -> Result<bool, DbErr> {
    let active_replacements = Query::select()
        .column(CEvaluation::Id)
        .from(gradient_entity::evaluation::Entity)
        .cond_where(active())
        .to_owned();
    Ok(evaluations_for_commit_on_branch(task, branch, commit_hash)
        .filter(CEvaluation::SupersededBy.in_subquery(active_replacements))
        .one(db)
        .await?
        .is_some())
}

pub async fn has_newer_unaborted_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: &MEvaluation,
    commit_hash: &[u8],
) -> Result<bool, DbErr> {
    let Some(task) = evaluation.task else {
        return Ok(false);
    };
    Ok(
        evaluations_for_commit_on_branch(task, &evaluation.branch, commit_hash)
            .filter(CEvaluation::Id.gt(evaluation.id))
            .filter(CEvaluation::Wildcard.eq(&evaluation.wildcard))
            .filter(CEvaluation::OnlyEvaluate.eq(evaluation.only_evaluate))
            .filter(CEvaluation::Status.ne(EvaluationStatus::Aborted))
            .one(db)
            .await?
            .is_some(),
    )
}

pub async fn active_on_branch<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    branch: &str,
) -> Result<Vec<MEvaluation>, DbErr> {
    EEvaluation::find()
        .filter(on_branch(task, branch))
        .filter(active())
        .filter(CEvaluation::Kind.ne(EvaluationKind::Sbom))
        .all(db)
        .await
}
