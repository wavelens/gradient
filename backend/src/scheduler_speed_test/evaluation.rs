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
use gradient_entity::{build_job, derivation_build};
use gradient_scheduler::jobs::eval_job_key;
use gradient_types::ids::{DerivationBuildId, EvaluationId};
use gradient_wire::codec;
use gradient_wire::messages::{ClientMessage, GradientCapabilities, JobKind};
use gradient_wire::types::{DiscoveredDerivation, JobUpdateKind};
use gradient_wire::{MAX_PROTO_BATCH_BYTES, PROTO_VERSIONS, chunk_by_encoded_size};
use gradient_worker_client::testing::{Assignment, ProtoPeer};
use sea_orm::sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QuerySelect, SqlxPostgresConnector,
};

use super::server::{EVAL_WORKER_ID, SpeedTestServer};
use super::workers::WorkerFrameCounts;
use super::workload::SyntheticGraph;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

gradient_db::sql! {
    pub(crate) EVALUATION_STATUS_SQL = "SELECT status FROM evaluation WHERE id = $1",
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
    run_evaluation_job(&peer, &assignment).await?;
    send_result_batches(&peer, &assignment, graph.derivations.clone()).await?;
    peer.complete(&assignment).await?;
    let reported_at = Instant::now();
    wait_until_completion_applied(server, give_up_at).await?;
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
        })
        .await?;
    }
    Ok(())
}

async fn send_result_batches(
    peer: &ProtoPeer,
    assignment: &Assignment,
    derivations: Vec<DiscoveredDerivation>,
) -> anyhow::Result<()> {
    let batches = chunk_by_encoded_size(derivations, MAX_PROTO_BATCH_BYTES, |derivation| {
        codec::to_bytes(derivation, *PROTO_VERSIONS.end()).map_or(0, |bytes| bytes.len())
    });
    for derivations in batches {
        peer.send(ClientMessage::JobUpdate {
            job_id: assignment.job_id.clone(),
            assignment_id: assignment.assignment_id.clone(),
            update: JobUpdateKind::EvalResult {
                derivations,
                warnings: Vec::new(),
                errors: Vec::new(),
            },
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
    server: &SpeedTestServer,
    evaluation: EvaluationId,
) -> anyhow::Result<u64> {
    let connection = server.db.connection();
    Ok(derivation_build::Entity::find()
        .filter(derivation_build::Column::Id.is_in(evaluation_builds(server, evaluation).await?))
        .filter(derivation_build::Column::Status.eq(BuildStatus::Completed))
        .count(&connection)
        .await?)
}

async fn evaluation_builds(
    server: &SpeedTestServer,
    evaluation: EvaluationId,
) -> anyhow::Result<Vec<DerivationBuildId>> {
    Ok(build_job::Entity::find()
        .select_only()
        .distinct()
        .column(build_job::Column::DerivationBuild)
        .filter(build_job::Column::Evaluation.eq(evaluation))
        .into_tuple()
        .all(&server.db.connection())
        .await?)
}

async fn format_evaluation_build_status_counts(
    server: &SpeedTestServer,
    evaluation: EvaluationId,
) -> anyhow::Result<String> {
    let mut counts = BTreeMap::<String, usize>::new();
    for build in derivation_build::Entity::find()
        .filter(derivation_build::Column::Id.is_in(evaluation_builds(server, evaluation).await?))
        .all(&server.db.connection())
        .await?
    {
        *counts.entry(format!("{:?}", build.status)).or_default() += 1;
    }
    Ok(counts
        .iter()
        .map(|(status, count)| format!("{status}: {count}"))
        .collect::<Vec<_>>()
        .join(", "))
}
