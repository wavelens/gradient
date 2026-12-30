/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::entity::prelude::*;

use crate::ids::{CacheId, ProjectId};

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "manufacturer")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub project: ProjectId,
    #[sea_orm(column_type = "Text", nullable)]
    pub name: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub contact: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub security_contact: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub report_encryption_key: Option<String>,
    pub signing_cache: Option<CacheId>,
    pub managed: bool,
}

impl Model {
    pub fn security_contact_or_contact(&self) -> Option<String> {
        self.security_contact
            .as_ref()
            .or(self.contact.as_ref())
            .cloned()
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::project::Entity",
        from = "Column::Project",
        to = "super::project::Column::Id",
        on_delete = "Cascade"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::cache::Entity",
        from = "Column::SigningCache",
        to = "super::cache::Column::Id",
        on_delete = "SetNull"
    )]
    SigningCache,
}

impl ActiveModelBehavior for ActiveModel {}
