/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::ServerInstanceId;

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "server_instance")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: ServerInstanceId,
    pub lock_number: i32,
    pub started_at: NaiveDateTime,
    pub ended_at: Option<NaiveDateTime>,
    pub host_name: String,
    pub version: String,
    pub storage_identity: String,
    pub secrets_fingerprint: String,
    pub state_file_hash: Option<String>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub shared_database_settings: Option<Json>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
