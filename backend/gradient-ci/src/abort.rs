/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! `abort_evaluation` can set the evaluation to `Aborted` and save the evaluation's status report in one transaction. The status at the Git host can leave `pending` with that report. Callers still need `Scheduler::stop_aborted_evaluation`. `AbortKind::Hard` can also stop unneeded shared builds. Running builds continue and fill the cache in `AbortKind::Soft`.

use gradient_db::lookup::by_id;
use gradient_db::status::{
    EvaluationAbortReasonWithUserIdAndReplacementId, change_evaluation_status,
    publish_evaluation_status, store_status_event,
};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::events::EventBus;
use gradient_types::*;
use sea_orm::sea_query::Expr;
use sea_orm::{ConnectionTrait, TransactionSession, TransactionTrait};
use tracing::debug;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortKind {
    Hard,
    Soft,
}

pub async fn abort_evaluation<C>(
    db: &C,
    bus: &EventBus,
    eval_id: EvaluationId,
    kind: AbortKind,
    abort: EvaluationAbortReasonWithUserIdAndReplacementId,
) -> Result<bool, sea_orm::DbErr>
where
    C: ConnectionTrait + TransactionTrait,
{
    let tx = db.begin().await?;
    let Some(aborted) = abort_evaluation_without_report(&tx, eval_id, kind, abort).await? else {
        return Ok(false);
    };
    let status = EvaluationStatus::Aborted;
    store_status_event(&tx, &aborted, status, aborted.updated_at).await?;
    tx.commit().await?;
    publish_evaluation_status(db, bus, &aborted, status).await;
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
    async fn aborting_an_sbom_evaluation_queues_its_result_for_the_releases() {
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building)
            .evaluation_kind(gradient_entity::evaluation::EvaluationKind::Sbom)
            .into_database()
            .await;
        let bus = EventBus::default();
        abort_evaluation(
            &db.connection(),
            &bus,
            evaluation,
            AbortKind::Soft,
            superseded(),
        )
        .await
        .expect("the abort runs");
        let deliveries = db.rows::<gradient_entity::pending_delivery::Entity>().await;
        let [delivery] = &deliveries[..] else {
            panic!("one delivery: {deliveries:?}");
        };
        assert_eq!(delivery.kind, PendingDeliveryKind::FinishReleaseSbom);
        assert_eq!(delivery.key, evaluation.to_string());
        db.finish().await;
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
