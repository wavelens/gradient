/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::DbContext;
use crate::scheduling::build_attempt::latest_attempts;
use crate::sql::StatusWrite;
use crate::status::logging::{PhaseSubjectKind, record_phase_events};
use crate::status::{TransitionChange, emit_transition_effects, enqueue_log_finalize};
use chrono::NaiveDateTime;
use gradient_entity::build::BuildStatus;
use gradient_entity::dispatched_job::Model as MDispatchedJob;
use gradient_entity::ids::{DerivationBuildId, DerivationId, DispatchedJobId, WorkerConnectionId};
use sea_orm::{ConnectionTrait, DbErr};
use std::collections::HashSet;
use uuid::Uuid;

crate::sql! {
    CLAIM_BUILD_BATCH_DISPATCH_ROWS = r#"
INSERT INTO dispatched_job
    (id, kind, evaluation_id, project, task, worker_id, worker_connection, job_id, score, queued_at, ready_at,
     dispatched_at, score_breakdown, worker_context, job_context, instance_context, created_at,
     missing_nar_size, missing_count, dependency_count)
SELECT p.id, p.kind, p.evaluation_id, p.project, p.task, $2, $3, p.job_id, p.score, p.queued_at, p.ready_at,
       $4, p.score_breakdown, p.worker_context, p.job_context, p.instance_context, $4,
       p.missing_nar_size, p.missing_count, p.dependency_count
FROM jsonb_to_recordset($1::jsonb) AS p(
    id uuid, derivation_build uuid, kind smallint, evaluation_id uuid, project uuid, task uuid, job_id text,
    score double precision, queued_at timestamp, ready_at timestamp, score_breakdown jsonb,
    worker_context jsonb, job_context jsonb, instance_context jsonb, missing_nar_size bigint,
    missing_count integer, dependency_count integer, substitute boolean, output_names text[])
JOIN derivation_build db ON db.id = p.derivation_build
WHERE db.status = 1
  AND db.cache_available = p.substitute
  AND (NOT p.substitute OR NOT EXISTS (
        SELECT 1 FROM derivation_output o
        WHERE o.derivation = db.derivation
          AND o.name <> ALL(db.unneeded_outputs)
          AND o.name <> ALL(p.output_names)))
  AND NOT EXISTS (SELECT 1 FROM fleet_settings WHERE draining)
  AND EXISTS (SELECT 1 FROM worker_connection wc WHERE wc.id = $3 AND wc.disconnected_at IS NULL)
ON CONFLICT (job_id) WHERE finished_at IS NULL DO NOTHING
RETURNING id
"#,
        params = [
            Text(r#"[{"id": "00000000-0000-7000-8000-000000000001", "derivation_build": "00000000-0000-7000-8000-000000000002", "kind": 1, "evaluation_id": "00000000-0000-7000-8000-000000000003", "project": "00000000-0000-7000-8000-000000000004", "job_id": "build:00000000-0000-7000-8000-000000000002", "score": 0, "queued_at": "2026-01-01T00:00:00", "score_breakdown": {}, "worker_context": {}, "job_context": {}, "substitute": false, "output_names": []}]"#),
            Text("worker"),
            NewUuid,
            Now,
        ];

    CLAIM_BUILD_BATCH_SET_BUILDING = r#"
UPDATE derivation_build db
SET status = 2, dispatched_at = coalesce(db.dispatched_at, $2), updated_at = $2
WHERE db.id = ANY($1::uuid[]) AND db.status = 1
RETURNING db.id, db.derivation
"#,
        params = [SharedBuildIds(64), Now],
        status_write = StatusWrite::build(BuildStatus::Building.report());

    CLAIM_BUILD_BATCH_BUILD_JOBS = r#"
INSERT INTO build_job (id, evaluation, derivation, derivation_build, created_at)
SELECT v.id, v.evaluation, db.derivation, db.id, $4
FROM unnest($1::uuid[], $2::uuid[], $3::uuid[]) AS v(id, evaluation, derivation_build)
JOIN derivation_build db ON db.id = v.derivation_build
ON CONFLICT (evaluation, derivation) DO NOTHING
RETURNING derivation
"#,
        params = [NewUuids(64), EvaluationIds(64), SharedBuildIds(64), Now];

    CLAIM_BUILD_BATCH_OPEN_ATTEMPTS = r#"
INSERT INTO build_attempt (id, build_job, derivation_build, dispatched_job, substitute, outcome, build_context, created_at)
SELECT v.id, bj.id, v.derivation_build, v.dispatched_job, v.substitute, 0, v.build_context, $6
FROM unnest($1::uuid[], $2::uuid[], $3::uuid[], $4::bool[], $5::jsonb[])
     AS v(id, derivation_build, dispatched_job, substitute, build_context)
JOIN derivation_build db ON db.id = v.derivation_build
JOIN dispatched_job dj ON dj.id = v.dispatched_job
JOIN build_job bj ON bj.evaluation = dj.evaluation_id AND bj.derivation = db.derivation
"#,
        params = [
            NewUuids(64), SharedBuildIds(64), NewUuids(64), Bools(false, 64), Texts("{}", 64), Now,
        ];

    CLAIM_BUILD_BATCH_ABORTED = "SELECT id FROM derivation_build WHERE id = ANY($1::uuid[]) AND status = 5",
        params = [SharedBuildIds(64)];
}

#[derive(Debug, Clone)]
pub struct BuildClaim {
    pub dispatch_row: MDispatchedJob,
    pub derivation_build: DerivationBuildId,
    pub output_names_to_substitute: Option<Vec<String>>,
    pub build_context: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildClaimResult {
    Claimed,
    ClaimRejected,
    BuildAborted,
}

pub async fn claim_build_batch(
    ctx: &DbContext,
    worker_id: &str,
    connection: WorkerConnectionId,
    claims: &[BuildClaim],
) -> Result<Vec<BuildClaimResult>, DbErr> {
    if claims.is_empty() {
        return Ok(Vec::new());
    }

    let db = &ctx.worker_db;
    let now = gradient_types::now();
    let won_dispatch_ids = insert_dispatched_jobs(db, worker_id, connection, claims, now).await?;
    let (won, lost): (Vec<&BuildClaim>, Vec<&BuildClaim>) = claims
        .iter()
        .partition(|claim| won_dispatch_ids.contains(&claim.dispatch_row.id));
    if !won.is_empty() {
        apply_won_claims(ctx, worker_id, &won, now).await?;
    }
    let lost_build_ids: Vec<DerivationBuildId> =
        lost.iter().map(|claim| claim.derivation_build).collect();
    let aborted = aborted_derivation_build_ids(db, &lost_build_ids).await?;

    Ok(claims
        .iter()
        .map(|claim| {
            if won_dispatch_ids.contains(&claim.dispatch_row.id) {
                BuildClaimResult::Claimed
            } else if aborted.contains(&claim.derivation_build) {
                BuildClaimResult::BuildAborted
            } else {
                BuildClaimResult::ClaimRejected
            }
        })
        .collect())
}

async fn apply_won_claims(
    ctx: &DbContext,
    worker_id: &str,
    won: &[&BuildClaim],
    now: NaiveDateTime,
) -> Result<(), DbErr> {
    let db = &ctx.worker_db;
    let won_build_ids: Vec<DerivationBuildId> =
        won.iter().map(|claim| claim.derivation_build).collect();
    let moved = mark_queued_builds_building(db, &won_build_ids, now).await?;
    let inserted = insert_claimed_build_jobs(db, won, now).await?;
    ctx.request_signature_sweep_to_check_parent_build_derivations(inserted);
    let superseded = latest_attempts(db, &won_build_ids).await?;
    insert_build_attempts(db, won, now).await?;
    enqueue_log_finalize(db, superseded.into_values().map(|attempt| attempt.id)).await?;

    let changes: Vec<TransitionChange> = moved
        .iter()
        .map(|&(_, derivation)| TransitionChange {
            derivation,
            from: BuildStatus::Queued,
            to: BuildStatus::Building,
        })
        .collect();
    emit_transition_effects(ctx, &changes).await?;
    let moved_ids: Vec<Uuid> = moved.iter().map(|(build, _)| build.into_inner()).collect();
    record_phase_events(
        db,
        PhaseSubjectKind::Build,
        &moved_ids,
        i16::from(BuildStatus::Building),
        Some(worker_id),
        now,
    )
    .await
}

fn claims_to_json(claims: &[BuildClaim]) -> String {
    let rows = claims
        .iter()
        .map(|claim| {
            let row = &claim.dispatch_row;
            serde_json::json!({
                "id": row.id,
                "derivation_build": claim.derivation_build,
                "kind": i16::from(row.kind),
                "evaluation_id": row.evaluation_id,
                "project": row.project,
                "task": row.task,
                "job_id": row.job_id,
                "score": row.score,
                "queued_at": row.queued_at,
                "ready_at": row.ready_at,
                "score_breakdown": row.score_breakdown,
                "worker_context": row.worker_context,
                "job_context": row.job_context,
                "instance_context": row.instance_context,
                "missing_nar_size": row.missing_nar_size,
                "missing_count": row.missing_count,
                "dependency_count": row.dependency_count,
                "substitute": claim.output_names_to_substitute.is_some(),
                "output_names": claim.output_names_to_substitute.clone().unwrap_or_default(),
            })
        })
        .collect();
    serde_json::Value::Array(rows).to_string()
}

async fn insert_dispatched_jobs(
    db: &impl ConnectionTrait,
    worker_id: &str,
    connection: WorkerConnectionId,
    claims: &[BuildClaim],
    now: NaiveDateTime,
) -> Result<HashSet<DispatchedJobId>, DbErr> {
    db.query_all_raw(CLAIM_BUILD_BATCH_DISPATCH_ROWS.bind([
        claims_to_json(claims).into(),
        worker_id.into(),
        connection.into_inner().into(),
        now.into(),
    ]))
    .await?
    .iter()
    .map(|row| row.try_get::<Uuid>("", "id").map(DispatchedJobId::new))
    .collect()
}

async fn mark_queued_builds_building(
    db: &impl ConnectionTrait,
    builds: &[DerivationBuildId],
    now: NaiveDateTime,
) -> Result<Vec<(DerivationBuildId, DerivationId)>, DbErr> {
    let ids: Vec<Uuid> = builds.iter().map(|build| build.into_inner()).collect();
    db.query_all_raw(CLAIM_BUILD_BATCH_SET_BUILDING.bind([ids.into(), now.into()]))
        .await?
        .iter()
        .map(|row| {
            Ok((
                DerivationBuildId::new(row.try_get("", "id")?),
                DerivationId::new(row.try_get("", "derivation")?),
            ))
        })
        .collect()
}

async fn insert_claimed_build_jobs(
    db: &impl ConnectionTrait,
    won: &[&BuildClaim],
    now: NaiveDateTime,
) -> Result<Vec<DerivationId>, DbErr> {
    let ids: Vec<Uuid> = won.iter().map(|_| Uuid::now_v7()).collect();
    let evaluations: Vec<Uuid> = won
        .iter()
        .map(|claim| claim.dispatch_row.evaluation_id.into_inner())
        .collect();
    let builds: Vec<Uuid> = won
        .iter()
        .map(|claim| claim.derivation_build.into_inner())
        .collect();
    db.query_all_raw(CLAIM_BUILD_BATCH_BUILD_JOBS.bind([
        ids.into(),
        evaluations.into(),
        builds.into(),
        now.into(),
    ]))
    .await?
    .iter()
    .map(|row| row.try_get::<Uuid>("", "derivation").map(DerivationId::new))
    .collect()
}

async fn insert_build_attempts(
    db: &impl ConnectionTrait,
    won: &[&BuildClaim],
    now: NaiveDateTime,
) -> Result<(), DbErr> {
    let ids: Vec<Uuid> = won.iter().map(|_| Uuid::now_v7()).collect();
    let builds: Vec<Uuid> = won
        .iter()
        .map(|claim| claim.derivation_build.into_inner())
        .collect();
    let dispatch_ids: Vec<Uuid> = won
        .iter()
        .map(|claim| claim.dispatch_row.id.into_inner())
        .collect();
    let substitutes: Vec<bool> = won
        .iter()
        .map(|claim| claim.output_names_to_substitute.is_some())
        .collect();
    let build_contexts: Vec<serde_json::Value> = won
        .iter()
        .map(|claim| claim.build_context.clone())
        .collect();
    db.execute_raw(CLAIM_BUILD_BATCH_OPEN_ATTEMPTS.bind([
        ids.into(),
        builds.into(),
        dispatch_ids.into(),
        substitutes.into(),
        build_contexts.into(),
        now.into(),
    ]))
    .await?;

    Ok(())
}

async fn aborted_derivation_build_ids(
    db: &impl ConnectionTrait,
    builds: &[DerivationBuildId],
) -> Result<HashSet<DerivationBuildId>, DbErr> {
    if builds.is_empty() {
        return Ok(HashSet::new());
    }

    let ids: Vec<Uuid> = builds.iter().map(|build| build.into_inner()).collect();
    db.query_all_raw(CLAIM_BUILD_BATCH_ABORTED.bind([ids.into()]))
        .await?
        .iter()
        .map(|row| row.try_get::<Uuid>("", "id").map(DerivationBuildId::new))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ctx::{count, in_one_transaction};
    use gradient_entity::ids::EvaluationId;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::{build_assignment, shape};
    use sea_orm::DatabaseConnection;

    fn path(index: usize) -> String {
        format!("/nix/store/{index:0>32}-build-{index}.drv")
    }

    async fn claim_for(
        db: &TestDatabase,
        evaluation: EvaluationId,
        path: &str,
        output_names_to_substitute: Option<Vec<String>>,
    ) -> BuildClaim {
        let derivation_build = db.shared_build(path).await.id;
        BuildClaim {
            dispatch_row: build_assignment(
                evaluation,
                db.project_of(evaluation).await,
                db.task_of(evaluation).await,
                derivation_build,
                gradient_types::now(),
            ),
            derivation_build,
            output_names_to_substitute,
            build_context: serde_json::json!({}),
        }
    }

    async fn claim(
        db: &DatabaseConnection,
        connection: WorkerConnectionId,
        claims: &[BuildClaim],
    ) -> Vec<BuildClaimResult> {
        in_one_transaction(db, async |ctx, _| {
            claim_build_batch(ctx, "w1", connection, claims)
                .await
                .expect("Run the claim.")
        })
        .await
    }

    async fn claim_again(
        db: &DatabaseConnection,
        connection: WorkerConnectionId,
        claims: &[BuildClaim],
    ) -> Vec<BuildClaimResult> {
        let fresh: Vec<BuildClaim> = claims
            .iter()
            .map(|claim| BuildClaim {
                dispatch_row: MDispatchedJob {
                    id: DispatchedJobId::now_v7(),
                    ..claim.dispatch_row.clone()
                },
                ..claim.clone()
            })
            .collect();
        claim(db, connection, &fresh).await
    }

    #[tokio::test]
    async fn eight_queued_builds_are_claimed_in_one_transaction_and_an_aborted_one_is_not() {
        let evaluation = EvaluationId::now_v7();
        let paths: Vec<String> = (0..9).map(path).collect();
        let mut fixture = shape().evaluation(evaluation);
        for (index, path) in paths.iter().enumerate() {
            let status = if index < 8 {
                BuildStatus::Queued
            } else {
                BuildStatus::Aborted
            };
            fixture = fixture.derivation(path).build_status(status);
        }
        let db = fixture.into_database().await;
        let connection = db.ensure_open_worker_connection_id("w1").await;
        let mut claims = Vec::new();
        for path in &paths {
            claims.push(claim_for(&db, evaluation, path, None).await);
        }

        let results = claim(&db.connection(), connection, &claims).await;
        let again = claim_again(&db.connection(), connection, &claims[..8]).await;

        let conn = db.connection();
        assert_eq!(results[..8], [BuildClaimResult::Claimed; 8]);
        assert_eq!(results[8], BuildClaimResult::BuildAborted);
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM derivation_build WHERE status = 2 AND dispatched_at IS NOT NULL"
            )
            .await,
            8
        );
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM dispatched_job WHERE finished_at IS NULL AND worker_id = 'w1'"
            )
            .await,
            8
        );
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM build_attempt WHERE outcome = 0 AND build_started_at IS NULL AND dispatched_job IS NOT NULL"
            )
            .await,
            8
        );
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM phase_event WHERE phase = 2 AND worker_id = 'w1'"
            )
            .await,
            8
        );
        assert_eq!(again, [BuildClaimResult::ClaimRejected; 8]);
        db.finish().await;
    }

    #[tokio::test]
    async fn a_substitute_claim_missing_a_needed_output_name_is_rejected() {
        let evaluation = EvaluationId::now_v7();
        let available = path(1);
        let db = shape()
            .evaluation(evaluation)
            .derivation(&available)
            .output("11111111111111111111111111111111")
            .named_output("22222222222222222222222222222222", "dev")
            .build_status(BuildStatus::Queued)
            .cache_available()
            .into_database()
            .await;
        let connection = db.ensure_open_worker_connection_id("w1").await;
        let claims = [claim_for(&db, evaluation, &available, Some(vec!["out".into()])).await];

        let results = claim(&db.connection(), connection, &claims).await;

        let conn = db.connection();
        assert_eq!(results, [BuildClaimResult::ClaimRejected]);
        assert_eq!(count(&conn, "SELECT count(*) FROM dispatched_job").await, 0);
        assert_eq!(count(&conn, "SELECT count(*) FROM build_attempt").await, 0);
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM derivation_build WHERE status = 1"
            )
            .await,
            1
        );
        db.finish().await;
    }
}
