/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Scores are additive, largest first. QOS_PRIORITIZED is outranking any wait, and WAIT_TIME_CAP is
//! out-budgeting the estimated time against starvation. Resource penalties are keeping doomed
//! placements out, and the estimated time is ranking everything else.

use crate::score::context::TransferTimings;

pub const ASSIGN_FLOOR: f64 = 0.0;

pub const WAIT_TIME_GAIN: f64 = 60.0;
pub const WAIT_TIME_FALLBACK_AVG_SECS: f64 = 60.0;
pub const WAIT_TIME_CAP: f64 = 4000.0;

pub const MAX_TRANSFER_PENALTY: f64 = WAIT_TIME_CAP;

pub const RESERVE_FETCH_PENALTY: f64 = 300.0;

pub const ESTIMATED_TIME_POINTS_PER_SEC: f64 = 1.0;
pub const ESTIMATED_TIME_CAP_SECS: f64 = 3600.0;
pub const BUILD_CONTENTION_PER_BUILD: f64 = 0.04;
pub const MEDIAN_DELAY_START_COUNT: usize = 3;
pub const MIN_COUNTED_START_DELAY_SECS: f64 = 5.0;
pub const CORE_SCORE_RATIO_MIN: f64 = 0.5;
pub const CORE_SCORE_RATIO_MAX: f64 = 2.0;
pub const STORED_PER_NAR_BYTE_FALLBACK: f64 = 1.0;
pub const INITIAL_DOWNLOAD_TIMINGS: TransferTimings = TransferTimings {
    secs_per_transfer: 0.1,
    secs_per_path: 0.05,
    secs_per_mb: 0.01,
};
pub const INITIAL_UPLOAD_TIMINGS: TransferTimings = TransferTimings {
    secs_per_transfer: 0.1,
    secs_per_path: 0.05,
    secs_per_mb: 0.02,
};
pub const SMALL_TRANSFER_BYTES: u64 = 1024 * 1024;

pub const UPLOAD_TIME_MARGIN_SECS: f64 = 20.0;
pub const HELD_BUILD_EXTRA_TRANSFER_WAIT_SECS: u32 = 600;

pub fn is_large_transfer(bytes: Option<u64>) -> bool {
    bytes.is_none_or(|bytes| bytes > SMALL_TRANSFER_BYTES)
}

pub const RESOURCE_SATURATION_PENALTY: f64 =
    5000.0 + ESTIMATED_TIME_POINTS_PER_SEC * ESTIMATED_TIME_CAP_SECS;
pub const CPU_SATURATED_PCT: f32 = 80.0;
pub const CPU_SATURATED_PCT_BUILTIN: f32 = 90.0;
pub const RAM_SATURATED_FREE_FRAC: f64 = 0.10;
pub const HELD_BUILD_RESERVES_RAM_AFTER_SECS: i64 = 60;
pub const WAITING_BUILD_DELAY_LIMIT_SECS: u64 = 600;

pub const FAIR_SHARE_WEIGHT: f64 = 500.0;

pub const EXEC_WARM_GUEST_POINTS: f64 = 30.0;
pub const EXEC_PROGRAM_TRANSFER_MBPS: f64 = 100.0;
pub const EXEC_PROGRAM_TRANSFER_CAP_SECS: f64 = 300.0;
pub const EXEC_DEVICE_FIT_POINTS: f64 = 600.0;
pub const EXEC_WAIT_POINTS_PER_SEC: f64 = 1.0;
pub const EXEC_WAIT_TIME_CAP: f64 = 3600.0;
pub const EXEC_WARM_GUEST_HOLD_ROUNDS: u32 = 2;

pub const CRITICAL_PATH_SCORE_CAP: f64 = 2000.0;
pub const CHAIN_STEP_SHARE: f64 = 0.9;
pub const CHAIN_FULL_POINTS_SECONDS: f64 = 120.0;

pub const MAX_BUSY_WORKER_WAIT_SECONDS: u64 = 30;
pub const NO_WAIT_DOWNSTREAM_BUILD_SECONDS: f64 = 600.0;

pub const QOS_PRIORITIZED: f64 = 5000.0;
pub const QOS_BUILD_REQUEST: f64 = CRITICAL_PATH_SCORE_CAP + 1000.0;
pub const QOS_IFD: f64 = CRITICAL_PATH_SCORE_CAP + 1000.0;

pub const REFERENCE_CORES: u32 = 16;
pub const REFERENCE_CORE_SCORE: f64 = 4000.0;
pub const RAM_UPPER_Z: f64 = 1.28;
pub const MAX_EXCLUDED_PEAK_RAM_MB: u64 = 1;
pub const OWN_SAMPLE_PRIOR_WEIGHT: f64 = 0.1;
pub const MIN_INPUT_OVERLAP: f64 = 0.3;
pub const OWN_SAMPLE_WINDOW: usize = 20;
pub const OWN_SAMPLE_DECAY_DAYS: f64 = 14.0;
pub const OWN_SAMPLE_CLIP_LOG_DISTANCE: f64 = 0.7;
pub const FEW_SAMPLES_SPREAD: f64 = 0.3;
pub const OWN_SAMPLES_FOR_MEASURED_SPREAD: f64 = 3.0;
pub const MIN_SPREAD: f64 = 0.05;
pub const BIG_BUILD_CORE_EXPONENT: f64 = 0.5;
pub const CORE_EFFECT_RAM_RANGE_MB: (f64, f64) = (500.0, 4_000.0);
pub const LONG_BUILD_CORE_EXPONENT: f64 = -0.35;
pub const CORE_EFFECT_GROWTH_BUILD_TIME_RANGE_MS: (f64, f64) = (5_000.0, 120_000.0);
pub const RIDGE_PENALTY: f64 = 1.0;
pub const OUTPUT_COUNT_BUCKETS: u32 = 3;
pub const RAM_FLOOR_MARGIN: f64 = 1.1;
