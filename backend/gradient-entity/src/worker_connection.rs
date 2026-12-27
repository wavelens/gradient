/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use num_enum::{IntoPrimitive, TryFromPrimitive};
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::{ServerInstanceId, WorkerConnectionId};

#[repr(i16)]
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    DeriveActiveEnum,
    EnumIter,
    Deserialize,
    Serialize,
    IntoPrimitive,
    TryFromPrimitive,
)]
#[sea_orm(rs_type = "i16", db_type = "SmallInteger")]
#[serde(rename_all = "snake_case")]
pub enum ConnectionCloseReason {
    #[sea_orm(num_value = 0)]
    Disconnected = 0,
    #[sea_orm(num_value = 1)]
    Moved = 1,
    #[sea_orm(num_value = 2)]
    ServerEnded = 2,
    #[sea_orm(num_value = 3)]
    ProxyRemovedWorker = 3,
}

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "worker_connection")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: WorkerConnectionId,
    pub worker_id: String,
    pub connected_at: NaiveDateTime,
    pub disconnected_at: Option<NaiveDateTime>,
    pub capabilities: Json,
    pub reason: Option<ConnectionCloseReason>,
    pub server_instance: Option<ServerInstanceId>,
    pub jobs_held_until: Option<NaiveDateTime>,
    pub recheck_access_at: Option<NaiveDateTime>,
    pub live_state: Option<Json>,
    pub proxy_worker_id: Option<String>,
    pub display_name: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

impl From<Model> for gradient_api_types::WorkerConnectionEntry {
    fn from(connection: Model) -> Self {
        Self {
            connected_at: connection.connected_at,
            disconnected_at: connection.disconnected_at,
        }
    }
}
