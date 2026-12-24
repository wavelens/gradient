/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::{DurationRound, NaiveDateTime, NaiveTime, TimeDelta, Weekday};
use num_enum::{IntoPrimitive, TryFromPrimitive};
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::MetricRollupId;

#[repr(i16)]
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Hash,
    DeriveActiveEnum,
    EnumIter,
    Deserialize,
    Serialize,
    IntoPrimitive,
    TryFromPrimitive,
)]
#[sea_orm(rs_type = "i16", db_type = "SmallInteger")]
#[serde(rename_all = "snake_case")]
pub enum RollupGranularity {
    #[default]
    #[sea_orm(num_value = 0)]
    Minute = 0,
    #[sea_orm(num_value = 1)]
    Hour = 1,
    #[sea_orm(num_value = 2)]
    Day = 2,
    #[sea_orm(num_value = 3)]
    Week = 3,
}

impl RollupGranularity {
    pub const fn trunc_unit(self) -> &'static str {
        match self {
            Self::Minute => "minute",
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
        }
    }

    pub fn bucket_length(self) -> TimeDelta {
        match self {
            Self::Minute => TimeDelta::minutes(1),
            Self::Hour => TimeDelta::hours(1),
            Self::Day => TimeDelta::days(1),
            Self::Week => TimeDelta::weeks(1),
        }
    }

    pub fn bucket_start(self, at: NaiveDateTime) -> NaiveDateTime {
        match self {
            Self::Week => at
                .date()
                .week(Weekday::Mon)
                .first_day()
                .and_time(NaiveTime::MIN),
            _ => at.duration_trunc(self.bucket_length()).unwrap_or(at),
        }
    }

    pub fn from_trunc_unit(unit: &str) -> Option<Self> {
        match unit {
            "minute" => Some(Self::Minute),
            "hour" => Some(Self::Hour),
            "day" => Some(Self::Day),
            "week" => Some(Self::Week),
            _ => None,
        }
    }

    pub fn from_query_param(param: Option<&str>) -> Self {
        param.and_then(Self::from_trunc_unit).unwrap_or(Self::Day)
    }
}

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "metric_rollup")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: MetricRollupId,
    pub metric: String,
    pub granularity: RollupGranularity,
    pub bucket_start: NaiveDateTime,
    pub scope: Json,
    pub scope_hash: i64,
    pub count: i64,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
    pub sum_sq: f64,
    pub histogram: Option<Json>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
