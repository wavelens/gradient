/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_types::*;
use sea_orm::{ActiveModelTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel};

crate::sql_fn! {
    ACTIVE_SBOM_EVALUATION_IDS_SQL = || format!(
        "SELECT id FROM evaluation WHERE kind = {sbom} AND status IN ({active})",
        sbom = i32::from(EvaluationKind::Sbom),
        active = crate::sql::status::eval_in(&EvaluationStatus::ACTIVE),
    ),
        params = [];
}

pub async fn active_evaluation_ids<C: ConnectionTrait>(db: &C) -> Result<Vec<EvaluationId>, DbErr> {
    db.query_all_raw(ACTIVE_SBOM_EVALUATION_IDS_SQL.stmt())
        .await?
        .iter()
        .map(|row| row.try_get::<uuid::Uuid>("", "id").map(EvaluationId::new))
        .collect()
}

pub async fn start_sbom_evaluation<C: ConnectionTrait>(
    db: &C,
    source: EvaluationId,
) -> Result<EvaluationId, DbErr> {
    let source = EEvaluation::find_by_id(source)
        .one(db)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound(format!("evaluation {source}")))?;
    let now = gradient_types::now();
    let evaluation = MEvaluation {
        id: EvaluationId::now_v7(),
        task: source.task,
        repository: source.repository,
        commit: source.commit,
        base_repository: source.base_repository,
        base_commit_hash: source.base_commit_hash,
        wildcard: source.wildcard,
        branch: source.branch,
        flake_source: source.flake_source,
        concurrent: true,
        status: EvaluationStatus::Building,
        kind: EvaluationKind::Sbom,
        excluded_from_task_status: true,
        previous: Some(source.id),
        created_at: now,
        updated_at: now,
        building_started_at: Some(now),
        ..Default::default()
    }
    .into_active_model()
    .insert(db)
    .await?;
    Ok(evaluation.id)
}
