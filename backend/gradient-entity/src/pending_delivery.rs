/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use num_enum::{IntoPrimitive, TryFromPrimitive};
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::{PendingDeliveryId, ServerInstanceId};

#[repr(i16)]
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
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
pub enum PendingDeliveryKind {
    #[sea_orm(num_value = 2)]
    LogFinalize = 2,
    #[sea_orm(num_value = 3)]
    ActionDelivery = 3,
    #[default]
    #[sea_orm(num_value = 4)]
    Event = 4,
    #[sea_orm(num_value = 5)]
    WebhookDelivery = 5,
    #[sea_orm(num_value = 6)]
    TriggerFire = 6,
    #[sea_orm(num_value = 7)]
    EvalCacheCompact = 7,
    #[sea_orm(num_value = 8)]
    TaskEventCommitStatusPost = 8,
    #[sea_orm(num_value = 9)]
    CommitStatusCheckDelivery = 9,
    #[sea_orm(num_value = 10)]
    ChannelAdvance = 10,
    #[sea_orm(num_value = 11)]
    PullRequestSummaryDelivery = 11,
    #[sea_orm(num_value = 12)]
    SourceCommentReactionDelivery = 12,
    #[sea_orm(num_value = 13)]
    LearnedResultsUpdate = 13,
    #[sea_orm(num_value = 14)]
    CreateReleases = 14,
    #[sea_orm(num_value = 15)]
    FinishReleaseSbom = 15,
    #[sea_orm(num_value = 16)]
    SignPublishedSboms = 16,
    #[sea_orm(num_value = 17)]
    UploadPublishedSboms = 17,
    #[sea_orm(num_value = 18)]
    PullRequestCommentDelivery = 18,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryLocation {
    Internal,
    ExternalDelivery,
}

impl PendingDeliveryKind {
    pub fn delivery_location(self) -> DeliveryLocation {
        match self {
            Self::ActionDelivery
            | Self::WebhookDelivery
            | Self::CommitStatusCheckDelivery
            | Self::PullRequestSummaryDelivery
            | Self::SourceCommentReactionDelivery
            | Self::LearnedResultsUpdate
            | Self::UploadPublishedSboms
            | Self::PullRequestCommentDelivery => DeliveryLocation::ExternalDelivery,
            Self::LogFinalize
            | Self::Event
            | Self::TriggerFire
            | Self::EvalCacheCompact
            | Self::TaskEventCommitStatusPost
            | Self::ChannelAdvance
            | Self::CreateReleases
            | Self::FinishReleaseSbom
            | Self::SignPublishedSboms => DeliveryLocation::Internal,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "pending_delivery")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: PendingDeliveryId,
    pub kind: PendingDeliveryKind,
    #[sea_orm(column_type = "Text")]
    pub key: String,
    pub payload: Json,
    pub created_at: NaiveDateTime,
    pub attempts: i32,
    pub next_attempt_at: NaiveDateTime,
    pub delivered_at: Option<NaiveDateTime>,
    pub first_failed_at: Option<NaiveDateTime>,
    pub failed_at: Option<NaiveDateTime>,
    #[sea_orm(column_type = "Text", nullable)]
    pub last_error: Option<String>,
    pub revision: i32,
    pub claimed_by: Option<ServerInstanceId>,
    pub event_owner_id: Option<Uuid>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
