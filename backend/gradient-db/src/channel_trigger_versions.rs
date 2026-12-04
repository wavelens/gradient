/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::sea_query::OnConflict;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, QueryFilter};

pub async fn get_channel_versions_for_trigger<C: ConnectionTrait>(
    db: &C,
    trigger: TaskTriggerId,
) -> Result<Vec<MChannelTriggerVersion>, DbErr> {
    EChannelTriggerVersion::find()
        .filter(CChannelTriggerVersion::Trigger.eq(trigger))
        .all(db)
        .await
}

pub async fn upsert_channel_versions<C: ConnectionTrait>(
    db: &C,
    versions: Vec<MChannelTriggerVersion>,
) -> Result<(), DbErr> {
    if versions.is_empty() {
        return Ok(());
    }
    EChannelTriggerVersion::insert_many(
        versions.into_iter().map(IntoActiveModel::into_active_model),
    )
    .on_conflict(
        OnConflict::columns([
            CChannelTriggerVersion::Trigger,
            CChannelTriggerVersion::Channel,
        ])
        .update_columns([
            CChannelTriggerVersion::FinalUrl,
            CChannelTriggerVersion::TarballEtag,
            CChannelTriggerVersion::LastModifiedHeader,
        ])
        .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    Ok(())
}
