/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! A call to `abort_evaluation` can set an evaluation to `Aborted` and write the aborted status
//! report on the same connection. The git host status can leave `pending` in the same
//! transaction. Callers still need `Scheduler::stop_aborted_evaluation`. The `AbortKind::Hard`
//! case can also stop unneeded shared builds. Running builds continue and fill the cache in the
//! `AbortKind::Soft` case.

use gradient_db::lookup::by_id;
use gradient_db::status::{
    EvaluationAbortReasonWithUserIdAndReplacementId, change_evaluation_status,
    report_evaluation_status,
};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::events::EventBus;
use gradient_types::*;
use sea_orm::ConnectionTrait;
use sea_orm::sea_query::Expr;
use tracing::debug;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortKind {
    Hard,
    Soft,
}

pub async fn abort_evaluation<C: ConnectionTrait>(
    db: &C,
    bus: &EventBus,
    eval_id: EvaluationId,
    kind: AbortKind,
    abort: EvaluationAbortReasonWithUserIdAndReplacementId,
) -> Result<bool, sea_orm::DbErr> {
    let Some(aborted) = abort_evaluation_without_report(db, eval_id, kind, abort).await? else {
        return Ok(false);
    };
    report_evaluation_status(
        db,
        bus,
        &aborted,
        EvaluationStatus::Aborted,
        aborted.updated_at,
    )
    .await?;
    Ok(true)
}

pub async fn abort_evaluation_without_report<C: ConnectionTrait>(
    db: &C,
    eval_id: EvaluationId,
    kind: AbortKind,
    abort: EvaluationAbortReasonWithUserIdAndReplacementId,
) -> Result<Option<MEvaluation>, sea_orm::DbErr> {
    let Some(eval) = by_id::<EEvaluation, _>(db, eval_id).await? else {
        return Ok(None);
    };
    if !eval.status.is_active() {
        return Ok(None);
    }

    let finished = |update: sea_orm::UpdateMany<EEvaluation>| {
        abort.columns(
            update
                .col_expr(CEvaluation::FinishedAt, Expr::value(now()))
                .col_expr(
                    CEvaluation::WaitingReason,
                    Expr::value(None::<serde_json::Value>),
                ),
        )
    };
    let aborted = change_evaluation_status(db, eval_id, EvaluationStatus::ABORT, finished).await?;
    if aborted.is_some() {
        debug!(evaluation_id = %eval_id, ?kind, "evaluation marked aborted");
    }
    Ok(aborted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::pending_delivery::PendingDeliveryKind;
    use gradient_fixtures::mock::mock_db;
    use gradient_fixtures::shape::shape;
    use gradient_types::events::Event;
    use gradient_types::events::evaluation::Phase;

    fn superseded() -> EvaluationAbortReasonWithUserIdAndReplacementId {
        EvaluationAbortReasonWithUserIdAndReplacementId::superseded(None)
    }

    fn make_eval(status: EvaluationStatus) -> gradient_entity::evaluation::Model {
        gradient_entity::evaluation::Model {
            id: EvaluationId::now_v7(),
            commit: CommitId::nil(),
            wildcard: "*".into(),
            status,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn abort_terminal_eval_is_noop() {
        let eval = make_eval(EvaluationStatus::Completed);
        let db = mock_db()
            .append_query_results([vec![eval.clone()]])
            .into_connection();
        let aborted = abort_evaluation(
            &db,
            &EventBus::default(),
            eval.id,
            AbortKind::Hard,
            superseded(),
        )
        .await
        .unwrap();
        assert!(!aborted, "a terminal evaluation is left alone");
    }

    fn aborted_reports_of(
        deliveries: &[gradient_entity::pending_delivery::Model],
        evaluation: EvaluationId,
    ) -> usize {
        deliveries
            .iter()
            .filter(|row| row.kind == PendingDeliveryKind::Event)
            .filter_map(|row| serde_json::from_value::<Event>(row.payload.clone()).ok())
            .filter(|event| {
                matches!(event, Event::EvaluationReported(reported)
                    if reported.evaluation_id == evaluation && reported.phase == Phase::Aborted)
            })
            .count()
    }

    #[tokio::test]
    async fn aborting_records_the_aborted_status_report_once() {
        for (status, kind) in [
            (EvaluationStatus::Queued, AbortKind::Hard),
            (EvaluationStatus::Building, AbortKind::Soft),
        ] {
            let evaluation = EvaluationId::now_v7();
            let db = shape()
                .evaluation(evaluation)
                .evaluation_status(status)
                .into_database()
                .await;
            let bus = EventBus::default();
            let mut published = bus.subscribe();

            let first = abort_evaluation(&db.connection(), &bus, evaluation, kind, superseded())
                .await
                .expect("the abort runs");
            let second = abort_evaluation(&db.connection(), &bus, evaluation, kind, superseded())
                .await
                .expect("the abort runs");

            let deliveries = db.rows::<gradient_entity::pending_delivery::Entity>().await;
            let phase_events = db
                .rows::<gradient_entity::phase_event::Entity>()
                .await
                .into_iter()
                .filter(|row| {
                    row.subject_id == evaluation.into_inner()
                        && row.phase == i16::from(EvaluationStatus::Aborted)
                })
                .count();
            let envelope = published.try_recv().expect("the abort is published");
            db.finish().await;

            assert_eq!((first, second), (true, false), "{status:?}");
            assert_eq!(aborted_reports_of(&deliveries, evaluation), 1, "{status:?}");
            assert_eq!(phase_events, 1, "{status:?}");
            assert!(
                matches!(&envelope.event, Event::EvaluationReported(reported)
                    if reported.evaluation_id == evaluation && reported.phase == Phase::Aborted),
                "{status:?}"
            );
            assert!(published.try_recv().is_err(), "{status:?}");
        }
    }
}
