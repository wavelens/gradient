/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::entity::prelude::*;

use crate::ids::{ProjectNixChannelId, TaskTriggerId};

#[derive(Clone, Debug, Default, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "channel_trigger_version")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub trigger: TaskTriggerId,
    #[sea_orm(primary_key, auto_increment = false)]
    pub channel: ProjectNixChannelId,
    #[sea_orm(column_type = "Text")]
    pub final_url: String,
    #[sea_orm(column_type = "Text", nullable)]
    pub tarball_etag: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub last_modified_header: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::task_trigger::Entity",
        from = "Column::Trigger",
        to = "super::task_trigger::Column::Id",
        on_delete = "Cascade"
    )]
    Trigger,
    #[sea_orm(
        belongs_to = "super::project_nix_channel::Entity",
        from = "Column::Channel",
        to = "super::project_nix_channel::Column::Id",
        on_delete = "Cascade"
    )]
    Channel,
}

impl ActiveModelBehavior for ActiveModel {}
