/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cell::OnceCell;
use std::sync::LazyLock;

use gradient_types::memory_kill_retries::{AttemptKilledForMemory, next_attempt_limits};

use crate::estimate::{
    BuildEstimate, BuildResourceTimeline, CapacityCheck, CoreChoice, CoreCountReason, NO_ESTIMATE,
    choose_cores,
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
        let ram_need = |ram_mb| RamNeed::of_build(ram_mb, substitution, build.is_fetch());
        let kills = estimate.attempts_killed_for_memory.as_slice();
        if !substitution && !kills.is_empty() {
            return self.core_choice_after_memory_kills(
                worker,
                unmeasured_mb,
                kills,
                |cores, required_ram_mb| ram_need(estimate.ram_mb(cores).max(required_ram_mb)),
            );
        }
        choose_cores(
            worker,
            None,
            |cores| {
                let with_margin_mb = estimate.ram_mb_with_safety_margin(cores)?;
                Some(ram_need(estimate.ram_mb(cores).max(Some(with_margin_mb))))
            },
            unmeasured_mb,
            self.largest_usable_worker_ram_mb,
            |cores| ram_need(estimate.ram_mb(cores)),
        )
    }

    fn core_choice_after_memory_kills(
        &self,
        worker: &WorkerMetricsView,
        unmeasured_mb: u64,
        kills: &[AttemptKilledForMemory],
        need_at: impl Fn(u32, Option<u64>) -> RamNeed,
    ) -> CoreChoice {
        let worker_mb = worker.single_build_memory_mb().unwrap_or(0);
        let best_mb = self
            .largest_usable_worker_ram_mb
            .unwrap_or(0)
            .max(worker_mb);
        let limits = next_attempt_limits(kills, best_mb);
        let required_ram_mb = limits.reserve_memory_mb(worker_mb);
        let worker = WorkerMetricsView {
            ram_total_mb: worker_mb,
            ..*worker
        };
        let mut choice = choose_cores(
            &worker,
            limits.max_cores,
            |_| None,
            unmeasured_mb,
            Some(best_mb),
            |cores| need_at(cores, required_ram_mb),
        );
        let needed_mb = required_ram_mb.unwrap_or(limits.min_build_memory_mb);
        if choice.need.reserved_mb(unmeasured_mb) < needed_mb {
            choice.need = RamNeed::Predicted(needed_mb);
            choice.fit = worker.ram_fit(needed_mb);
        }
        if required_ram_mb.is_none() {
            choice.fit = RamFit::WaitsForLargerWorker;
            choice.reason = CoreCountReason::WaitsForMoreMemory;
        }
        choice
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::score::context::ScoredBuild;
    use gradient_types::memory_kill_retries::AttemptKilledForMemory;

    #[test]
    fn build_killed_for_memory_gets_all_cores_on_worker_with_more_free_ram_and_waits_on_others() {
        let estimate = BuildEstimate {
            attempts_killed_for_memory: vec![AttemptKilledForMemory {
                cores: 2,
                peak_ram_mb: Some(1_600),
                ram_available_mb: Some(2_500),
                ram_without_jobs_mb: Some(2_500),
                ram_total_mb: Some(3_000),
            }],
            ..BuildEstimate::fixed(Some(1_000), Some(1_000), 1)
        };
        let job = ScoredJob::new_build(
            "test",
            gradient_types::ids::ProjectId::nil(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: &estimate,
                ..Default::default()
            },
        );
        let choice_on = |free_mb: u64, largest_mb: u64, outputs_present: bool| {
            let worker = WorkerMetricsView {
                cpu_count: 8,
                ram_total_mb: 64_000,
                ram_free_mb: Some(free_mb),
                ram_without_jobs_mb: Some(free_mb),
                ..Default::default()
            };
            let choice = JobContext {
                job: &job,
                outputs_present,
                largest_usable_worker_ram_mb: Some(largest_mb),
                ..JobContext::default()
            }
            .core_choice(&worker, 0);
            (choice.cores, choice.need, choice.fit, choice.reason)
        };

        let predicted = RamNeed::Predicted;
        assert_eq!(
            [
                choice_on(12_000, 12_000, false),
                choice_on(2_500, 12_000, false),
                choice_on(2_500, 2_600, false),
            ],
            [
                (8, predicted(3_520), RamFit::Fits, CoreCountReason::AllCores),
                (
                    8,
                    predicted(2_750),
                    RamFit::WaitsForLargerWorker,
                    CoreCountReason::WaitsForMoreMemory
                ),
                (
                    1,
                    predicted(2_273),
                    RamFit::Fits,
                    CoreCountReason::CappedForOutOfMemory
                ),
            ]
        );
        assert_eq!(
            choice_on(2_500, 12_000, true).2,
            RamFit::Fits,
            "a build with present outputs only copies them and needs no larger worker"
        );
    }
}
