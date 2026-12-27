/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use gradient_entity::ids::EvaluationId;
use gradient_fixtures::shape::{Shape, shape};
use gradient_pool::score::{BuildEstimate, InstanceContext};
use gradient_wire::types::JobKind;
use sea_orm::ConnectionTrait;

use super::{
    A, A_OUT, B, B_OUT, C, C_OUT, CaseShapes, D, D_OUT, N, N_OUT, P, P_OUT, SchedulerCase, X,
    X_OUT, w_all,
};

const W1: &str = "w1";
const MB: u64 = 1_000_000;

fn four_builds() -> Shape {
    shape()
        .one(EvaluationId::now_v7(), A, A_OUT)
        .startable(B, B_OUT)
        .startable(C, C_OUT)
        .startable(X, X_OUT)
}

fn storage_of_one_mb_per_sec() -> InstanceContext {
    InstanceContext {
        concurrent_upload_window_secs: 120,
        compression_ratio: Some(1.0),
        storage_upload_rate_mbps: Some(8.0),
        storage_download_rate_mbps: Some(8.0),
        ..Default::default()
    }
}

async fn start(seed: Shape, instance: InstanceContext) -> SchedulerCase {
    let case = SchedulerCase::start(seed).await;
    let instance = Arc::new(instance);
    case.scheduler.scoring.instance.store(Arc::clone(&instance));
    case.scheduler
        .cast(crate::actor::SchedulerMsg::UpdateInstanceContext(instance))
        .await
        .expect("the instance context reaches the scheduler");
    case.connect(W1, w_all().slots(4)).await;
    case
}

async fn admit_with_outputs(case: &SchedulerCase, outputs: &[(&str, u64)]) {
    case.admit_startable_moves().await;
    let mut estimates = Vec::new();
    for (path, output_nar_bytes) in outputs {
        let key = case.key(path).await;
        estimates.push((
            key,
            BuildEstimate {
                output_nar_bytes: Some(*output_nar_bytes),
                output_nar_bytes_known: true,
                ..BuildEstimate::default()
            },
        ));
    }
    case.scheduler
        .cast(crate::actor::SchedulerMsg::LearnEstimates { estimates })
        .await
        .expect("the estimates reach the scheduler");
}

async fn count_started_builds(case: &SchedulerCase) -> usize {
    let mut started = 0;
    while case.request_job(W1, JobKind::Build).await.is_some() {
        started += 1;
    }
    started
}

#[tokio::test]
async fn large_outputs_start_together_although_their_uploads_are_due_at_once() {
    let case = start(four_builds(), storage_of_one_mb_per_sec()).await;
    admit_with_outputs(
        &case,
        &[(A, 500 * MB), (B, 500 * MB), (C, 500 * MB), (X, 500 * MB)],
    )
    .await;

    assert_eq!(count_started_builds(&case).await, 4);

    case.finish().await;
}

#[tokio::test]
async fn large_downloads_start_together() {
    let seed = shape()
        .one(EvaluationId::now_v7(), A, A_OUT)
        .startable(B, B_OUT)
        .startable(C, C_OUT)
        .add_missing_cached_build_input(A, D, D_OUT)
        .add_missing_cached_build_input(B, N, N_OUT)
        .add_missing_cached_build_input(C, P, P_OUT);
    let case = start(seed, storage_of_one_mb_per_sec()).await;
    case.db
        .connection()
        .execute_unprepared(
            "UPDATE cached_path SET nar_size = 50000000; UPDATE derivation_output SET nar_size = 50000000 WHERE nar_size IS NOT NULL",
        )
        .await
        .expect("the inputs grow to 50 MB");
    admit_with_outputs(&case, &[(A, 100), (B, 100), (C, 100)]).await;

    assert_eq!(count_started_builds(&case).await, 3);

    case.finish().await;
}
