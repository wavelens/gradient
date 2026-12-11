/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::Context;
use gradient_entity::evaluation::{self, EvaluationStatus};
use gradient_entity::{build_job, derivation_build};
use gradient_scheduler::jobs::eval_job_key;
use gradient_types::ids::{DerivationBuildId, EvaluationId};
use gradient_wire::codec;
use gradient_wire::messages::{ClientMessage, GradientCapabilities, JobKind};
use gradient_wire::types::{DiscoveredDerivation, JobUpdateKind};
use gradient_wire::{MAX_PROTO_BATCH_BYTES, PROTO_VERSIONS, chunk_by_encoded_size};
use gradient_worker_client::testing::{Assignment, ProtoPeer};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};

use super::server::{EVAL_WORKER_ID, SpeedTestServer};
use super::workers::WorkerFrameCounts;
use super::workload::SyntheticGraph;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) struct ReportedEvaluation {
    pub evaluation: EvaluationId,
    pub claimed_at: Instant,
    pub reported_at: Instant,
    pub frames: WorkerFrameCounts,
}

pub(crate) async fn report_evaluation(
    server: &SpeedTestServer,
    graph: &SyntheticGraph,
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
    wait_until_completion_applied(server).await?;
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
    deadline: Duration,
    worker_failure: impl Future<Output = anyhow::Error>,
) -> anyhow::Result<Instant> {
    let give_up_at = Instant::now() + deadline;
    let mut worker_failure = std::pin::pin!(worker_failure);
    loop {
        let status = read_evaluation_status(server, evaluation).await?;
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
                "Evaluation {evaluation} didn't complete within {deadline:?}. Build counts by status: {counts}"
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

async fn wait_until_completion_applied(server: &SpeedTestServer) -> anyhow::Result<()> {
    let give_up_at = Instant::now() + Duration::from_secs(15 * 60);
    while matches!(
        read_evaluation_status(server, server.evaluation).await?,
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

async fn read_evaluation_status(
    server: &SpeedTestServer,
    evaluation: EvaluationId,
) -> anyhow::Result<EvaluationStatus> {
    Ok(evaluation::Entity::find_by_id(evaluation)
        .one(&server.db.connection())
        .await?
        .with_context(|| format!("no evaluation {evaluation}"))?
        .status)
}

async fn format_evaluation_build_status_counts(
    server: &SpeedTestServer,
    evaluation: EvaluationId,
) -> anyhow::Result<String> {
    let connection = server.db.connection();
    let builds: Vec<DerivationBuildId> = build_job::Entity::find()
        .select_only()
        .column(build_job::Column::DerivationBuild)
        .filter(build_job::Column::Evaluation.eq(evaluation))
        .into_tuple()
        .all(&connection)
        .await?;
    let mut counts = BTreeMap::<String, usize>::new();
    for build in derivation_build::Entity::find()
        .filter(derivation_build::Column::Id.is_in(builds))
        .all(&connection)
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
