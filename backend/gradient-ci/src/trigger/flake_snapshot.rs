/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, QueryFilter,
};

pub(super) async fn copy_evaluation_input_overrides<C: ConnectionTrait>(
    db: &C,
    from: EvaluationId,
    to: EvaluationId,
) -> Result<(), sea_orm::DbErr> {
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
    gradient_db::evaluations::flake_input_overrides::insert_many(db, overrides).await
}

pub(super) async fn snapshot_flake_input_overrides<C: ConnectionTrait>(
    txn: &C,
    task_id: gradient_entity::ids::TaskId,
    evaluation_id: gradient_entity::ids::EvaluationId,
) -> Result<(), sea_orm::DbErr> {
    let rows = ETaskFlakeInputOverride::find()
        .filter(CTaskFlakeInputOverride::Task.eq(task_id))
        .all(txn)
        .await?;

    for r in rows {
        let am = MEvaluationFlakeInputOverride {
            id: EvaluationFlakeInputOverrideId::now_v7(),
            evaluation: evaluation_id,
            input_name: r.input_name,
            url: r.url,
        }
        .into_active_model();

        am.insert(txn).await?;
    }
    Ok(())
}
