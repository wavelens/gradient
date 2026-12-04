/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;

use crate::ids::{ChannelUpdateId, EvaluationId, TaskId};

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "channel_update")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ChannelUpdateId,
    pub task: TaskId,
    pub evaluation: Option<EvaluationId>,
    pub commit_hash: Vec<u8>,
    pub advanced_at: NaiveDateTime,
    pub evaluation_created_at: NaiveDateTime,
    #[sea_orm(column_type = "Text", nullable)]
    pub tarball: Option<String>,
    pub has_default_nix: bool,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::task::Entity",
        from = "Column::Task",
        to = "super::task::Column::Id",
        on_delete = "Cascade"
    )]
    Task,
    #[sea_orm(
        belongs_to = "super::evaluation::Entity",
        from = "Column::Evaluation",
        to = "super::evaluation::Column::Id",
        on_delete = "SetNull"
    )]
    Evaluation,
}

impl Related<super::task::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Task.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
