/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};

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
