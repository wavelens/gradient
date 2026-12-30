/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;

use gradient_db::error::is_foreign_key_violation;
use gradient_db::evaluations::sbom::start_sbom_evaluation;
use gradient_db::maintenance::gc::scan_deletable_path_hashes;
use gradient_entity::evaluation::{self, EvaluationStatus};
use gradient_entity::ids::{EvaluationId, ProductId, ProductReleaseId, TaskId};
use gradient_entity::{product, product_release};
use gradient_fixtures::shape::{Shape, shape};
use sea_orm::{
    ActiveModelTrait, DatabaseTransaction, DbErr, EntityTrait, IntoActiveModel, QuerySelect,
    TransactionTrait,
};
use uuid::Uuid;

use super::two_writers::{pause_before_commit, until_paused, until_sessions_wait_on_lock};
use super::{A, B, B_OUT, Case, SOURCE, chain_done};
use crate::messages::GcRequest;

const FLAKE_SOURCE: &str = "b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5";
const LINKED_FOLDER: &str = "b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6";
const LINKED_CRATE: &str = "b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7";

fn finished(id: EvaluationId) -> Shape {
    shape()
        .evaluation(id)
        .evaluation_status(EvaluationStatus::Completed)
}

async fn insert_product_release_on_tx(
    tx: &DatabaseTransaction,
    task: Option<TaskId>,
    evaluation: EvaluationId,
    sbom_evaluation: Option<EvaluationId>,
) -> Result<(), DbErr> {
    let product = product::Model {
        id: ProductId::now_v7(),
        task: task.expect("the evaluation belongs to a task"),
        name: "gateway".into(),
        ..Default::default()
    }
    .into_active_model()
    .insert(tx)
    .await?;
    product_release::Model {
        id: ProductReleaseId::now_v7(),
        product: product.id,
        version: Some("1.0".into()),
        evaluation: Some(evaluation),
        sbom_evaluation,
        serial: Uuid::now_v7(),
        created_at: gradient_types::now(),
        ..Default::default()
    }
    .into_active_model()
    .insert(tx)
    .await
    .map(|_| ())
}

async fn listed_by_the_scan(case: &Case) -> BTreeSet<String> {
    scan_deletable_path_hashes(
        &case.ctx.worker_db,
        gradient_types::now(),
        gradient_types::now(),
    )
    .await
    .expect("the scan runs")
    .into_iter()
    .collect()
}

#[tokio::test]
async fn an_evaluation_with_a_release_is_never_collected_and_its_nars_stay() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain_done(e1)).await;
    let release = case.db.insert_release_for_evaluation(e1, Some("1.0")).await;

    let report = case.collect_evaluations(&[e1]).await;

    assert_eq!(report.deleted_evaluations, vec![]);
    let candidates = case.ids(&[A, B]).await.into_iter().collect();
    let report = case.gc(GcRequest::Derivations { candidates }).await;
    assert_eq!(report.deleted_derivations, vec![]);
    case.gc_paths([B_OUT.to_owned()]).await;
    assert!(case.find_cached_path(B_OUT).await.is_some());
    assert!(!listed_by_the_scan(&case).await.contains(B_OUT));

    case.db
        .execute(&format!(
            "DELETE FROM product_release WHERE id = '{release}'"
        ))
        .await;
    let report = case.collect_evaluations(&[e1]).await;
    assert_eq!(report.deleted_evaluations, vec![e1]);
    case.finish().await;
}

#[tokio::test]
async fn a_release_created_between_choosing_and_deleting_wins() {
    let (released, unused) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        finished(released)
            .evaluation(unused)
            .same_task_as(released)
            .evaluation_status(EvaluationStatus::Completed),
    )
    .await;
    let connection = case.db.connection();
    let sbom = start_sbom_evaluation(&connection, released, &[])
        .await
        .expect("the sbom evaluation starts");
    case.set_evaluation_status(sbom, EvaluationStatus::Completed)
        .await;
    let chosen = vec![released, sbom, unused];
    let release = case
        .db
        .insert_release_for_evaluation(released, Some("1.0"))
        .await;
    case.db
        .execute(&format!(
            "UPDATE product_release SET sbom_evaluation = '{sbom}' WHERE id = '{release}'"
        ))
        .await;

    let report = case.gc(GcRequest::Evaluations { ids: chosen }).await;

    assert_eq!(report.deleted_evaluations, vec![unused]);
    case.evaluation(released).await;
    case.evaluation(sbom).await;
    case.finish().await;
}

#[tokio::test]
async fn with_two_connections_the_release_that_came_first_keeps_its_evaluation() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(finished(e1)).await;
    let task = case.evaluation(e1).await.task;
    let tx = case.db.connection().begin().await.expect("a transaction");
    insert_product_release_on_tx(&tx, task, e1, None)
        .await
        .expect("the release is inserted");

    let (report, ()) = tokio::join!(case.gc(GcRequest::Evaluations { ids: vec![e1] }), async {
        assert_eq!(until_sessions_wait_on_lock(&case, 1).await, 1);
        tx.commit().await.expect("the release commits");
    });

    assert_eq!(report.deleted_evaluations, vec![]);
    let releases = case.db.rows::<product_release::Entity>().await;
    assert_eq!(
        releases.iter().map(|r| r.evaluation).collect::<Vec<_>>(),
        [Some(e1)]
    );
    case.finish().await;
}

#[tokio::test]
async fn with_two_connections_the_delete_that_came_first_refuses_the_release() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(finished(e1)).await;
    let task = case.evaluation(e1).await.task;
    let release_gc = pause_before_commit("gc");

    let (report, (inserted, started)) =
        tokio::join!(case.gc(GcRequest::Evaluations { ids: vec![e1] }), async {
            until_paused().await;
            let connection = case.db.connection();
            let tx = connection.begin().await.expect("a transaction");
            tokio::join!(
                async {
                    let inserted = insert_product_release_on_tx(&tx, task, e1, None).await;
                    tx.rollback().await.expect("the transaction ends");
                    inserted
                },
                async {
                    let started = start_sbom_evaluation(&connection, e1, &[]);
                    let (started, ()) = tokio::join!(started, async {
                        assert_eq!(until_sessions_wait_on_lock(&case, 2).await, 2);
                        release_gc.notify_one();
                    });
                    started
                }
            )
        });

    assert_eq!(report.deleted_evaluations, vec![e1]);
    let error = inserted.expect_err("the evaluation is gone");
    assert!(is_foreign_key_violation(&error), "{error}");
    assert!(
        matches!(started, Err(DbErr::RecordNotFound(_))),
        "{started:?}"
    );
    assert!(case.db.rows::<product_release::Entity>().await.is_empty());
    case.finish().await;
}

#[tokio::test]
async fn an_sbom_evaluation_that_the_cleanup_deletes_is_not_reused() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(finished(e1)).await;
    let connection = case.db.connection();
    let deleted = start_sbom_evaluation(&connection, e1, &[])
        .await
        .expect("the sbom evaluation starts");
    case.set_evaluation_status(deleted, EvaluationStatus::Completed)
        .await;
    let release_gc = pause_before_commit("gc");

    let (report, started) = tokio::join!(
        case.gc(GcRequest::Evaluations { ids: vec![deleted] }),
        async {
            until_paused().await;
            let started = start_sbom_evaluation(&connection, e1, &[]);
            let (started, ()) = tokio::join!(started, async {
                assert_eq!(until_sessions_wait_on_lock(&case, 1).await, 1);
                release_gc.notify_one();
            });
            started
        }
    );

    assert_eq!(report.deleted_evaluations, vec![deleted]);
    let started = started.expect("a new sbom evaluation starts");
    assert_ne!(started, deleted);
    case.evaluation(started).await;
    case.finish().await;
}

#[tokio::test]
async fn cleaning_up_waits_for_a_release_that_reuses_the_sbom_evaluation_without_a_deadlock() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(finished(e1)).await;
    let task = case.evaluation(e1).await.task;
    let connection = case.db.connection();
    let sbom = start_sbom_evaluation(&connection, e1, &[])
        .await
        .expect("the sbom evaluation starts");
    case.set_evaluation_status(sbom, EvaluationStatus::Completed)
        .await;
    let tx = connection.begin().await.expect("a transaction");
    evaluation::Entity::find_by_id(e1)
        .lock_exclusive()
        .one(&tx)
        .await
        .expect("the source evaluation is locked");

    let (report, released) = tokio::join!(
        case.gc(GcRequest::Evaluations {
            ids: vec![sbom, e1]
        }),
        async {
            assert_eq!(until_sessions_wait_on_lock(&case, 1).await, 1);
            insert_product_release_on_tx(&tx, task, e1, Some(sbom)).await?;
            tx.commit().await
        }
    );

    released.expect("the release is written without a deadlock");
    assert_eq!(report.deleted_evaluations, vec![]);
    case.finish().await;
}

#[tokio::test]
async fn the_flake_source_and_read_paths_of_a_release_stay_after_the_time_limit() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        chain_done(e1)
            .evaluation_option(|e| {
                e.flake_source = Some(format!("/nix/store/{FLAKE_SOURCE}-source"));
            })
            .cached_path(FLAKE_SOURCE, "source")
            .cached_path(SOURCE, "gateway-src"),
    )
    .await;
    case.db
        .execute(&format!(
            "INSERT INTO derivation_read_state (project, derivation, readable) \
             SELECT '{project}', id, true FROM derivation; \
             INSERT INTO package_read_paths (project, derivation, hash, package, role) \
             SELECT '{project}', id, '{SOURCE}', 'gateway-src', 3 FROM derivation \
             WHERE id = '{b}'",
            project = case.db.project_of(e1).await,
            b = case.derivation(B).await.id,
        ))
        .await;
    let kept_paths = BTreeSet::from([FLAKE_SOURCE.to_owned(), SOURCE.to_owned()]);
    assert!(kept_paths.is_subset(&listed_by_the_scan(&case).await));
    let release = case.db.insert_release_for_evaluation(e1, Some("1.0")).await;

    let listed = listed_by_the_scan(&case).await;
    case.gc_paths(kept_paths.clone()).await;

    assert!(listed.is_disjoint(&kept_paths), "{listed:?}");
    for hash in &kept_paths {
        assert!(case.find_cached_path(hash).await.is_some(), "{hash}");
    }

    case.db
        .execute(&format!(
            "DELETE FROM product_release WHERE id = '{release}'"
        ))
        .await;
    case.gc_paths(kept_paths.clone()).await;
    for hash in &kept_paths {
        assert!(case.find_cached_path(hash).await.is_none(), "{hash}");
    }
    case.finish().await;
}

#[tokio::test]
async fn symlink_targets_in_the_sources_of_a_release_stay_after_the_time_limit() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        chain_done(e1)
            .cached_path(SOURCE, "vendored-crates")
            .cached_path(LINKED_FOLDER, "crates-from-git")
            .cached_path(LINKED_CRATE, "crate-serde-1.0.0"),
    )
    .await;
    case.db
        .execute(&format!(
            "INSERT INTO derivation_read_state (project, derivation, readable) \
             SELECT '{project}', id, true FROM derivation; \
             INSERT INTO package_read_paths (project, derivation, hash, package, role) \
             VALUES ('{project}', '{b}', '{SOURCE}', 'vendored-crates', 3); \
             INSERT INTO sbom_symlink_target_paths (cached_path, hash) \
             SELECT folder.id, target.hash FROM (VALUES \
               ('{SOURCE}', '{SOURCE}'), ('{SOURCE}', '{LINKED_FOLDER}'), \
               ('{LINKED_FOLDER}', '{LINKED_CRATE}')) AS target(folder, hash) \
             JOIN cached_path folder ON folder.hash = target.folder",
            project = case.db.project_of(e1).await,
            b = case.derivation(B).await.id,
        ))
        .await;
    let sources = BTreeSet::from([SOURCE, LINKED_FOLDER, LINKED_CRATE].map(str::to_owned));
    assert!(sources.is_subset(&listed_by_the_scan(&case).await));
    let release = case.db.insert_release_for_evaluation(e1, Some("1.0")).await;

    let listed = listed_by_the_scan(&case).await;
    case.gc_paths(sources.clone()).await;

    assert!(listed.is_disjoint(&sources), "{listed:?}");
    for hash in &sources {
        assert!(case.find_cached_path(hash).await.is_some(), "{hash}");
    }

    case.db
        .execute(&format!(
            "DELETE FROM product_release WHERE id = '{release}'"
        ))
        .await;
    case.gc_paths(sources.clone()).await;
    for hash in &sources {
        assert!(case.find_cached_path(hash).await.is_none(), "{hash}");
    }
    case.finish().await;
}
