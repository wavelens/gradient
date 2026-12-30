/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_api_types::{ReleasePatchRequest, ReleaseProduct};
use gradient_db::products::lock_products_for_update;
use gradient_fixtures::rows;
use sea_orm::QuerySelect;
use sea_orm::sea_query::{Expr, LockBehavior, LockType};

use super::release_commands::text;
use super::*;

impl TestProductDatabase {
    async fn run_while_a_result_is_stored<T>(
        &self,
        build: &MEvaluation,
        release: &MProductRelease,
        change: impl Future<Output = T>,
    ) -> T {
        let tx = self.db.connection().begin().await.expect("a transaction");
        EEvaluation::find_by_id(build.id)
            .lock(LockType::KeyShare)
            .one(&tx)
            .await
            .expect("the build is locked");
        let store = async {
            self.db.wait_for_row_lock_waiter().await;
            EProductRelease::find_by_id(release.id)
                .lock(LockType::NoKeyUpdate)
                .one(&tx)
                .await
                .expect("the release is locked");
            tx.commit().await.expect("the result is stored");
        };
        let (changed, ()) = tokio::join!(change, store);
        changed
    }
}

#[tokio::test]
async fn read_again_locks_all_builds_before_the_first_release() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let shown = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&shown).await;
    t.read(&shown).await;
    t.create(
        ReleaseProduct::Existing(product.id),
        "1",
        &shown,
        &[GATEWAY],
    )
    .await
    .expect("the release is created");
    let newer = t.evaluation(main_commit(2)).await;
    t.test_finished_evaluation_updates_releases(&newer).await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(shown.id), Some(newer.id))
    );

    let reread = t.reread(&product, None);
    t.run_while_a_result_is_stored(&newer, &next, reread)
        .await
        .expect("both builds are read again");
    t.db.finish().await;
}

#[tokio::test]
async fn a_moved_task_locks_all_builds_before_the_first_release() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let shown = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&shown).await;
    t.read(&shown).await;
    t.create(
        ReleaseProduct::Existing(product.id),
        "1",
        &shown,
        &[GATEWAY],
    )
    .await
    .expect("the release is created");
    let newer = t.evaluation(main_commit(2)).await;
    t.test_finished_evaluation_updates_releases(&newer).await;
    t.db.execute("UPDATE evaluation SET status = 5").await;
    let next = t.release(&product, None).await;
    assert_eq!(next.next_release_build, Some(newer.id));
    let other = rows::project_with_id(ProjectId::now_v7(), "other");
    let other = other
        .into_active_model()
        .insert(&t.db.connection())
        .await
        .expect("the project is inserted");

    let (task, user) = (t.task_row().await, t.user().await);
    let permissions = EditProductsPermissions {
        can_edit_products_in_source_project: true,
        can_edit_products_in_target_project: true,
    };
    let moved = async {
        let tx = t.db.connection().begin().await.expect("a transaction");
        let moved = move_with_sbom_answers_and_settings(&tx, task, other.id, user, permissions);
        let moved = moved.await?;
        tx.commit().await?;
        Ok::<_, MoveTaskError>(moved)
    };
    let moved = t
        .run_while_a_result_is_stored(&newer, &next, moved)
        .await
        .expect("the task is moved");
    assert_eq!(moved.task.project, other.id);
    t.db.finish().await;
}

#[tokio::test]
async fn a_new_version_and_other_packages_lock_the_build_before_the_release() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = FinishedEvaluation {
        built: &[GATEWAY, CLI],
        ..tag("refs/tags/v1", 1)
    };
    let build = t.evaluation(build).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let release = t.release(&product, Some("1")).await;

    let request = ReleasePatchRequest {
        version: Some("1.1".to_owned()),
        packages: Some(list(&[GATEWAY, CLI])),
        ..Default::default()
    };
    let changed = t
        .run_while_a_result_is_stored(&build, &release, t.edit(&release, request))
        .await
        .expect("the release is changed");
    assert_eq!(changed.version.as_deref(), Some("1.1"));
    assert_eq!(changed.packages, [GATEWAY, CLI]);
    t.db.finish().await;
}

#[tokio::test]
async fn a_tag_pushed_later_locks_its_build_before_the_release() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let on_main = t.evaluation(main_commit(1)).await;
    let existing = ReleaseProduct::Existing(product.id);
    t.create(existing, "2", &on_main, &[GATEWAY])
        .await
        .expect("the release is created");
    let release = t.release(&product, Some("2")).await;
    assert_eq!(release.git_tag_name, None);
    let tagged = t.evaluation(tag("refs/tags/v2", 1)).await;

    let moved = create_product_releases_on_tag_match(&t.ctx, &tagged, tagged.status);
    t.run_while_a_result_is_stored(&tagged, &release, moved)
        .await
        .expect("the release moves to the build of the tag");
    let release = t.release(&product, Some("2")).await;
    assert_eq!(release.git_tag_name.as_deref(), Some("v2"));
    assert_eq!(release.evaluation, Some(tagged.id));
    t.db.finish().await;
}

#[tokio::test]
async fn a_deleted_task_does_not_deadlock_with_a_new_release() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(main_commit(1)).await;
    let tx = t.db.connection().begin().await.expect("a transaction");
    ETask::find_by_id(t.task)
        .lock_exclusive()
        .one(&tx)
        .await
        .expect("the task is locked");
    let delete = async {
        t.db.wait_for_row_lock_waiter().await;
        EProduct::delete_by_id(product.id)
            .exec(&tx)
            .await
            .expect("the product is deleted");
        tx.commit().await.expect("the deletion is stored");
    };
    let create = t.create(
        ReleaseProduct::Existing(product.id),
        "1",
        &build,
        &[GATEWAY],
    );
    let (created, ()) = tokio::join!(create, delete);
    assert_eq!(text(created), "Product not found");
    t.db.finish().await;
}

#[tokio::test]
async fn a_tag_that_waits_for_a_move_locks_the_new_project_and_not_the_old_one() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let old = t.task_row().await.project;
    let new = rows::project_with_id(ProjectId::now_v7(), "other")
        .into_active_model()
        .insert(&t.db.connection())
        .await
        .expect("the project is inserted")
        .id;
    let moving = t.db.connection().begin().await.expect("a transaction");
    ETask::find_by_id(t.task)
        .lock_exclusive()
        .one(&moving)
        .await
        .expect("the task is locked");
    let finish_move = async {
        t.db.wait_for_row_lock_waiter().await;
        ETask::update_many()
            .col_expr(CTask::Project, Expr::value(new))
            .filter(CTask::Id.eq(t.task))
            .exec(&moving)
            .await
            .expect("the task has the new project");
        moving.commit().await.expect("the move is stored");
    };

    let tag = t.db.connection().begin().await.expect("a transaction");
    let locked = lock_products_for_update(&tag, CProduct::Id.eq(product.id));
    let (locked, ()) = tokio::join!(locked, finish_move);
    let locked = locked.expect("the products are locked");
    assert_eq!(
        locked.iter().map(|p| p.id).collect::<Vec<_>>(),
        [product.id]
    );

    let connection = t.db.connection();
    let can_delete = |project: ProjectId| {
        EProject::find_by_id(project)
            .lock_with_behavior(LockType::Update, LockBehavior::Nowait)
            .one(&connection)
    };
    can_delete(old)
        .await
        .expect("the old project has no lock left");
    can_delete(new)
        .await
        .expect_err("the new project is locked before the task");
    tag.commit().await.expect("the locks end");
    can_delete(new).await.expect("the new project is free");
    t.db.finish().await;
}
