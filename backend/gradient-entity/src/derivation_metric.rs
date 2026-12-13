/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::{
    DerivationId, DerivationMetricId, DispatchedJobId, ProjectId, TeamWorkerId,
    WorkerRegistrationId,
};

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "derivation_metric")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: DerivationMetricId,
    pub derivation: DerivationId,
    pub pname: Option<String>,
    pub architecture: String,
    pub closure_size: Option<i64>,
    pub peak_ram_mb: Option<i64>,
    pub cpu_time_ms: Option<i64>,
    pub avg_cpu_pct: Option<f64>,
    pub disk_read_bytes: Option<i64>,
    pub disk_write_bytes: Option<i64>,
    pub oom_killed: bool,
    pub build_time_ms: Option<i64>,
    pub concurrent_builds: Option<i32>,
    pub build_cores: Option<i32>,
    pub cpu_core_score: Option<i32>,
    pub input_pnames: Option<Vec<String>>,
    pub worker_id: String,
    pub worker_registration: Option<WorkerRegistrationId>,
    pub team_worker: Option<TeamWorkerId>,
    pub project: Option<ProjectId>,
    pub required_features: Vec<String>,
    pub prefer_local_build: bool,
    pub output_count: i32,
    pub output_hashes: Vec<String>,
    pub output_nar_bytes: Option<i64>,
    pub dispatched_job: Option<DispatchedJobId>,
    pub upload_ms: Option<i64>,
    pub completed_at: Option<NaiveDateTime>,
    pub cpu_ram_phases: Option<Json>,
    pub created_at: NaiveDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
