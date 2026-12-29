/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cell::OnceCell;
use std::sync::LazyLock;

use crate::estimate::{
    BuildEstimate, BuildResourceTimeline, CapacityCheck, CoreChoice, NO_ESTIMATE, choose_cores,
};
use crate::score::context::{InstanceContext, RamFit, RamNeed, ScoredJob, WorkerMetricsView};
use crate::score::rules::estimated_time::TimeEstimate;

static DEFAULT_JOB: LazyLock<ScoredJob<'static>> = LazyLock::new(|| {
    ScoredJob::new_eval(
        "",
        gradient_types::ids::ProjectId::nil(),
        false,
        &NO_ESTIMATE,
    )
});

#[derive(Clone, Copy)]
pub struct JobContext<'a> {
    pub job: &'a ScoredJob<'a>,
    pub missing_count: u32,
    pub missing_nar_size: u64,
    pub missing_download_size: u64,
    pub outputs_present: bool,
    pub substitute_outputs: Option<u32>,
    pub dependency_count: u32,
    pub queued_at: chrono::NaiveDateTime,
    pub ready_at: chrono::NaiveDateTime,
    pub project_work_share: Option<f32>,
    pub prioritized: bool,
    pub build_request: bool,
    pub ifd: bool,
    pub rescore_count: u32,
    pub largest_usable_worker_ram_mb: Option<u64>,
    pub now: chrono::NaiveDateTime,
}

impl Default for JobContext<'_> {
    fn default() -> Self {
        let now = gradient_types::now();
        Self {
            job: &DEFAULT_JOB,
            missing_count: 0,
            missing_nar_size: 0,
            missing_download_size: 0,
            outputs_present: false,
            substitute_outputs: None,
            dependency_count: 0,
            queued_at: now,
            ready_at: now,
            project_work_share: None,
            prioritized: false,
            build_request: false,
            ifd: false,
            rescore_count: 0,
            largest_usable_worker_ram_mb: None,
            now,
        }
    }
}

impl<'a> JobContext<'a> {
    pub fn build_estimate(&self) -> &'a BuildEstimate {
        if self.outputs_present {
            &NO_ESTIMATE
        } else {
            self.job.estimate()
        }
    }

    pub fn core_choice(&self, worker: &WorkerMetricsView, unmeasured_mb: u64) -> CoreChoice {
        let Some(build) = self.job.build() else {
            return choose_cores(
                worker,
                None,
                |_| None,
                unmeasured_mb,
                None,
                |_| RamNeed::Negligible,
            );
        };
        let estimate = self.build_estimate();
        let substitution = self.only_copies_outputs();
        choose_cores(
            worker,
            estimate.max_cores,
            |cores| {
                let ram_mb = estimate.ram_mb_with_safety_margin(cores)?;
                Some(RamNeed::of_build(
                    Some(ram_mb),
                    substitution,
                    build.is_fetch(),
                ))
            },
            unmeasured_mb,
            self.largest_usable_worker_ram_mb,
            |cores| RamNeed::of_build(estimate.ram_mb(cores), substitution, build.is_fetch()),
        )
    }

    pub fn only_copies_outputs(&self) -> bool {
        self.outputs_present || self.substitute_outputs.is_some()
    }

    pub fn is_derivation_build(&self) -> bool {
        self.job.build().is_some_and(|build| {
            crate::score::context::is_derivation_build(
                build.steps,
                build.build_kind,
                self.outputs_present,
            )
        })
    }

    pub fn core_choice_on_worker(
        &self,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> Option<CoreChoice> {
        worker
            .metrics
            .as_ref()
            .map(|m| self.core_choice(m, instance.unmeasured_build_ram_mb()))
    }
}

pub struct CandidateEstimate {
    pub time: TimeEstimate,
    pub core_choice: Option<CoreChoice>,
    pub ignores_reservation: bool,
    pub capacity_check: OnceCell<Option<CapacityCheck>>,
}

impl CandidateEstimate {
    pub fn new(
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> Self {
        Self::estimate_with_reused_ram_and_cores(job, worker, instance)
            .unwrap_or_else(|| Self::estimate_with_available_ram(job, worker, instance))
    }

    fn estimate_with_reused_ram_and_cores(
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> Option<Self> {
        let metrics = worker.metrics?;
        let free_seconds = metrics.waiting_build_resources_free_seconds?;
        let worker = WorkerContext {
            metrics: Some(WorkerMetricsView {
                ram_reserved_for_waiting_build_mb: 0,
                ..metrics
            }),
            ..*worker
        };
        let estimate = Self {
            ignores_reservation: true,
            ..Self::estimate_with_available_ram(job, &worker, instance)
        };
        let choice = estimate.core_choice.as_ref()?;
        job.build_estimate().build_ms(choice.cores)?;
        let ends_in_time = estimate.time.known_total_secs()? <= free_seconds;
        (choice.fit == RamFit::Fits && ends_in_time).then_some(estimate)
    }

    fn estimate_with_available_ram(
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> Self {
        let core_choice = job.core_choice_on_worker(worker, instance);
        Self {
            time: crate::score::rules::estimated_time::estimate(
                job,
                worker,
                instance,
                core_choice.as_ref(),
            ),
            core_choice,
            ignores_reservation: false,
            capacity_check: OnceCell::new(),
        }
    }

    pub fn capacity_check(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> Option<&CapacityCheck> {
        self.capacity_check
            .get_or_init(|| {
                crate::score::rules::core_saturation::candidate_capacity_check(
                    job, worker, instance, self,
                )
            })
            .as_ref()
    }
}

#[derive(Clone, Copy, Default)]
pub struct WorkerContext<'a> {
    pub architectures: &'a [String],
    pub system_features: &'a [String],
    pub fetches_flakes: bool,
    pub metrics: Option<WorkerMetricsView>,
    pub worker_id: Option<&'a str>,
    pub exec: Option<&'a gradient_wire::types::ExecInventory>,
    pub rejected_job_ids: Option<&'a std::collections::HashSet<String>>,
    pub waiting_build_id: Option<&'a str>,
    pub running_build_phases: &'a [BuildResourceTimeline],
}

pub trait ScoreRule: Send + Sync + std::fmt::Debug {
    /// The name is persisted in `dispatched_job.score_breakdown`. It is declared explicitly because
    /// a struct rename must not change the persisted key.
    fn name(&self) -> &'static str;
    fn score(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> f64;
    fn score_with_estimate(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
        _estimate: &CandidateEstimate,
    ) -> f64 {
        self.score(job, worker, instance)
    }
    /// A veto is holding the job off this worker for the round, regardless of the summed score.
    /// Penalties dragging the sum under the floor could be out-voted by unrelated bonuses.
    fn veto(
        &self,
        _job: &JobContext<'_>,
        _worker: &WorkerContext<'_>,
        _instance: &InstanceContext,
        _estimate: &CandidateEstimate,
    ) -> bool {
        false
    }
    fn vetoes_all_builds(&self, _worker: &WorkerContext<'_>, _instance: &InstanceContext) -> bool {
        false
    }
    fn uses_project_work_share(&self) -> bool {
        false
    }
    fn description(&self) -> &'static str;
}
