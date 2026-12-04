/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::evaluation_hold::{
    Column as CEvaluationHold, Entity as EEvaluationHold, Model as MEvaluationHold,
};
use gradient_entity::ids::{EvaluationId, ServerInstanceId};
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter,
};

pub(crate) async fn insert_evaluation_hold_ignore_existing<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    server_instance: ServerInstanceId,
) -> Result<(), DbErr> {
    let row = MEvaluationHold {
        evaluation,
        server_instance,
        created_at: gradient_types::now(),
    };
    EEvaluationHold::insert(row.into_active_model())
        .on_conflict(
            OnConflict::columns([CEvaluationHold::Evaluation, CEvaluationHold::ServerInstance])
                .do_nothing()
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    Ok(())
}

pub(crate) async fn delete_evaluation_hold<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    server_instance: ServerInstanceId,
) -> Result<(), DbErr> {
    EEvaluationHold::delete_many()
        .filter(CEvaluationHold::Evaluation.eq(evaluation))
        .filter(CEvaluationHold::ServerInstance.eq(server_instance))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn other_instance_holds_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    own: ServerInstanceId,
) -> Result<bool, DbErr> {
    Ok(EEvaluationHold::find()
        .filter(CEvaluationHold::Evaluation.eq(evaluation))
        .filter(CEvaluationHold::ServerInstance.ne(own))
        .count(db)
        .await?
        > 0)
}

pub async fn delete_for_instance<C: ConnectionTrait>(
    db: &C,
    server_instance: ServerInstanceId,
) -> Result<u64, DbErr> {
    Ok(EEvaluationHold::delete_many()
        .filter(CEvaluationHold::ServerInstance.eq(server_instance))
        .exec(db)
        .await?
        .rows_affected)
}
