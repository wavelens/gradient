/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_scheduler::jobs::eval_job_key;
use gradient_types::ids::EvaluationId;
use gradient_wire::codec;
use gradient_wire::messages::{ClientMessage, GradientCapabilities, JobKind};
use gradient_wire::types::{DiscoveredDerivation, JobUpdateKind};
use gradient_wire::{MAX_PROTO_BATCH_BYTES, PROTO_VERSIONS, chunk_by_encoded_size};
use gradient_worker_client::testing::{Assignment, ProtoPeer};
use sea_orm::sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sea_orm::{ConnectionTrait, DatabaseConnection, SqlxPostgresConnector};

use super::server::{EVAL_WORKER_ID, SpeedTestServer};
use super::workers::{SimulatedWorker, WorkerFrameCounts, send_heartbeat};
use super::workload::SyntheticGraph;
use tokio::sync::watch;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

gradient_db::sql! {
    pub(crate) EVALUATION_STATUS_SQL = "SELECT status FROM evaluation WHERE id = $1",
        params = [EvaluationId];
}

gradient_db::sql! {
    COMPLETED_BUILD_COUNT_BY_EVALUATION_SQL = "SELECT count(*) AS count FROM derivation_build b \
        WHERE b.status = $2 \
        AND b.id IN (SELECT j.derivation_build FROM build_job j WHERE j.evaluation = $1)",
        params = [EvaluationId, Int(3)];

    DERIVATION_BUILD_STATUS_COUNT_SQL = "SELECT b.status, count(*) AS count FROM derivation_build b \
        WHERE b.id IN (SELECT j.derivation_build FROM build_job j WHERE j.evaluation = $1) \
        GROUP BY b.status",
        params = [EvaluationId];
}

gradient_db::sql! {
    pub(crate) PARENTS_BLOCKED_SQL = "SELECT EXISTS (SELECT 1 FROM derivation_build b \
        JOIN derivation d ON d.id = b.derivation \
        WHERE d.hash = $1 AND b.last_unblocked_parent_id IS NOT NULL) AS blocked",
        params = [Text("hash")];
}

pub(crate) struct ReportedEvaluation {
    pub evaluation: EvaluationId,
    pub claimed_at: Instant,
    pub reported_at: Instant,
    pub frames: WorkerFrameCounts,
}

pub(crate) struct TransactionCountingConnection {
    connection: DatabaseConnection,
    harness_transaction_count: AtomicI64,
}

impl TransactionCountingConnection {
    pub async fn connect(database: &str) -> anyhow::Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(PgConnectOptions::new().database(database))
            .await?;
        let connection = SqlxPostgresConnector::from_sqlx_postgres_pool(pool);
        // Prepared status queries add one transaction commit each. Warm up that statement here before measurement, on the single connection that all later reads reuse.
        connection
            .query_one_raw(EVALUATION_STATUS_SQL.bind([EvaluationId::now_v7().into_inner().into()]))
            .await?;
        connection
            .query_one_raw(PARENTS_BLOCKED_SQL.bind([String::new().into()]))
            .await?;
        Ok(Self {
            connection,
            harness_transaction_count: AtomicI64::new(0),
        })
    }

    pub async fn read(&self, evaluation: EvaluationId) -> anyhow::Result<EvaluationStatus> {
        self.harness_transaction_count
            .fetch_add(1, Ordering::Relaxed);
        EVALUATION_STATUS_SQL
            .scalar(&self.connection, [evaluation.into_inner().into()], "status")
            .await
            .with_context(|| format!("no evaluation {evaluation}"))
    }

    pub async fn derivation_has_blocked_parents(&self, hash: &str) -> anyhow::Result<bool> {
        self.harness_transaction_count
            .fetch_add(1, Ordering::Relaxed);
        Ok(PARENTS_BLOCKED_SQL
            .scalar(&self.connection, [hash.into()], "blocked")
            .await?)
    }

    pub fn harness_transaction_count(&self) -> i64 {
        self.harness_transaction_count.load(Ordering::Relaxed)
    }
}

pub(crate) async fn report_evaluation(
    server: &SpeedTestServer,
    graph: &SyntheticGraph,
    give_up_at: Instant,
) -> anyhow::Result<ReportedEvaluation> {
    let capabilities = GradientCapabilities {
        eval: true,
        network: true,
        ..Default::default()
    };
    let spec = server.worker_connection_settings(EVAL_WORKER_ID.to_owned(), capabilities, 1);
    let mut peer = ProtoPeer::connect(&server.proto_url, spec).await?;
    let assignment = peer.claim(JobKind::Flake).await?;
    let claimed_at = Instant::now();
    let expected = eval_job_key(server.evaluation, 0);
    anyhow::ensure!(
        assignment.job_id == expected,
        "the evaluation worker got the job {} instead of {expected}",
        assignment.job_id
    );
    let reported = async {
        run_evaluation_job(&peer, &assignment).await?;
        send_result_batches(&peer, &assignment, &graph.derivations).await?;
        peer.complete(&assignment).await?;
        let reported_at = Instant::now();
        wait_until_completion_applied(server, give_up_at).await?;
        anyhow::Ok(reported_at)
    };
    let idle_worker = SimulatedWorker::new(String::new(), 0.0, watch::channel(true).1);
    let worker_liveness_task = send_heartbeat(&peer, &idle_worker);
    let reported_at = tokio::select! {
        reported_at = reported => reported_at?,
        () = worker_liveness_task => anyhow::bail!("the evaluation worker connection closed"),
    };
    let (to_server, from_server) = peer.sent_and_received_frame_counts();
    Ok(ReportedEvaluation {
        evaluation: server.evaluation,
        claimed_at,
        reported_at,
        frames: WorkerFrameCounts {
            to_server,
            from_server,
        },
    })
}

pub(crate) async fn wait_for_evaluation_finished(
    server: &SpeedTestServer,
    evaluation: EvaluationId,
    give_up_at: Instant,
    worker_failure: impl Future<Output = anyhow::Error>,
) -> anyhow::Result<Instant> {
    let mut worker_failure = std::pin::pin!(worker_failure);
    loop {
        let status = server.counting_connection.read(evaluation).await?;
        if status == EvaluationStatus::Completed {
            return Ok(Instant::now());
        }
        if !status.is_active() {
            let counts = format_evaluation_build_status_counts(server, evaluation).await?;
            anyhow::bail!(
                "Evaluation {evaluation} ended with status {status:?}. Number of builds per status: {counts}"
            );
        }
        if Instant::now() >= give_up_at {
            let counts = format_evaluation_build_status_counts(server, evaluation).await?;
            anyhow::bail!(
                "Evaluation {evaluation} didn't complete before the run deadline. Build counts by status: {counts}"
            );
        }
        tokio::select! {
            () = tokio::time::sleep(POLL_INTERVAL) => {}
            failure = &mut worker_failure => return Err(failure),
        }
    }
}

async fn run_evaluation_job(peer: &ProtoPeer, assignment: &Assignment) -> anyhow::Result<()> {
    for update in [
        JobUpdateKind::Fetching,
        JobUpdateKind::FetchResult {
            flake_source: None,
            flake_generated: false,
            nix_channel_pins: Vec::new(),
        },
        JobUpdateKind::EvaluatingFlake,
        JobUpdateKind::EvaluatingDerivations,
    ] {
        peer.send(ClientMessage::JobUpdate {
            job_id: assignment.job_id.clone(),
            assignment_id: assignment.assignment_id.clone(),
            update,
            update_number: 0,
        })
        .await?;
    }
    Ok(())
}

async fn send_result_batches(
    peer: &ProtoPeer,
    assignment: &Assignment,
    derivations: &[DiscoveredDerivation],
) -> anyhow::Result<()> {
    let batches = chunk_by_encoded_size(
        derivations.iter().collect(),
        MAX_PROTO_BATCH_BYTES,
        |derivation| {
            codec::to_bytes(*derivation, *PROTO_VERSIONS.end()).map_or(0, |bytes| bytes.len())
        },
    );
    for batch in batches {
        let derivations = batch.into_iter().cloned().collect();
        peer.send(ClientMessage::JobUpdate {
            job_id: assignment.job_id.clone(),
            assignment_id: assignment.assignment_id.clone(),
            update: JobUpdateKind::EvalResult {
                derivations,
                warnings: Vec::new(),
                errors: Vec::new(),
            },
            update_number: 0,
        })
        .await?;
    }
    Ok(())
}

async fn wait_until_completion_applied(
    server: &SpeedTestServer,
    give_up_at: Instant,
) -> anyhow::Result<()> {
    while matches!(
        server.counting_connection.read(server.evaluation).await?,
        EvaluationStatus::Queued
            | EvaluationStatus::Fetching
            | EvaluationStatus::EvaluatingFlake
            | EvaluationStatus::EvaluatingDerivation
    ) {
        anyhow::ensure!(
            Instant::now() < give_up_at,
            "the server did not apply the completed evaluation job"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    Ok(())
}

pub(crate) async fn count_completed_derivation_builds(
    db: &impl ConnectionTrait,
    evaluation: EvaluationId,
) -> anyhow::Result<u64> {
    let count: i64 = COMPLETED_BUILD_COUNT_BY_EVALUATION_SQL
        .scalar(
            db,
            [
                evaluation.into_inner().into(),
                (BuildStatus::Completed as i32).into(),
            ],
            "count",
        )
        .await?;
    Ok(u64::try_from(count)?)
}

async fn format_evaluation_build_status_counts(
    server: &SpeedTestServer,
    evaluation: EvaluationId,
) -> anyhow::Result<String> {
    let mut counts = BTreeMap::<String, i64>::new();
    for row in server
        .db
        .connection()
        .query_all_raw(DERIVATION_BUILD_STATUS_COUNT_SQL.bind([evaluation.into_inner().into()]))
        .await?
    {
        let status = row.try_get::<BuildStatus>("", "status")?;
        *counts.entry(format!("{status:?}")).or_default() += row.try_get::<i64>("", "count")?;
    }
    Ok(counts
        .iter()
        .map(|(status, count)| format!("{status}: {count}"))
        .collect::<Vec<_>>()
        .join(", "))
}

#[cfg(test)]
mod tests {
    use gradient_fixtures::shape::shape;

    use super::*;

    #[tokio::test]
    async fn completed_builds_are_counted_for_an_evaluation_above_the_bind_limit() {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        db.execute(&format!(
            "INSERT INTO derivation (id, hash, name, architecture, inputs_recorded, created_at) \
             SELECT uuidv7(), lpad(g::text, 32, '0'), 'd', '', false, now() \
             FROM generate_series(1, 70000) g; \
             INSERT INTO derivation_build (id, derivation, status, cache_available, \
             unneeded_outputs, probed, substituted, fetchable, blocking_deps, \
             missing_runtime_deps, wanted, prioritized, attempt, created_at, updated_at) \
             SELECT uuidv7(), d.id, {completed}, false, '{{}}', false, false, false, 0, 0, \
             true, false, 0, now(), now() FROM derivation d; \
             INSERT INTO build_job (id, evaluation, derivation, derivation_build, score, \
             score_breakdown, aborted, created_at) \
             SELECT uuidv7(), '{evaluation}', b.derivation, b.id, 0, 'null', false, now() \
             FROM derivation_build b",
            completed = BuildStatus::Completed as i32,
        ))
        .await;

        assert_eq!(
            count_completed_derivation_builds(&db.connection(), evaluation)
                .await
                .unwrap(),
            70_000
        );
        db.finish().await;
    }
}
