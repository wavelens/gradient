/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::branch::active;
use gradient_entity::evaluation::{EvaluationKind, WalkMode};
use gradient_types::branch_key::NO_BRANCH;
use gradient_types::*;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, JoinType, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, RelationTrait, Select,
};

pub const MAX_ACTIVE_COMMIT_RUNS_PER_TASK: u64 = 50;

fn select_unfinished_commit_evaluations(task: TaskId) -> Select<EEvaluation> {
    EEvaluation::find()
        .filter(CEvaluation::Task.eq(task))
        .filter(CEvaluation::Branch.eq(NO_BRANCH))
        .filter(CEvaluation::Kind.eq(EvaluationKind::Normal))
        .filter(active())
}

pub async fn count_unfinished_requested_commit_evaluations<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<u64, DbErr> {
    select_unfinished_commit_evaluations(task).count(db).await
}

pub async fn find_unfinished_evaluation_for_same_wildcard_walk_mode<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    commit_hash: &[u8],
    wildcard: &str,
    walk_mode: WalkMode,
) -> Result<Option<MEvaluation>, DbErr> {
    select_unfinished_commit_evaluations(task)
        .join(
            JoinType::InnerJoin,
            gradient_entity::evaluation::Relation::Commit.def(),
        )
        .filter(CCommit::Hash.eq(commit_hash.to_vec()))
        .filter(CEvaluation::Wildcard.eq(wildcard))
        .filter(CEvaluation::WalkMode.eq(walk_mode))
        .order_by_desc(CEvaluation::Id)
        .one(db)
        .await
}
