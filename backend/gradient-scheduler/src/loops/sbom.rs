/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use gradient_db::evaluations::compute_pipeline::{
    DerivationToCompute, collect_pending_derivations,
};
use gradient_db::evaluations::sbom::active_evaluation_ids;
use gradient_db::status::check_evaluation_done;
use gradient_graph::fill_library_store_paths::fill_library_store_paths;
use gradient_types::ids::EvaluationId;
use gradient_util::supervision::{Pass, PassError};
use gradient_wire::types::{BuildRequirement, BuildSpec, BuildSpecKind, ComputeJob, ComputeStep};
use tracing::warn;

use crate::Scheduler;
use crate::cluster::Route;
use crate::jobs::{PendingComputeJob, PendingJob, sbom_outputs_job_key};

use super::build::{nonzero, resolve_limit};

const MAX_CONCURRENT_SBOM_EVALUATIONS: usize = 8;

pub(crate) struct SbomOutputsQueueLoop {
    pub(crate) scheduler: Arc<Scheduler>,
}

impl Pass for SbomOutputsQueueLoop {
    const NAME: &'static str = "sbom-outputs-queue";
    const BUDGET: Duration = super::ASSIGN_BUDGET;

    fn period(&self) -> Duration {
        super::ASSIGN_TICK
    }

    async fn run(&self) -> Result<(), PassError> {
        assign_sbom_outputs_jobs(&self.scheduler)
            .await
            .map_err(Into::into)
    }
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn assign_sbom_outputs_jobs(scheduler: &Scheduler) -> anyhow::Result<()> {
    if scheduler.draining.is_draining().await {
        return Ok(());
    }
    let active = active_evaluation_ids(&scheduler.db.worker_db).await?;
    let tracked = scheduler
        .retain_sbom_outputs_jobs_for_active_evaluations(active.iter().copied().collect())
        .await?;
    let untracked = active.into_iter().filter(|id| !tracked.contains(id));
    futures::stream::iter(untracked)
        .for_each_concurrent(MAX_CONCURRENT_SBOM_EVALUATIONS, |evaluation| async move {
            if let Err(e) = assign_jobs_of_evaluation(scheduler, evaluation).await {
                warn!(%evaluation, error = %format!("{e:#}"), "Failed to create the SBOM evaluation job. Retrying on the next pass.");
            }
        })
        .await;
    Ok(())
}

async fn assign_jobs_of_evaluation(
    scheduler: &Scheduler,
    evaluation: EvaluationId,
) -> anyhow::Result<()> {
    fill_library_store_paths(&scheduler.db, evaluation).await?;
    let work = collect_pending_derivations(&scheduler.db.worker_db, evaluation).await?;
    if work.is_empty() {
        check_evaluation_done(&scheduler.db, evaluation).await?;
        return Ok(());
    }
    let now = gradient_types::now();
    let config = &scheduler.db.config.build;
    let timeout_secs = resolve_limit(
        None,
        nonzero(config.default_timeout_secs),
        nonzero(config.max_timeout_secs),
    );
    let routed = work
        .into_iter()
        .map(|w| {
            let key = sbom_outputs_job_key(w.evaluation, w.derivation, &w.store_hash);
            let job = sbom_outputs_job(key.clone(), w, timeout_secs, now);
            (Route::Single, key, job)
        })
        .collect();
    scheduler.enqueue_many_routed(routed).await?;
    Ok(())
}

fn sbom_outputs_job(
    key: String,
    work: DerivationToCompute,
    timeout_secs: Option<u64>,
    now: chrono::NaiveDateTime,
) -> PendingJob {
    let is_uncached = work.cached_path.is_none();
    let (kind, fetch_steps, verifying_keys) = if is_uncached {
        (
            BuildSpecKind::Substitute,
            vec![ComputeStep::Build, ComputeStep::Upload],
            vec![work.cache_public_key],
        )
    } else {
        (BuildSpecKind::Download, Vec::new(), Vec::new())
    };
    PendingJob::Compute(PendingComputeJob {
        build_ram: None,
        evaluation_id: work.evaluation,
        project_id: work.project,
        derivation: work.derivation,
        job: ComputeJob {
            build: BuildSpec {
                build_id: key,
                kind,
                outputs: vec![work.output],
                timeout_secs,
                ..BuildSpec::default()
            },
            requirement: BuildRequirement {
                architecture: gradient_types::BUILTIN_ARCH.to_owned(),
                ..BuildRequirement::default()
            },
            steps: fetch_steps.into_iter().chain(work.steps).collect(),
        },
        queued_at: now,
        ready_at: now,
        substitute: is_uncached,
        verifying_keys,
        ..PendingComputeJob::default()
    })
}
