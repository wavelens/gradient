/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::ids::EvaluationId;
use gradient_fixtures::shape::shape;
use gradient_wire::types::JobKind;

use super::{A, A_OUT, CaseShapes, D, D_OUT, SchedulerCase, w_build};

struct EarlierBuildMeasurements {
    builds_on_two_cores: usize,
    peak_ram_mb: i64,
    cpu_time_ms: i64,
    inputs_mb: i64,
    other_builds: i32,
    peak_ram_mb_on_eight_cores: Vec<i64>,
}

impl Default for EarlierBuildMeasurements {
    fn default() -> Self {
        Self {
            builds_on_two_cores: 1,
            peak_ram_mb: 100,
            cpu_time_ms: 124_000,
            inputs_mb: 0,
            other_builds: 0,
            peak_ram_mb_on_eight_cores: Vec::new(),
        }
    }
}

async fn seed_build_history_and_queue(earlier: EarlierBuildMeasurements) -> &'static str {
    seed_build_history_and_queue_with_cores(earlier).await.0
}

async fn seed_build_history_and_queue_with_cores(
    earlier: EarlierBuildMeasurements,
) -> (&'static str, Option<u32>) {
    let mut seed = shape()
        .one(EvaluationId::now_v7(), A, A_OUT)
        .pname("compiler")
        .add_missing_cached_build_input(A, D, D_OUT)
        .derivation(D)
        .pname("stdenv")
        .worker_registration("2-cores-12-gib")
        .worker_registration("8-cores-3-gib");
    for _ in 0..earlier.builds_on_two_cores {
        seed = seed.derivation_metric_reported_by_worker("2-cores-12-gib", |m| {
            m.pname = Some("compiler".into());
            m.input_pnames = Some(vec!["stdenv".into()]);
            m.output_count = 1;
            m.build_cores = Some(2);
            m.concurrent_builds = Some(earlier.other_builds);
            m.cpu_core_score = Some(4_000);
            m.build_time_ms = Some(62_000);
            m.cpu_time_ms = Some(earlier.cpu_time_ms);
            m.peak_ram_mb = Some(earlier.peak_ram_mb);
            m.created_at = gradient_types::now();
        });
    }
    for peak_ram_mb in earlier.peak_ram_mb_on_eight_cores {
        seed = seed.derivation_metric_reported_by_worker("8-cores-3-gib", |m| {
            m.pname = Some("compiler".into());
            m.input_pnames = Some(vec!["stdenv".into()]);
            m.output_count = 1;
            m.build_cores = Some(8);
            m.concurrent_builds = Some(0);
            m.cpu_core_score = Some(4_000);
            m.build_time_ms = Some(earlier.cpu_time_ms / 8);
            m.cpu_time_ms = Some(earlier.cpu_time_ms);
            m.peak_ram_mb = Some(peak_ram_mb);
            m.created_at = gradient_types::now();
        });
    }
    let case = SchedulerCase::start(seed).await;
    let bytes = earlier.inputs_mb * 1_000_000;
    case.db
        .execute(&format!(
            "UPDATE cached_path SET nar_size = {bytes}, file_size = {bytes}"
        ))
        .await;
    let builders = [
        ("2-cores-12-gib", 2, 11_960, &[D_OUT][..]),
        ("2-cores-3-gib", 2, 2_960, &[][..]),
        ("8-cores-3-gib", 8, 2_960, &[][..]),
    ];
    for (worker, cores, ram_mb, inputs) in builders {
        case.connect(worker, w_build().cpus(cores).ram_total_mb(ram_mb).slots(1))
            .await;
        case.install_worker_local_store_bloom_filter(worker, inputs)
            .await;
    }
    case.refit_build_history().await;
    for (worker, ..) in builders {
        case.job_limit(worker, JobKind::Build, 1).await;
    }
    case.build_timer_pass(true).await;
    case.admit_startable_moves().await;

    let mut chosen = Vec::new();
    for (worker, ..) in builders {
        for taken in case.claim_waiting_assignments(worker).await {
            let build = taken.job.build_spec();
            chosen.push((worker, build.and_then(|build| build.build_cores)));
        }
    }
    case.finish().await;

    assert_eq!(chosen.len(), 1, "{chosen:?}");
    chosen[0]
}

#[tokio::test]
async fn a_new_version_of_a_build_that_kept_all_cores_busy_goes_to_the_builder_with_more_cores() {
    let builder = seed_build_history_and_queue(EarlierBuildMeasurements {
        inputs_mb: 2_500,
        ..Default::default()
    })
    .await;

    assert_eq!(builder, "8-cores-3-gib");
}

#[tokio::test]
async fn a_new_version_of_a_build_that_used_one_core_stays_on_the_builder_with_its_inputs() {
    let builder = seed_build_history_and_queue(EarlierBuildMeasurements {
        cpu_time_ms: 62_000,
        inputs_mb: 500,
        ..Default::default()
    })
    .await;

    assert_eq!(builder, "2-cores-12-gib");
}

#[tokio::test]
async fn a_new_version_of_a_build_that_got_one_core_beside_others_goes_to_the_builder_with_more_cores()
 {
    let builder = seed_build_history_and_queue(EarlierBuildMeasurements {
        cpu_time_ms: 62_000,
        inputs_mb: 500,
        other_builds: 1,
        ..Default::default()
    })
    .await;

    assert_eq!(builder, "8-cores-3-gib");
}

#[tokio::test]
async fn a_new_version_that_needs_more_ram_than_the_builder_with_more_cores_never_goes_there() {
    let builder = seed_build_history_and_queue(EarlierBuildMeasurements {
        peak_ram_mb: 5_000,
        ..Default::default()
    })
    .await;

    assert_eq!(builder, "2-cores-12-gib");
}

#[tokio::test]
async fn version_above_worker_ram_is_built_with_fewer_cores() {
    for builds_on_two_cores in [1, 3, 10] {
        let builder = seed_build_history_and_queue_with_cores(EarlierBuildMeasurements {
            builds_on_two_cores,
            peak_ram_mb: 1_500,
            ..Default::default()
        })
        .await;

        assert_eq!(
            builder,
            ("8-cores-3-gib", Some(6)),
            "{builds_on_two_cores} builds"
        );
    }
}

#[tokio::test]
async fn a_new_version_close_to_the_ram_of_the_builder_with_more_cores_goes_there_after_three_builds()
 {
    for (builds_on_eight_cores, expected) in [(1, "2-cores-12-gib"), (3, "8-cores-3-gib")] {
        let builder = seed_build_history_and_queue(EarlierBuildMeasurements {
            builds_on_two_cores: 3,
            peak_ram_mb: 2_100,
            peak_ram_mb_on_eight_cores: vec![2_100; builds_on_eight_cores],
            ..Default::default()
        })
        .await;

        assert_eq!(builder, expected, "{builds_on_eight_cores} builds");
    }
}

#[tokio::test]
async fn a_new_version_whose_ram_fitted_the_builder_with_more_cores_before_goes_there() {
    let builder = seed_build_history_and_queue(EarlierBuildMeasurements {
        peak_ram_mb: 1_500,
        peak_ram_mb_on_eight_cores: vec![1_500],
        ..Default::default()
    })
    .await;

    assert_eq!(builder, "8-cores-3-gib");
}

#[tokio::test]
async fn new_version_with_more_ram_built_on_fewer_cores() {
    let builder = seed_build_history_and_queue_with_cores(EarlierBuildMeasurements {
        peak_ram_mb: 1_000,
        peak_ram_mb_on_eight_cores: vec![2_600],
        ..Default::default()
    })
    .await;

    assert_eq!(builder, ("8-cores-3-gib", Some(4)));
}

#[tokio::test]
async fn new_version_never_goes_to_more_cores_builder() {
    let builder = seed_build_history_and_queue(EarlierBuildMeasurements {
        builds_on_two_cores: 3,
        peak_ram_mb: 5_000,
        peak_ram_mb_on_eight_cores: vec![2_000],
        ..Default::default()
    })
    .await;

    assert_eq!(builder, "2-cores-12-gib");
}
