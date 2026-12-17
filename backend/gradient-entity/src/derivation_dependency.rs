/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::DerivationId;

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "derivation_dependency")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub derivation: DerivationId,
    #[sea_orm(primary_key, auto_increment = false)]
    pub dependency: DerivationId,
    pub dependency_outputs: Option<Vec<String>>,
}

#[derive(Copy, Clone, Debug, EnumIter)]
pub enum Relation {
    Derivation,
    Dependency,
}

impl RelationTrait for Relation {
    fn def(&self) -> RelationDef {
        match self {
            Self::Derivation => Entity::belongs_to(super::derivation::Entity)
                .from(Column::Derivation)
                .to(super::derivation::Column::Id)
                .into(),
            Self::Dependency => Entity::belongs_to(super::derivation::Entity)
                .from(Column::Dependency)
                .to(super::derivation::Column::Id)
                .into(),
        }
    }
}

impl ActiveModelBehavior for ActiveModel {}

impl From<Model> for gradient_api_types::ClosureEdge {
    fn from(edge: Model) -> Self {
        Self {
            source: edge.dependency.to_string(),
            target: edge.derivation.to_string(),
        }
    }
}

impl From<Model> for gradient_api_types::DependencyEdge {
    fn from(edge: Model) -> Self {
        Self {
            source: edge.dependency,
            target: edge.derivation,
        }
    }
}
