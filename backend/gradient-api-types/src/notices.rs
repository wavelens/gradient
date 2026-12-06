/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::*;

use serde::{Deserialize, Serialize};

#[repr(i16)]
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Deserialize,
    Serialize,
    utoipa::ToSchema,
)]
#[cfg_attr(
    feature = "server-only-sea-orm-and-trait-derives",
    derive(
        sea_orm::DeriveActiveEnum,
        sea_orm::EnumIter,
        num_enum::IntoPrimitive,
        num_enum::TryFromPrimitive
    )
)]
#[cfg_attr(
    feature = "server-only-sea-orm-and-trait-derives",
    sea_orm(rs_type = "i16", db_type = "SmallInteger")
)]
#[serde(rename_all = "snake_case")]
pub enum NoticeSeverity {
    #[default]
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 0)
    )]
    Info = 0,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 1)
    )]
    Warning = 1,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 2)
    )]
    Urgent = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NoticeScope {
    Server,
    Project,
    Cache,
}

#[derive(Deserialize, Serialize, Debug, utoipa::ToSchema)]
pub struct CreateNoticeRequest {
    pub level: NoticeSeverity,
    pub title: String,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_from: Option<chrono::NaiveDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_until: Option<chrono::NaiveDateTime>,
}

#[derive(Deserialize, Serialize, Debug, Default, utoipa::ToSchema)]
pub struct NoticePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<NoticeSeverity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_from: Option<chrono::NaiveDateTime>,
    /// To keep the end time, omit the field. To show the notice with no end time, send null.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub show_until: Option<Option<chrono::NaiveDateTime>>,
}

#[derive(Deserialize, Serialize, Debug, utoipa::ToSchema)]
pub struct NoticeResponse {
    pub id: NoticeId,
    pub scope: NoticeScope,
    pub level: NoticeSeverity,
    pub title: String,
    pub message: String,
    pub show_from: chrono::NaiveDateTime,
    pub show_until: Option<chrono::NaiveDateTime>,
    pub created_by: Option<String>,
    pub created_at: chrono::NaiveDateTime,
    pub updated_at: chrono::NaiveDateTime,
}
