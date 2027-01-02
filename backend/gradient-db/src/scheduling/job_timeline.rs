/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_entity::dispatched_job::{
    DispatchedJobOutcome, Entity as EDispatchedJob, Model as MDispatchedJob,
};
use gradient_entity::dispatched_job_phase::Model as MDispatchedJobPhase;
use gradient_entity::ids::DispatchedJobId;
use gradient_wire::types::JobPhase;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, TransactionTrait, Value};
use uuid::Uuid;

crate::sql! {
    WRITE_FINISHED_TIMELINES_CLOSE_ROWS = concat!(r#"
UPDATE dispatched_job dj
SET finished_at = v.received_at, outcome = v.outcome, worker_elapsed_ms = v.worker_elapsed_ms
FROM unnest($1::uuid[], $2::timestamp[], $3::smallint[], $4::bigint[]) AS v(id, received_at, outcome, worker_elapsed_ms)
WHERE dj.id = v.id AND dj.finished_at IS NULL AND "#, crate::lock_dispatched_job_in_id_order!()),
        params = [NewUuids(256), Texts("2026-01-01 00:00:00", 256), Ints(0, 256), Ints(0, 256)];

    WRITE_FINISHED_TIMELINES_SET_ELAPSED = concat!(r#"
UPDATE dispatched_job dj SET finished_at = v.received_at, worker_elapsed_ms = v.worker_elapsed_ms
FROM unnest($1::uuid[], $2::timestamp[], $3::smallint[], $4::bigint[]) AS v(id, received_at, outcome, worker_elapsed_ms)
WHERE dj.id = v.id AND (dj.finished_at = v.received_at OR (dj.outcome = 0 AND v.outcome = 0))
  AND dj.worker_elapsed_ms IS NULL AND "#, crate::lock_dispatched_job_in_id_order!()),
        params = [NewUuids(256), Texts("2026-01-01 00:00:00", 256), Ints(0, 256), Ints(0, 256)];

    WRITE_FINISHED_TIMELINES_PHASES = r#"
INSERT INTO dispatched_job_phase (id, dispatched_job, seq, parent_seq, phase, start_ms, end_ms, paths, bytes, created_at)
SELECT p.id, p.dispatched_job, p.seq, NULLIF(p.parent_seq, -1), p.phase, p.start_ms, p.end_ms, p.paths,
       p.bytes, p.created_at
FROM unnest($1::uuid[], $2::uuid[], $3::int[], $4::int[], $5::smallint[], $6::bigint[], $7::bigint[],
            $8::int[], $9::bigint[], $10::timestamp[])
    AS p(id, dispatched_job, seq, parent_seq, phase, start_ms, end_ms, paths, bytes, created_at)
WHERE EXISTS (SELECT 1 FROM dispatched_job dj WHERE dj.id = p.dispatched_job)
ON CONFLICT (dispatched_job, seq) DO NOTHING
"#,
        params = [
            NewUuids(768), NewUuids(768), Positions(768), Ints(-1, 768), Ints(0, 768), Ints(0, 768),
            Ints(0, 768), Ints(0, 768), Ints(0, 768), Texts("2026-01-01 00:00:00", 768),
        ],
        tier = Bulk;

    WRITE_FINISHED_TIMELINES_CLOSED_BY_REPORT = r#"
SELECT dj.* FROM dispatched_job dj
JOIN unnest($1::uuid[], $2::timestamp[]) AS v(id, received_at) ON dj.id = v.id
WHERE dj.finished_at = v.received_at
"#,
        params = [NewUuids(256), Texts("2026-01-01 00:00:00", 256)];

    WRITE_FINISHED_TIMELINES_BUILD_STARTED_AT = r#"
UPDATE build_attempt a
SET build_started_at = dj.finished_at - make_interval(secs => (dj.worker_elapsed_ms - p.start_ms) / 1000.0)
FROM dispatched_job dj
JOIN dispatched_job_phase p ON p.dispatched_job = dj.id AND p.phase = $2 AND p.parent_seq IS NULL
WHERE a.dispatched_job = dj.id AND dj.id = ANY($1::uuid[])
  AND p.seq = (SELECT min(q.seq) FROM dispatched_job_phase q
               WHERE q.dispatched_job = dj.id AND q.phase = $2 AND q.parent_seq IS NULL)
"#,
        params = [NewUuids(256), Int(10)];
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueuedJobTimeline {
    pub dispatched_job: DispatchedJobId,
    pub outcome: DispatchedJobOutcome,
    pub received_at: NaiveDateTime,
    pub worker_elapsed_ms: i64,
    pub phases: Vec<MDispatchedJobPhase>,
}

pub async fn write_finished_timelines<C>(
    db: &C,
    timelines: &[QueuedJobTimeline],
) -> Result<Vec<MDispatchedJob>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    if timelines.is_empty() {
        return Ok(Vec::new());
    }

    let txn = db.begin().await?;
    close_jobs_set_elapsed(&txn, timelines).await?;
    insert_phases(&txn, timelines).await?;
    let closed = select_jobs_closed_by_batch(&txn, timelines).await?;
    set_build_started_at(&txn, &closed).await?;
    txn.commit().await?;

    Ok(closed)
}

fn dispatch_ids(timelines: &[QueuedJobTimeline]) -> Value {
    timelines
        .iter()
        .map(|t| t.dispatched_job.into_inner())
        .collect::<Vec<Uuid>>()
        .into()
}

fn received_ats(timelines: &[QueuedJobTimeline]) -> Value {
    timelines
        .iter()
        .map(|t| t.received_at)
        .collect::<Vec<NaiveDateTime>>()
        .into()
}

async fn close_jobs_set_elapsed(
    txn: &DatabaseTransaction,
    timelines: &[QueuedJobTimeline],
) -> Result<(), DbErr> {
    let outcomes: Vec<i16> = timelines.iter().map(|t| i16::from(t.outcome)).collect();
    let elapsed: Vec<i64> = timelines.iter().map(|t| t.worker_elapsed_ms).collect();
    let values = [
        dispatch_ids(timelines),
        received_ats(timelines),
        outcomes.into(),
        elapsed.into(),
    ];
    txn.execute_raw(WRITE_FINISHED_TIMELINES_CLOSE_ROWS.bind(values.clone()))
        .await?;
    txn.execute_raw(WRITE_FINISHED_TIMELINES_SET_ELAPSED.bind(values))
        .await?;

    Ok(())
}

async fn insert_phases(
    txn: &DatabaseTransaction,
    timelines: &[QueuedJobTimeline],
) -> Result<(), DbErr> {
    let phases: Vec<&MDispatchedJobPhase> = timelines.iter().flat_map(|t| &t.phases).collect();
    if phases.is_empty() {
        return Ok(());
    }

    txn.execute_raw(WRITE_FINISHED_TIMELINES_PHASES.bind([
        column(&phases, |p| p.id.into_inner()),
        column(&phases, |p| p.dispatched_job.into_inner()),
        column(&phases, |p| p.seq),
        column(&phases, |p| p.parent_seq.unwrap_or(-1)),
        column(&phases, |p| p.phase),
        column(&phases, |p| p.start_ms),
        column(&phases, |p| p.end_ms),
        column(&phases, |p| p.paths),
        column(&phases, |p| p.bytes),
        column(&phases, |p| p.created_at),
    ]))
    .await?;

    Ok(())
}

fn column<T>(phases: &[&MDispatchedJobPhase], value: impl Fn(&MDispatchedJobPhase) -> T) -> Value
where
    Vec<T>: Into<Value>,
{
    phases.iter().map(|p| value(p)).collect::<Vec<T>>().into()
}

async fn select_jobs_closed_by_batch(
    txn: &DatabaseTransaction,
    timelines: &[QueuedJobTimeline],
) -> Result<Vec<MDispatchedJob>, DbErr> {
    EDispatchedJob::find()
        .from_raw_sql(
            WRITE_FINISHED_TIMELINES_CLOSED_BY_REPORT
                .bind([dispatch_ids(timelines), received_ats(timelines)]),
        )
        .all(txn)
        .await
}

async fn set_build_started_at(
    txn: &DatabaseTransaction,
    closed: &[MDispatchedJob],
) -> Result<(), DbErr> {
    if closed.is_empty() {
        return Ok(());
    }

    let ids: Vec<Uuid> = closed.iter().map(|row| row.id.into_inner()).collect();
    txn.execute_raw(
        WRITE_FINISHED_TIMELINES_BUILD_STARTED_AT
            .bind([ids.into(), JobPhase::Build.as_i16().into()]),
    )
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ctx::count;
    use chrono::{Duration, NaiveDate};
    use gradient_entity::build::BuildStatus;
    use gradient_entity::build_attempt::AttemptOutcome;
    use gradient_entity::ids::{DispatchedJobPhaseId, EvaluationId};
    use gradient_fixtures::shape::shape;
    use sea_orm::DatabaseConnection;

    fn path(index: usize) -> String {
        format!("/nix/store/{index:0>32}-build-{index}.drv")
    }

    fn received_at() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 10)
            .unwrap()
            .and_hms_micro_opt(12, 0, 0, 123_456)
            .unwrap()
    }

    fn phase(
        dispatched_job: DispatchedJobId,
        seq: i32,
        phase: JobPhase,
        start_ms: i64,
        end_ms: i64,
    ) -> MDispatchedJobPhase {
        MDispatchedJobPhase {
            id: DispatchedJobPhaseId::now_v7(),
            dispatched_job,
            seq,
            parent_seq: None,
            phase: phase.as_i16(),
            start_ms,
            end_ms,
            paths: 0,
            bytes: 0,
            created_at: received_at(),
        }
    }

    fn build_timeline(dispatched_job: DispatchedJobId) -> QueuedJobTimeline {
        QueuedJobTimeline {
            dispatched_job,
            outcome: DispatchedJobOutcome::Completed,
            received_at: received_at(),
            worker_elapsed_ms: 10_000,
            phases: vec![
                phase(dispatched_job, 0, JobPhase::Prefetch, 0, 2_500),
                phase(dispatched_job, 1, JobPhase::Build, 2_500, 9_000),
                phase(dispatched_job, 2, JobPhase::Compress, 9_000, 10_000),
            ],
        }
    }

    async fn distinct_transaction_ids(db: &DatabaseConnection, table: &str) -> i64 {
        count(
            db,
            &format!("SELECT count(DISTINCT xmin::text) FROM {table}"),
        )
        .await
    }

    #[tokio::test]
    async fn sixty_four_timelines_are_written_in_one_transaction() {
        let paths: Vec<String> = (0..64).map(path).collect();
        let mut fixture = shape().evaluation(EvaluationId::now_v7());
        for path in &paths {
            fixture = fixture
                .derivation(path)
                .build_status(BuildStatus::Building)
                .attempt(AttemptOutcome::Running, None)
                .open_assignment();
        }
        let db = fixture.into_database().await;
        let mut timelines = Vec::new();
        for path in &paths {
            let dispatched = db.open_assignment(path).await.expect("an open row").id;
            timelines.push(build_timeline(dispatched));
        }
        let conn = db.connection();

        let closed = write_finished_timelines(&conn, &timelines).await.unwrap();

        assert_eq!(closed.len(), 64);
        assert_eq!(
            count(&conn, "SELECT count(*) FROM dispatched_job_phase").await,
            192
        );
        assert_eq!(
            distinct_transaction_ids(&conn, "dispatched_job_phase").await,
            1
        );
        let late_report_of_superseded_dispatch = QueuedJobTimeline {
            received_at: received_at() + Duration::seconds(1),
            ..build_timeline(timelines[0].dispatched_job)
        };
        assert_eq!(
            write_finished_timelines(&conn, &[late_report_of_superseded_dispatch])
                .await
                .unwrap()
                .len(),
            0
        );
        let attempt = db.attempts(&paths[0]).await.remove(0);
        assert_eq!(
            attempt.build_started_at,
            Some(received_at() - Duration::milliseconds(10_000 - 2_500))
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_row_closed_earlier_with_the_same_finish_time_counts_as_closed_by_its_report() {
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&path(1))
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment()
            .closed(DispatchedJobOutcome::Completed, received_at())
            .into_database()
            .await;
        let conn = db.connection();
        let dispatched = db.rows::<EDispatchedJob>().await.remove(0).id;

        let closed = write_finished_timelines(&conn, &[build_timeline(dispatched)])
            .await
            .unwrap();

        let [row] = closed.as_slice() else {
            panic!("one closed row, got {closed:?}");
        };
        assert_eq!((row.id, row.worker_elapsed_ms), (dispatched, Some(10_000)));
        db.finish().await;
    }

    #[tokio::test]
    async fn final_report_keeps_times_after_early_row_close() {
        for (outcome, stored) in [
            (DispatchedJobOutcome::Completed, true),
            (DispatchedJobOutcome::Abandoned, false),
        ] {
            let saved_at = received_at() - Duration::seconds(3);
            let db = shape()
                .evaluation(EvaluationId::now_v7())
                .derivation(&path(1))
                .build_status(BuildStatus::Building)
                .attempt(AttemptOutcome::Running, None)
                .open_assignment()
                .closed(outcome, saved_at)
                .into_database()
                .await;
            let conn = db.connection();
            let dispatched = db.rows::<EDispatchedJob>().await.remove(0).id;

            let closed = write_finished_timelines(&conn, &[build_timeline(dispatched)])
                .await
                .unwrap();

            let row = db.rows::<EDispatchedJob>().await.remove(0);
            let (finished_at, elapsed_ms) = if stored {
                (received_at(), Some(10_000))
            } else {
                (saved_at, None)
            };
            assert_eq!(closed.len(), usize::from(stored), "{outcome:?}");
            assert_eq!(row.outcome, Some(outcome));
            assert_eq!(row.finished_at, Some(finished_at), "{outcome:?}");
            assert_eq!(row.worker_elapsed_ms, elapsed_ms, "{outcome:?}");
            db.finish().await;
        }
    }

    #[tokio::test]
    async fn a_timeline_of_an_unknown_dispatch_does_not_drop_the_batch() {
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&path(1))
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment()
            .into_database()
            .await;
        let conn = db.connection();
        let known = db.open_assignment(&path(1)).await.expect("an open row").id;

        let closed = write_finished_timelines(
            &conn,
            &[
                build_timeline(DispatchedJobId::now_v7()),
                build_timeline(known),
            ],
        )
        .await
        .unwrap();

        assert_eq!(closed.iter().map(|row| row.id).collect::<Vec<_>>(), [known]);
        assert_eq!(
            count(&conn, "SELECT count(*) FROM dispatched_job_phase").await,
            3
        );
        db.finish().await;
    }
}
