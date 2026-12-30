/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, QueryFilter};

pub async fn has_url_override<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<bool, DbErr> {
    Ok(EEvaluationFlakeInputOverride::find()
        .filter(CEvaluationFlakeInputOverride::Evaluation.eq(evaluation))
        .filter(CEvaluationFlakeInputOverride::Url.is_not_null())
        .one(db)
        .await?
        .is_some())
}

pub async fn insert_many<C: ConnectionTrait>(
    db: &C,
    overrides: Vec<MEvaluationFlakeInputOverride>,
) -> Result<(), DbErr> {
    let rows: Vec<AEvaluationFlakeInputOverride> = overrides
        .into_iter()
        .map(IntoActiveModel::into_active_model)
        .collect();
    EEvaluationFlakeInputOverride::insert_many(rows)
        .exec(db)
        .await?;

    Ok(())
}

pub async fn copy_evaluation_input_overrides<C: ConnectionTrait>(
    db: &C,
    from: EvaluationId,
    to: EvaluationId,
) -> Result<(), DbErr> {
    let overrides: Vec<MEvaluationFlakeInputOverride> = EEvaluationFlakeInputOverride::find()
        .filter(CEvaluationFlakeInputOverride::Evaluation.eq(from))
        .all(db)
        .await?
        .into_iter()
        .map(|input_override| MEvaluationFlakeInputOverride {
            id: EvaluationFlakeInputOverrideId::now_v7(),
            evaluation: to,
            ..input_override
        })
        .collect();
    if overrides.is_empty() {
        return Ok(());
    }
    insert_many(db, overrides).await
}
