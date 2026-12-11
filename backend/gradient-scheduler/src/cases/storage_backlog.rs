/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use gradient_entity::ids::{DispatchedJobId, EvaluationId};
use gradient_fixtures::shape::{Shape, shape};
use gradient_pool::score::{BuildEstimate, InstanceContext, StorageTransferCost};
use gradient_wire::types::{BuildStage, JobKind};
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
    let one_mb_per_sec = StorageTransferCost {
        shared_storage_mbps: Some(8.0),
        ..Default::default()
    };
    InstanceContext {
        storage_backlog_limit_secs: 120,
        compression_ratio: Some(1.0),
        upload_cost: one_mb_per_sec,
        download_cost: one_mb_per_sec,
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

async fn admit_with_outputs(case: &SchedulerCase, outputs: &[(&str, u64)]) -> Vec<String> {
    case.admit_startable_moves().await;
    let mut keys = Vec::new();
    let mut estimates = Vec::new();
    for (path, output_nar_bytes) in outputs {
        let key = case.key(path).await;
        estimates.push((
            key.clone(),
            BuildEstimate {
                output_nar_bytes: Some(*output_nar_bytes),
                output_nar_bytes_known: true,
                ..BuildEstimate::default()
            },
        ));
        keys.push(key);
    }
    case.scheduler
        .cast(crate::actor::SchedulerMsg::LearnEstimates { estimates })
        .await
        .expect("the estimates reach the scheduler");
    keys
}

async fn take_all(case: &SchedulerCase) -> BTreeMap<String, DispatchedJobId> {
    let mut taken = BTreeMap::new();
    while let Some(assignment) = case.request_job(W1, JobKind::Build).await {
        taken.insert(assignment.job_id().to_owned(), assignment.assignment_id());
    }
    taken
}

async fn woken(case: &SchedulerCase) -> BTreeSet<String> {
    case.job_limit(W1, JobKind::Build, 4)
        .await
        .iter()
        .map(|assignment| assignment.job_id().to_owned())
        .collect()
}

#[tokio::test]
async fn large_outputs_start_only_as_many_as_fit_into_the_storage_window() {
    let case = start(four_builds(), storage_of_one_mb_per_sec()).await;
    let keys = admit_with_outputs(
        &case,
        &[(A, 50 * MB), (B, 50 * MB), (C, 50 * MB), (X, 50 * MB)],
    )
    .await;

    let first = take_all(&case).await;
    assert_eq!(
        first.len(),
        2,
        "50 s of upload each fit twice into 120 s: {first:?}"
    );
    case.check("two started").await;

    let (done, assignment) = first.first_key_value().expect("a started build");
    case.enter_stage(W1, done, BuildStage::Upload).await;
    case.complete(W1, done, *assignment, Vec::new(), 0).await;
    let next = woken(&case).await;
    assert_eq!(
        next.len(),
        1,
        "a finished upload frees room for one: {next:?}"
    );
    assert!(next.iter().all(|key| !first.contains_key(key)));
    assert!(keys.iter().any(|key| next.contains(key)));

    case.finish().await;
}

#[tokio::test]
async fn a_build_leaving_its_download_wakes_a_held_build() {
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

    let first = take_all(&case).await;
    assert_eq!(
        first.len(),
        2,
        "50 s of download each fit twice into 120 s: {first:?}"
    );

    let downloaded = first.keys().next().expect("a started build");
    case.enter_stage(W1, downloaded, BuildStage::Prefetch).await;
    case.enter_stage(W1, downloaded, BuildStage::Build).await;
    let next = woken(&case).await;
    assert_eq!(next.len(), 1, "the finished download frees room: {next:?}");
    assert!(next.iter().all(|key| !first.contains_key(key)));

    case.finish().await;
}

#[tokio::test]
async fn without_a_learned_storage_rate_every_build_starts() {
    let unlearned = InstanceContext {
        storage_backlog_limit_secs: 120,
        ..Default::default()
    };
    let case = start(four_builds(), unlearned).await;
    admit_with_outputs(
        &case,
        &[(A, 500 * MB), (B, 500 * MB), (C, 500 * MB), (X, 500 * MB)],
    )
    .await;

    assert_eq!(take_all(&case).await.len(), 4);

    case.finish().await;
}

#[tokio::test]
async fn builds_with_small_transfers_start_while_large_ones_are_held() {
    let case = start(four_builds(), storage_of_one_mb_per_sec()).await;
    let keys = admit_with_outputs(&case, &[(A, 100 * MB), (B, 100 * MB), (C, 100), (X, 100)]).await;

    let taken = take_all(&case).await;
    assert!(
        keys[2..].iter().all(|key| taken.contains_key(key)),
        "small builds start: {taken:?}"
    );
    assert_eq!(taken.len(), 3, "one large build waits: {taken:?}");

    case.finish().await;
}

#[tokio::test]
async fn one_build_starts_when_every_pending_build_is_large_and_nothing_runs() {
    let case = start(four_builds(), storage_of_one_mb_per_sec()).await;
    admit_with_outputs(
        &case,
        &[(A, 500 * MB), (B, 500 * MB), (C, 500 * MB), (X, 500 * MB)],
    )
    .await;

    assert_eq!(take_all(&case).await.len(), 1);

    case.finish().await;
}
