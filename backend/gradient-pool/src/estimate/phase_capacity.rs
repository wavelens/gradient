/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_wire::types::ResourceUsageSegment;

use crate::estimate::cores::MIN_RESERVED_MILLICORES;

const CPU_LOOKAHEAD_MIN_MS: u64 = 30_000;
const CPU_LOOKAHEAD_MAX_MS: u64 = 60_000;
const MIN_PHASE_CONTENTION_WEIGHT: f64 = 0.05;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildResourceTimeline {
    pub elapsed_ms: u64,
    pub remaining_ms: Option<u64>,
    pub usage_phases: Vec<ResourceUsageSegment>,
    pub flat_cpu_millicores: u32,
    pub flat_ram_mb: u64,
    pub observed_peak_ram_mb: u64,
    pub observed_current_ram_mb: Option<u64>,
    pub observed_cpu_millicores: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlapPeaks {
    pub peak_cpu_millicores: u64,
    pub peak_ram_mb: u64,
    pub effective_parallel_builds: f64,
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

pub fn candidate_peak_cpu_ram_builds(
    running: &[BuildResourceTimeline],
    candidate_duration_ms: u64,
    candidate_phases: &[ResourceUsageSegment],
    candidate_flat_cpu_millicores: u32,
    candidate_flat_ram_mb: u64,
) -> OverlapPeaks {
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

    let mut peak_cpu = 0u64;
    let mut peak_ram = 0u64;
    let mut peak_parallel = 0.0f64;

    for dt in points {
        let (cand_cpu, cand_ram) = candidate_cpu_ram_at(
            candidate_phases,
            &candidate_spans,
            candidate_flat_cpu_millicores,
            candidate_flat_ram_mb,
            dt,
        );
        let mut cpu = u64::from(cand_cpu);
        let mut ram = cand_ram;
        let mut parallel = 0.0f64;
        for (timeline, (spans, peak_phase_cpu)) in running.iter().zip(&prepared) {
            let running_cpu = running_cpu_at(timeline, spans, dt);
            let running_ram = observed_ram_reservation_with_spans(timeline, spans, dt);
            cpu = cpu.saturating_add(u64::from(running_cpu));
            ram = ram.saturating_add(running_ram);
            if spans.is_empty() {
                if running_cpu > 0 || running_ram > 0 {
                    parallel += 1.0;
                }
            } else if running_cpu > 0 {
                let share = (f64::from(running_cpu) / f64::from(*peak_phase_cpu))
                    .clamp(MIN_PHASE_CONTENTION_WEIGHT, 1.0);
                parallel += share;
            }
        }
        peak_cpu = peak_cpu.max(cpu);
        peak_ram = peak_ram.max(ram);
        peak_parallel = peak_parallel.max(parallel);
    }

    OverlapPeaks {
        peak_cpu_millicores: peak_cpu,
        peak_ram_mb: peak_ram,
        effective_parallel_builds: peak_parallel,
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
}
