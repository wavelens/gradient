/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::DbContext;
use crate::scheduling::assignment_record::abandon_open_assignments;
use crate::scheduling::build_attempt::latest_attempts;
use crate::sql::StatusWrite;
use crate::status::logging::record_phase_events_for_build_workers;
use crate::status::{TransitionChange, emit_transition_effects, enqueue_log_finalize};
use chrono::NaiveDateTime;
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::AttemptFailureReason;
use gradient_entity::dispatched_job::Model as MDispatchedJob;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{DerivationBuildId, DerivationId, DispatchedJobId, WorkerConnectionId};
use sea_orm::{ConnectionTrait, DbErr};
use std::collections::HashSet;
use uuid::Uuid;

crate::sql! {
    CLAIM_BUILD_BATCH_DISPATCH_ROWS = r#"
INSERT INTO dispatched_job
    (id, kind, evaluation_id, project, task, worker_id, worker_connection, job_id, score, queued_at, ready_at,
     dispatched_at, score_breakdown, worker_context, job_context, instance_context, candidates, created_at,
     missing_nar_size, missing_count, dependency_count)
SELECT p.id, p.kind, p.evaluation_id, p.project, p.task, p.worker_id, p.worker_connection, p.job_id, p.score,
       p.queued_at, p.ready_at, $2, coalesce(p.score_breakdown, 'null'::jsonb),
       coalesce(p.worker_context, 'null'::jsonb), coalesce(p.job_context, 'null'::jsonb),
       p.instance_context -> 0, p.candidates, $2, p.missing_nar_size, p.missing_count, p.dependency_count
FROM jsonb_to_recordset($1::jsonb) AS p(
    id uuid, derivation_build uuid, kind smallint, evaluation_id uuid, project uuid, task uuid,
    worker_id text, worker_connection uuid, job_id text, score double precision, queued_at timestamp,
    ready_at timestamp, score_breakdown jsonb, worker_context jsonb, job_context jsonb,
    instance_context jsonb, candidates jsonb, missing_nar_size bigint, missing_count integer, dependency_count integer,
    substitute boolean, output_names text[])
JOIN derivation_build db ON db.id = p.derivation_build
WHERE db.status = 1
  AND db.cache_available = p.substitute
  AND (NOT p.substitute OR NOT EXISTS (
        SELECT 1 FROM derivation_output o
        WHERE o.derivation = db.derivation
          AND o.name <> ALL(db.unneeded_outputs)
          AND o.name <> ALL(p.output_names)))
  AND NOT EXISTS (SELECT 1 FROM fleet_settings WHERE draining)
  AND EXISTS (SELECT 1 FROM evaluation e WHERE e.id = p.evaluation_id)
  AND EXISTS (
        SELECT 1 FROM worker_connection wc
        WHERE wc.id = p.worker_connection AND wc.disconnected_at IS NULL)
ON CONFLICT (job_id) WHERE finished_at IS NULL DO NOTHING
RETURNING id
"#,
        params = [
            Text(r#"[{"id": "00000000-0000-7000-8000-000000000001", "derivation_build": "00000000-0000-7000-8000-000000000002", "kind": 1, "evaluation_id": "00000000-0000-7000-8000-000000000003", "project": "00000000-0000-7000-8000-000000000004", "worker_id": "worker", "worker_connection": "00000000-0000-7000-8000-000000000005", "job_id": "build:00000000-0000-7000-8000-000000000002", "score": 0, "queued_at": "2026-01-01T00:00:00", "score_breakdown": {}, "worker_context": {}, "job_context": {}, "substitute": false, "output_names": []}]"#),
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
ORDER BY v.evaluation, db.derivation
ON CONFLICT (evaluation, derivation) DO NOTHING
RETURNING derivation
"#,
        params = [NewUuids(64), EvaluationIds(64), SharedBuildIds(64), Now];

    CLAIM_BUILD_BATCH_OPEN_ATTEMPTS = r#"
INSERT INTO build_attempt (id, build_job, derivation_build, dispatched_job, substitute, outcome, build_context, build_started_at, created_at)
SELECT v.id, bj.id, v.derivation_build, v.dispatched_job, v.substitute, 0, v.build_context, $6, $6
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

fn query_builds_without_compile_cache_sql() -> String {
    format!(
        "SELECT bj.derivation_build AS id FROM build_job bj \
         JOIN evaluation e ON e.id = bj.evaluation \
         LEFT JOIN task t ON t.id = e.task \
         WHERE bj.derivation_build = ANY($1::uuid[]) AND e.status NOT IN ({}) \
           AND NOT coalesce(t.enable_compile_cache, false) \
         UNION \
         SELECT ba.derivation_build FROM build_attempt ba \
         WHERE ba.derivation_build = ANY($1::uuid[]) AND ba.reason = {}",
        crate::sql::status::eval_in(&EvaluationStatus::TERMINAL),
        AttemptFailureReason::WorkerLost as i32
    )
}

crate::sql_fn! {
    QUERY_BUILDS_WITHOUT_COMPILE_CACHE = query_builds_without_compile_cache_sql,
        params = [SharedBuildIds(64)];
}

#[derive(Debug, Clone)]
pub struct BuildClaim {
    pub dispatch_row: MDispatchedJob,
    pub derivation_build: DerivationBuildId,
    pub output_names_to_substitute: Option<Vec<String>>,
    pub build_context: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchClaimResult {
    pub results: Vec<BuildClaimResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildClaimResult {
    Claimed,
    ClaimRejected,
    BuildAborted,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkerClaims<'a> {
    pub worker_id: &'a str,
    pub connection: WorkerConnectionId,
    pub claims: &'a [BuildClaim],
}

struct WorkerBuildClaim<'a> {
    worker_id: &'a str,
    connection: WorkerConnectionId,
    claim: &'a BuildClaim,
}

pub async fn claim_builds_for_workers(
    ctx: &DbContext,
    workers: &[WorkerClaims<'_>],
) -> Result<Vec<BatchClaimResult>, DbErr> {
    let claims: Vec<WorkerBuildClaim> = workers
        .iter()
        .flat_map(|worker| {
            worker.claims.iter().map(|claim| WorkerBuildClaim {
                worker_id: worker.worker_id,
                connection: worker.connection,
                claim,
            })
        })
        .collect();
    let results = if claims.is_empty() {
        Vec::new()
    } else {
        let now = gradient_types::now();
        let won_dispatch_ids = insert_dispatched_jobs(&ctx.worker_db, &claims, now).await?;
        start_claimed_builds(ctx, &claims, &won_dispatch_ids, now).await?
    };

    let mut results = results.into_iter();
    Ok(workers
        .iter()
        .map(|worker| BatchClaimResult {
            results: results.by_ref().take(worker.claims.len()).collect(),
        })
        .collect())
}

async fn start_claimed_builds(
    ctx: &DbContext,
    claims: &[WorkerBuildClaim<'_>],
    won_dispatch_ids: &HashSet<DispatchedJobId>,
    now: NaiveDateTime,
) -> Result<Vec<BuildClaimResult>, DbErr> {
    let db = &ctx.worker_db;
    let won: Vec<(&str, &BuildClaim)> = claims
        .iter()
        .filter(|worker_claim| won_dispatch_ids.contains(&worker_claim.claim.dispatch_row.id))
        .map(|worker_claim| (worker_claim.worker_id, worker_claim.claim))
        .collect();
    let won_build_ids: Vec<DerivationBuildId> = won
        .iter()
        .map(|(_, claim)| claim.derivation_build)
        .collect();
    let moved = mark_queued_builds_building(db, &won_build_ids, now).await?;
    let moved_builds: HashSet<DerivationBuildId> = moved.iter().map(|&(build, _)| build).collect();
    let (started, stale): (Vec<_>, Vec<_>) = won
        .into_iter()
        .partition(|(_, claim)| moved_builds.contains(&claim.derivation_build));
    if !started.is_empty() {
        record_claims_that_started_building(ctx, &started, &moved, now).await?;
    }
    let stale_dispatch_ids: Vec<DispatchedJobId> = stale
        .iter()
        .map(|(_, claim)| claim.dispatch_row.id)
        .collect();
    abandon_open_assignments(db, &stale_dispatch_ids).await?;

    let started_dispatch_ids: HashSet<DispatchedJobId> = started
        .iter()
        .map(|(_, claim)| claim.dispatch_row.id)
        .collect();
    let unstarted_build_ids: Vec<DerivationBuildId> = claims
        .iter()
        .map(|worker_claim| worker_claim.claim)
        .filter(|claim| !started_dispatch_ids.contains(&claim.dispatch_row.id))
        .map(|claim| claim.derivation_build)
        .collect();
    let aborted = aborted_derivation_build_ids(db, &unstarted_build_ids).await?;

    Ok(claims
        .iter()
        .map(|worker_claim| {
            let claim = worker_claim.claim;
            if started_dispatch_ids.contains(&claim.dispatch_row.id) {
                BuildClaimResult::Claimed
            } else if aborted.contains(&claim.derivation_build) {
                BuildClaimResult::BuildAborted
            } else {
                BuildClaimResult::ClaimRejected
            }
        })
        .collect())
}

pub(crate) async fn record_claims_that_started_building(
    ctx: &DbContext,
    started_by_worker: &[(&str, &BuildClaim)],
    moved: &[(DerivationBuildId, DerivationId)],
    now: NaiveDateTime,
) -> Result<(), DbErr> {
    let db = &ctx.worker_db;
    let started: Vec<&BuildClaim> = started_by_worker.iter().map(|(_, claim)| *claim).collect();
    let started_build_ids: Vec<DerivationBuildId> =
        started.iter().map(|claim| claim.derivation_build).collect();
    let inserted = insert_claimed_build_jobs(db, &started, now).await?;
    ctx.request_signature_sweep_to_check_parent_build_derivations(inserted);
    let superseded = latest_attempts(db, &started_build_ids).await?;
    insert_build_attempts(db, &started, now).await?;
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
    let started_builds_by_worker: Vec<(Uuid, &str)> = started_by_worker
        .iter()
        .map(|(worker_id, claim)| (claim.derivation_build.into_inner(), *worker_id))
        .collect();
    record_phase_events_for_build_workers(
        db,
        &started_builds_by_worker,
        i16::from(BuildStatus::Building),
        now,
    )
    .await
}

fn claims_to_json(claims: &[WorkerBuildClaim<'_>]) -> String {
    let rows = claims
        .iter()
        .map(|worker_claim| {
            let claim = worker_claim.claim;
            let row = &claim.dispatch_row;
            serde_json::json!({
                "id": row.id,
                "derivation_build": claim.derivation_build,
                "kind": i16::from(row.kind),
                "evaluation_id": row.evaluation_id,
                "project": row.project,
                "task": row.task,
                "worker_id": worker_claim.worker_id,
                "worker_connection": worker_claim.connection,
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
                "candidates": row.candidates,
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
    claims: &[WorkerBuildClaim<'_>],
    now: NaiveDateTime,
) -> Result<HashSet<DispatchedJobId>, DbErr> {
    db.query_all_raw(
        CLAIM_BUILD_BATCH_DISPATCH_ROWS.bind([claims_to_json(claims).into(), now.into()]),
    )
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

pub async fn query_builds_without_compile_cache(
    db: &impl ConnectionTrait,
    builds: &[DerivationBuildId],
) -> Result<HashSet<DerivationBuildId>, DbErr> {
    build_ids_from_query(db, &QUERY_BUILDS_WITHOUT_COMPILE_CACHE, builds).await
}

async fn aborted_derivation_build_ids(
    db: &impl ConnectionTrait,
    builds: &[DerivationBuildId],
) -> Result<HashSet<DerivationBuildId>, DbErr> {
    build_ids_from_query(db, &CLAIM_BUILD_BATCH_ABORTED, builds).await
}

async fn build_ids_from_query(
    db: &impl ConnectionTrait,
    query: &crate::sql::Query,
    builds: &[DerivationBuildId],
) -> Result<HashSet<DerivationBuildId>, DbErr> {
    if builds.is_empty() {
        return Ok(HashSet::new());
    }

    let ids: Vec<Uuid> = builds.iter().map(|build| build.into_inner()).collect();
    db.query_all_raw(query.bind([ids.into()]))
        .await?
        .iter()
        .map(|row| row.try_get::<Uuid>("", "id").map(DerivationBuildId::new))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduling::assignment_record::{ClaimGate, claim_assignment};
    use crate::scheduling::build_input_closure::input_closure_rows_after_commit;
    use crate::scheduling::dependency_graph::{DependencyGraph, EvaluationDerivation};
    use crate::test_ctx::{count, in_one_transaction, in_rolled_back_transaction};
    use gradient_entity::dispatched_job::DispatchedJobOutcome;
    use gradient_entity::ids::EvaluationId;
    use gradient_entity::worker_connection::{
        Column as CWorkerConnection, Entity as EWorkerConnection,
    };
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::{build_assignment, shape};
    use sea_orm::sea_query::Expr;
    use sea_orm::{
        ActiveModelTrait, ColumnTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction,
        EntityTrait, IntoActiveModel, QueryFilter, Statement,
    };
    use std::sync::{Arc, Mutex};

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

    async fn claim_builds_for_w1(
        ctx: &DbContext,
        connection: WorkerConnectionId,
        claims: &[BuildClaim],
    ) -> Vec<BuildClaimResult> {
        let worker = WorkerClaims {
            worker_id: "w1",
            connection,
            claims,
        };
        let mut results = claim_builds_for_workers(ctx, &[worker])
            .await
            .expect("Run the claim.");
        results.pop().expect("One result per worker.").results
    }

    async fn claim(
        db: &DatabaseConnection,
        connection: WorkerConnectionId,
        claims: &[BuildClaim],
    ) -> Vec<BuildClaimResult> {
        in_one_transaction(db, async |ctx, _| {
            claim_builds_for_w1(ctx, connection, claims).await
        })
        .await
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "The test can compare rows with SQL that the entities don't cover."
    )]
    async fn read_claim_rows(transaction: &DatabaseTransaction) -> Vec<String> {
        let mut rows = Vec::new();
        for sql in [
            "SELECT concat_ws(' ', id, worker_id, worker_connection, job_id, finished_at IS NULL) AS row FROM dispatched_job ORDER BY 1",
            "SELECT concat_ws(' ', derivation_build, dispatched_job, substitute, outcome) AS row FROM build_attempt ORDER BY 1",
            "SELECT concat_ws(' ', id, status, dispatched_at IS NOT NULL) AS row FROM derivation_build ORDER BY 1",
            "SELECT concat_ws(' ', subject_id, phase, worker_id) AS row FROM phase_event ORDER BY 1",
        ] {
            let found = transaction
                .query_all_raw(Statement::from_string(DatabaseBackend::Postgres, sql))
                .await
                .expect("Read the claimed rows.");
            rows.extend(
                found
                    .iter()
                    .map(|row| row.try_get::<String>("", "row").expect("A text row.")),
            );
        }
        rows
    }

    #[tokio::test]
    async fn test_claim_inserts_job_rows_sorted_by_evaluation_and_derivation() {
        let evaluations = [EvaluationId::now_v7(), EvaluationId::now_v7()];
        let paths: Vec<String> = (0..8).map(path).collect();
        let mut fixture = shape()
            .evaluation(evaluations[1])
            .evaluation(evaluations[0]);
        for path in &paths {
            fixture = fixture.derivation(path).build_status(BuildStatus::Queued);
        }
        let db = fixture.into_database().await;
        let connection = db.ensure_open_worker_connection_id("w1").await;
        let mut claims = Vec::new();
        for (index, path) in paths.iter().enumerate().rev() {
            claims.push(claim_for(&db, evaluations[index % 2], path, None).await);
        }

        claim(&db.connection(), connection, &claims).await;

        let row = "SELECT concat_ws(' ', evaluation, derivation) FROM build_job ORDER BY";
        let inserted = db.texts(&format!("{row} ctid")).await;
        let sorted = db.texts(&format!("{row} evaluation, derivation")).await;
        db.finish().await;
        assert_eq!(inserted.len(), paths.len());
        assert_eq!(inserted, sorted);
    }

    #[tokio::test]
    async fn claims_of_two_workers_in_one_call_equal_two_calls() {
        let evaluation = EvaluationId::now_v7();
        let paths: Vec<String> = (0..4).map(path).collect();
        let mut fixture = shape().evaluation(evaluation);
        for (index, path) in paths.iter().enumerate() {
            let status = if index == 3 {
                BuildStatus::Aborted
            } else {
                BuildStatus::Queued
            };
            fixture = fixture.derivation(path).build_status(status);
        }
        let db = fixture.into_database().await;
        let w1 = db.ensure_open_worker_connection_id("w1").await;
        let w2 = db.ensure_open_worker_connection_id("w2").await;
        let mut claims = Vec::new();
        for path in &paths {
            claims.push(claim_for(&db, evaluation, path, None).await);
        }
        let (of_w1, of_w2) = claims.split_at(2);
        let workers = [
            WorkerClaims {
                worker_id: "w1",
                connection: w1,
                claims: of_w1,
            },
            WorkerClaims {
                worker_id: "w2",
                connection: w2,
                claims: of_w2,
            },
        ];

        let (in_one_call, rows_of_one_call) =
            in_rolled_back_transaction(&db.connection(), async |ctx, transaction| {
                let results = claim_builds_for_workers(ctx, &workers)
                    .await
                    .expect("Run the claims of both workers.");
                (results, read_claim_rows(transaction).await)
            })
            .await;
        let (in_two_calls, rows_of_two_calls) =
            in_rolled_back_transaction(&db.connection(), async |ctx, transaction| {
                let mut results = Vec::new();
                for worker in &workers {
                    results.extend(
                        claim_builds_for_workers(ctx, std::slice::from_ref(worker))
                            .await
                            .expect("Run the claims of one worker."),
                    );
                }
                (results, read_claim_rows(transaction).await)
            })
            .await;

        assert_eq!(in_one_call, in_two_calls);
        assert_eq!(rows_of_one_call, rows_of_two_calls);
        assert_eq!(
            in_one_call[1].results,
            [BuildClaimResult::Claimed, BuildClaimResult::BuildAborted]
        );
        assert_eq!(rows_of_one_call.len(), 3 + 3 + 4 + 3);
        db.finish().await;
    }

    #[tokio::test]
    async fn two_workers_claiming_one_build_in_one_call_start_it_once() {
        let evaluation = EvaluationId::now_v7();
        let build = path(1);
        let db = shape()
            .evaluation(evaluation)
            .derivation(&build)
            .build_status(BuildStatus::Queued)
            .into_database()
            .await;
        let w1 = db.ensure_open_worker_connection_id("w1").await;
        let w2 = db.ensure_open_worker_connection_id("w2").await;
        let of_w1 = [claim_for(&db, evaluation, &build, None).await];
        let of_w2 = [claim_for(&db, evaluation, &build, None).await];
        let workers = [
            WorkerClaims {
                worker_id: "w1",
                connection: w1,
                claims: &of_w1,
            },
            WorkerClaims {
                worker_id: "w2",
                connection: w2,
                claims: &of_w2,
            },
        ];

        let results = in_one_transaction(&db.connection(), async |ctx, _| {
            claim_builds_for_workers(ctx, &workers)
                .await
                .expect("Run the claims of both workers.")
        })
        .await;

        let results: Vec<_> = results.into_iter().map(|batch| batch.results).collect();
        assert_eq!(
            results,
            [
                vec![BuildClaimResult::Claimed],
                vec![BuildClaimResult::ClaimRejected]
            ]
        );
        let conn = db.connection();
        assert_eq!(count(&conn, "SELECT count(*) FROM dispatched_job").await, 1);
        assert_eq!(count(&conn, "SELECT count(*) FROM build_attempt").await, 1);
        db.finish().await;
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
                "SELECT count(*) FROM build_attempt WHERE outcome = 0 AND build_started_at IS NOT NULL AND dispatched_job IS NOT NULL"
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
    async fn the_claim_transaction_runs_no_closure_statement() {
        let evaluation = EvaluationId::now_v7();
        let built: Vec<String> = (2..5).map(path).collect();
        let mut fixture = shape()
            .evaluation(evaluation)
            .derivation(&path(1))
            .output("11111111111111111111111111111111");
        for built_path in &built {
            fixture = fixture
                .derivation(built_path)
                .depends_on(&path(1))
                .build_status(BuildStatus::Queued);
        }
        let db = fixture.into_database().await;
        let connection = db.ensure_open_worker_connection_id("w1").await;
        let input_id = db.id_of(&path(1)).await;
        let (mut claims, mut built_ids) = (Vec::new(), Vec::new());
        for built_path in &built {
            claims.push(claim_for(&db, evaluation, built_path, None).await);
            built_ids.push(db.id_of(built_path).await);
        }
        let graph = DependencyGraph::default();
        let graph_entry = |id, index: usize, build_dependency_ids| EvaluationDerivation {
            id,
            hash: format!("{index:0>32}"),
            name: format!("build-{index}"),
            drv_file_reported: true,
            build_dependency_ids,
        };
        let mut entries = vec![graph_entry(input_id, 1, Vec::new())];
        entries.extend(
            (2..5)
                .zip(&built_ids)
                .map(|(index, &id)| graph_entry(id, index, vec![input_id])),
        );
        graph.add_derivations(None, &entries);
        let statements = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut counted = db.connection();
        let recorded = Arc::clone(&statements);
        counted.set_metric_callback(move |info| {
            recorded.lock().unwrap().push(info.statement.sql.clone());
        });

        let results = claim(&counted, connection, &claims).await;
        let claim_statements = std::mem::take(&mut *statements.lock().unwrap());
        input_closure_rows_after_commit(&counted, &graph, &built_ids)
            .await
            .unwrap();
        let dispatch_statements = statements.lock().unwrap().clone();

        let runs = |statements: &[String], walk: &str| {
            statements.iter().filter(|sql| sql.contains(walk)).count()
        };
        assert_eq!(results, [BuildClaimResult::Claimed; 3]);
        assert!(!claim_statements.is_empty());
        assert_eq!(runs(&claim_statements, "drv_closure"), 0);
        assert_eq!(runs(&claim_statements, "path_closure"), 0);
        assert_eq!(runs(&dispatch_statements, "drv_closure"), 0);
        assert_eq!(runs(&dispatch_statements, "path_closure"), 1);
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
    async fn a_claim_for_a_missing_evaluation_is_rejected_and_the_other_build_is_claimed() {
        let evaluation = EvaluationId::now_v7();
        let (kept, orphaned) = (path(1), path(2));
        let db = shape()
            .evaluation(evaluation)
            .derivation(&kept)
            .build_status(BuildStatus::Queued)
            .derivation(&orphaned)
            .build_status(BuildStatus::Queued)
            .into_database()
            .await;
        let connection = db.ensure_open_worker_connection_id("w1").await;
        let mut orphaned_claim = claim_for(&db, evaluation, &orphaned, None).await;
        orphaned_claim.dispatch_row.evaluation_id = EvaluationId::now_v7();
        let claims = [
            claim_for(&db, evaluation, &kept, None).await,
            orphaned_claim,
        ];

        let results = claim(&db.connection(), connection, &claims).await;

        let conn = db.connection();
        assert_eq!(
            results,
            [BuildClaimResult::Claimed, BuildClaimResult::ClaimRejected]
        );
        assert_eq!(count(&conn, "SELECT count(*) FROM build_job").await, 1);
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

        let claims: Vec<WorkerBuildClaim> = claims
            .iter()
            .map(|claim| WorkerBuildClaim {
                worker_id: "w1",
                connection,
                claim,
            })
            .collect();

        let results = in_one_transaction(&db.connection(), async |ctx, _| {
            let now = gradient_types::now();
            let won = insert_dispatched_jobs(&ctx.worker_db, &claims, now)
                .await
                .expect("Insert the dispatch rows.");
            ctx.worker_db
                .execute_unprepared(&format!(
                    "UPDATE derivation_build SET status = {} WHERE id = '{aborted_build}'",
                    i16::from(BuildStatus::Aborted)
                ))
                .await
                .expect("Abort the build.");
            start_claimed_builds(ctx, &claims, &won, now)
                .await
                .expect("Start the claimed builds.")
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
    async fn a_claim_stores_the_refusals_before_the_assignment() {
        let evaluation = EvaluationId::now_v7();
        let (refused, at_once) = (path(1), path(2));
        let db = shape()
            .evaluation(evaluation)
            .derivation(&refused)
            .build_status(BuildStatus::Queued)
            .derivation(&at_once)
            .build_status(BuildStatus::Queued)
            .into_database()
            .await;
        let connection = db.ensure_open_worker_connection_id("w1").await;
        let mut with_refusals = claim_for(&db, evaluation, &refused, None).await;
        with_refusals.dispatch_row.candidates = Some(serde_json::json!([{"worker_id": "w2"}]));
        let without_refusals = claim_for(&db, evaluation, &at_once, None).await;

        let results = claim(
            &db.connection(),
            connection,
            &[with_refusals, without_refusals],
        )
        .await;

        let conn = db.connection();
        assert_eq!(results, [BuildClaimResult::Claimed; 2]);
        for condition in [
            "candidates -> 0 ->> 'worker_id' = 'w2'",
            "candidates IS NULL",
        ] {
            let sql = format!("SELECT count(*) FROM dispatched_job WHERE {condition}");
            assert_eq!(count(&conn, &sql).await, 1, "{condition}");
        }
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
    ) -> Option<String> {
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
            let claimed = claim_assignment(transaction, dispatch_row, gate)
                .await
                .expect("Run the single claim.");
            if !claimed {
                return None;
            }
            insert_claimed_build_jobs(transaction, &[claim], gradient_types::now())
                .await
                .expect("Write the build job.");
            let derivation =
                gradient_entity::derivation_build::Entity::find_by_id(claim.derivation_build)
                    .one(transaction)
                    .await
                    .expect("Read the shared build.")
                    .expect("The shared build exists.")
                    .derivation;
            let build_job = gradient_entity::build_job::Entity::find()
                .filter(
                    gradient_entity::build_job::Column::Evaluation
                        .eq(claim.dispatch_row.evaluation_id),
                )
                .filter(gradient_entity::build_job::Column::Derivation.eq(derivation))
                .one(transaction)
                .await
                .expect("Read the build job.")
                .expect("The build job exists.");
            crate::scheduling::build_attempt::open_attempt(
                transaction,
                build_job.id,
                claim.derivation_build,
                claim.dispatch_row.id,
                claim.output_names_to_substitute.is_some(),
                claim.build_context.clone(),
            )
            .await
            .expect("Open the attempt.");
            Some(build_attempt_column_presence(transaction).await)
        })
        .await
    }

    async fn batch_claim_in_rollback(
        db: &TestDatabase,
        row: &ClaimComparisonRow,
        claim: &BuildClaim,
        connection: WorkerConnectionId,
    ) -> Option<String> {
        in_rolled_back_transaction(&db.connection(), async |ctx, transaction| {
            write_extra_case_state(transaction, row.state, claim, connection).await;
            match claim_builds_for_w1(ctx, connection, std::slice::from_ref(claim)).await[..] {
                [BuildClaimResult::Claimed] => {
                    Some(build_attempt_column_presence(transaction).await)
                }
                _ => None,
            }
        })
        .await
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "The test reads every column of the row without listing the columns."
    )]
    async fn build_attempt_column_presence(transaction: &DatabaseTransaction) -> String {
        transaction
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT jsonb_object_agg(c.key, c.value <> 'null'::jsonb)::text AS row FROM build_attempt ba, jsonb_each(to_jsonb(ba)) c",
            ))
            .await
            .expect("Read the attempt.")
            .expect("One attempt row.")
            .try_get::<String>("", "row")
            .expect("A text row.")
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
            assert_eq!(
                (single.is_some(), batch.is_some()),
                (row.claimed, row.claimed),
                "{}",
                row.name
            );
            assert_eq!(single, batch, "{}: filled attempt columns", row.name);
        }
        db.finish().await;
    }
}
