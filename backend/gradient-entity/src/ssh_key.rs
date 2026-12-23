/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::ids::{ProjectId, SshKeyId, UserId};
use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "ssh_key")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: SshKeyId,
    pub owned_by: Option<UserId>,
    pub owned_by_project: Option<ProjectId>,
    pub name: String,
    pub public_key: String,
    #[sea_orm(unique)]
    pub fingerprint: String,
    pub permission: Option<i64>,
    pub created_at: NaiveDateTime,
    pub last_used_at: Option<NaiveDateTime>,
    pub created_by: Option<UserId>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::user::Entity",
        from = "Column::OwnedBy",
        to = "super::user::Column::Id",
        on_delete = "Cascade"
    )]
    OwnedBy,
    #[sea_orm(
        belongs_to = "super::project::Entity",
        from = "Column::OwnedByProject",
        to = "super::project::Column::Id",
        on_delete = "Cascade"
    )]
    OwnedByProject,
}

impl ActiveModelBehavior for ActiveModel {}

impl From<Model> for gradient_api_types::SshKeyInfo {
    fn from(key: Model) -> Self {
        Self {
            id: key.id,
            name: key.name,
            fingerprint: key.fingerprint,
            created_at: key.created_at,
            last_used_at: key.last_used_at,
        }
    }
}
