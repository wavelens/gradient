/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, IntoActiveModel,
    QueryFilter, QueryOrder,
};

crate::sql! {
    NEWEST_TRUSTED_CHANNEL_TARBALL_SQL = concat!("SELECT channel.project, newest.name, newest.url, \
            newest.locked_url, newest.nar_hash, newest.last_modified \
         FROM project_nix_channel channel \
         CROSS JOIN LATERAL ( \
            SELECT pin.* FROM task \
            JOIN evaluation ev ON ev.task = task.id \
            JOIN evaluation_channel_pin pin ON pin.evaluation = ev.id AND pin.name = channel.name \
            WHERE task.project = channel.project \
              AND ev.allows_project_credentials_and_privileged_actions \
              AND ", crate::exclude_sbom_evaluations!("ev"), " \
            ORDER BY ev.created_at DESC, ev.id DESC LIMIT 1) newest \
         WHERE channel.project = ANY($1::uuid[])"),
        params = [ProjectIds(8)];
}

#[derive(Debug, FromQueryResult)]
pub struct TrustedChannelPin {
    pub project: ProjectId,
    pub name: String,
    pub url: String,
    pub locked_url: String,
    pub nar_hash: String,
    pub last_modified: i64,
}

pub async fn list_newest_pins_for_projects<C: ConnectionTrait>(
    db: &C,
    projects: &[ProjectId],
) -> Result<Vec<TrustedChannelPin>, DbErr> {
    if projects.is_empty() {
        return Ok(Vec::new());
    }
    TrustedChannelPin::find_by_statement(
        NEWEST_TRUSTED_CHANNEL_TARBALL_SQL.bind([projects.to_vec().into()]),
    )
    .all(db)
    .await
}

pub async fn list<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Vec<MEvaluationChannelPin>, DbErr> {
    EEvaluationChannelPin::find()
        .filter(CEvaluationChannelPin::Evaluation.eq(evaluation))
        .order_by_asc(CEvaluationChannelPin::Name)
        .all(db)
        .await
}

pub async fn copy_channel_pins<C: ConnectionTrait>(
    db: &C,
    from: EvaluationId,
    to: EvaluationId,
) -> Result<(), DbErr> {
    let pins: Vec<AEvaluationChannelPin> = EEvaluationChannelPin::find()
        .filter(CEvaluationChannelPin::Evaluation.eq(from))
        .all(db)
        .await?
        .into_iter()
        .map(|pin| {
            MEvaluationChannelPin {
                evaluation: to,
                ..pin
            }
            .into_active_model()
        })
        .collect();
    if pins.is_empty() {
        return Ok(());
    }

    EEvaluationChannelPin::insert_many(pins).exec(db).await?;
    Ok(())
}
