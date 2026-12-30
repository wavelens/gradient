/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::{DerivationId, ProjectId};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "derivation_read_state")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub project: ProjectId,
    #[sea_orm(primary_key, auto_increment = false)]
    pub derivation: DerivationId,
    pub readable: bool,
    /// Time of the last final result. All evaluations created before it use the result. Only newer evaluations read an unreadable derivation file again. Storage errors do not change it.
    pub last_read_result_at: Option<NaiveDateTime>,
    pub first_read_error_at: Option<NaiveDateTime>,
    pub last_read_error_at: Option<NaiveDateTime>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::project::Entity",
        from = "Column::Project",
        to = "super::project::Column::Id"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::derivation::Entity",
        from = "Column::Derivation",
        to = "super::derivation::Column::Id"
    )]
    Derivation,
}

impl ActiveModelBehavior for ActiveModel {}
