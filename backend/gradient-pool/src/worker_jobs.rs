/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

use gradient_wire::types::{BuildStage, JobKind};

use crate::ExpectedJobRelease;
use crate::worker_state::{AssignedJob, BuildSlotUse, stage_reserves_cpu_cores};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct AssignedJobTotals {
    builds: u64,
    flakes: u64,
    execs: u64,
    cpu_build_jobs: u64,
    cpu_reserved_millicores: u64,
    ram_reserved_mb: u64,
    ram_reserved_unused_mb: u64,
    prefetching: u64,
    building: u64,
    uploading: u64,
    waiting_for_input: u64,
}

impl AssignedJobTotals {
    fn apply(&mut self, job: &AssignedJob, add: bool) {
        let kind_count = match job.kind {
            JobKind::Build => &mut self.builds,
            JobKind::Flake => &mut self.flakes,
            JobKind::Exec => &mut self.execs,
        };
        step(
            kind_count,
            u64::from(job.slot == BuildSlotUse::WorkerBuildLimit),
            add,
        );
        let reserves_cpu = stage_reserves_cpu_cores(job);
        step(
            &mut self.cpu_build_jobs,
            u64::from(job.runs_build && reserves_cpu),
            add,
        );
        let reserved_millicores = if job.kind == JobKind::Build {
            u64::from(job.live_cpu_millicores())
        } else {
            0
        };
        step(&mut self.cpu_reserved_millicores, reserved_millicores, add);
        step(
            &mut self.ram_reserved_mb,
            job.current_reserved_ram_mb(),
            add,
        );
        step(
            &mut self.ram_reserved_unused_mb,
            job.unused_reserved_ram_mb(),
            add,
        );
        if let Some(stage) = job.stage {
            let stage_count = match stage {
                BuildStage::Prefetch => &mut self.prefetching,
                BuildStage::Build => &mut self.building,
                BuildStage::Upload => &mut self.uploading,
            };
            step(stage_count, 1, add);
        }
        step(
            &mut self.waiting_for_input,
            u64::from(job.waiting_for_input),
            add,
        );
    }
}

fn step(total: &mut u64, amount: u64, add: bool) {
    if add {
        *total = total.saturating_add(amount);
    } else {
        debug_assert!(*total >= amount, "assigned job totals drifted below zero");
        *total = total.saturating_sub(amount);
    }
}

fn clamp_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct JobsWithTotals {
    jobs: HashMap<String, AssignedJob>,
    totals: AssignedJobTotals,
    jobs_by_expected_end: BTreeSet<(Instant, String)>,
}

impl JobsWithTotals {
    pub fn get(&self, job_id: &str) -> Option<&AssignedJob> {
        self.jobs.get(job_id)
    }

    pub fn contains_key(&self, job_id: &str) -> bool {
        self.jobs.contains_key(job_id)
    }

    pub fn insert(&mut self, job_id: String, job: AssignedJob) -> Option<AssignedJob> {
        let previous = self.remove(&job_id);
        track(
            &mut self.totals,
            &mut self.jobs_by_expected_end,
            &job_id,
            &job,
            true,
        );
        self.jobs.insert(job_id, job);
        previous
    }

    pub fn remove(&mut self, job_id: &str) -> Option<AssignedJob> {
        let job = self.jobs.remove(job_id)?;
        track(
            &mut self.totals,
            &mut self.jobs_by_expected_end,
            job_id,
            &job,
            false,
        );
        let sharing = self.job_sharing_slot_of(job_id).cloned();
        if let Some(sharing) = sharing {
            self.update_job(&sharing, |job| job.slot = BuildSlotUse::WorkerBuildLimit);
        }
        Some(job)
    }

    fn job_sharing_slot_of(&self, job_id: &str) -> Option<&String> {
        self.jobs
            .iter()
            .find(
                |(_, job)| matches!(&job.slot, BuildSlotUse::UploadResultSlot(id) if id == job_id),
            )
            .map(|(sharing, _)| sharing)
    }

    pub fn slot_taken_by_other(&self, job_id: &str) -> bool {
        self.job_sharing_slot_of(job_id).is_some()
    }

    pub fn update_job<R>(
        &mut self,
        job_id: &str,
        change: impl FnOnce(&mut AssignedJob) -> R,
    ) -> Option<R> {
        let job = self.jobs.get_mut(job_id)?;
        track(
            &mut self.totals,
            &mut self.jobs_by_expected_end,
            job_id,
            job,
            false,
        );
        let result = change(job);
        track(
            &mut self.totals,
            &mut self.jobs_by_expected_end,
            job_id,
            job,
            true,
        );
        Some(result)
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.jobs.keys()
    }

    pub fn values(&self) -> impl Iterator<Item = &AssignedJob> {
        self.jobs.values()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &AssignedJob)> {
        self.jobs.iter()
    }

    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    pub fn count_of_kind(&self, kind: &JobKind) -> u32 {
        clamp_u32(match kind {
            JobKind::Build => self.totals.builds,
            JobKind::Flake => self.totals.flakes,
            JobKind::Exec => self.totals.execs,
        })
    }

    pub fn cpu_build_jobs(&self) -> u32 {
        clamp_u32(self.totals.cpu_build_jobs)
    }

    pub fn cpu_reserved_millicores(&self) -> u32 {
        clamp_u32(self.totals.cpu_reserved_millicores)
    }

    pub fn ram_reserved_mb(&self) -> u64 {
        self.totals.ram_reserved_mb
    }

    pub fn ram_reserved_unused_mb(&self) -> u64 {
        self.totals.ram_reserved_unused_mb
    }

    pub fn released_ram_and_cores(&self) -> Vec<ExpectedJobRelease> {
        self.jobs
            .iter()
            .map(expected_release)
            .filter(|release| release.ram_mb > 0 || release.cpu_millicores > 0)
            .collect()
    }

    pub fn expected_slot_releases(&self) -> Vec<ExpectedJobRelease> {
        self.jobs
            .iter()
            .filter(|(_, job)| job.kind == JobKind::Build && job.expected_end.is_some())
            .filter(|(job_id, _)| !self.slot_taken_by_other(job_id))
            .map(expected_release)
            .collect()
    }

    pub fn in_stage(&self, stage: BuildStage) -> u32 {
        clamp_u32(match stage {
            BuildStage::Prefetch => self.totals.prefetching,
            BuildStage::Build => self.totals.building,
            BuildStage::Upload => self.totals.uploading,
        })
    }

    pub fn waiting_for_input(&self) -> usize {
        usize::try_from(self.totals.waiting_for_input).unwrap_or(usize::MAX)
    }

    pub fn next_build_to_finish(&self, now: Instant) -> Option<(Duration, &str, &AssignedJob)> {
        let (end, job_id) = self
            .jobs_by_expected_end
            .range((now, String::new())..)
            .find(|(_, job_id)| !self.slot_taken_by_other(job_id))?;
        Some((end.duration_since(now), job_id, self.jobs.get(job_id)?))
    }
}

fn expected_release((job_id, job): (&String, &AssignedJob)) -> ExpectedJobRelease {
    ExpectedJobRelease {
        job_id: job_id.clone(),
        ram_mb: job.current_reserved_ram_mb(),
        cpu_millicores: job.live_cpu_millicores(),
        expected_end: job.expected_end,
    }
}

fn track(
    totals: &mut AssignedJobTotals,
    jobs_by_expected_end: &mut BTreeSet<(Instant, String)>,
    job_id: &str,
    job: &AssignedJob,
    add: bool,
) {
    totals.apply(job, add);
    let Some(end) = job
        .expected_end
        .filter(|_| job.runs_build && job.kind == JobKind::Build)
    else {
        return;
    };
    let key = (end, job_id.to_owned());
    if add {
        jobs_by_expected_end.insert(key);
    } else {
        jobs_by_expected_end.remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::types::GuestSize;

    fn build(index: u64, now: Instant) -> AssignedJob {
        AssignedJob {
            kind: [JobKind::Build, JobKind::Flake, JobKind::Exec][(index % 3) as usize].clone(),
            runs_build: !index.is_multiple_of(4),
            stage: [None, Some(BuildStage::Prefetch), Some(BuildStage::Build)]
                [(index % 3) as usize],
            reserved_ram_mb: index * 100,
            initial_reserved_ram_mb: index * 100,
            reserved_cpu_millicores: u32::try_from(index).unwrap() * 250,
            expected_end: (!index.is_multiple_of(5))
                .then(|| now + Duration::from_secs(index * 7 % 11)),
            build_started_at: None,
            usage_phases: Vec::new(),
            observed_ram_mb: index * 70 % 500,
            observed_current_ram_mb: None,
            observed_cpu_millicores: None,
            devices: Vec::new(),
            guest: GuestSize::default(),
            waiting_for_input: index.is_multiple_of(6),
            slot: BuildSlotUse::default(),
            split_member: false,
            assigned_at: gradient_types::now(),
            expected_work: Default::default(),
        }
    }

    fn recount(jobs: &JobsWithTotals) -> AssignedJobTotals {
        let mut totals = AssignedJobTotals::default();
        for job in jobs.values() {
            totals.apply(job, true);
        }
        totals
    }

    fn next_build_by_scan(jobs: &JobsWithTotals, now: Instant) -> Option<Duration> {
        jobs.values()
            .filter(|job| job.runs_build && job.kind == JobKind::Build)
            .filter_map(|job| job.expected_end?.checked_duration_since(now))
            .min()
    }

    #[test]
    fn reserved_ram_jobs_use_max_ram_and_expected_end() {
        let now = Instant::now();
        let mut jobs = JobsWithTotals::default();
        let (reserved, observed) = (build(3, now), build(7, now));
        for (job_id, job) in [("reserved", &reserved), ("observed", &observed)] {
            jobs.insert(job_id.to_owned(), job.clone());
        }
        jobs.update_job("observed", |job| job.observed_ram_mb = 900);
        jobs.insert("without-ram".to_owned(), build(0, now));

        let mut releases = jobs.released_ram_and_cores();
        releases.sort_by_key(|release| release.ram_mb);

        assert_eq!(
            releases,
            [
                ExpectedJobRelease {
                    job_id: "reserved".into(),
                    ram_mb: 300,
                    cpu_millicores: reserved.live_cpu_millicores(),
                    expected_end: reserved.expected_end,
                },
                ExpectedJobRelease {
                    job_id: "observed".into(),
                    ram_mb: 900,
                    cpu_millicores: observed.live_cpu_millicores(),
                    expected_end: observed.expected_end,
                },
            ]
        );
    }

    #[test]
    fn totals_match_a_recount_after_inserts_changes_and_removals() {
        let now = Instant::now();
        let mut jobs = JobsWithTotals::default();
        for index in 0..40 {
            jobs.insert(format!("job-{index}"), build(index, now));
        }
        for index in (0..40).step_by(3) {
            jobs.update_job(&format!("job-{index}"), |job| {
                job.stage = Some(BuildStage::Upload);
                job.waiting_for_input = !job.waiting_for_input;
                job.observed_ram_mb += 900;
                job.expected_end = Some(now + Duration::from_secs(1));
            });
        }
        for index in (0..40).step_by(4) {
            jobs.remove(&format!("job-{index}"));
        }
        jobs.insert("job-1".to_owned(), build(13, now));

        assert_eq!(jobs.totals, recount(&jobs));
        assert_eq!(
            jobs.next_build_to_finish(now).map(|(until, ..)| until),
            next_build_by_scan(&jobs, now)
        );
    }
}
