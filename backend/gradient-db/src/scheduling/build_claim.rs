/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::DbContext;
use crate::scheduling::assignment_record::abandon_open_assignments;
use crate::scheduling::build_attempt::latest_attempts;
use crate::scheduling::build_input_closure::{ClosureQueryRow, load_input_closure_paths};
use crate::sql::StatusWrite;
use crate::status::logging::{PhaseSubjectKind, record_phase_events};
use crate::status::{TransitionChange, emit_transition_effects, enqueue_log_finalize};
use chrono::NaiveDateTime;
use gradient_entity::build::BuildStatus;
use gradient_entity::dispatched_job::Model as MDispatchedJob;
use gradient_entity::ids::{DerivationBuildId, DerivationId, DispatchedJobId, WorkerConnectionId};
use sea_orm::{ConnectionTrait, DbErr};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

crate::sql! {
    CLAIM_BUILD_BATCH_DISPATCH_ROWS = r#"
INSERT INTO dispatched_job
    (id, kind, evaluation_id, project, task, worker_id, worker_connection, job_id, score, queued_at, ready_at,
     dispatched_at, score_breakdown, worker_context, job_context, instance_context, created_at,
     missing_nar_size, missing_count, dependency_count)
SELECT p.id, p.kind, p.evaluation_id, p.project, p.task, $2, $3, p.job_id, p.score, p.queued_at, p.ready_at,
       $4, coalesce(p.score_breakdown, 'null'::jsonb), coalesce(p.worker_context, 'null'::jsonb),
       coalesce(p.job_context, 'null'::jsonb), p.instance_context -> 0, $4,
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
    pub needs_input_closure: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchClaimResult {
    pub results: Vec<BuildClaimResult>,
    pub input_closure_rows: Vec<ClosureQueryRow>,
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
) -> Result<BatchClaimResult, DbErr> {
    if claims.is_empty() {
        return Ok(BatchClaimResult {
            results: Vec::new(),
            input_closure_rows: Vec::new(),
        });
    }

    let now = gradient_types::now();
    let won_dispatch_ids =
        insert_dispatched_jobs(&ctx.worker_db, worker_id, connection, claims, now).await?;
    start_claimed_builds(ctx, worker_id, claims, &won_dispatch_ids, now).await
}

async fn start_claimed_builds(
    ctx: &DbContext,
    worker_id: &str,
    claims: &[BuildClaim],
    won_dispatch_ids: &HashSet<DispatchedJobId>,
    now: NaiveDateTime,
) -> Result<BatchClaimResult, DbErr> {
    let db = &ctx.worker_db;
    let won: Vec<&BuildClaim> = claims
        .iter()
        .filter(|claim| won_dispatch_ids.contains(&claim.dispatch_row.id))
        .collect();
    let won_build_ids: Vec<DerivationBuildId> =
        won.iter().map(|claim| claim.derivation_build).collect();
    let moved = mark_queued_builds_building(db, &won_build_ids, now).await?;
    let moved_builds: HashSet<DerivationBuildId> = moved.iter().map(|&(build, _)| build).collect();
    let (started, stale): (Vec<&BuildClaim>, Vec<&BuildClaim>) = won
        .into_iter()
        .partition(|claim| moved_builds.contains(&claim.derivation_build));
    if !started.is_empty() {
        record_claims_that_started_building(ctx, worker_id, &started, &moved, now).await?;
    }
    let stale_dispatch_ids: Vec<DispatchedJobId> =
        stale.iter().map(|claim| claim.dispatch_row.id).collect();
    abandon_open_assignments(db, &stale_dispatch_ids).await?;

    let started_dispatch_ids: HashSet<DispatchedJobId> =
        started.iter().map(|claim| claim.dispatch_row.id).collect();
    let unstarted_build_ids: Vec<DerivationBuildId> = claims
        .iter()
        .filter(|claim| !started_dispatch_ids.contains(&claim.dispatch_row.id))
        .map(|claim| claim.derivation_build)
        .collect();
    let aborted = aborted_derivation_build_ids(db, &unstarted_build_ids).await?;

    let derivation_of_build: HashMap<DerivationBuildId, DerivationId> = moved.into_iter().collect();
    let built_derivations: Vec<DerivationId> = started
        .iter()
        .filter(|claim| claim.needs_input_closure && claim.output_names_to_substitute.is_none())
        .map(|claim| derivation_of_build[&claim.derivation_build])
        .collect();
    let input_closure_rows = load_input_closure_paths(db, &built_derivations).await?;

    let results = claims
        .iter()
        .map(|claim| {
            if started_dispatch_ids.contains(&claim.dispatch_row.id) {
                BuildClaimResult::Claimed
            } else if aborted.contains(&claim.derivation_build) {
                BuildClaimResult::BuildAborted
            } else {
                BuildClaimResult::ClaimRejected
            }
        })
        .collect();
    Ok(BatchClaimResult {
        results,
        input_closure_rows,
    })
}

pub(crate) async fn record_claims_that_started_building(
    ctx: &DbContext,
    worker_id: &str,
    started: &[&BuildClaim],
    moved: &[(DerivationBuildId, DerivationId)],
    now: NaiveDateTime,
) -> Result<(), DbErr> {
    let db = &ctx.worker_db;
    let started_build_ids: Vec<DerivationBuildId> =
        started.iter().map(|claim| claim.derivation_build).collect();
    let inserted = insert_claimed_build_jobs(db, started, now).await?;
    ctx.request_signature_sweep_to_check_parent_build_derivations(inserted);
    let superseded = latest_attempts(db, &started_build_ids).await?;
    insert_build_attempts(db, started, now).await?;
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
                // The SQL can unwrap instance_context from a one-element array, so a JSON null and
                // a missing value remain distinct. jsonb_to_recordset can convert both to SQL NULL.
                "instance_context": row.instance_context.as_ref().map(|context| [context]),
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

pub(crate) async fn mark_queued_builds_building(
    db: &impl ConnectionTrait,
    builds: &[DerivationBuildId],
    now: NaiveDateTime,
) -> Result<Vec<(DerivationBuildId, DerivationId)>, DbErr> {
    if builds.is_empty() {
        return Ok(Vec::new());
    }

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
    use crate::scheduling::assignment_record::{ClaimGate, claim_assignment};
    use crate::test_ctx::{count, in_one_transaction, in_rolled_back_transaction};
    use gradient_entity::derivation_build::{
        Column as CDerivationBuild, Entity as EDerivationBuild,
    };
    use gradient_entity::dispatched_job::DispatchedJobOutcome;
    use gradient_entity::ids::EvaluationId;
    use gradient_entity::worker_connection::{
        Column as CWorkerConnection, Entity as EWorkerConnection,
    };
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::{build_assignment, shape};
    use sea_orm::sea_query::Expr;
    use sea_orm::{
        ActiveModelTrait, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
        IntoActiveModel, QueryFilter,
    };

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
            needs_input_closure: true,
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
                .results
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
    async fn a_substitute_claim_in_a_batch_gets_no_input_closure() {
        let evaluation = EvaluationId::now_v7();
        let (input, built, substituted) = (path(1), path(2), path(3));
        let db = shape()
            .evaluation(evaluation)
            .derivation(&input)
            .output("11111111111111111111111111111111")
            .derivation(&built)
            .depends_on(&input)
            .build_status(BuildStatus::Queued)
            .derivation(&substituted)
            .depends_on(&input)
            .output("22222222222222222222222222222222")
            .build_status(BuildStatus::Queued)
            .cache_available()
            .into_database()
            .await;
        let connection = db.ensure_open_worker_connection_id("w1").await;
        let claims = [
            claim_for(&db, evaluation, &built, None).await,
            claim_for(&db, evaluation, &substituted, Some(vec!["out".into()])).await,
        ];
        let built_id = db.id_of(&built).await;

        let claimed = in_one_transaction(&db.connection(), async |ctx, _| {
            claim_build_batch(ctx, "w1", connection, &claims)
                .await
                .expect("Run the claim.")
        })
        .await;

        assert_eq!(
            claimed.results,
            [BuildClaimResult::Claimed, BuildClaimResult::Claimed]
        );
        assert!(
            claimed
                .input_closure_rows
                .iter()
                .all(|r| r.build == built_id)
        );
        assert!(
            claimed
                .input_closure_rows
                .iter()
                .any(|r| r.build == built_id)
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_claim_without_need_for_the_input_closure_loads_no_closure_rows() {
        let evaluation = EvaluationId::now_v7();
        let (input, built, committed) = (path(1), path(2), path(3));
        let db = shape()
            .evaluation(evaluation)
            .derivation(&input)
            .output("11111111111111111111111111111111")
            .derivation(&built)
            .depends_on(&input)
            .build_status(BuildStatus::Queued)
            .derivation(&committed)
            .depends_on(&input)
            .build_status(BuildStatus::Queued)
            .into_database()
            .await;
        let connection = db.ensure_open_worker_connection_id("w1").await;
        let claims = [
            claim_for(&db, evaluation, &built, None).await,
            BuildClaim {
                needs_input_closure: false,
                ..claim_for(&db, evaluation, &committed, None).await
            },
        ];
        let committed_id = db.id_of(&committed).await;

        let claimed = in_one_transaction(&db.connection(), async |ctx, _| {
            claim_build_batch(ctx, "w1", connection, &claims)
                .await
                .expect("Run the claim.")
        })
        .await;

        assert_eq!(
            claimed.results,
            [BuildClaimResult::Claimed, BuildClaimResult::Claimed]
        );
        assert!(!claimed.input_closure_rows.is_empty());
        assert!(
            claimed
                .input_closure_rows
                .iter()
                .all(|r| r.build != committed_id),
            "{:?}",
            claimed.input_closure_rows
        );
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

    #[tokio::test]
    async fn a_build_aborted_after_its_dispatch_row_is_written_is_reported_aborted_and_its_dispatch_closed()
     {
        let evaluation = EvaluationId::now_v7();
        let (kept, aborted_later) = (path(1), path(2));
        let db = shape()
            .evaluation(evaluation)
            .derivation(&kept)
            .build_status(BuildStatus::Queued)
            .derivation(&aborted_later)
            .build_status(BuildStatus::Queued)
            .into_database()
            .await;
        let connection = db.ensure_open_worker_connection_id("w1").await;
        let claims = [
            claim_for(&db, evaluation, &kept, None).await,
            claim_for(&db, evaluation, &aborted_later, None).await,
        ];
        let aborted_build = claims[1].derivation_build;

        let results = in_one_transaction(&db.connection(), async |ctx, _| {
            let now = gradient_types::now();
            let won = insert_dispatched_jobs(&ctx.worker_db, "w1", connection, &claims, now)
                .await
                .expect("Insert the dispatch rows.");
            EDerivationBuild::update_many()
                .col_expr(
                    CDerivationBuild::Status,
                    Expr::value(i16::from(BuildStatus::Aborted)),
                )
                .filter(CDerivationBuild::Id.eq(aborted_build))
                .exec(&ctx.worker_db)
                .await
                .expect("Abort the build.");
            start_claimed_builds(ctx, "w1", &claims, &won, now)
                .await
                .expect("Start the claimed builds.")
                .results
        })
        .await;

        let conn = db.connection();
        assert_eq!(
            results,
            [BuildClaimResult::Claimed, BuildClaimResult::BuildAborted]
        );
        assert_eq!(count(&conn, "SELECT count(*) FROM build_attempt").await, 1);
        assert_eq!(count(&conn, "SELECT count(*) FROM build_job").await, 1);
        assert_eq!(
            count(&conn, "SELECT count(*) FROM phase_event WHERE phase = 2").await,
            1
        );
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM dispatched_job WHERE finished_at IS NULL"
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &conn,
                &format!(
                    "SELECT count(*) FROM dispatched_job WHERE job_id = 'build:{aborted_build}' AND outcome = {}",
                    i16::from(DispatchedJobOutcome::Abandoned)
                )
            )
            .await,
            1
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn json_null_contexts_are_stored_as_json_null_and_a_missing_instance_context_as_sql_null()
    {
        let evaluation = EvaluationId::now_v7();
        let (nulls, missing) = (path(1), path(2));
        let db = shape()
            .evaluation(evaluation)
            .derivation(&nulls)
            .build_status(BuildStatus::Queued)
            .derivation(&missing)
            .build_status(BuildStatus::Queued)
            .into_database()
            .await;
        let connection = db.ensure_open_worker_connection_id("w1").await;
        let mut with_nulls = claim_for(&db, evaluation, &nulls, None).await;
        with_nulls.dispatch_row.score_breakdown = serde_json::Value::Null;
        with_nulls.dispatch_row.worker_context = serde_json::Value::Null;
        with_nulls.dispatch_row.job_context = serde_json::Value::Null;
        with_nulls.dispatch_row.instance_context = Some(serde_json::Value::Null);
        let mut without_instance_context = claim_for(&db, evaluation, &missing, None).await;
        without_instance_context.dispatch_row.instance_context = None;

        let results = claim(
            &db.connection(),
            connection,
            &[with_nulls, without_instance_context],
        )
        .await;

        let conn = db.connection();
        assert_eq!(results, [BuildClaimResult::Claimed; 2]);
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM dispatched_job WHERE score_breakdown = 'null'::jsonb AND worker_context = 'null'::jsonb AND job_context = 'null'::jsonb AND instance_context = 'null'::jsonb"
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM dispatched_job WHERE instance_context IS NULL"
            )
            .await,
            1
        );
        db.finish().await;
    }

    #[derive(Clone, Copy)]
    enum CaseDatabaseState {
        NoExtraState,
        BuildHasOpenJob,
        WorkerConnectionDisconnected,
        Draining,
    }

    struct ClaimComparisonRow {
        name: &'static str,
        path: &'static str,
        output_names_to_substitute: Option<&'static [&'static str]>,
        state: CaseDatabaseState,
        claimed: bool,
    }

    async fn write_extra_case_state(
        transaction: &DatabaseTransaction,
        state: CaseDatabaseState,
        claim: &BuildClaim,
        connection: WorkerConnectionId,
    ) {
        match state {
            CaseDatabaseState::NoExtraState => {}
            CaseDatabaseState::BuildHasOpenJob => {
                MDispatchedJob {
                    id: DispatchedJobId::now_v7(),
                    worker_connection: Some(connection),
                    ..claim.dispatch_row.clone()
                }
                .into_active_model()
                .insert(transaction)
                .await
                .expect("Write the open dispatch row.");
            }
            CaseDatabaseState::WorkerConnectionDisconnected => {
                EWorkerConnection::update_many()
                    .col_expr(
                        CWorkerConnection::DisconnectedAt,
                        Expr::value(gradient_types::now()),
                    )
                    .filter(CWorkerConnection::Id.eq(connection))
                    .exec(transaction)
                    .await
                    .expect("Disconnect the worker.");
            }
            CaseDatabaseState::Draining => {
                crate::evaluations::draining::set_draining(transaction, true, None)
                    .await
                    .expect("Drain the fleet.");
            }
        }
    }

    async fn run_single_build_claim(
        db: &TestDatabase,
        row: &ClaimComparisonRow,
        claim: &BuildClaim,
        connection: WorkerConnectionId,
    ) -> bool {
        in_rolled_back_transaction(&db.connection(), async |_, transaction| {
            write_extra_case_state(transaction, row.state, claim, connection).await;
            let dispatch_row = MDispatchedJob {
                worker_connection: Some(connection),
                ..claim.dispatch_row.clone()
            };
            let gate = ClaimGate::Build {
                shared_build: claim.derivation_build,
                output_names_to_substitute: claim.output_names_to_substitute.clone(),
            };
            claim_assignment(transaction, dispatch_row, gate)
                .await
                .expect("Run the single claim.")
        })
        .await
    }

    async fn batch_claim_in_rollback(
        db: &TestDatabase,
        row: &ClaimComparisonRow,
        claim: &BuildClaim,
        connection: WorkerConnectionId,
    ) -> bool {
        in_rolled_back_transaction(&db.connection(), async |ctx, transaction| {
            write_extra_case_state(transaction, row.state, claim, connection).await;
            claim_build_batch(ctx, "w1", connection, std::slice::from_ref(claim))
                .await
                .expect("Run the batch claim.")
                .results
                == [BuildClaimResult::Claimed]
        })
        .await
    }

    #[tokio::test]
    async fn the_batch_claim_gate_accepts_and_rejects_exactly_what_the_single_build_gate_does() {
        const QUEUED: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-queued.drv";
        const DONE: &str = "/nix/store/0c7kxbq0fdq6pnxpzhg5yvbbrylx4v3f-done.drv";
        const AVAILABLE: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-available.drv";
        use CaseDatabaseState::*;
        let rows = [
            ClaimComparisonRow {
                name: "queued",
                path: QUEUED,
                output_names_to_substitute: None,
                state: NoExtraState,
                claimed: true,
            },
            ClaimComparisonRow {
                name: "queued with an open job",
                path: QUEUED,
                output_names_to_substitute: None,
                state: BuildHasOpenJob,
                claimed: false,
            },
            ClaimComparisonRow {
                name: "queued on a closed connection",
                path: QUEUED,
                output_names_to_substitute: None,
                state: WorkerConnectionDisconnected,
                claimed: false,
            },
            ClaimComparisonRow {
                name: "fleet draining",
                path: QUEUED,
                output_names_to_substitute: None,
                state: Draining,
                claimed: false,
            },
            ClaimComparisonRow {
                name: "completed",
                path: DONE,
                output_names_to_substitute: None,
                state: NoExtraState,
                claimed: false,
            },
            ClaimComparisonRow {
                name: "build of a cache-available derivation",
                path: AVAILABLE,
                output_names_to_substitute: None,
                state: NoExtraState,
                claimed: false,
            },
            ClaimComparisonRow {
                name: "substitute missing dev",
                path: AVAILABLE,
                output_names_to_substitute: Some(&["out"]),
                state: NoExtraState,
                claimed: false,
            },
            ClaimComparisonRow {
                name: "substitute with out and dev",
                path: AVAILABLE,
                output_names_to_substitute: Some(&["out", "dev"]),
                state: NoExtraState,
                claimed: true,
            },
            ClaimComparisonRow {
                name: "substitute with the unneeded doc too",
                path: AVAILABLE,
                output_names_to_substitute: Some(&["out", "dev", "doc"]),
                state: NoExtraState,
                claimed: true,
            },
            ClaimComparisonRow {
                name: "substitute with no names",
                path: AVAILABLE,
                output_names_to_substitute: Some(&[]),
                state: NoExtraState,
                claimed: false,
            },
            ClaimComparisonRow {
                name: "substitute without a cache",
                path: QUEUED,
                output_names_to_substitute: Some(&["out"]),
                state: NoExtraState,
                claimed: false,
            },
        ];
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .derivation(QUEUED)
            .build_status(BuildStatus::Queued)
            .derivation(DONE)
            .build_status(BuildStatus::Completed)
            .derivation(AVAILABLE)
            .output("11111111111111111111111111111111")
            .named_output("22222222222222222222222222222222", "dev")
            .unneeded_output("33333333333333333333333333333333", "doc")
            .build_status(BuildStatus::Queued)
            .cache_available()
            .into_database()
            .await;
        let connection = db.ensure_open_worker_connection_id("w1").await;

        for row in &rows {
            let names = row
                .output_names_to_substitute
                .map(|names| names.iter().map(|name| (*name).to_owned()).collect());
            let claim = claim_for(&db, evaluation, row.path, names).await;
            let single = run_single_build_claim(&db, row, &claim, connection).await;
            let batch = batch_claim_in_rollback(&db, row, &claim, connection).await;
            assert_eq!((single, batch), (row.claimed, row.claimed), "{}", row.name);
        }
        db.finish().await;
    }
}
