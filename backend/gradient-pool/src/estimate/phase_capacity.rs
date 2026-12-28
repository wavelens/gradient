/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::ids::DispatchedJobId;
use gradient_wire::types::ResourceUsageSegment;
use serde::{Deserialize, Serialize};

use crate::estimate::cores::MIN_RESERVED_MILLICORES;

const CPU_LOOKAHEAD_MIN_MS: u64 = 30_000;
const CPU_LOOKAHEAD_MAX_MS: u64 = 60_000;
const MIN_PHASE_CONTENTION_WEIGHT: f64 = 0.05;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildResourceTimeline {
    pub job_key: String,
    pub elapsed_ms: u64,
    pub remaining_ms: Option<u64>,
    pub usage_phases: Vec<ResourceUsageSegment>,
    pub flat_cpu_millicores: u32,
    pub flat_ram_mb: u64,
    pub observed_peak_ram_mb: u64,
    pub observed_current_ram_mb: Option<u64>,
    pub observed_cpu_millicores: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OverlapPeaks {
    pub peak_cpu_millicores: u64,
    pub peak_ram_mb: u64,
    pub effective_parallel_builds: f64,
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "positive scaled durations and RAM values"
)]
pub fn scale_usage_phases(phases: &mut [ResourceUsageSegment], build_ms: f64, peak_ram_mb: u64) {
    let measured_ms: u64 = phases.iter().map(|phase| phase.duration_ms).sum();
    let measured_ram_mb = phases.iter().map(|phase| phase.peak_ram_mb).max();
    let scale = |wanted: f64, measured: u64| {
        if wanted > 0.0 && measured > 0 {
            wanted / measured as f64
        } else {
            1.0
        }
    };
    let time_scale = scale(build_ms, measured_ms);
    let ram_scale = scale(peak_ram_mb as f64, measured_ram_mb.unwrap_or(0));
    for phase in phases {
        phase.duration_ms = ((phase.duration_ms as f64 * time_scale).round() as u64).max(1);
        phase.peak_ram_mb = (phase.peak_ram_mb as f64 * ram_scale).round() as u64;
    }
}

#[derive(Clone, Copy)]
struct PhaseSpan {
    start_ms: u64,
    cpu_start_ms: u64,
    end_ms: u64,
    avg_millicores: u32,
    peak_ram_mb: u64,
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "positive RAM values scaled upward when worker or floor reservation exceeds phase peak"
)]
fn build_spans(phases: &[ResourceUsageSegment], min_peak_ram_mb: u64) -> Vec<PhaseSpan> {
    let raw_peak_ram = phases.iter().map(|p| p.peak_ram_mb).max().unwrap_or(0);
    let ram_up_scale = if min_peak_ram_mb > raw_peak_ram && raw_peak_ram > 0 {
        min_peak_ram_mb as f64 / raw_peak_ram as f64
    } else {
        1.0
    };
    let mut spans = Vec::with_capacity(phases.len());
    let mut cursor = 0u64;
    let mut prev_cpu = 0u32;
    for (idx, phase) in phases.iter().enumerate() {
        let start_ms = cursor;
        let end_ms = cursor.saturating_add(phase.duration_ms.max(1));
        let cpu_start_ms = if idx > 0 && phase.avg_millicores > prev_cpu {
            let lookahead =
                (phase.duration_ms / 5).clamp(CPU_LOOKAHEAD_MIN_MS, CPU_LOOKAHEAD_MAX_MS);
            start_ms.saturating_sub(lookahead)
        } else {
            start_ms
        };
        let peak_ram_mb = if raw_peak_ram == 0 {
            min_peak_ram_mb
        } else {
            (phase.peak_ram_mb as f64 * ram_up_scale).round() as u64
        };
        spans.push(PhaseSpan {
            start_ms,
            cpu_start_ms,
            end_ms,
            avg_millicores: phase.avg_millicores,
            peak_ram_mb,
        });
        cursor = end_ms;
        prev_cpu = phase.avg_millicores;
    }
    spans
}

fn running_cpu_at(timeline: &BuildResourceTimeline, spans: &[PhaseSpan], dt_ms: u64) -> u32 {
    if spans.is_empty() {
        let active = timeline.remaining_ms.is_none_or(|rem| dt_ms < rem.max(1));
        return if active {
            timeline.flat_cpu_millicores
        } else {
            0
        };
    }

    let total_end = spans.last().map_or(0, |s| s.end_ms);
    let t = timeline.elapsed_ms.saturating_add(dt_ms);
    if t >= total_end {
        let overrun_now = timeline.elapsed_ms >= total_end;
        let still_running =
            overrun_now || timeline.remaining_ms.is_some_and(|rem| dt_ms < rem.max(1));
        if !still_running {
            return 0;
        }
        let fallback = spans
            .last()
            .map_or(timeline.flat_cpu_millicores, |s| s.avg_millicores)
            .max(MIN_RESERVED_MILLICORES);
        return timeline
            .observed_cpu_millicores
            .map_or(fallback, |obs| obs.max(MIN_RESERVED_MILLICORES));
    }

    let mut cpu = 0u32;
    for span in spans {
        if t >= span.cpu_start_ms && t < span.end_ms {
            cpu = cpu.max(span.avg_millicores);
        }
    }
    if dt_ms < CPU_LOOKAHEAD_MAX_MS
        && let Some(observed_cpu) = timeline.observed_cpu_millicores
    {
        cpu = cpu.max(observed_cpu);
    }
    cpu
}

fn observed_ram_reservation_with_spans(
    timeline: &BuildResourceTimeline,
    spans: &[PhaseSpan],
    dt_ms: u64,
) -> u64 {
    let flat = timeline.flat_ram_mb.max(timeline.observed_peak_ram_mb);
    if spans.is_empty() {
        let active = timeline.remaining_ms.is_none_or(|rem| dt_ms < rem.max(1));
        return if active { flat } else { 0 };
    }

    let total_end = spans.last().map_or(0, |s| s.end_ms);
    let t = timeline.elapsed_ms.saturating_add(dt_ms);
    let overrun_now = timeline.elapsed_ms >= total_end;
    if t >= total_end && !overrun_now && timeline.remaining_ms.is_none_or(|rem| dt_ms >= rem.max(1))
    {
        return 0;
    }

    let remaining_peak = if t >= total_end {
        spans.last().map_or(0, |s| s.peak_ram_mb)
    } else {
        spans
            .iter()
            .filter(|s| s.end_ms > t)
            .map(|s| s.peak_ram_mb)
            .max()
            .unwrap_or(0)
    };
    let passed_peak = spans
        .iter()
        .filter(|s| s.end_ms <= timeline.elapsed_ms)
        .map(|s| s.peak_ram_mb)
        .max()
        .unwrap_or(0);

    if passed_peak > remaining_peak {
        if timeline.observed_peak_ram_mb.saturating_mul(4) >= passed_peak.saturating_mul(3)
            && let Some(current_ram) = timeline.observed_current_ram_mb
            && current_ram < passed_peak
        {
            remaining_peak.max(current_ram)
        } else {
            flat
        }
    } else {
        flat.max(remaining_peak)
            .max(timeline.observed_current_ram_mb.unwrap_or(0))
    }
}

pub fn observed_ram_reservation(timeline: &BuildResourceTimeline, dt_ms: u64) -> u64 {
    let flat = timeline.flat_ram_mb.max(timeline.observed_peak_ram_mb);
    let spans = build_spans(&timeline.usage_phases, flat);
    observed_ram_reservation_with_spans(timeline, &spans, dt_ms)
}

fn candidate_cpu_ram_at(
    candidate_phases: &[ResourceUsageSegment],
    candidate_spans: &[PhaseSpan],
    flat_cpu: u32,
    flat_ram: u64,
    dt_ms: u64,
) -> (u32, u64) {
    if candidate_phases.is_empty() {
        return (flat_cpu, flat_ram);
    }
    let mut cpu = 0u32;
    let mut ram = 0u64;
    for span in candidate_spans {
        if dt_ms >= span.cpu_start_ms && dt_ms < span.end_ms {
            cpu = cpu.max(span.avg_millicores);
        }
        if dt_ms >= span.start_ms && dt_ms < span.end_ms {
            ram = ram.max(span.peak_ram_mb);
        }
    }
    if cpu == 0 && ram == 0 {
        (flat_cpu, flat_ram)
    } else {
        (cpu, ram)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct BuildUseAtInstant {
    cpu_millicores: u32,
    ram_mb: u64,
    contention_share: f64,
}

fn visit_overlap_instants(
    running: &[BuildResourceTimeline],
    candidate_duration_ms: u64,
    candidate_phases: &[ResourceUsageSegment],
    candidate_flat_cpu_millicores: u32,
    candidate_flat_ram_mb: u64,
    mut visit: impl FnMut(u64, (u32, u64), &[BuildUseAtInstant]),
) {
    let horizon = candidate_duration_ms.max(1);
    let candidate_spans = build_spans(candidate_phases, candidate_flat_ram_mb);
    let prepared: Vec<(Vec<PhaseSpan>, u32)> = running
        .iter()
        .map(|timeline| {
            let flat = timeline.flat_ram_mb.max(timeline.observed_peak_ram_mb);
            let spans = build_spans(&timeline.usage_phases, flat);
            let peak_cpu = spans
                .iter()
                .map(|s| s.avg_millicores)
                .max()
                .unwrap_or(timeline.flat_cpu_millicores)
                .max(1_000);
            (spans, peak_cpu)
        })
        .collect();

    let mut points = Vec::with_capacity(1 + running.len() * 8 + candidate_spans.len() * 2);
    points.push(0u64);
    for (timeline, (spans, _)) in running.iter().zip(&prepared) {
        if spans.is_empty() {
            if let Some(rem) = timeline.remaining_ms
                && rem < horizon
            {
                points.push(rem);
            }
            continue;
        }
        for span in spans {
            for boundary in [span.cpu_start_ms, span.start_ms, span.end_ms] {
                if boundary > timeline.elapsed_ms {
                    let dt = boundary - timeline.elapsed_ms;
                    if dt < horizon {
                        points.push(dt);
                    }
                }
            }
        }
    }
    for span in &candidate_spans {
        for boundary in [span.cpu_start_ms, span.start_ms, span.end_ms] {
            if boundary < horizon {
                points.push(boundary);
            }
        }
    }
    points.sort_unstable();
    points.dedup();

    let mut usage = vec![BuildUseAtInstant::default(); running.len()];
    for dt in points {
        let candidate = candidate_cpu_ram_at(
            candidate_phases,
            &candidate_spans,
            candidate_flat_cpu_millicores,
            candidate_flat_ram_mb,
            dt,
        );
        for ((timeline, (spans, peak_phase_cpu)), at) in
            running.iter().zip(&prepared).zip(&mut usage)
        {
            let cpu_millicores = running_cpu_at(timeline, spans, dt);
            let ram_mb = observed_ram_reservation_with_spans(timeline, spans, dt);
            let contention_share = if spans.is_empty() {
                if cpu_millicores > 0 || ram_mb > 0 {
                    1.0
                } else {
                    0.0
                }
            } else if cpu_millicores > 0 {
                (f64::from(cpu_millicores) / f64::from(*peak_phase_cpu))
                    .clamp(MIN_PHASE_CONTENTION_WEIGHT, 1.0)
            } else {
                0.0
            };
            *at = BuildUseAtInstant {
                cpu_millicores,
                ram_mb,
                contention_share,
            };
        }
        visit(dt, candidate, &usage);
    }
}

impl OverlapPeaks {
    fn raise_with_totals(
        &mut self,
        (candidate_cpu, candidate_ram): (u32, u64),
        running: &[BuildUseAtInstant],
    ) {
        let cpu = running.iter().fold(u64::from(candidate_cpu), |sum, at| {
            sum.saturating_add(u64::from(at.cpu_millicores))
        });
        let ram = running
            .iter()
            .fold(candidate_ram, |sum, at| sum.saturating_add(at.ram_mb));
        let parallel: f64 = running.iter().map(|at| at.contention_share).sum();
        self.peak_cpu_millicores = self.peak_cpu_millicores.max(cpu);
        self.peak_ram_mb = self.peak_ram_mb.max(ram);
        self.effective_parallel_builds = self.effective_parallel_builds.max(parallel);
    }
}

pub fn candidate_peak_cpu_ram_builds(
    running: &[BuildResourceTimeline],
    candidate_duration_ms: u64,
    candidate_phases: &[ResourceUsageSegment],
    candidate_flat_cpu_millicores: u32,
    candidate_flat_ram_mb: u64,
) -> OverlapPeaks {
    let mut peaks = OverlapPeaks::default();
    visit_overlap_instants(
        running,
        candidate_duration_ms,
        candidate_phases,
        candidate_flat_cpu_millicores,
        candidate_flat_ram_mb,
        |_, candidate, usage| peaks.raise_with_totals(candidate, usage),
    );
    peaks
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CapacityCheck {
    PhaseOverlap(PhaseOverlapCheck),
    FlatCoreCheck { reason: FlatCoreCheckReason },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlatCoreCheckReason {
    NoWorkerMetrics,
    NoBuildAssigned,
    NoRunningBuildWithPhases,
    PolicyWithoutCoreSaturationRule,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PhaseOverlapCheck {
    pub worker_cpu_millicores: u64,
    pub worker_ram_mb: u64,
    pub duration_ms: u64,
    pub flat_reservation: bool,
    pub peaks: OverlapPeaks,
    pub candidate_steps: Vec<CapacityStep>,
    pub running_builds: Vec<RunningBuildUsage>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunningBuildUsage {
    #[serde(skip)]
    pub job_key: String,
    pub dispatched_job: Option<DispatchedJobId>,
    pub steps: Vec<CapacityStep>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityStep {
    pub at_ms: u64,
    pub cpu_millicores: u32,
    pub ram_mb: u64,
}

fn append_changed_step(
    steps: &mut Vec<CapacityStep>,
    at_ms: u64,
    cpu_millicores: u32,
    ram_mb: u64,
) {
    if steps
        .last()
        .is_none_or(|last| last.cpu_millicores != cpu_millicores || last.ram_mb != ram_mb)
    {
        steps.push(CapacityStep {
            at_ms,
            cpu_millicores,
            ram_mb,
        });
    }
}

#[derive(Clone, Copy, Debug)]
pub struct WorkerCapacity {
    pub cpu_millicores: u64,
    pub ram_mb: u64,
}

pub fn phase_overlap_check(
    running: &[BuildResourceTimeline],
    candidate_duration_ms: u64,
    candidate_phases: &[ResourceUsageSegment],
    candidate_flat_cpu_millicores: u32,
    candidate_flat_ram_mb: u64,
    worker: WorkerCapacity,
) -> PhaseOverlapCheck {
    let mut peaks = OverlapPeaks::default();
    let mut candidate_steps = Vec::new();
    let mut running_builds: Vec<RunningBuildUsage> = running
        .iter()
        .map(|timeline| RunningBuildUsage {
            job_key: timeline.job_key.clone(),
            dispatched_job: None,
            steps: Vec::new(),
        })
        .collect();
    visit_overlap_instants(
        running,
        candidate_duration_ms,
        candidate_phases,
        candidate_flat_cpu_millicores,
        candidate_flat_ram_mb,
        |dt, (cpu, ram), usage| {
            peaks.raise_with_totals((cpu, ram), usage);
            append_changed_step(&mut candidate_steps, dt, cpu, ram);
            for (build, at) in running_builds.iter_mut().zip(usage) {
                append_changed_step(&mut build.steps, dt, at.cpu_millicores, at.ram_mb);
            }
        },
    );
    PhaseOverlapCheck {
        worker_cpu_millicores: worker.cpu_millicores,
        worker_ram_mb: worker.ram_mb,
        duration_ms: candidate_duration_ms.max(1),
        flat_reservation: candidate_phases.is_empty(),
        peaks,
        candidate_steps,
        running_builds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unittest_phases() -> Vec<ResourceUsageSegment> {
        vec![
            ResourceUsageSegment {
                duration_ms: 600_000,
                avg_millicores: 8_000,
                peak_ram_mb: 25_000,
            },
            ResourceUsageSegment {
                duration_ms: 900_000,
                avg_millicores: 1_000,
                peak_ram_mb: 38_000,
            },
            ResourceUsageSegment {
                duration_ms: 60_000,
                avg_millicores: 96_000,
                peak_ram_mb: 16_000,
            },
        ]
    }

    #[test]
    fn short_build_fits_inside_single_core_link_phase_without_overlapping_burst() {
        let running = vec![BuildResourceTimeline {
            job_key: String::new(),
            elapsed_ms: 700_000,
            remaining_ms: Some(860_000),
            usage_phases: unittest_phases(),
            flat_cpu_millicores: 96_000,
            flat_ram_mb: 38_000,
            observed_peak_ram_mb: 36_000,
            observed_current_ram_mb: Some(36_000),
            observed_cpu_millicores: Some(1_000),
        }];

        let short = candidate_peak_cpu_ram_builds(&running, 120_000, &[], 4_000, 2_000);
        assert_eq!(short.peak_cpu_millicores, 5_000);
        assert!(short.effective_parallel_builds < 0.1);

        let long = candidate_peak_cpu_ram_builds(&running, 900_000, &[], 40_000, 2_000);
        assert_eq!(long.peak_cpu_millicores, 136_000);
        assert!((long.effective_parallel_builds - 1.0).abs() < 1e-9);
    }

    #[test]
    fn lookahead_buffer_prevents_overcommit_right_before_burst() {
        let running = vec![BuildResourceTimeline {
            job_key: String::new(),
            elapsed_ms: 1_480_000,
            remaining_ms: Some(80_000),
            usage_phases: unittest_phases(),
            flat_cpu_millicores: 96_000,
            flat_ram_mb: 38_000,
            observed_peak_ram_mb: 38_000,
            observed_current_ram_mb: Some(20_000),
            observed_cpu_millicores: Some(1_000),
        }];

        let near_burst = candidate_peak_cpu_ram_builds(&running, 5_000, &[], 40_000, 1_000);
        assert_eq!(near_burst.peak_cpu_millicores, 136_000);
    }

    #[test]
    fn ram_peak_is_released_only_after_observation_confirms_peak_passed() {
        let mut timeline = BuildResourceTimeline {
            job_key: String::new(),
            elapsed_ms: 1_510_000,
            remaining_ms: Some(50_000),
            usage_phases: unittest_phases(),
            flat_cpu_millicores: 96_000,
            flat_ram_mb: 38_000,
            observed_peak_ram_mb: 10_000,
            observed_current_ram_mb: Some(10_000),
            observed_cpu_millicores: Some(90_000),
        };
        assert_eq!(observed_ram_reservation(&timeline, 0), 38_000);

        timeline.observed_peak_ram_mb = 35_000;
        timeline.observed_current_ram_mb = Some(14_000);
        assert_eq!(observed_ram_reservation(&timeline, 0), 16_000);
    }

    #[test]
    fn early_cpu_burst_raises_near_term_cpu_without_skipping_later_phases() {
        let running = vec![BuildResourceTimeline {
            job_key: String::new(),
            elapsed_ms: 100_000,
            remaining_ms: Some(1_460_000),
            usage_phases: unittest_phases(),
            flat_cpu_millicores: 96_000,
            flat_ram_mb: 38_000,
            observed_peak_ram_mb: 10_000,
            observed_current_ram_mb: Some(10_000),
            observed_cpu_millicores: Some(80_000),
        }];
        let short = candidate_peak_cpu_ram_builds(&running, 10_000, &[], 40_000, 1_000);
        assert_eq!(short.peak_cpu_millicores, 120_000);
        assert_eq!(observed_ram_reservation(&running[0], 0), 38_000);
    }

    #[test]
    fn overrun_keeps_unreached_ram_peak_and_live_cpu() {
        let running = vec![BuildResourceTimeline {
            job_key: String::new(),
            elapsed_ms: 1_700_000,
            remaining_ms: None,
            usage_phases: unittest_phases(),
            flat_cpu_millicores: 96_000,
            flat_ram_mb: 38_000,
            observed_peak_ram_mb: 10_000,
            observed_current_ram_mb: Some(10_000),
            observed_cpu_millicores: Some(64_000),
        }];
        assert_eq!(observed_ram_reservation(&running[0], 0), 38_000);
        let overlap = candidate_peak_cpu_ram_builds(&running, 30_000, &[], 40_000, 2_000);
        assert_eq!(overlap.peak_cpu_millicores, 104_000);
        assert_eq!(overlap.peak_ram_mb, 40_000);
        assert!(overlap.effective_parallel_builds > 0.6);
    }

    #[test]
    fn flat_ram_floor_above_phase_peak_is_never_dropped_before_peak_passes() {
        let timeline = BuildResourceTimeline {
            job_key: String::new(),
            elapsed_ms: 10_000,
            remaining_ms: Some(1_550_000),
            usage_phases: unittest_phases(),
            flat_cpu_millicores: 96_000,
            flat_ram_mb: 80_000,
            observed_peak_ram_mb: 4_000,
            observed_current_ram_mb: Some(4_000),
            observed_cpu_millicores: Some(8_000),
        };
        assert_eq!(observed_ram_reservation(&timeline, 0), 80_000);
    }

    #[test]
    fn the_stored_step_series_peaks_at_the_peaks_of_the_overlap_check_during_a_burst() {
        let running = vec![BuildResourceTimeline {
            job_key: "build:running".into(),
            elapsed_ms: 1_520_000,
            remaining_ms: Some(40_000),
            usage_phases: unittest_phases(),
            flat_cpu_millicores: 96_000,
            flat_ram_mb: 38_000,
            observed_peak_ram_mb: 38_000,
            observed_current_ram_mb: Some(16_000),
            observed_cpu_millicores: Some(96_000),
        }];
        let worker = WorkerCapacity {
            cpu_millicores: 128_000,
            ram_mb: 64_000,
        };

        let check = phase_overlap_check(&running, 900_000, &[], 40_000, 2_000, worker);

        let series: Vec<&[CapacityStep]> = std::iter::once(check.candidate_steps.as_slice())
            .chain(check.running_builds.iter().map(|b| b.steps.as_slice()))
            .collect();
        let value_at = |steps: &[CapacityStep], at_ms: u64| {
            steps
                .iter()
                .rev()
                .find(|s| s.at_ms <= at_ms)
                .map_or((0, 0), |s| (u64::from(s.cpu_millicores), s.ram_mb))
        };
        let totals: Vec<(u64, u64)> = series
            .iter()
            .flat_map(|steps| steps.iter().map(|s| s.at_ms))
            .map(|at_ms| {
                series
                    .iter()
                    .map(|steps| value_at(steps, at_ms))
                    .fold((0, 0), |(cpu, ram), (c, r)| (cpu + c, ram + r))
            })
            .collect();
        assert_eq!(
            totals.iter().map(|t| t.0).max(),
            Some(check.peaks.peak_cpu_millicores)
        );
        assert_eq!(
            totals.iter().map(|t| t.1).max(),
            Some(check.peaks.peak_ram_mb)
        );
        assert_eq!(
            check.peaks,
            candidate_peak_cpu_ram_builds(&running, 900_000, &[], 40_000, 2_000)
        );
        assert_eq!(check.peaks.peak_cpu_millicores, 136_000);
        assert_eq!(check.running_builds[0].job_key, "build:running");
    }
}
