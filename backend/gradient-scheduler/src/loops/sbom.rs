/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use gradient_db::evaluations::sbom::{
    PendingHashWork, active_evaluation_ids, list_derivations_missing_output_hash_algorithms,
};
use gradient_db::status::check_evaluation_done;
use gradient_types::ids::EvaluationId;
use gradient_util::supervision::{Pass, PassError};
use gradient_wire::types::{
    BuildRequirement, BuildSpec, BuildSpecKind, ComputeJob, ComputeStep, DerivationOutput,
};
use tracing::warn;

use crate::Scheduler;
use crate::cluster::Route;
use crate::jobs::{PendingHashOutputsJob, PendingJob, hash_job_key};

pub(crate) struct SbomHashQueueLoop {
    pub(crate) scheduler: Arc<Scheduler>,
}

impl Pass for SbomHashQueueLoop {
    const NAME: &'static str = "sbom-hash-queue";
    const BUDGET: Duration = super::ASSIGN_BUDGET;

    fn period(&self) -> Duration {
        super::ASSIGN_TICK
    }

    async fn run(&self) -> Result<(), PassError> {
        assign_hash_jobs(&self.scheduler).await.map_err(Into::into)
    }
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn assign_hash_jobs(scheduler: &Scheduler) -> anyhow::Result<()> {
    if scheduler.draining.is_draining().await {
        return Ok(());
    }
    let active = active_evaluation_ids(&scheduler.db.worker_db).await?;
    if active.is_empty() {
        return Ok(());
    }
    let tracked = scheduler
        .retain_hash_jobs_for_active_evaluations(active.iter().copied().collect())
        .await?;
    let untracked: Vec<EvaluationId> = active
        .into_iter()
        .filter(|evaluation| !tracked.contains(evaluation))
        .collect();
    let work = list_derivations_missing_output_hash_algorithms(&scheduler.db.worker_db, &untracked)
        .await?;
    let with_work: HashSet<EvaluationId> = work.iter().map(|w| w.evaluation).collect();
    let now = gradient_types::now();
    let routed = work
        .into_iter()
        .map(|w| {
            let key = hash_job_key(w.evaluation, w.derivation);
            (Route::Single, key.clone(), hash_job(key, w, now))
        })
        .collect();
    scheduler.enqueue_many_routed(routed).await?;
    for evaluation in untracked.into_iter().filter(|e| !with_work.contains(e)) {
        if let Err(e) = check_evaluation_done(&scheduler.db, evaluation).await {
            warn!(%evaluation, error = %e, "Failed to complete an SBOM evaluation with no remaining hash work.");
        }
    }
    Ok(())
}

fn hash_job(key: String, work: PendingHashWork, now: chrono::NaiveDateTime) -> PendingJob {
    let steps = [
        (!work.nar.is_empty()).then_some(ComputeStep::HashNarOutputs(work.nar)),
        (!work.files.is_empty()).then_some(ComputeStep::HashOutputFiles(work.files)),
    ]
    .into_iter()
    .flatten()
    .collect();
    let outputs = work
        .outputs
        .into_iter()
        .map(|(name, path)| DerivationOutput { name, path })
        .collect();
    PendingJob::Hash(Box::new(PendingHashOutputsJob {
        evaluation_id: work.evaluation,
        project_id: work.project,
        derivation: work.derivation,
        job: ComputeJob {
            build: BuildSpec {
                build_id: key,
                kind: BuildSpecKind::Download,
                outputs,
                ..BuildSpec::default()
            },
            requirement: BuildRequirement {
                architecture: gradient_types::BUILTIN_ARCH.to_owned(),
                ..BuildRequirement::default()
            },
            steps,
        },
        queued_at: now,
        ready_at: now,
        rescore_count: 0,
    }))
}
