/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::evaluation_message::MessageLevel;
use gradient_types::*;
use sea_orm::{
    ActiveEnum, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, Order,
    QueryFilter, QueryOrder,
};

crate::sql_fn! {
    EVALUATION_MESSAGE_COUNTS_AND_ERROR_TEXT = || format!(
        "SELECT count(*) FILTER (WHERE level = {error}) AS error_count, \
                count(*) FILTER (WHERE level = {warning}) AS warning_count, \
                string_agg(message, E'\\n' ORDER BY created_at, id) \
                    FILTER (WHERE level = {error}) AS error_text \
         FROM evaluation_message WHERE evaluation = $1",
        error = MessageLevel::Error.to_value(),
        warning = MessageLevel::Warning.to_value(),
    ),
        params = [EvaluationId],
        tier = Bulk;
}

#[derive(Debug, PartialEq, Eq, FromQueryResult)]
pub struct EvaluationMessages {
    pub error_count: i64,
    pub warning_count: i64,
    pub error_text: Option<String>,
}

pub async fn evaluation_message_counts_and_error_text<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<EvaluationMessages, DbErr> {
    EvaluationMessages::find_by_statement(
        EVALUATION_MESSAGE_COUNTS_AND_ERROR_TEXT.bind([evaluation.into()]),
    )
    .one(db)
    .await?
    .ok_or_else(|| DbErr::RecordNotFound("evaluation message counts".to_owned()))
}

pub async fn of_evaluation_oldest_first<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Vec<MEvaluationMessage>, DbErr> {
    EEvaluationMessage::find()
        .filter(CEvaluationMessage::Evaluation.eq(evaluation))
        .order_by(CEvaluationMessage::CreatedAt, Order::Asc)
        .all(db)
        .await
}

pub async fn entry_points_of_messages<C: ConnectionTrait>(
    db: &C,
    messages: Vec<EvaluationMessageId>,
) -> Result<Vec<MEntryPointMessage>, DbErr> {
    EEntryPointMessage::find()
        .filter(CEntryPointMessage::Message.is_in(messages))
        .all(db)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::shape::shape;
    use sea_orm::{IntoActiveModel, TransactionTrait};

    #[tokio::test]
    async fn errors_and_warnings_of_one_evaluation_are_counted_and_errors_joined_oldest_first() {
        let evaluations = [(); 3].map(|()| EvaluationId::now_v7());
        let [evaluation, other_evaluation, _] = evaluations;
        let db = evaluations
            .iter()
            .fold(shape(), |shape, id| shape.evaluation(*id))
            .into_database()
            .await;
        let conn = db.connection();
        let start = gradient_types::now();
        let messages = [
            (evaluation, MessageLevel::Error, "second", 2),
            (evaluation, MessageLevel::Error, "first\nwith two lines", 1),
            (evaluation, MessageLevel::Warning, "warning", 0),
            (evaluation, MessageLevel::Notice, "notice", 0),
            (other_evaluation, MessageLevel::Error, "", 0),
        ];
        let txn = conn.begin().await.unwrap();
        for (evaluation, level, message, second) in messages {
            EEvaluationMessage::insert(
                MEvaluationMessage {
                    id: EvaluationMessageId::now_v7(),
                    evaluation,
                    level,
                    message: message.to_owned(),
                    source: None,
                    created_at: start + chrono::Duration::seconds(second),
                }
                .into_active_model(),
            )
            .exec(&txn)
            .await
            .unwrap();
        }
        txn.commit().await.unwrap();

        let mut summaries = Vec::new();
        for id in evaluations {
            summaries.push(
                evaluation_message_counts_and_error_text(&conn, id)
                    .await
                    .unwrap(),
            );
        }
        db.finish().await;

        let expected = |error_count, warning_count, error_text: Option<&str>| EvaluationMessages {
            error_count,
            warning_count,
            error_text: error_text.map(str::to_owned),
        };
        assert_eq!(
            summaries,
            [
                expected(2, 1, Some("first\nwith two lines\nsecond")),
                expected(1, 0, Some("")),
                expected(0, 0, None),
            ]
        );
    }
}
