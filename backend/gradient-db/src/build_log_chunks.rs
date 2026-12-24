/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build_log_chunk::{Column, Entity, Model};
use gradient_types::ids::{BuildAttemptId, ExecJobAttemptId};
use sea_orm::sea_query::SimpleExpr;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LogAttempt {
    BuildAttempt(BuildAttemptId),
    ExecJobAttempt(ExecJobAttemptId),
}

impl From<BuildAttemptId> for LogAttempt {
    fn from(attempt: BuildAttemptId) -> Self {
        Self::BuildAttempt(attempt)
    }
}

impl From<ExecJobAttemptId> for LogAttempt {
    fn from(attempt: ExecJobAttemptId) -> Self {
        Self::ExecJobAttempt(attempt)
    }
}

impl LogAttempt {
    pub fn log_storage_key(self) -> BuildAttemptId {
        match self {
            Self::BuildAttempt(attempt) => attempt,
            Self::ExecJobAttempt(attempt) => crate::exec_jobs::log_key(attempt),
        }
    }

    pub(crate) fn build_log_chunk_condition(self) -> SimpleExpr {
        match self {
            Self::BuildAttempt(attempt) => Column::BuildAttempt.eq(attempt),
            Self::ExecJobAttempt(attempt) => Column::ExecJobAttempt.eq(attempt),
        }
    }
}

pub async fn of_attempt<C: ConnectionTrait>(
    db: &C,
    attempt: impl Into<LogAttempt>,
) -> Result<Vec<Model>, DbErr> {
    Entity::find()
        .filter(attempt.into().build_log_chunk_condition())
        .order_by_asc(Column::ChunkIndex)
        .all(db)
        .await
}

pub async fn by_index<C: ConnectionTrait>(
    db: &C,
    attempt: BuildAttemptId,
    index: i32,
) -> Result<Option<Model>, DbErr> {
    Entity::find()
        .filter(Column::BuildAttempt.eq(attempt))
        .filter(Column::ChunkIndex.eq(index))
        .one(db)
        .await
}
