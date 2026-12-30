/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use gradient_db::evaluations::compute_pipeline::{
    DerivationToCompute, MissingResultTarget, collect_pending_derivations,
};
use gradient_db::evaluations::sbom::active_evaluation_ids;
use gradient_db::status::check_evaluation_done;
use gradient_types::ids::EvaluationId;
use gradient_util::supervision::{Pass, PassError};
use gradient_wire::types::{BuildRequirement, BuildSpec, BuildSpecKind, ComputeJob};
use tracing::warn;

use crate::Scheduler;
use crate::cluster::Route;
use crate::jobs::{PendingComputeJob, PendingJob, sbom_outputs_job_key};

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
    if active.is_empty() {
        return Ok(());
    }
    let untracked: Vec<EvaluationId> = active
        .into_iter()
        .filter(|evaluation| !tracked.contains(evaluation))
        .collect();
    let work = collect_pending_derivations(
        &scheduler.db.worker_db,
        MissingResultTarget::Evaluations(&untracked),
    )
    .await?;
    let with_work: HashSet<EvaluationId> = work.iter().map(|w| w.evaluation).collect();
    let now = gradient_types::now();
    let routed = work
        .into_iter()
        .map(|w| {
            let key = sbom_outputs_job_key(w.evaluation, w.derivation);
            (Route::Single, key.clone(), sbom_outputs_job(key, w, now))
        })
        .collect();
    scheduler.enqueue_many_routed(routed).await?;
    for evaluation in untracked.into_iter().filter(|e| !with_work.contains(e)) {
        if let Err(e) = check_evaluation_done(&scheduler.db, evaluation).await {
            warn!(%evaluation, error = %e, "Failed to complete an SBOM evaluation with no missing results.");
        }
    }
    Ok(())
}

fn sbom_outputs_job(
    key: String,
    work: DerivationToCompute,
    now: chrono::NaiveDateTime,
) -> PendingJob {
    PendingJob::Compute(PendingComputeJob {
        build_ram: None,
        evaluation_id: work.evaluation,
        project_id: work.project,
        derivation: work.derivation,
        job: ComputeJob {
            build: BuildSpec {
                build_id: key,
                kind: BuildSpecKind::Download,
                outputs: work.outputs,
                ..BuildSpec::default()
            },
            requirement: BuildRequirement {
                architecture: gradient_types::BUILTIN_ARCH.to_owned(),
                ..BuildRequirement::default()
            },
            steps: work.steps.into(),
        },
        queued_at: now,
        ready_at: now,
        ..PendingComputeJob::default()
    })
}
