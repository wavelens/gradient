/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;

use gradient_db::evaluations::sbom::start_sbom_evaluation;
use gradient_db::maintenance::gc::{
    evaluation_gc_plan, finished_evaluations_of_task_created_before,
    tasks_with_evaluations_to_delete,
};
use gradient_db::products::{
    DeleteRefusal, ProductOwner, delete_task_or_project_with_published_sboms,
};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::package_field_override::{self, PackageField};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_fixtures::shape::shape;
use gradient_types::*;
use sea_orm::sea_query::LockType;
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, QuerySelect, TransactionTrait};
use uuid::Uuid;

async fn delete_in_transaction(
    db: &TestDatabase,
    owner: ProductOwner,
    confirmed_count: u64,
) -> Result<(), DeleteRefusal> {
    let tx = db.connection().begin().await.expect("a transaction");
    let deleted = delete_task_or_project_with_published_sboms(&tx, owner, confirmed_count)
        .await
        .expect("the queries run");
    tx.commit().await.expect("the transaction is committed");
    deleted.map(drop)
}

struct ThreeBuilds {
    db: TestDatabase,
    task: TaskId,
    oldest: EvaluationId,
    middle: EvaluationId,
    newest: EvaluationId,
}

async fn three_builds() -> ThreeBuilds {
    let [oldest, middle, newest] = std::array::from_fn(|_| EvaluationId::now_v7());
    let db = shape()
        .evaluation(oldest)
        .evaluation_status(EvaluationStatus::Completed)
        .evaluation(middle)
        .same_task_as(oldest)
        .evaluation_status(EvaluationStatus::Completed)
        .evaluation_option(|e| e.created_at += chrono::TimeDelta::hours(1))
        .evaluation(newest)
        .same_task_as(oldest)
        .evaluation_status(EvaluationStatus::Completed)
        .evaluation_option(|e| e.created_at += chrono::TimeDelta::hours(2))
        .into_database()
        .await;
    ThreeBuilds {
        task: db.task_of(oldest).await,
        db,
        oldest,
        middle,
        newest,
    }
}

impl ThreeBuilds {
    async fn finished_sbom_evaluation(&self, source: EvaluationId) -> EvaluationId {
        self.sbom_evaluation_with_status(source, EvaluationStatus::Completed)
            .await
    }

    async fn sbom_evaluation_with_status(
        &self,
        source: EvaluationId,
        status: EvaluationStatus,
    ) -> EvaluationId {
        let sbom = start_sbom_evaluation(&self.db.connection(), source, &[])
            .await
            .expect("the sbom evaluation starts");
        self.db
            .execute(&format!(
                "UPDATE evaluation SET status = {status} WHERE id = '{sbom}'",
                status = i32::from(status),
            ))
            .await;
        sbom
    }

    async fn tasks_to_clean_up(&self) -> usize {
        tasks_with_evaluations_to_delete(&self.db.connection())
            .await
            .expect("the query runs")
            .len()
    }

    async fn keep_evaluations(&self, keep: usize) {
        self.db
            .execute(&format!("UPDATE task SET keep_evaluations = {keep}"))
            .await;
    }

    async fn deleted_by_date(&self) -> BTreeSet<EvaluationId> {
        let tomorrow = gradient_types::now() + chrono::TimeDelta::days(1);
        finished_evaluations_of_task_created_before(&self.db.connection(), self.task, tomorrow)
            .await
            .expect("the plan is made")
            .into_iter()
            .collect()
    }

    async fn deleted_by_limit(&self, keep: usize) -> BTreeSet<EvaluationId> {
        evaluation_gc_plan(&self.db.connection(), self.task, keep)
            .await
            .expect("the plan is made")
            .into_iter()
            .collect()
    }

    async fn move_release_to(&self, release: ProductReleaseId, evaluation: EvaluationId) {
        self.db
            .execute(&format!(
                "UPDATE product_release SET evaluation = '{evaluation}' WHERE id = '{release}'"
            ))
            .await;
    }
}

#[tokio::test]
async fn deleting_evaluations_by_date_keeps_those_with_a_release() {
    let builds = three_builds().await;
    let sbom_of_oldest = builds.finished_sbom_evaluation(builds.oldest).await;
    let sbom_of_middle = builds.finished_sbom_evaluation(builds.middle).await;
    assert_eq!(
        builds.deleted_by_date().await,
        BTreeSet::from([builds.oldest, sbom_of_oldest, builds.middle, sbom_of_middle])
    );

    builds
        .db
        .insert_release_for_evaluation(builds.oldest, Some("1.0"))
        .await;

    assert_eq!(
        builds.deleted_by_date().await,
        BTreeSet::from([builds.middle, sbom_of_middle])
    );
    builds.db.finish().await;
}

#[tokio::test]
async fn the_limit_of_kept_evaluations_keeps_those_with_a_release() {
    let builds = three_builds().await;
    let sbom_of_oldest = builds.finished_sbom_evaluation(builds.oldest).await;
    assert_eq!(
        builds.deleted_by_limit(1).await,
        BTreeSet::from([builds.oldest, sbom_of_oldest, builds.middle])
    );

    builds
        .db
        .insert_release_for_evaluation(builds.oldest, Some("1.0"))
        .await;

    assert_eq!(
        builds.deleted_by_limit(1).await,
        BTreeSet::from([builds.middle])
    );
    builds.db.finish().await;
}

#[tokio::test]
async fn the_old_evaluation_of_the_next_release_is_collected_after_it_moved_on() {
    let builds = three_builds().await;
    let next_release = builds
        .db
        .insert_release_for_evaluation(builds.oldest, None)
        .await;
    assert_eq!(
        builds.deleted_by_limit(1).await,
        BTreeSet::from([builds.middle])
    );

    builds.move_release_to(next_release, builds.newest).await;

    assert_eq!(
        builds.deleted_by_limit(1).await,
        BTreeSet::from([builds.oldest])
    );
    builds.db.finish().await;
}

#[tokio::test]
async fn replaced_sbom_evaluations_of_a_released_build_are_deleted() {
    let builds = three_builds().await;
    let source = builds.oldest;
    let failed = builds
        .sbom_evaluation_with_status(source, EvaluationStatus::Failed)
        .await;
    let aborted = builds
        .sbom_evaluation_with_status(source, EvaluationStatus::Aborted)
        .await;
    let used = builds.finished_sbom_evaluation(source).await;
    let release = builds
        .db
        .insert_release_for_evaluation(source, Some("1.0"))
        .await;
    builds
        .db
        .execute(&format!(
            "UPDATE product_release SET sbom_evaluation = '{used}' WHERE id = '{release}'"
        ))
        .await;
    builds.keep_evaluations(3).await;

    assert_eq!(builds.tasks_to_clean_up().await, 1);
    assert_eq!(
        builds.deleted_by_limit(3).await,
        BTreeSet::from([failed, aborted])
    );

    builds
        .db
        .execute(&format!(
            "DELETE FROM evaluation WHERE id IN ('{failed}', '{aborted}')"
        ))
        .await;
    assert_eq!(builds.tasks_to_clean_up().await, 0);
    builds.db.finish().await;
}

#[tokio::test]
async fn the_newest_and_the_running_sbom_evaluation_of_a_kept_build_stay() {
    let builds = three_builds().await;
    builds.finished_sbom_evaluation(builds.newest).await;
    builds.keep_evaluations(3).await;
    assert_eq!(builds.deleted_by_limit(3).await, BTreeSet::new());

    let entry_point = EntryPointId::now_v7();
    builds
        .db
        .execute(&format!(
            "INSERT INTO derivation (id, hash, name, created_at, architecture) \
             VALUES ('{entry_point}', 'a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0', 'gateway', now(), 'x86_64-linux'); \
             INSERT INTO entry_point (id, task, evaluation, derivation, eval, created_at) \
             VALUES ('{entry_point}', '{task}', '{newest}', '{entry_point}', 'gateway', now())",
            task = builds.task,
            newest = builds.newest,
        ))
        .await;
    let running = start_sbom_evaluation(&builds.db.connection(), builds.newest, &[entry_point])
        .await
        .expect("an evaluation with one more package starts");
    let deleted = builds.deleted_by_limit(3).await;
    assert_eq!(deleted.len(), 1);
    assert!(!deleted.contains(&running));
    builds.db.finish().await;
}

#[tokio::test]
async fn released_builds_do_not_count_as_kept_evaluations() {
    let builds = three_builds().await;
    for (build, version) in [(builds.oldest, "1.0"), (builds.middle, "1.1")] {
        builds
            .db
            .insert_release_for_evaluation(build, Some(version))
            .await;
    }

    builds.keep_evaluations(1).await;

    assert_eq!(builds.tasks_to_clean_up().await, 0);
    assert_eq!(builds.deleted_by_limit(1).await, BTreeSet::new());
    builds.db.finish().await;
}

#[tokio::test]
async fn the_build_that_the_next_release_waits_for_stays() {
    let builds = three_builds().await;
    let next_release = builds
        .db
        .insert_release_for_evaluation(builds.newest, None)
        .await;
    builds
        .db
        .execute(&format!(
            "UPDATE product_release SET next_release_build = '{}' WHERE id = '{next_release}'",
            builds.oldest
        ))
        .await;

    assert_eq!(
        builds.deleted_by_date().await,
        BTreeSet::from([builds.middle])
    );
    builds.db.finish().await;
}

#[tokio::test]
async fn the_sbom_evaluation_of_a_release_stays_after_its_build_is_gone() {
    let builds = three_builds().await;
    let sbom = builds.finished_sbom_evaluation(builds.oldest).await;
    let unused = builds.finished_sbom_evaluation(builds.middle).await;
    let release = builds
        .db
        .insert_release_for_evaluation(builds.newest, Some("1.0"))
        .await;
    builds
        .db
        .execute(&format!(
            "UPDATE product_release SET evaluation = NULL, sbom_evaluation = '{sbom}' \
             WHERE id = '{release}'; \
             UPDATE evaluation SET previous = NULL WHERE id IN ('{sbom}', '{unused}')"
        ))
        .await;
    let connection = builds.db.connection();

    assert_eq!(builds.deleted_by_limit(0).await, BTreeSet::from([unused]));
    assert_eq!(
        tasks_with_evaluations_to_delete(&connection)
            .await
            .expect("the query runs")
            .len(),
        1
    );
    EEvaluation::delete_by_id(unused)
        .exec(&connection)
        .await
        .expect("the unused sbom evaluation is deleted");

    assert_eq!(builds.deleted_by_limit(0).await, BTreeSet::new());
    assert_eq!(
        tasks_with_evaluations_to_delete(&connection)
            .await
            .expect("the query runs"),
        vec![]
    );
    builds.db.finish().await;
}

#[tokio::test]
async fn a_release_with_a_published_sbom_cannot_be_deleted() {
    let builds = three_builds().await;
    let connection = builds.db.connection();
    let release = builds
        .db
        .insert_release_for_evaluation(builds.oldest, Some("1.0"))
        .await;
    builds.db.insert_released_sbom(release).await;

    let error = EProductRelease::delete_by_id(release)
        .exec(&connection)
        .await
        .expect_err("the published sbom refers to the release");
    assert!(gradient_db::error::is_foreign_key_violation(&error));

    let project = builds.db.project_of(builds.oldest).await;
    let task = ProductOwner::Task {
        task: builds.task,
        project,
    };
    for owner in [task, ProductOwner::Project(project)] {
        for confirmed_count in [0, 2] {
            assert_eq!(
                delete_in_transaction(&builds.db, owner, confirmed_count).await,
                Err(DeleteRefusal::PublishedSbomsExist { count: 1 })
            );
        }
    }
    assert_eq!(builds.db.rows::<EReleasedSbom>().await.len(), 1);
    let moved = ProductOwner::Task {
        task: builds.task,
        project: ProjectId::now_v7(),
    };
    for owner in [moved, ProductOwner::Project(ProjectId::now_v7())] {
        for confirmed_count in [0, 1] {
            assert_eq!(
                delete_in_transaction(&builds.db, owner, confirmed_count).await,
                Err(DeleteRefusal::NotFoundOrNotInProject)
            );
        }
    }
    assert_eq!(builds.db.rows::<ETask>().await.len(), 1);

    assert_eq!(delete_in_transaction(&builds.db, task, 1).await, Ok(()));
    assert!(builds.db.rows::<EReleasedSbom>().await.is_empty());
    assert!(builds.db.rows::<EProduct>().await.is_empty());
    assert!(builds.db.rows::<EProductRelease>().await.is_empty());
    assert!(builds.db.rows::<ETask>().await.is_empty());
    assert_eq!(builds.db.rows::<EProject>().await.len(), 1);
    builds.db.finish().await;
}

#[tokio::test]
async fn a_deleted_task_does_not_deadlock_with_a_change_of_its_product() {
    let builds = three_builds().await;
    let db = &builds.db;
    db.insert_release_for_evaluation(builds.oldest, Some("1.0"))
        .await;
    let changing = db.connection().begin().await.expect("a transaction");
    ETask::find_by_id(builds.task)
        .lock(LockType::KeyShare)
        .one(&changing)
        .await
        .expect("the task is locked");
    let change_product = async {
        db.wait_for_row_lock_waiter().await;
        EProduct::find()
            .lock(LockType::NoKeyUpdate)
            .all(&changing)
            .await
            .expect("the delete holds no lock on the product yet");
        changing.commit().await.expect("the change is stored");
    };
    let owner = ProductOwner::Task {
        task: builds.task,
        project: db.project_of(builds.oldest).await,
    };
    let delete = delete_in_transaction(db, owner, 0);
    let (deleted, ()) = tokio::join!(delete, change_product);
    assert_eq!(deleted, Ok(()));
    assert!(db.rows::<EProduct>().await.is_empty());
    builds.db.finish().await;
}

fn answer(
    project: ProjectId,
    release: ProductReleaseId,
    created_by: Option<UserId>,
    replaced_by: Option<PackageFieldOverrideId>,
) -> MPackageFieldOverride {
    package_field_override::Model {
        id: PackageFieldOverrideId::now_v7(),
        project,
        release: Some(release),
        answer_key: "gateway".into(),
        field: PackageField::License,
        question: None,
        expected_text: None,
        other_package_questions: serde_json::json!([]),
        value: serde_json::json!("MIT"),
        reason: None,
        answer_group_id: Uuid::now_v7(),
        replaced_by,
        created_at: gradient_types::now(),
        created_by,
        undone_at: None,
        undone_by: created_by,
    }
}

async fn insert_answer(db: &TestDatabase, row: MPackageFieldOverride) -> PackageFieldOverrideId {
    row.into_active_model()
        .insert(&db.connection())
        .await
        .expect("the answer is inserted")
        .id
}

#[tokio::test]
async fn a_user_who_published_and_answered_can_be_deleted() {
    let builds = three_builds().await;
    let db = &builds.db;
    let user = MUser {
        id: UserId::now_v7(),
        username: "publisher".into(),
        email: "publisher@example.org".into(),
        ..rows::user()
    };
    EUser::insert(user.clone().into_active_model())
        .exec(&db.connection())
        .await
        .expect("the user is inserted");
    let release = db
        .insert_release_for_evaluation(builds.oldest, Some("1.0"))
        .await;
    let sbom = db.insert_released_sbom(release).await;
    let project = db.project_of(builds.oldest).await;
    insert_answer(db, answer(project, release, Some(user.id), None)).await;
    db.execute(&format!(
        "UPDATE product_release SET created_by = '{user}'; \
         UPDATE released_sbom SET published_by = '{user}'",
        user = user.id
    ))
    .await;

    EUser::delete_by_id(user.id)
        .exec(&db.connection())
        .await
        .expect("the user is deleted");

    let published = db.find::<EReleasedSbom>(sbom).await.expect("it stays");
    assert_eq!(published.published_by, None);
    let release = db.find::<EProductRelease>(release).await.expect("it stays");
    assert_eq!(release.created_by, None);
    let answers = db.rows::<EPackageFieldOverride>().await;
    assert_eq!(
        answers
            .iter()
            .map(|row| (row.created_by, row.undone_by))
            .collect::<Vec<_>>(),
        [(None, None)]
    );
    builds.db.finish().await;
}

#[tokio::test]
async fn deleting_a_project_without_published_sboms_removes_all_rows() {
    let builds = three_builds().await;
    let db = &builds.db;
    let release = db
        .insert_release_for_evaluation(builds.oldest, Some("1.0"))
        .await;
    let project = db.project_of(builds.oldest).await;
    let newer = insert_answer(db, answer(project, release, None, None)).await;
    insert_answer(db, answer(project, release, None, Some(newer))).await;
    let project_wide = MPackageFieldOverride {
        release: None,
        ..answer(project, release, None, Some(newer))
    };
    insert_answer(db, project_wide).await;

    assert_eq!(
        delete_in_transaction(db, ProductOwner::Project(project), 0).await,
        Ok(())
    );
    assert!(db.rows::<EProductRelease>().await.is_empty());
    assert!(db.rows::<EPackageFieldOverride>().await.is_empty());
    assert!(db.rows::<EEvaluation>().await.is_empty());
    builds.db.finish().await;
}
