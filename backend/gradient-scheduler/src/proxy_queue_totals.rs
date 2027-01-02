/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap};
use std::ops::{AddAssign, SubAssign};
use std::slice;
use std::sync::Arc;

use gradient_pool::estimate::MILLISECONDS_PER_SECOND;
use gradient_pool::score::weights::REFERENCE_CORES;
use gradient_pool::score::{BYTES_PER_MB, InstanceContext, Windowed, WorkerMetricsView};
use gradient_pool::{AllowedJobs, ProjectAccess, WorkerCaps, WorkerInfo, WorkerJobPolicy};
use gradient_types::BUILTIN_ARCH;
use gradient_types::memory_kill_retries::next_attempt_limits;
use gradient_wire::types::{JobSizeTotals, JobTotals};

use crate::input_fetch_vm_needs::UnassignedFetchWithProxyWorkers;
use crate::jobs::{PendingComputeJob, PendingJob, visible_to};
use crate::loops::caps_of;
use crate::vm_kinds_to_workers::runnable_workers;
use crate::worker_queued_job_counts::{same_job_eligibility, total_ram_mb};

pub(crate) const DEFAULT_JOB_DURATION_SECONDS: u64 = 60;
const MILLICORES_PER_CORE: u32 = 1000;
const MIN_VM_TOTAL_RAM_PERCENT_OF_SIZE: u64 = 75;
const THOUSANDTHS: u128 = 1000;
const MIN_RAM_STEP_MB: u64 = 2048;

#[derive(Debug)]
pub(crate) struct ProxyWithVmKinds {
    pub proxy_worker_id: String,
    pub project_access: ProjectAccess,
    pub vm_kinds: Vec<WorkerCaps>,
}

impl ProxyWithVmKinds {
    pub fn new(session: &WorkerInfo, job_policy: &Arc<dyn WorkerJobPolicy>) -> Self {
        let vm_kinds = runnable_workers(slice::from_ref(session))
            .iter()
            .map(|kind| WorkerCaps {
                allowed_jobs: AllowedJobs::of(&session.id, None, job_policy),
                protocol_version: kind.protocol_version,
                metrics: Some(WorkerMetricsView {
                    ram_total_mb: kind.ram_total_mb,
                    ..WorkerMetricsView::default()
                }),
                ..caps_of(kind)
            })
            .collect();
        Self {
            proxy_worker_id: session.id.clone(),
            project_access: session.project_access.clone(),
            vm_kinds,
        }
    }

    pub fn record_reported_vm_memory<'a>(&mut self, workers: impl Iterator<Item = &'a WorkerCaps>) {
        let reports: Vec<(u64, u64)> = workers
            .filter(|caps| caps.proxy_worker_id.as_deref() == Some(&self.proxy_worker_id))
            .filter_map(|caps| {
                let metrics = caps.metrics?;
                Some((
                    metrics.ram_total_mb,
                    metrics.ram_without_jobs_mb_with_only_builds?,
                ))
            })
            .collect();
        for metrics in self.vm_kinds.iter_mut().filter_map(|k| k.metrics.as_mut()) {
            let largest_report = reports
                .iter()
                .filter(|(total_mb, _)| is_vm_of_size(*total_mb, metrics.ram_total_mb))
                .map(|(_, usable_mb)| *usable_mb)
                .max();
            metrics.ram_without_jobs_mb = largest_report.or(metrics.ram_without_jobs_mb);
        }
    }

    pub fn keep_reported_vm_memory(&mut self, previous: &[Self]) {
        let Some(previous) = previous
            .iter()
            .find(|proxy| proxy.proxy_worker_id == self.proxy_worker_id)
        else {
            return;
        };
        for metrics in self.vm_kinds.iter_mut().filter_map(|k| k.metrics.as_mut()) {
            metrics.ram_without_jobs_mb = previous
                .vm_kinds
                .iter()
                .filter_map(|kind| kind.metrics)
                .find(|known| known.ram_total_mb == metrics.ram_total_mb)
                .and_then(|known| known.ram_without_jobs_mb);
        }
    }

    pub fn vm_memory_offers<'a>(&'a self, job: &'a PendingJob) -> impl Iterator<Item = u64> + 'a {
        self.vm_kinds
            .iter()
            .filter(|kind| visible_to(job, &self.project_access, Some(kind)))
            .filter_map(|kind| kind.metrics?.single_build_memory_mb())
    }

    fn can_run(&self, job: &PendingJob) -> bool {
        self.vm_kinds
            .iter()
            .any(|kind| visible_to(job, &self.project_access, Some(kind)))
    }
}

const fn is_vm_of_size(vm_total_ram_mb: u64, size_mb: u64) -> bool {
    vm_total_ram_mb <= size_mb
        && vm_total_ram_mb * 100 >= size_mb * MIN_VM_TOTAL_RAM_PERCENT_OF_SIZE
}

pub(crate) fn same_job_eligibility_for_proxies(
    a: &[ProxyWithVmKinds],
    b: &[ProxyWithVmKinds],
) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            a.proxy_worker_id == b.proxy_worker_id
                && a.project_access == b.project_access
                && a.vm_kinds.len() == b.vm_kinds.len()
                && a.vm_kinds
                    .iter()
                    .zip(&b.vm_kinds)
                    .all(|(a, b)| same_job_eligibility(a, b) && total_ram_mb(a) == total_ram_mb(b))
        })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ScaledJobTotals {
    jobs: u128,
    exec_jobs: u128,
    core_seconds: u128,
    millicores: u128,
    ram_mb: u128,
}

impl ScaledJobTotals {
    fn one_job(millicores: u64, duration_ms: u64, ram_mb: u64) -> Self {
        Self {
            jobs: THOUSANDTHS,
            exec_jobs: 0,
            core_seconds: u128::from(millicores) * u128::from(duration_ms) / THOUSANDTHS,
            millicores: u128::from(millicores) * THOUSANDTHS,
            ram_mb: u128::from(ram_mb) * THOUSANDTHS,
        }
    }

    fn divide_by_proxy_count(self, proxy_count: usize) -> Self {
        let share = |amount: u128| amount / proxy_count as u128;
        Self {
            jobs: share(self.jobs),
            exec_jobs: share(self.exec_jobs),
            core_seconds: share(self.core_seconds),
            millicores: share(self.millicores),
            ram_mb: share(self.ram_mb),
        }
    }

    pub fn rounded_up(self) -> JobTotals {
        let whole = |amount: u128| u64::try_from(amount.div_ceil(THOUSANDTHS)).unwrap_or(u64::MAX);
        let whole_jobs = |amount: u128| u32::try_from(whole(amount)).unwrap_or(u32::MAX);
        JobTotals {
            jobs: whole_jobs(self.jobs),
            exec_jobs: whole_jobs(self.exec_jobs),
            core_seconds: whole(self.core_seconds),
            millicores: whole(self.millicores),
            ram_mb: whole(self.ram_mb),
        }
    }
}

impl AddAssign for ScaledJobTotals {
    fn add_assign(&mut self, other: Self) {
        self.jobs += other.jobs;
        self.exec_jobs += other.exec_jobs;
        self.core_seconds += other.core_seconds;
        self.millicores += other.millicores;
        self.ram_mb += other.ram_mb;
    }
}

impl SubAssign for ScaledJobTotals {
    fn sub_assign(&mut self, other: Self) {
        self.jobs -= other.jobs;
        self.exec_jobs -= other.exec_jobs;
        self.core_seconds -= other.core_seconds;
        self.millicores -= other.millicores;
        self.ram_mb -= other.ram_mb;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct JobResourceKey {
    architecture: String,
    max_job_cores: u32,
    job_ram_mb: u64,
}

impl JobResourceKey {
    fn of_one_job(architecture: &str, job: ScaledJobTotals, min_ram_mb: u64) -> Self {
        let JobTotals {
            millicores, ram_mb, ..
        } = job.rounded_up();
        let cores = round_up_power_of_two_or_max(millicores.div_ceil(MILLICORES_PER_CORE.into()));
        Self {
            architecture: architecture.to_owned(),
            max_job_cores: u32::try_from(cores).unwrap_or(u32::MAX),
            job_ram_mb: round_up_power_of_two_or_max(ram_mb.max(min_ram_mb).max(MIN_RAM_STEP_MB)),
        }
    }
}

fn round_up_power_of_two_or_max(amount: u64) -> u64 {
    amount.checked_next_power_of_two().unwrap_or(u64::MAX)
}

#[derive(Debug)]
struct QueuedJobProxyAmounts {
    proxy_worker_ids: Vec<String>,
    resource_key: JobResourceKey,
    amounts: ScaledJobTotals,
}

#[derive(Debug, Default)]
pub(crate) struct ProxyQueueTotals {
    by_proxy: HashMap<String, BTreeMap<JobResourceKey, ScaledJobTotals>>,
    by_job: HashMap<String, QueuedJobProxyAmounts>,
    input_fetches: Vec<String>,
}

impl ProxyQueueTotals {
    pub fn add(
        &mut self,
        job_id: &str,
        job: &PendingJob,
        proxies: &[ProxyWithVmKinds],
        averages: &InstanceContext,
    ) {
        self.remove(job_id);
        if proxies.is_empty() || runs_on_several_nodes(job) {
            return;
        }
        let proxy_worker_ids: Vec<String> = proxies
            .iter()
            .filter(|proxy| proxy.can_run(job))
            .map(|proxy| proxy.proxy_worker_id.clone())
            .collect();
        self.add_work_across_proxies(
            job_id,
            counted_architecture(job),
            expected_work(job, averages, false),
            min_next_attempt_ram_mb(job, proxies),
            proxy_worker_ids,
        );
    }

    pub fn replace_input_fetches(&mut self, fetches: Vec<UnassignedFetchWithProxyWorkers>) {
        for job_id in std::mem::take(&mut self.input_fetches) {
            self.remove(&job_id);
        }
        for fetch in fetches {
            self.add_work_across_proxies(
                &fetch.job_id,
                BUILTIN_ARCH,
                expected_fetch_work(),
                0,
                fetch.proxy_worker_ids,
            );
            self.input_fetches.push(fetch.job_id);
        }
    }

    fn add_work_across_proxies(
        &mut self,
        job_id: &str,
        architecture: &str,
        work: ScaledJobTotals,
        min_ram_mb: u64,
        proxy_worker_ids: Vec<String>,
    ) {
        if proxy_worker_ids.is_empty() {
            return;
        }
        let added = QueuedJobProxyAmounts {
            amounts: work.divide_by_proxy_count(proxy_worker_ids.len()),
            resource_key: JobResourceKey::of_one_job(architecture, work, min_ram_mb),
            proxy_worker_ids,
        };
        for proxy in &added.proxy_worker_ids {
            *self
                .by_proxy
                .entry(proxy.clone())
                .or_default()
                .entry(added.resource_key.clone())
                .or_default() += added.amounts;
        }
        self.by_job.insert(job_id.to_owned(), added);
    }

    pub fn remove(&mut self, job_id: &str) {
        let Some(added) = self.by_job.remove(job_id) else {
            return;
        };
        for proxy in &added.proxy_worker_ids {
            let Some(by_resources) = self.by_proxy.get_mut(proxy) else {
                continue;
            };
            if let Some(sum) = by_resources.get_mut(&added.resource_key) {
                *sum -= added.amounts;
                if *sum == ScaledJobTotals::default() {
                    by_resources.remove(&added.resource_key);
                }
            }
        }
    }

    pub fn totals_of(&self, proxy_worker_id: &str) -> Vec<(String, JobTotals)> {
        let mut by_architecture: BTreeMap<&str, ScaledJobTotals> = BTreeMap::new();
        for (key, sum) in self.by_proxy.get(proxy_worker_id).into_iter().flatten() {
            *by_architecture.entry(&key.architecture).or_default() += *sum;
        }
        by_architecture
            .into_iter()
            .map(|(architecture, sum)| (architecture.to_owned(), sum.rounded_up()))
            .collect()
    }

    pub fn queued_work_by_arch_size(&self, proxy_worker_id: &str) -> Vec<JobSizeTotals> {
        self.by_proxy
            .get(proxy_worker_id)
            .into_iter()
            .flatten()
            .map(|(key, sum)| JobSizeTotals {
                architecture: key.architecture.clone(),
                max_job_cores: key.max_job_cores,
                job_ram_mb: key.job_ram_mb,
                totals: sum.rounded_up(),
            })
            .collect()
    }
}

fn min_next_attempt_ram_mb(job: &PendingJob, proxies: &[ProxyWithVmKinds]) -> u64 {
    let kills = job.attempts_killed_for_memory();
    if kills.is_empty() || !job.is_derivation_build(false) {
        return 0;
    }
    let largest_vm_mb = proxies
        .iter()
        .flat_map(|proxy| proxy.vm_memory_offers(job))
        .max()
        .unwrap_or(0);
    next_attempt_limits(kills, largest_vm_mb).min_build_memory_mb
}

fn runs_on_several_nodes(job: &PendingJob) -> bool {
    matches!(job, PendingJob::Exec(exec) if exec.spec.nodes > 1)
}

fn counted_architecture(job: &PendingJob) -> &str {
    match job {
        PendingJob::Compute(build) if job.is_derivation_build(false) => {
            &build.job.requirement.architecture
        }
        PendingJob::Exec(exec) => &exec.architecture,
        PendingJob::Compute(_) | PendingJob::Eval(_) => BUILTIN_ARCH,
    }
}

pub(crate) fn average_became_available(
    previous: &InstanceContext,
    current: &InstanceContext,
) -> bool {
    let measured = |average: &Windowed| average.w24h.is_some_and(|value| value > 0.0);
    let available = |averages: &InstanceContext| {
        [
            measured(&averages.build_time_ms),
            measured(&averages.cpu_time_ms),
            measured(&averages.peak_ram_mb),
            averages
                .substitute_transfer_costs_by_bytes
                .combined_timings
                .is_some(),
        ]
    };
    available(previous)
        .into_iter()
        .zip(available(current))
        .any(|(before, now)| now && !before)
}

pub(crate) fn expected_work(
    job: &PendingJob,
    averages: &InstanceContext,
    outputs_present: bool,
) -> ScaledJobTotals {
    match job {
        PendingJob::Compute(build) if job.is_derivation_build(outputs_present) => {
            expected_build_work(job, build, averages)
        }
        PendingJob::Compute(transfer) => one_core_work(
            expected_transfer_millis(transfer, averages, outputs_present),
            0,
        ),
        PendingJob::Eval(evaluation) => one_core_work(
            expected_duration_ms(evaluation.estimate.build_ms(REFERENCE_CORES)),
            evaluation
                .estimate
                .ram_mb(REFERENCE_CORES)
                .unwrap_or_default(),
        ),
        PendingJob::Exec(exec) => {
            let guest = exec.spec.guest;
            let millicores = u64::from(guest.cpus) * u64::from(MILLICORES_PER_CORE);
            ScaledJobTotals {
                exec_jobs: THOUSANDTHS,
                ..ScaledJobTotals::one_job(millicores, expected_duration_ms(None), guest.memory_mb)
            }
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rounded and positive"
)]
fn expected_build_work(
    job: &PendingJob,
    build: &PendingComputeJob,
    averages: &InstanceContext,
) -> ScaledJobTotals {
    let expected_build_ms = build.estimate.build_ms(REFERENCE_CORES);
    let millicores = match build.estimate.cpu_time_ms.zip(expected_build_ms) {
        Some((cpu_time_ms, build_ms)) => {
            (cpu_time_ms / build_ms * f64::from(MILLICORES_PER_CORE)).round() as u32
        }
        None => match job.expected_millicores(averages, u32::MAX) {
            0 => MILLICORES_PER_CORE,
            known => known,
        },
    };
    let duration_ms =
        expected_build_ms.or_else(|| averages.build_time_ms.w24h.filter(|ms| *ms > 0.0));
    let ram_mb = build
        .estimate
        .ram_mb_within_measured_cores(REFERENCE_CORES)
        .unwrap_or_else(|| averages.unmeasured_build_ram_mb());
    ScaledJobTotals::one_job(millicores.into(), expected_duration_ms(duration_ms), ram_mb)
}

fn expected_transfer_millis(
    transfer: &PendingComputeJob,
    averages: &InstanceContext,
    outputs_present: bool,
) -> u64 {
    let (costs, paths) = if outputs_present {
        (&averages.output_upload_costs, 1)
    } else if transfer.substitute {
        (
            &averages.substitute_transfer_costs_by_bytes,
            transfer.job.build.outputs.len(),
        )
    } else {
        return expected_duration_ms(None);
    };
    let measured_ms = costs
        .combined_timings
        .as_ref()
        .zip(transfer.estimate.output_nar_bytes)
        .map(|(timings, nar_bytes)| {
            timings.estimated_seconds(paths as f64, nar_bytes as f64 / BYTES_PER_MB)
                * MILLISECONDS_PER_SECOND
        });
    expected_duration_ms(measured_ms)
}

pub(crate) fn expected_fetch_work() -> ScaledJobTotals {
    one_core_work(expected_duration_ms(None), 0)
}

fn one_core_work(duration_ms: u64, ram_mb: u64) -> ScaledJobTotals {
    ScaledJobTotals::one_job(MILLICORES_PER_CORE.into(), duration_ms, ram_mb)
}

pub(crate) fn core_seconds(millicores: u64, seconds: u64) -> u64 {
    millicores
        .saturating_mul(seconds)
        .div_ceil(MILLICORES_PER_CORE.into())
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "a float cast saturates at the largest integer"
)]
fn expected_duration_ms(known_ms: Option<f64>) -> u64 {
    known_ms.map_or(DEFAULT_JOB_DURATION_SECONDS * THOUSANDTHS as u64, |ms| {
        ms.round() as u64
    })
}

#[cfg(test)]
mod tests {
    use gradient_pool::EveryJobAllowed;
    use gradient_pool::score::{BuildEstimate, TransferTimings, WorkerTransferCosts};
    use gradient_types::ids::{DerivationBuildId, DispatchedJobId, EvaluationId, ProjectId};
    use gradient_types::memory_kill_retries::AttemptKilledForMemory;
    use gradient_wire::types::{DerivationOutput, GradientCapabilities, GuestSize, VmKind};

    use super::*;
    use crate::jobs::{JobTracker, Reattached};
    use crate::test_jobs::{
        allow_all, build_job, eval_job, exec_caps, exec_job, sbom_outputs_job, substitution_job,
        worker_info,
    };

    const X86: &str = "x86_64-linux";

    fn vm_kind() -> VmKind {
        VmKind {
            architectures: vec![X86.into()],
            system_features: vec!["kvm".into()],
            capabilities: GradientCapabilities {
                build: true,
                eval: true,
                network: true,
                exec: true,
                ..GradientCapabilities::default()
            },
            cores: 4,
            ram_mb: 8192,
            slots: 4,
            exec: exec_caps(allow_all(), Default::default()).exec,
        }
    }

    fn proxy(id: &str, project_access: ProjectAccess, vm_kinds: Vec<VmKind>) -> ProxyWithVmKinds {
        let session = WorkerInfo {
            manages_workers: true,
            project_access,
            vm_kinds,
            ..worker_info(id, WorkerCaps::default())
        };
        let policy: Arc<dyn WorkerJobPolicy> = Arc::new(EveryJobAllowed);
        ProxyWithVmKinds::new(&session, &policy)
    }

    fn proxy_for_all_projects(id: &str) -> ProxyWithVmKinds {
        proxy(id, ProjectAccess::AllProjects, vec![vm_kind()])
    }

    fn build(change: impl FnOnce(&mut PendingComputeJob)) -> PendingJob {
        let mut job = build_job(
            EvaluationId::now_v7(),
            ProjectId::now_v7(),
            DerivationBuildId::now_v7(),
        );
        change(&mut job);
        PendingJob::Compute(job)
    }

    fn estimated_build(ram_mb: u64, build_ms: u64, avg_cores: f64) -> PendingJob {
        build(|job| {
            job.estimate = BuildEstimate {
                avg_cores: Some(avg_cores),
                ..BuildEstimate::fixed(Some(ram_mb), Some(build_ms), 1)
            }
        })
    }

    fn build_with_history(
        builds: usize,
        cores: u32,
        peak_ram_mb: u64,
        cpu_seconds: u32,
        other_builds_on_worker: u32,
    ) -> PendingJob {
        let build_ms = 620_000.0;
        let measured = gradient_pool::estimate::Sample {
            derivation: gradient_types::ids::DerivationId::now_v7(),
            architecture: "x86_64-linux".into(),
            pname: "lib".into(),
            input_pnames: vec!["cc".into()],
            cores: Some(cores),
            peak_ram_mb: Some(peak_ram_mb),
            build_ms: Some(build_ms),
            reported_build_ms: Some(build_ms),
            cpu_time_ms: Some(u64::from(cpu_seconds) * 1_000),
            other_builds_on_worker,
            output_nar_bytes: None,
            compressed_per_output_byte: None,
            lower_bound: false,
            created_at: gradient_types::now(),
            traits: Default::default(),
            usage_phases: Vec::new(),
        };
        let model = gradient_pool::estimate::Model::fit(std::slice::from_ref(&measured));
        let own = vec![(1.0, &measured); builds];
        build(|job| job.estimate = model.estimate(&measured.group(), &own))
    }

    #[test]
    fn queued_core_seconds_match_the_measured_cpu_time() {
        for (cores, cpu_seconds, other_builds) in [
            (1, 620, 0),
            (2, 620, 0),
            (2, 1_240, 0),
            (2, 310, 3),
            (4, 558, 4),
            (8, 310, 0),
            (8, 310, 8),
            (8, 558, 8),
            (128, 620, 0),
            (128, 22_940, 0),
            (128, 79_360, 0),
        ] {
            let job = build_with_history(1, cores, 100, cpu_seconds, other_builds);

            let queued = expected_work(&job, &InstanceContext::default(), false).rounded_up();

            assert!(
                (queued.core_seconds as f64 / f64::from(cpu_seconds) - 1.0).abs() < 0.05,
                "{} core seconds queued, {cpu_seconds} measured on {cores} cores beside {other_builds} builds",
                queued.core_seconds
            );
        }
    }

    #[test]
    fn queued_ram_does_not_grow_beyond_the_measured_core_count() {
        for (builds, highest_margin) in [(1, 1.5), (3, 1.1), (10, 1.1)] {
            for peak_ram_mb in [100, 1_500, 5_000] {
                let job = build_with_history(builds, 2, peak_ram_mb, 620, 0);

                let queued = expected_work(&job, &InstanceContext::default(), false).rounded_up();

                let margin = queued.ram_mb as f64 / peak_ram_mb as f64;
                assert!(
                    (1.0..highest_margin).contains(&margin),
                    "{} MB queued after {builds} builds with {peak_ram_mb} MB",
                    queued.ram_mb
                );
            }
        }
    }

    fn totals_of_one_proxy(job: &PendingJob) -> Vec<(String, JobTotals)> {
        let mut totals = ProxyQueueTotals::default();
        totals.add(
            "job",
            job,
            &[proxy_for_all_projects("p1")],
            &InstanceContext::default(),
        );
        totals.totals_of("p1")
    }

    #[test]
    fn totals_return_to_zero_after_all_jobs_left_in_any_order() {
        let proxies = ["p1", "p2", "p3"].map(proxy_for_all_projects);
        let averages = InstanceContext::default();
        let jobs = [
            ("a", estimated_build(1_001, 7_777, 1.3)),
            ("b", estimated_build(35, 100_100, 0.7)),
            ("c", PendingJob::Eval(eval_job(ProjectId::now_v7()))),
            ("d", build(|_| {})),
        ];
        for order in [
            ["a", "b", "c", "d"],
            ["d", "b", "a", "c"],
            ["c", "d", "b", "a"],
        ] {
            let mut totals = ProxyQueueTotals::default();
            for (job_id, job) in &jobs {
                totals.add(job_id, job, &proxies, &averages);
            }
            totals.add(
                "b",
                &estimated_build(9_999, 1_234_567, 3.1),
                &proxies,
                &averages,
            );
            assert_eq!(totals.totals_of("p1").len(), 2);

            for job_id in order {
                totals.remove(job_id);
            }

            for proxy in &proxies {
                assert_eq!(
                    totals.totals_of(&proxy.proxy_worker_id),
                    vec![],
                    "{order:?}"
                );
            }
            assert!(totals.by_job.is_empty());
        }
    }

    #[test]
    fn two_proxies_share_a_job_equally() {
        let proxies = ["p1", "p2"].map(proxy_for_all_projects);
        let averages = InstanceContext::default();
        let mut totals = ProxyQueueTotals::default();
        totals.add(
            "a",
            &estimated_build(3_001, 100_000, 2.0),
            &proxies,
            &averages,
        );
        let half = JobTotals {
            jobs: 1,
            exec_jobs: 0,
            core_seconds: 100,
            millicores: 1_000,
            ram_mb: 1_501,
        };
        for proxy in ["p1", "p2"] {
            assert_eq!(totals.totals_of(proxy), vec![(X86.to_owned(), half)]);
        }

        totals.add(
            "b",
            &estimated_build(3_001, 100_000, 2.0),
            &proxies,
            &averages,
        );
        let both = JobTotals {
            jobs: 1,
            exec_jobs: 0,
            core_seconds: 200,
            millicores: 2_000,
            ram_mb: 3_001,
        };
        for proxy in ["p1", "p2"] {
            assert_eq!(totals.totals_of(proxy), vec![(X86.to_owned(), both)]);
        }
    }

    #[test]
    fn queued_jobs_are_grouped_by_the_next_larger_core_and_ram_step() {
        for (ram_mb, avg_cores, expected) in [
            (0, 0.2, (1, 2_048)),
            (2_048, 1.0, (1, 2_048)),
            (2_049, 1.1, (2, 4_096)),
            (30_000, 5.0, (8, 32_768)),
            (70_000, 16.0, (16, 131_072)),
        ] {
            let mut totals = ProxyQueueTotals::default();
            totals.add(
                "job",
                &estimated_build(ram_mb, 60_000, avg_cores),
                &[proxy_for_all_projects("p1")],
                &InstanceContext::default(),
            );
            let sizes = totals.queued_work_by_arch_size("p1");
            assert_eq!(sizes.len(), 1);
            assert_eq!(
                (sizes[0].max_job_cores, sizes[0].job_ram_mb),
                expected,
                "{ram_mb} MB, {avg_cores} cores"
            );
        }
        assert_eq!(round_up_power_of_two_or_max(u64::MAX), u64::MAX);
    }

    #[test]
    fn a_memory_killed_build_counts_in_larger_ram_size_with_same_queued_work() {
        let large_vm = VmKind {
            ram_mb: 32_768,
            ..vm_kind()
        };
        let proxies = [proxy(
            "p1",
            ProjectAccess::AllProjects,
            vec![vm_kind(), large_vm],
        )];
        let reported = |kills| {
            let mut job = estimated_build(1_000, 60_000, 1.0);
            if let PendingJob::Compute(build) = &mut job {
                build.estimate.attempts_killed_for_memory = kills;
            }
            let mut totals = ProxyQueueTotals::default();
            totals.add("job", &job, &proxies, &InstanceContext::default());
            let ram_sizes: Vec<u64> = totals
                .queued_work_by_arch_size("p1")
                .iter()
                .map(|size| size.job_ram_mb)
                .collect();
            (ram_sizes, totals.totals_of("p1"))
        };
        let killed_on_small_vm = AttemptKilledForMemory {
            cores: 4,
            ram_available_mb: Some(7_800),
            ram_without_jobs_mb: Some(7_800),
            ..AttemptKilledForMemory::default()
        };

        let (ram_sizes, queued) = reported(Vec::new());
        assert_eq!(ram_sizes, [2_048]);
        assert_eq!(reported(vec![killed_on_small_vm]), (vec![16_384], queued));
    }

    #[test]
    fn job_sizes_split_the_total_of_their_architecture() {
        let proxies = ["p1", "p2"].map(proxy_for_all_projects);
        let averages = InstanceContext::default();
        let mut totals = ProxyQueueTotals::default();
        for (job_id, job) in [
            ("small 1", estimated_build(1_000, 60_000, 1.0)),
            ("small 2", estimated_build(2_000, 60_000, 1.0)),
            ("large 1", estimated_build(60_000, 600_000, 8.0)),
            ("large 2", estimated_build(50_000, 600_000, 8.0)),
        ] {
            totals.add(job_id, &job, &proxies, &averages);
        }

        let of_size = |max_job_cores, job_ram_mb, core_seconds, millicores, ram_mb| JobSizeTotals {
            architecture: X86.into(),
            max_job_cores,
            job_ram_mb,
            totals: JobTotals {
                jobs: 1,
                exec_jobs: 0,
                core_seconds,
                millicores,
                ram_mb,
            },
        };
        for proxy in ["p1", "p2"] {
            let sizes = totals.queued_work_by_arch_size(proxy);
            assert_eq!(
                sizes,
                [
                    of_size(1, 2_048, 60, 1_000, 1_500),
                    of_size(8, 65_536, 4_800, 8_000, 55_000),
                ],
                "a job shared by two proxies keeps its full size"
            );
            assert_eq!(
                totals.totals_of(proxy),
                [(X86.to_owned(), sizes.iter().map(|size| size.totals).sum())]
            );
        }

        totals.remove("large 1");
        totals.remove("large 2");
        assert_eq!(
            totals.queued_work_by_arch_size("p1"),
            [of_size(1, 2_048, 60, 1_000, 1_500)]
        );
    }

    #[test]
    fn a_job_no_vm_kind_can_run_is_not_counted() {
        let project = ProjectId::now_v7();
        let access = ProjectAccess::OnlyListedProjects([project].into());
        let of_project = |change: fn(&mut PendingComputeJob)| {
            build(|job| {
                job.project_id = project;
                change(job);
            })
        };
        let cluster_job = PendingJob::Exec(Box::new(crate::jobs::PendingExecJob {
            project_id: project,
            ..exec_job(gradient_types::exec::ExecSpec {
                nodes: 2,
                ..Default::default()
            })
        }));
        let cases = [
            ("runnable", of_project(|_| {}), 1),
            (
                "own feature",
                of_project(|job| {
                    job.job.requirement.required_features = vec!["kvm".into()];
                }),
                1,
            ),
            (
                "other architecture",
                of_project(|job| job.job.requirement.architecture = "aarch64-linux".into()),
                0,
            ),
            (
                "missing feature",
                of_project(|job| {
                    job.job.requirement.required_features = vec!["big-parallel".into()];
                }),
                0,
            ),
            ("other project", build(|_| {}), 0),
            ("several nodes", cluster_job, 0),
        ];
        for (name, job, expected) in cases {
            let mut totals = ProxyQueueTotals::default();
            totals.add(
                "job",
                &job,
                &[proxy("p1", access.clone(), vec![vm_kind()])],
                &InstanceContext::default(),
            );
            assert_eq!(totals.totals_of("p1").len(), expected, "{name}");
        }
    }

    #[test]
    fn a_build_without_estimate_uses_the_24_hour_average_then_one_core_for_60_seconds() {
        let day = |value| Windowed {
            w24h: Some(value),
            ..Windowed::default()
        };
        let averages = InstanceContext {
            build_time_ms: day(200_000.0),
            cpu_time_ms: day(500_000.0),
            peak_ram_mb: day(3_000.0),
            ..InstanceContext::default()
        };
        let unknown = build(|_| {});

        assert_eq!(
            expected_work(&unknown, &averages, false).rounded_up(),
            JobTotals {
                jobs: 1,
                exec_jobs: 0,
                core_seconds: 500,
                millicores: 2_500,
                ram_mb: 3_000,
            }
        );
        assert_eq!(
            expected_work(&unknown, &InstanceContext::default(), false).rounded_up(),
            JobTotals {
                jobs: 1,
                exec_jobs: 0,
                core_seconds: 60,
                millicores: 1_000,
                ram_mb: 0,
            }
        );
        assert_eq!(
            expected_work(&estimated_build(700, 10_000, 4.0), &averages, false).rounded_up(),
            JobTotals {
                jobs: 1,
                exec_jobs: 0,
                core_seconds: 40,
                millicores: 4_000,
                ram_mb: 700,
            }
        );
    }

    #[test]
    fn short_builds_are_rounded_up_once_per_total() {
        let proxies = [proxy_for_all_projects("p1")];
        let mut totals = ProxyQueueTotals::default();
        for job_id in 0..10 {
            totals.add(
                &job_id.to_string(),
                &estimated_build(100, 150, 4.0),
                &proxies,
                &InstanceContext::default(),
            );
        }

        assert_eq!(
            totals.totals_of("p1"),
            vec![(
                X86.to_owned(),
                JobTotals {
                    jobs: 10,
                    exec_jobs: 0,
                    core_seconds: 6,
                    millicores: 40_000,
                    ram_mb: 1_000,
                }
            )]
        );
    }

    #[test]
    fn evaluations_and_substitutes_are_reported_as_builtin() {
        let project = ProjectId::now_v7();
        let one_core_minute = JobTotals {
            jobs: 1,
            exec_jobs: 0,
            core_seconds: 60,
            millicores: 1_000,
            ram_mb: 0,
        };
        let mut arm_substitution =
            substitution_job(project, DerivationBuildId::now_v7(), Vec::new());
        arm_substitution.job.requirement.architecture = "aarch64-linux".into();
        for job in [
            PendingJob::Eval(eval_job(project)),
            PendingJob::Compute(arm_substitution),
            PendingJob::Compute(sbom_outputs_job(EvaluationId::now_v7(), project)),
        ] {
            assert_eq!(
                totals_of_one_proxy(&job),
                vec![(BUILTIN_ARCH.to_owned(), one_core_minute)]
            );
        }
    }

    fn tracker_with(proxies: Vec<ProxyWithVmKinds>, job: PendingJob) -> JobTracker {
        let mut tracker = JobTracker::new();
        tracker.replace_worker_vm_kinds(proxies);
        tracker.add_pending("job".into(), job);
        tracker
    }

    fn averages_24h(build_ms: f64) -> Arc<InstanceContext> {
        Arc::new(InstanceContext {
            build_time_ms: Windowed {
                w24h: Some(build_ms),
                ..Windowed::default()
            },
            ..InstanceContext::default()
        })
    }

    fn queued_core_seconds(tracker: &JobTracker, proxy: &str) -> Vec<u64> {
        tracker
            .proxy_queued_work_by_architecture(proxy)
            .iter()
            .map(|(_, totals)| totals.core_seconds)
            .collect()
    }

    #[test]
    fn a_drained_or_paused_proxy_leaves_the_whole_job_to_the_others() {
        let session = |draining, vm_kinds| WorkerInfo {
            draining,
            manages_workers: true,
            vm_kinds,
            ..worker_info("p1", WorkerCaps::default())
        };
        let policy: Arc<dyn WorkerJobPolicy> = Arc::new(EveryJobAllowed);
        let proxies = |first: &WorkerInfo| {
            vec![
                ProxyWithVmKinds::new(first, &policy),
                proxy_for_all_projects("p2"),
            ]
        };
        let active = session(false, vec![vm_kind()]);
        let mut tracker = tracker_with(proxies(&active), estimated_build(100, 100_000, 1.0));
        assert_eq!(queued_core_seconds(&tracker, "p1"), vec![50]);

        for (state, inactive) in [
            ("drained", session(true, vec![vm_kind()])),
            ("paused", session(false, Vec::new())),
        ] {
            tracker.replace_worker_vm_kinds(proxies(&inactive));
            assert!(queued_core_seconds(&tracker, "p1").is_empty(), "{state}");
            assert_eq!(queued_core_seconds(&tracker, "p2"), vec![100], "{state}");

            tracker.replace_worker_vm_kinds(proxies(&active));
            assert_eq!(queued_core_seconds(&tracker, "p1"), vec![50], "{state}");
            assert_eq!(queued_core_seconds(&tracker, "p2"), vec![50], "{state}");
        }
    }

    #[test]
    fn a_job_that_returns_to_the_queue_is_counted_again() {
        let job = estimated_build(100, 100_000, 1.0);
        let mut tracker = tracker_with(vec![proxy_for_all_projects("p1")], job.clone());
        let queued = tracker.proxy_queued_work_by_architecture("p1");
        assert_eq!(queued.len(), 1);

        let running = Reattached::single("job".into(), DispatchedJobId::now_v7(), job);
        assert!(tracker.restore_active("w1", running));
        assert_eq!(tracker.proxy_queued_work_by_architecture("p1"), vec![]);

        assert!(tracker.release_to_pending("job"));
        assert_eq!(tracker.proxy_queued_work_by_architecture("p1"), queued);
    }

    #[test]
    fn a_learned_estimate_changes_the_queued_work() {
        let mut tracker = tracker_with(vec![proxy_for_all_projects("p1")], build(|_| {}));
        assert_eq!(queued_core_seconds(&tracker, "p1"), vec![60]);

        let learned = BuildEstimate {
            avg_cores: Some(2.0),
            ..BuildEstimate::fixed(Some(100), Some(100_000), 1)
        };
        tracker.learn_estimates(vec![("job".into(), learned)]);

        assert_eq!(queued_core_seconds(&tracker, "p1"), vec![200]);
    }

    #[test]
    fn queued_jobs_are_counted_again_when_the_first_24_hour_averages_arrive() {
        let mut tracker = tracker_with(vec![proxy_for_all_projects("p1")], build(|_| {}));
        assert_eq!(queued_core_seconds(&tracker, "p1"), vec![60]);

        tracker.set_server_averages_24h(averages_24h(300_000.0));
        assert_eq!(queued_core_seconds(&tracker, "p1"), vec![300]);

        tracker.set_server_averages_24h(averages_24h(400_000.0));
        assert_eq!(
            queued_core_seconds(&tracker, "p1"),
            vec![300],
            "a changed average applies only to jobs queued later"
        );
    }

    #[test]
    fn reannounced_vm_kind_uses_new_memory_for_killed_build() {
        let job = build(|_| {});
        let mut tracker = JobTracker::new();
        for (ram_mb, offer_mb) in [(8_192, 6_553), (16_384, 13_107)] {
            let kind = VmKind {
                ram_mb,
                ..vm_kind()
            };
            tracker.replace_worker_vm_kinds(vec![proxy(
                "p1",
                ProjectAccess::AllProjects,
                vec![kind],
            )]);
            assert_eq!(tracker.best_retry_memory_offer(&job), Some(offer_mb));
        }
    }

    #[test]
    fn vm_kind_offers_what_its_vms_reported_last() {
        let offer = |tracker: &JobTracker| tracker.best_retry_memory_offer(&build(|_| {}));
        let announce = |tracker: &mut JobTracker, ram_mb: u64, slots: u32| {
            let kind = VmKind {
                ram_mb,
                slots,
                ..vm_kind()
            };
            tracker.replace_worker_vm_kinds(vec![proxy(
                "p1",
                ProjectAccess::AllProjects,
                vec![kind],
            )]);
        };
        let vm = |proxy: &str, ram_total_mb, usable_mb| {
            let caps = WorkerCaps {
                proxy_worker_id: Some(proxy.into()),
                metrics: Some(WorkerMetricsView {
                    ram_total_mb,
                    ram_without_jobs_mb_with_only_builds: usable_mb,
                    ..WorkerMetricsView::default()
                }),
                ..WorkerCaps::default()
            };
            (format!("vm-of-{proxy}"), ProjectAccess::AllProjects, caps)
        };
        let mut tracker = JobTracker::new();
        announce(&mut tracker, 1_536, 4);

        for (connected, expected) in [
            (vm("p1", 1_350, None), 1_228),
            (vm("p2", 1_350, Some(1_000)), 1_228),
            (vm("p1", 700, Some(600)), 1_228),
            (vm("p1", 1_350, Some(1_100)), 1_100),
            (vm("p1", 1_350, Some(1_045)), 1_045),
        ] {
            tracker.replace_connected_workers(vec![connected.clone()]);
            tracker.replace_connected_workers(Vec::new());
            tracker.expire_disconnected_workers();
            assert_eq!(offer(&tracker), Some(expected), "{connected:?}");
        }

        announce(&mut tracker, 1_536, 8);
        assert_eq!(offer(&tracker), Some(1_045), "same size, more slots");
        announce(&mut tracker, 4_096, 8);
        assert_eq!(offer(&tracker), Some(3_276), "another size");
    }

    #[test]
    fn a_proxy_without_vm_kinds_causes_no_recount() {
        let mut tracker = tracker_with(vec![proxy_for_all_projects("p1")], build(|_| {}));
        tracker.set_server_averages_24h(averages_24h(300_000.0));
        tracker.set_server_averages_24h(averages_24h(400_000.0));

        tracker.replace_worker_vm_kinds(vec![
            proxy_for_all_projects("p1"),
            proxy("p2", ProjectAccess::AllProjects, Vec::new()),
        ]);
        assert_eq!(
            queued_core_seconds(&tracker, "p1"),
            vec![300],
            "a recount would use the new average"
        );
    }

    #[test]
    fn transfers_count_60_seconds_until_a_transfer_time_is_measured() {
        let timings = |secs_per_mb| WorkerTransferCosts {
            combined_timings: Some(TransferTimings {
                secs_per_transfer: 2.0,
                secs_per_path: 1.0,
                secs_per_mb,
            }),
            ..WorkerTransferCosts::default()
        };
        let unmeasured = InstanceContext::default();
        let measured = InstanceContext {
            substitute_transfer_costs_by_bytes: timings(0.5),
            output_upload_costs: timings(0.1),
            ..InstanceContext::default()
        };
        let slow_build = |nar_bytes| BuildEstimate {
            output_nar_bytes: nar_bytes,
            ..BuildEstimate::fixed(Some(4_096), Some(3_600_000), 1)
        };
        let substitution = |nar_bytes| {
            let mut job =
                substitution_job(ProjectId::now_v7(), DerivationBuildId::now_v7(), Vec::new());
            job.job.build.outputs = ["out", "dev", "man"]
                .map(|name| DerivationOutput {
                    name: name.into(),
                    path: format!("/nix/store/ichjbbakqq16d5y6hgilxvs961fhy8x7-{name}"),
                })
                .into();
            job.estimate = slow_build(nar_bytes);
            PendingJob::Compute(job)
        };
        let known_size = substitution(Some(100_000_000));
        let built_elsewhere = build(|job| job.estimate = slow_build(Some(100_000_000)));

        for (name, job, averages, outputs_present, seconds) in [
            ("no measured time", &known_size, &unmeasured, false, 60),
            ("unknown size", &substitution(None), &measured, false, 60),
            ("measured, 3 outputs", &known_size, &measured, false, 55),
            ("outputs present", &built_elsewhere, &unmeasured, true, 60),
            ("measured upload", &built_elsewhere, &measured, true, 13),
        ] {
            assert_eq!(
                expected_work(job, averages, outputs_present),
                one_core_work(seconds * 1_000, 0),
                "{name}"
            );
        }
    }

    #[test]
    fn open_input_fetches_are_shared_as_builtin_work_and_replaced() {
        let fetch = |job_id: &str, proxies: &[&str]| UnassignedFetchWithProxyWorkers {
            job_id: job_id.into(),
            proxy_worker_ids: proxies.iter().map(ToString::to_string).collect(),
        };
        let mut totals = ProxyQueueTotals::default();
        totals.replace_input_fetches(vec![
            fetch("input:a", &["p1"]),
            fetch("input:b", &["p1", "p2"]),
        ]);
        let builtin = |jobs, core_seconds, millicores| {
            let work = JobTotals {
                jobs,
                exec_jobs: 0,
                core_seconds,
                millicores,
                ram_mb: 0,
            };
            vec![(BUILTIN_ARCH.to_owned(), work)]
        };
        assert_eq!(totals.totals_of("p1"), builtin(2, 90, 1_500));
        assert_eq!(totals.totals_of("p2"), builtin(1, 30, 500));

        totals.replace_input_fetches(vec![fetch("input:b", &["p2"])]);
        assert_eq!(totals.totals_of("p1"), vec![]);
        assert_eq!(totals.totals_of("p2"), builtin(1, 60, 1_000));

        totals.replace_input_fetches(Vec::new());
        assert_eq!(totals.totals_of("p2"), vec![]);
    }

    #[test]
    fn an_exec_job_counts_its_guest_cores_and_memory() {
        let job = PendingJob::Exec(Box::new(exec_job(gradient_types::exec::ExecSpec {
            nodes: 1,
            guest: GuestSize {
                cpus: 6,
                memory_mb: 12_288,
                ..GuestSize::default()
            },
            ..Default::default()
        })));

        assert_eq!(
            expected_work(&job, &InstanceContext::default(), false).rounded_up(),
            JobTotals {
                jobs: 1,
                exec_jobs: 1,
                core_seconds: 360,
                millicores: 6_000,
                ram_mb: 12_288,
            }
        );
        assert_eq!(counted_architecture(&job), X86);
    }
}
