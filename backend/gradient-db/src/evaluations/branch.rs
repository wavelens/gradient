/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::sbom::not_sbom;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::evaluation_message::MessageLevel;
use gradient_types::*;
use gradient_wire::types::{attr_eval_source, attr_of_eval_source};
use sea_orm::sea_query::{IntoCondition, Query, SimpleExpr};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, JoinType, QueryFilter, QueryOrder,
    QuerySelect, RelationTrait, Select,
};
use std::collections::HashSet;

fn on_branch(task: TaskId, branch: &str) -> Condition {
    Condition::all()
        .add(CEvaluation::Task.eq(task))
        .add(CEvaluation::Branch.eq(branch))
        .add(not_sbom())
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

fn evaluations_for_commit(of_tasks: impl IntoCondition, commit_hash: &[u8]) -> Select<EEvaluation> {
    EEvaluation::find()
        .join(
            JoinType::InnerJoin,
            gradient_entity::evaluation::Relation::Commit.def(),
        )
        .filter(of_tasks)
        .filter(CCommit::Hash.eq(commit_hash.to_vec()))
}

fn evaluations_in_project(project: ProjectId) -> SimpleExpr {
    CEvaluation::Task.in_subquery(
        Query::select()
            .column(CTask::Id)
            .from(gradient_entity::task::Entity)
            .and_where(CTask::Project.eq(project))
            .to_owned(),
    )
}

fn evaluations_for_commit_on_branch(
    task: TaskId,
    branch: &str,
    commit_hash: &[u8],
) -> Select<EEvaluation> {
    evaluations_for_commit(on_branch(task, branch), commit_hash)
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

pub async fn skipped_attributes_not_built_elsewhere<C: ConnectionTrait>(
    db: &C,
    evaluation: &MEvaluation,
    commit_hash: &[u8],
) -> Result<Vec<String>, DbErr> {
    let skipped = &evaluation.skipped_attributes;
    let Some(task) = evaluation.task.filter(|_| !skipped.is_empty()) else {
        return Ok(skipped.clone());
    };
    let others: Vec<EvaluationId> = evaluations_for_commit(CEvaluation::Task.eq(task), commit_hash)
        .filter(CEvaluation::Id.ne(evaluation.id))
        .filter(not_sbom())
        .filter(CEvaluation::OnlyEvaluate.eq(false))
        .filter(CEvaluation::Status.ne(EvaluationStatus::Aborted))
        .all(db)
        .await?
        .into_iter()
        .map(|other| other.id)
        .collect();
    if others.is_empty() {
        return Ok(skipped.clone());
    }

    let entry_points = EEntryPoint::find()
        .filter(CEntryPoint::Evaluation.is_in(others.iter().copied()))
        .filter(CEntryPoint::Eval.is_in(skipped))
        .all(db)
        .await?;
    let failed = EEvaluationMessage::find()
        .filter(CEvaluationMessage::Evaluation.is_in(others))
        .filter(CEvaluationMessage::Level.eq(MessageLevel::Error))
        .filter(CEvaluationMessage::Source.is_in(skipped.iter().map(|attr| attr_eval_source(attr))))
        .all(db)
        .await?;
    let built: HashSet<&str> = entry_points
        .iter()
        .map(|entry| entry.eval.as_str())
        .chain(
            failed
                .iter()
                .filter_map(|message| attr_of_eval_source(message.source.as_deref()?)),
        )
        .collect();
    Ok(skipped
        .iter()
        .filter(|attr| !built.contains(attr.as_str()))
        .cloned()
        .collect())
}

pub async fn has_pr_evaluation_targeting_branch<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    branch_name: &str,
) -> Result<bool, DbErr> {
    Ok(EEvaluation::find()
        .filter(evaluations_in_project(project))
        .filter(CEvaluation::PrBaseBranchName.eq(branch_name))
        .one(db)
        .await?
        .is_some())
}

pub async fn active_on_branch<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    branch: &str,
) -> Result<Vec<MEvaluation>, DbErr> {
    EEvaluation::find()
        .filter(on_branch(task, branch))
        .filter(active())
        .all(db)
        .await
}
