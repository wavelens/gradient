/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use gradient_pool::score::weights::{INITIAL_DOWNLOAD_TIMINGS, INITIAL_UPLOAD_TIMINGS};
use gradient_pool::score::{TransferTimings, WorkerTransferCosts};
use gradient_wire::types::JobPhase;
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};

use crate::instance::TRANSFER_COST_WINDOW_DAYS;

const RECENT_TRANSFER_COUNT: i64 = 200;
const SMALL_TRANSFER_MAX_BYTES: i64 = 1_000_000;
const PRIOR_SAMPLE_COUNT: f64 = 5.0;
const FULL_WEIGHT_TRANSFERS_PER_WORKER: f64 = 50.0;
const TIME_COMPARISON_SLACK_SECS: f64 = 0.05;
const MAX_IMPROVEMENT_STEPS: usize = 30;

gradient_db::sql! {
    LATEST_WEEKLY_TRANSFERS_PER_WORKER_KIND = r#"
        SELECT worker_id, phase, secs, paths, mb
        FROM (
          SELECT d.worker_id, p.phase,
                 (p.end_ms - p.start_ms)::float8 / 1000.0 AS secs,
                 CASE WHEN p.phase = $3 THEN 1.0 ELSE GREATEST(p.paths, 1) END::float8 AS paths,
                 p.bytes::float8 / 1000000.0 AS mb,
                 ROW_NUMBER() OVER (
                   PARTITION BY d.worker_id, p.phase, p.bytes < $5
                   ORDER BY p.created_at DESC
                 ) AS newest
          FROM dispatched_job_phase p
          JOIN dispatched_job d ON d.id = p.dispatched_job
          WHERE p.phase IN ($2, $3, $4) AND p.created_at >= $1 AND p.parent_seq IS NULL
            AND p.end_ms > p.start_ms AND p.bytes > 0
        ) transfer
        WHERE newest <= $6
    "#,
        params = [Now, Int(8), Int(11), Int(14), Int(1_000_000), Int(200)];
}

#[derive(Clone, Debug, FromQueryResult)]
struct TransferRecord {
    worker_id: String,
    phase: i16,
    secs: f64,
    paths: f64,
    mb: f64,
}

impl TransferRecord {
    fn secs_by_part(&self, [per_transfer, per_path, per_mb]: [f64; 3]) -> [f64; 3] {
        [per_transfer, self.paths * per_path, self.mb * per_mb]
    }

    fn log_error(&self, estimated: [f64; 3]) -> f64 {
        let estimated = estimated.iter().sum::<f64>() + TIME_COMPARISON_SLACK_SECS;
        (estimated / (self.secs + TIME_COMPARISON_SLACK_SECS)).ln()
    }
}

#[derive(Clone, Debug, Default)]
pub struct WorkerTransferTiming {
    pub download: WorkerTransferCosts,
    pub upload: WorkerTransferCosts,
    pub substitute: WorkerTransferCosts,
}

type WeightedTransfer<'a> = (&'a TransferRecord, f64);

fn error_cost(log_error: f64) -> f64 {
    let error = log_error.abs();
    if error > 1.0 {
        2.0 * error - 1.0
    } else {
        error * error
    }
}

fn timing_error_sum(
    transfers: &[WeightedTransfer<'_>],
    expected: [f64; 3],
    log_timings: [f64; 3],
) -> f64 {
    let timings = log_timings.map(f64::exp);
    let of_transfers: f64 = transfers
        .iter()
        .map(|(record, weight)| weight * error_cost(record.log_error(record.secs_by_part(timings))))
        .sum();
    let of_expected: f64 = (0..3)
        .map(|i| error_cost(log_timings[i] - expected[i]))
        .sum();
    of_transfers + PRIOR_SAMPLE_COUNT * of_expected
}

fn solve_linear_system(mut matrix: [[f64; 3]; 3], mut right: [f64; 3]) -> [f64; 3] {
    for column in 0..3 {
        let pivot = matrix[column];
        for row in column + 1..3 {
            let factor = matrix[row][column] / pivot[column];
            for (value, above) in matrix[row].iter_mut().zip(pivot) {
                *value -= factor * above;
            }
            right[row] -= factor * right[column];
        }
    }
    let mut solution = [0.0; 3];
    for row in (0..3).rev() {
        let known: f64 = (row + 1..3).map(|i| matrix[row][i] * solution[i]).sum();
        solution[row] = (right[row] - known) / matrix[row][row];
    }
    solution
}

fn best_matching_timings(
    transfers: &[WeightedTransfer<'_>],
    expected: TransferTimings,
) -> TransferTimings {
    let expected = [
        expected.secs_per_transfer,
        expected.secs_per_path,
        expected.secs_per_mb,
    ]
    .map(f64::ln);
    let mut best = expected;
    let mut error_sum = timing_error_sum(transfers, expected, best);
    let mut damping = 0.01;
    for _ in 0..MAX_IMPROVEMENT_STEPS {
        let timings = best.map(f64::exp);
        let distances: [f64; 3] = std::array::from_fn(|i| best[i] - expected[i]);
        let expected_weights = distances.map(|error| PRIOR_SAMPLE_COUNT / error.abs().max(1.0));
        let mut matrix = [[0.0; 3]; 3];
        let mut right: [f64; 3] = std::array::from_fn(|i| expected_weights[i] * distances[i]);
        for (record, weight) in transfers {
            let parts = record.secs_by_part(timings);
            let error = record.log_error(parts);
            let weight = weight / error.abs().max(1.0);
            let secs = parts.iter().sum::<f64>() + TIME_COMPARISON_SLACK_SECS;
            let shares = parts.map(|part| part / secs);
            for row in 0..3 {
                right[row] += weight * error * shares[row];
                for column in 0..3 {
                    matrix[row][column] += weight * shares[row] * shares[column];
                }
            }
        }
        for (i, row) in matrix.iter_mut().enumerate() {
            row[i] = (row[i] + expected_weights[i]) * (1.0 + damping);
        }
        let step = solve_linear_system(matrix, right);
        let next = std::array::from_fn(|i| best[i] - step[i]);
        let next_error_sum = timing_error_sum(transfers, expected, next);
        if next_error_sum < error_sum {
            let converged = error_sum - next_error_sum < 1e-6 * error_sum;
            (best, error_sum) = (next, next_error_sum);
            damping /= 3.0;
            if converged {
                break;
            }
        } else {
            damping *= 5.0;
        }
    }
    let [secs_per_transfer, secs_per_path, secs_per_mb] = best.map(f64::exp);
    TransferTimings {
        secs_per_transfer,
        secs_per_path,
        secs_per_mb,
    }
}

fn measure_worker_transfer_costs(
    records: &[TransferRecord],
    initial: TransferTimings,
) -> WorkerTransferCosts {
    let mut by_worker: HashMap<&str, Vec<WeightedTransfer<'_>>> = HashMap::new();
    for record in records {
        by_worker
            .entry(record.worker_id.as_str())
            .or_default()
            .push((record, 1.0));
    }
    if by_worker.is_empty() {
        return WorkerTransferCosts::default();
    }
    let of_all_workers: Vec<WeightedTransfer<'_>> = by_worker
        .values()
        .flat_map(|transfers| {
            let weight = (FULL_WEIGHT_TRANSFERS_PER_WORKER / transfers.len() as f64).min(1.0);
            transfers.iter().map(move |(record, _)| (*record, weight))
        })
        .collect();
    let combined = best_matching_timings(&of_all_workers, initial);
    WorkerTransferCosts {
        timings_by_worker: by_worker
            .into_iter()
            .map(|(worker, transfers)| {
                (
                    worker.to_owned(),
                    best_matching_timings(&transfers, combined),
                )
            })
            .collect(),
        combined_timings: Some(combined),
    }
}

pub async fn load_worker_costs(
    db: &impl ConnectionTrait,
    now: chrono::NaiveDateTime,
) -> Result<WorkerTransferTiming, DbErr> {
    let records =
        TransferRecord::find_by_statement(LATEST_WEEKLY_TRANSFERS_PER_WORKER_KIND.bind([
            (now - chrono::Duration::days(TRANSFER_COST_WINDOW_DAYS)).into(),
            JobPhase::Prefetch.as_i16().into(),
            JobPhase::Compress.as_i16().into(),
            JobPhase::SubstituteFetch.as_i16().into(),
            SMALL_TRANSFER_MAX_BYTES.into(),
            RECENT_TRANSFER_COUNT.into(),
        ]))
        .all(db)
        .await?;
    tokio::task::spawn_blocking(move || {
        let costs = |phase: JobPhase, initial: TransferTimings| {
            let of_phase: Vec<TransferRecord> = records
                .iter()
                .filter(|record| record.phase == phase.as_i16())
                .cloned()
                .collect();
            measure_worker_transfer_costs(&of_phase, initial)
        };
        WorkerTransferTiming {
            download: costs(JobPhase::Prefetch, INITIAL_DOWNLOAD_TIMINGS),
            upload: costs(JobPhase::Compress, INITIAL_UPLOAD_TIMINGS),
            substitute: costs(JobPhase::SubstituteFetch, INITIAL_DOWNLOAD_TIMINGS),
        }
    })
    .await
    .map_err(|error| {
        DbErr::Custom(format!(
            "calculation of the worker transfer timings failed: {error}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const INITIAL: TransferTimings = TransferTimings {
        secs_per_transfer: 0.1,
        secs_per_path: 0.05,
        secs_per_mb: 0.01,
    };
    const SIZES: [(f64, f64); 5] = [
        (1.0, 0.001),
        (30.0, 0.1),
        (1.0, 100.0),
        (400.0, 20.0),
        (20.0, 1_000.0),
    ];

    fn transfers(
        worker_id: &str,
        count_per_size: usize,
        sizes: &[(f64, f64)],
        real: TransferTimings,
    ) -> Vec<TransferRecord> {
        sizes
            .iter()
            .flat_map(|&(paths, mb)| {
                let record = TransferRecord {
                    worker_id: worker_id.into(),
                    phase: JobPhase::Prefetch.as_i16(),
                    secs: real.estimated_seconds(paths, mb),
                    paths,
                    mb,
                };
                vec![record; count_per_size]
            })
            .collect()
    }

    fn assert_estimates_match(measured: TransferTimings, real: TransferTimings) {
        for (paths, mb) in SIZES {
            let (estimated, secs) = (
                measured.estimated_seconds(paths, mb),
                real.estimated_seconds(paths, mb),
            );
            assert!(
                (estimated / secs).ln().abs() < 0.3,
                "{paths} paths with {mb} MB took {secs} s, estimated {estimated} s by {measured:?}"
            );
        }
    }

    #[test]
    fn each_worker_gets_the_timings_of_its_own_transfers() {
        let fast = TransferTimings {
            secs_per_transfer: 0.4,
            secs_per_path: 0.005,
            secs_per_mb: 0.002,
        };
        let slow = TransferTimings {
            secs_per_transfer: 2.0,
            secs_per_path: 0.5,
            secs_per_mb: 0.3,
        };
        let records = [
            transfers("fast", 40, &SIZES, fast),
            transfers("slow", 40, &SIZES, slow),
        ]
        .concat();

        let costs = measure_worker_transfer_costs(&records, INITIAL);

        assert_estimates_match(costs.timings_by_worker["fast"], fast);
        assert_estimates_match(costs.timings_by_worker["slow"], slow);
    }

    #[test]
    fn many_paths_downloaded_at_once_are_not_charged_like_single_paths() {
        let real = TransferTimings {
            secs_per_transfer: 0.2,
            secs_per_path: 0.0005,
            secs_per_mb: 0.015,
        };
        let records = transfers("a", 40, &SIZES, real);

        let costs = measure_worker_transfer_costs(&records, INITIAL);

        assert_estimates_match(costs.timings_by_worker["a"], real);
    }

    #[test]
    fn a_worker_with_one_transfer_stays_near_the_other_workers() {
        let hundred_times_slower = TransferTimings {
            secs_per_mb: 1.0,
            ..INITIAL
        };
        let records = [
            transfers("a", 40, &SIZES, INITIAL),
            transfers("b", 40, &SIZES, INITIAL),
            transfers("new", 1, &[(1.0, 100.0)], hundred_times_slower),
        ]
        .concat();

        let costs = measure_worker_transfer_costs(&records, INITIAL);

        let new = costs.timings_by_worker["new"];
        assert!((0.011..0.03).contains(&new.secs_per_mb), "{new:?}");
        assert_estimates_match(costs.combined_timings.unwrap(), INITIAL);
    }

    #[test]
    fn a_few_extreme_transfers_barely_change_the_timings() {
        let stalled = TransferTimings {
            secs_per_transfer: 3_600.0,
            ..INITIAL
        };
        let records = [
            transfers("a", 40, &SIZES, INITIAL),
            transfers("a", 1, &SIZES, stalled),
        ]
        .concat();

        let costs = measure_worker_transfer_costs(&records, INITIAL);

        assert_estimates_match(costs.timings_by_worker["a"], INITIAL);
    }

    #[test]
    fn without_transfers_there_are_no_costs() {
        assert_eq!(
            measure_worker_transfer_costs(&[], INITIAL),
            WorkerTransferCosts::default()
        );
    }
}
