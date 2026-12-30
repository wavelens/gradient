/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;
use std::time::Duration;

use gradient_entity::pending_delivery::PendingDeliveryKind;
use gradient_types::ids::PendingDeliveryId;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DbErr, Value};

use super::pending::{
    NewPendingDelivery, enqueue_after, enqueue_or_increment_revision,
    enqueue_or_increment_revision_many,
};

pub const FAILED_READER_DURATION: Duration = Duration::from_secs(5 * 60);

crate::sql! {
    RESTART_WAITING_DELIVERIES_SQL = "UPDATE pending_delivery SET next_attempt_at = (now() AT TIME ZONE 'UTC') \
         WHERE kind = $1::smallint AND key = ANY($2::text[]) AND claimed_by IS NULL \
           AND delivered_at IS NULL AND failed_at IS NULL AND next_attempt_at > (now() AT TIME ZONE 'UTC')",
        params = [Int(17), Texts("pending-delivery-gate-probe", 1)];

    PENDING_DELIVERY_ENQUEUE_OPEN_QUESTIONS_COUNT = "INSERT INTO pending_delivery (id, kind, key, payload, created_at, next_attempt_at) \
         VALUES ($1, $2::smallint, $3, $4::jsonb, (now() AT TIME ZONE 'UTC'), (now() AT TIME ZONE 'UTC')) \
         ON CONFLICT (kind, key) WHERE delivered_at IS NULL AND failed_at IS NULL \
         DO UPDATE SET revision = pending_delivery.revision + 1, payload = EXCLUDED.payload, attempts = 0, first_failed_at = NULL, \
             next_attempt_at = CASE WHEN pending_delivery.claimed_by IS NULL AND pending_delivery.last_error IS NULL \
                 THEN LEAST(pending_delivery.next_attempt_at, EXCLUDED.next_attempt_at) \
                 ELSE pending_delivery.next_attempt_at END",
        params = [NewUuid, Int(15), Text("pending-delivery-gate-probe"), Text("{}")];
}

pub async fn enqueue_finish_release_sbom<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<(), DbErr> {
    let payload = serde_json::json!({ "evaluation": evaluation });
    db.execute_raw(PENDING_DELIVERY_ENQUEUE_OPEN_QUESTIONS_COUNT.bind([
        Value::Uuid(Some(PendingDeliveryId::now_v7().into_inner())),
        Value::SmallInt(Some(i16::from(PendingDeliveryKind::FinishReleaseSbom))),
        Value::String(Some(evaluation.to_string())),
        Value::String(Some(payload.to_string())),
    ]))
    .await?;

    Ok(())
}

pub async fn enqueue_release_open_question_count<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<(), DbErr> {
    enqueue_after(
        db,
        PendingDeliveryKind::FinishReleaseSbom,
        evaluation.to_string(),
        serde_json::json!({ "evaluation": evaluation }),
        FAILED_READER_DURATION,
    )
    .await
}

pub async fn enqueue_recount_open_questions<C: ConnectionTrait>(
    db: &C,
    evaluations: BTreeSet<EvaluationId>,
) -> Result<(), DbErr> {
    for evaluation in evaluations {
        enqueue_finish_release_sbom(db, evaluation).await?;
    }
    Ok(())
}

pub async fn enqueue_create_releases<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<(), DbErr> {
    enqueue_or_increment_revision(
        db,
        PendingDeliveryKind::CreateReleases,
        evaluation.to_string(),
        serde_json::json!({ "evaluation": evaluation }),
    )
    .await
}

pub async fn enqueue_sign_release_sboms<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<(), DbErr> {
    enqueue_or_increment_revision(
        db,
        PendingDeliveryKind::SignPublishedSboms,
        project.to_string(),
        serde_json::json!({ "project": project }),
    )
    .await
}

pub async fn enqueue_upload_release_sboms<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    releases: &[ProductReleaseId],
) -> Result<(), DbErr> {
    if releases.is_empty() {
        return Ok(());
    }
    let kind = PendingDeliveryKind::UploadPublishedSboms;
    let row = |release: &ProductReleaseId| NewPendingDelivery {
        key: release.to_string(),
        payload: serde_json::json!({ "release": release }),
        event_owner_id: Some(project.into_inner()),
    };
    let rows: Vec<NewPendingDelivery> = releases.iter().map(row).collect();
    let keys: Vec<String> = rows.iter().map(|row| row.key.clone()).collect();
    enqueue_or_increment_revision_many(db, kind, rows).await?;
    db.execute_raw(RESTART_WAITING_DELIVERIES_SQL.bind([i16::from(kind).into(), keys.into()]))
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deliveries::pending::tests::claim_and_mark_due_row;
    use crate::deliveries::pending::{DeliveryLocation, Outcome, claim_due};
    use gradient_entity::pending_delivery;
    use gradient_fixtures::database::TestDatabase;
    use gradient_types::ids::ServerInstanceId;
    use sea_orm::DatabaseConnection;

    #[tokio::test]
    async fn a_new_upload_request_does_not_wait_for_the_retry_of_an_old_one() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let project = ProjectId::now_v7();
        let release = ProductReleaseId::now_v7();
        let queue = async || {
            enqueue_upload_release_sboms(&conn, project, &[release])
                .await
                .expect("the upload is queued");
            let mut rows = db.rows::<pending_delivery::Entity>().await;
            rows.pop().expect("a delivery")
        };
        let first = queue().await;
        assert_eq!(first.event_owner_id, Some(project.into_inner()));
        assert_eq!(first.payload, serde_json::json!({ "release": release }));

        let later = "UPDATE pending_delivery SET next_attempt_at = (now() AT TIME ZONE 'UTC') + interval '900 s'";
        db.execute(later).await;
        let restarted = queue().await;
        assert_eq!(restarted.revision, first.revision + 1);
        assert!(restarted.next_attempt_at < now() + chrono::Duration::seconds(60));

        let server = uuid::Uuid::now_v7();
        db.execute(&format!("{later}, claimed_by = '{server}'"))
            .await;
        let running = queue().await;
        assert!(running.next_attempt_at > now() + chrono::Duration::seconds(60));
        db.finish().await;
    }

    async fn queue_change(db: &DatabaseConnection, evaluation: EvaluationId) {
        enqueue_finish_release_sbom(db, evaluation)
            .await
            .expect("the count is queued");
    }

    async fn claimed_revisions(db: &DatabaseConnection) -> Vec<i32> {
        let internal = DeliveryLocation::Internal;
        claim_due(db, internal, 8, ServerInstanceId::now_v7())
            .await
            .expect("claim_due leases due deliveries")
            .iter()
            .map(|row| row.revision)
            .collect()
    }

    async fn stored_row(db: &TestDatabase) -> pending_delivery::Model {
        let rows = db.rows::<pending_delivery::Entity>().await;
        let [row] = <[_; 1]>::try_from(rows).expect("one count is stored");
        row
    }

    #[tokio::test]
    async fn a_change_makes_a_count_that_waits_five_minutes_due_at_once() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let evaluation = EvaluationId::now_v7();
        enqueue_release_open_question_count(&conn, evaluation)
            .await
            .expect("the later count is queued");
        assert!(claimed_revisions(&conn).await.is_empty());

        queue_change(&conn, evaluation).await;

        assert_eq!(claimed_revisions(&conn).await, [1]);
        db.finish().await;
    }

    #[tokio::test]
    async fn a_change_makes_a_count_that_waits_for_a_lock_file_reader_due_at_once() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let evaluation = EvaluationId::now_v7();
        queue_change(&conn, evaluation).await;
        claim_and_mark_due_row(&conn, Outcome::Retry("the merge failed".into())).await;
        db.execute("UPDATE pending_delivery SET next_attempt_at = created_at")
            .await;
        claim_and_mark_due_row(&conn, Outcome::WaitingForLockReader).await;
        let waiting = stored_row(&db).await;
        assert_eq!((waiting.attempts, waiting.failed_at), (2, None));
        assert!(waiting.first_failed_at.is_some());
        assert!(claimed_revisions(&conn).await.is_empty());

        queue_change(&conn, evaluation).await;

        assert_eq!(claimed_revisions(&conn).await, [1]);
        db.finish().await;
    }

    #[tokio::test]
    async fn a_failed_count_keeps_its_delay_after_changes() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let evaluation = EvaluationId::now_v7();
        queue_change(&conn, evaluation).await;
        claim_and_mark_due_row(&conn, Outcome::Retry("the merge failed".into())).await;
        let failed = stored_row(&db).await;

        for revision in [1, 2] {
            queue_change(&conn, evaluation).await;
            let changed = stored_row(&db).await;
            assert_eq!(changed.revision, revision);
            assert_eq!(changed.next_attempt_at, failed.next_attempt_at);
        }

        assert!(claimed_revisions(&conn).await.is_empty());
        db.finish().await;
    }

    #[tokio::test]
    async fn a_change_does_not_start_a_count_twice_while_it_runs() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let evaluation = EvaluationId::now_v7();
        queue_change(&conn, evaluation).await;
        assert_eq!(claimed_revisions(&conn).await, [0]);
        let running = stored_row(&db).await;

        queue_change(&conn, evaluation).await;

        assert_eq!(
            stored_row(&db).await.next_attempt_at,
            running.next_attempt_at
        );
        assert!(claimed_revisions(&conn).await.is_empty());
        db.finish().await;
    }

    #[tokio::test]
    async fn a_change_keeps_the_place_of_a_count_that_is_already_due() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let evaluation = EvaluationId::now_v7();
        queue_change(&conn, evaluation).await;
        db.execute(
            "UPDATE pending_delivery SET next_attempt_at = next_attempt_at - interval '1 minute'",
        )
        .await;
        let due = stored_row(&db).await;

        queue_change(&conn, evaluation).await;

        assert_eq!(stored_row(&db).await.next_attempt_at, due.next_attempt_at);
        db.finish().await;
    }
}
