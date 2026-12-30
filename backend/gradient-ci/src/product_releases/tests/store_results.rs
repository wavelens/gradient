/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use gradient_db::evaluations::sbom::start_new_sbom_evaluation;
use gradient_entity::store_path::StoreHash;
use gradient_entity::{MappingContext, StorePathMapping};
use sea_orm::{ConnectionTrait, DatabaseTransaction};

use super::*;

struct PanickingMapping;

impl StorePathMapping for PanickingMapping {
    fn inbound(&self, _: MappingContext, _: StoreHash) -> StoreHash {
        panic!("a mapping that fails")
    }

    fn outbound(&self, _: MappingContext, _: StoreHash) -> StoreHash {
        panic!("a mapping that fails")
    }

    fn inbound_prefix(&self, _: MappingContext, _: &str) -> Option<String> {
        panic!("a mapping that fails")
    }

    fn resolve(
        &self,
        _: MappingContext,
    ) -> futures::future::BoxFuture<'_, Result<MappingContext, gradient_entity::MappingError>> {
        panic!("a mapping that fails")
    }
}

impl TestProductDatabase {
    async fn change_in_transaction(&self, sql: &str) -> DatabaseTransaction {
        let tx = self.db.connection().begin().await.expect("a transaction");
        tx.execute_unprepared(sql).await.expect("the change runs");
        tx
    }

    async fn store_while_open(&self, sbom: EvaluationId, other: DatabaseTransaction) {
        let commit = async {
            self.db.wait_for_row_lock_waiter().await;
            other.commit().await.expect("the change is stored");
        };
        let store = apply_sbom_evaluation(&self.ctx, sbom, DatabaseErrorAction::ReturnError);
        let (stored, ()) = tokio::join!(store, commit);
        stored.expect("no error");
    }
}

#[tokio::test]
async fn a_panic_during_the_merge_is_a_failure_that_a_newer_build_replaces() {
    let mut t = TestProductDatabase::new().await;
    let mapping = std::mem::replace(&mut t.ctx.db.store_path_mapping, Arc::new(PanickingMapping));
    let product = t.gateway().await;
    let numbered = t.evaluation(tag("refs/tags/v1", 1)).await;
    let broken = t.evaluation(main_commit(2)).await;
    for build in [&numbered, &broken] {
        t.test_finished_evaluation_updates_releases(build).await;
        t.read(build).await;
    }
    for version in [Some("1"), None] {
        let release = t.release(&product, version).await;
        assert_eq!(release.failure, Some(ReleaseReadFailure::ReadingError));
        let error = release.error.expect("a message");
        assert!(error.starts_with("An internal error"), "{error}");
    }
    let events = t.release_collection_finished_events_as_json().await;
    assert_eq!(events.len(), 1);
    assert!(events[0].to_string().contains("\"failed\":true"));

    t.ctx.db.store_path_mapping = mapping;
    let newer = t.evaluation(main_commit(3)).await;
    t.test_finished_evaluation_updates_releases(&newer).await;
    t.read(&newer).await;
    let next = t.release(&product, None).await;
    assert_eq!((next.evaluation, next.failure), (Some(newer.id), None));
    t.db.finish().await;
}

#[tokio::test]
async fn a_newer_build_replaces_a_build_whose_reading_is_over_without_a_result() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let stuck = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&stuck).await;
    t.end_sbom_evaluation(&stuck, EvaluationStatus::Completed)
        .await;

    let newer = t.evaluation(main_commit(2)).await;
    t.test_finished_evaluation_updates_releases(&newer).await;
    let next = t.release(&product, None).await;
    assert_eq!(next.next_release_build, Some(newer.id));
    t.db.finish().await;
}

#[tokio::test]
async fn a_result_for_packages_that_changed_meanwhile_is_not_stored() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(tag("refs/tags/v1", 1)).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let sbom = t
        .end_sbom_evaluation(&build, EvaluationStatus::Completed)
        .await;
    let sql = format!("UPDATE product_release SET packages = ARRAY['{CLI}']");
    let other = t.change_in_transaction(&sql).await;
    t.store_while_open(sbom, other).await;
    let release = t.release(&product, Some("1")).await;
    assert_eq!(release.packages, [CLI]);
    assert_eq!(release.open_question_keys, None);
    t.db.finish().await;
}

#[tokio::test]
async fn a_result_of_a_build_that_was_exchanged_meanwhile_is_not_stored() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(tag("refs/tags/v1", 1)).await;
    let other_build = t.evaluation(main_commit(2)).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let sbom = t
        .end_sbom_evaluation(&build, EvaluationStatus::Completed)
        .await;
    let sql = format!(
        "UPDATE product_release SET evaluation = '{}', sbom_evaluation = NULL",
        other_build.id
    );
    let other = t.change_in_transaction(&sql).await;
    t.store_while_open(sbom, other).await;
    let release = t.release(&product, Some("1")).await;
    assert_eq!(
        (release.evaluation, release.open_question_keys),
        (Some(other_build.id), None)
    );
    t.db.finish().await;
}

#[tokio::test]
async fn a_failed_second_reading_does_not_mark_a_newer_build_as_failed() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let shown = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&shown).await;
    t.read(&shown).await;
    let connection = t.db.connection();
    let entry_points = t.db.entry_point_ids_of(shown.id).await;
    start_new_sbom_evaluation(&connection, shown.id, &entry_points, None)
        .await
        .expect("the shown build is read again");
    let sbom = t
        .end_sbom_evaluation(&shown, EvaluationStatus::Failed)
        .await;
    let newer = t.evaluation(main_commit(2)).await;

    let sql = format!(
        "UPDATE product_release SET next_release_build = '{}'",
        newer.id
    );
    let other = t.change_in_transaction(&sql).await;
    t.store_while_open(sbom, other).await;
    let next = t.release(&product, None).await;
    assert_eq!(next.next_release_build, Some(newer.id));
    assert_eq!((next.failure, next.error), (None, None));
    t.db.finish().await;
}

#[tokio::test]
async fn a_result_that_a_newer_reading_replaced_meanwhile_is_not_stored() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let sbom = t
        .end_sbom_evaluation(&build, EvaluationStatus::Completed)
        .await;
    let entry_points = t.db.entry_point_ids_of(build.id).await;
    let other = t.db.connection().begin().await.expect("a transaction");
    let newer = start_new_sbom_evaluation(&other, build.id, &entry_points, None)
        .await
        .expect("the build is read again");
    assert_ne!(newer, sbom);
    t.store_while_open(sbom, other).await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (None, Some(build.id))
    );
    assert_eq!(next.open_question_keys, None);
    t.db.finish().await;
}

#[tokio::test]
async fn a_server_that_waits_for_the_product_does_not_start_an_older_build() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    t.evaluation(main_commit(1)).await;
    let sql = format!(
        "UPDATE product SET name = 'renamed' WHERE id = '{}'",
        product.id
    );
    let other = t.change_in_transaction(&sql).await;
    let products = [product.id];
    let start = start_next_release(&t.ctx, &products);
    let finish = async {
        t.db.wait_for_row_lock_waiter().await;
        let newer = t.evaluation(main_commit(2)).await;
        other.commit().await.expect("the other server is done");
        newer
    };
    let (started, newer) = tokio::join!(start, finish);
    started.expect("no error");
    assert_eq!(t.releases(&product).await, []);

    t.test_finished_evaluation_updates_releases(&newer).await;
    let next = t.release(&product, None).await;
    assert_eq!(next.next_release_build, Some(newer.id));
    t.db.finish().await;
}
