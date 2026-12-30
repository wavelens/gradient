/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_api_types::{
    ProductRequest, ReleasePatchRequest, ReleaseProduct, ReleaseRequest, TriggerType,
};
use serde_json::json;

use super::*;

impl TestProductDatabase {
    async fn project(&self) -> ProjectId {
        self.task_row().await.project
    }

    pub(super) async fn task_row(&self) -> MTask {
        self.db.find::<ETask>(self.task).await.expect("the task")
    }

    pub(super) async fn user(&self) -> UserId {
        self.db.rows::<EUser>().await[0].id
    }

    pub(super) async fn create(
        &self,
        product: ReleaseProduct,
        version: &str,
        build: &MEvaluation,
        packages: &[&str],
    ) -> Result<CreatedRelease, RefusedChangeError> {
        let request = ReleaseRequest {
            product,
            version: version.to_owned(),
            evaluation: build.id,
            packages: list(packages),
        };
        create_product_release(
            &self.ctx,
            &self.task_row().await,
            Some(UserOrApiKey::User(self.user().await)),
            request,
        )
        .await
    }

    pub(super) async fn edit(
        &self,
        release: &MProductRelease,
        request: ReleasePatchRequest,
    ) -> Result<MProductRelease, RefusedChangeError> {
        edit_release(
            &self.ctx,
            self.project().await,
            release.id,
            self.user().await,
            request,
        )
        .await
    }

    pub(super) async fn reread(
        &self,
        product: &MProduct,
        release: Option<&MProductRelease>,
    ) -> Result<(), RefusedChangeError> {
        let release = release.map(|release| release.id);
        reread_release_packages(
            &self.ctx,
            self.project().await,
            product.id,
            release,
            self.user().await,
        )
        .await
    }

    pub(super) async fn queued_release_deliveries(&self) -> Vec<String> {
        self.db
            .texts("SELECT payload->>'evaluation' FROM pending_delivery WHERE kind = 14 ORDER BY 1")
            .await
    }
}

pub(super) fn new_product(name: &str, branch: Option<&str>) -> ReleaseProduct {
    ReleaseProduct::New(ProductRequest {
        name: Some(name.to_owned()),
        next_release_branch: Some(branch.map(str::to_owned)),
        ..Default::default()
    })
}

pub(super) fn select_build(build: &MEvaluation) -> ReleasePatchRequest {
    ReleasePatchRequest {
        evaluation: Some(build.id),
        ..Default::default()
    }
}

pub(super) fn text<T>(result: Result<T, RefusedChangeError>) -> String {
    match result {
        Ok(_) => panic!("the change was not refused"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn a_trigger_builds_a_branch_by_its_patterns_or_as_the_default_branch() {
    let push = |branches: &[&str], releases_only| TriggerConfig::ReporterPush {
        branches: list(branches),
        tags: Vec::new(),
        releases_only,
        include_flake_inputs: false,
        path_filter: Default::default(),
    };
    let nightly = |branch: Option<&str>| TriggerConfig::Time {
        cron: "0 0 * * *".to_owned(),
        branch: branch.map(str::to_owned),
    };
    for (triggers, default_branch, builds) in [
        (vec![nightly(None)], None, true),
        (vec![nightly(None)], Some("trunk"), false),
        (vec![nightly(Some("main"))], Some("trunk"), true),
        (vec![push(&[], false)], Some("trunk"), true),
    ] {
        assert_eq!(
            any_trigger_builds_branch("main", &triggers, default_branch),
            builds,
            "{triggers:?} {default_branch:?}"
        );
    }
    for (triggers, builds) in [
        (vec![], false),
        (vec![push(&["main"], false)], true),
        (vec![push(&["main"], true)], false),
        (vec![push(&["release/*"], false)], false),
        (vec![push(&[], false)], true),
        (vec![nightly(None)], true),
        (vec![nightly(Some("develop"))], false),
        (vec![nightly(Some("develop")), push(&["ma*"], false)], true),
    ] {
        assert_eq!(
            any_trigger_builds_branch("main", &triggers, Some("main")),
            builds,
            "{triggers:?}"
        );
    }
}

#[tokio::test]
async fn a_new_product_takes_the_newest_finished_build_of_its_branch() {
    let t = TestProductDatabase::new().await;
    let build = t.evaluation(main_commit(1)).await;
    let newest = t.evaluation(main_commit(2)).await;
    let created = t
        .create(
            new_product(" gateway ", Some("main")),
            "2.4.0",
            &build,
            &[GATEWAY],
        )
        .await
        .expect("the release is created");
    assert!(created.is_new_product);
    assert_eq!(created.product.name, "gateway");
    assert_eq!(created.product.packages, [GATEWAY]);
    assert_eq!(created.release.evaluation, Some(build.id));
    assert_eq!(created.release.created_by, Some(t.user().await));
    assert!(created.release.sbom_evaluation.is_some());
    let next = t.release(&created.product, None).await;
    assert_eq!(next.next_release_build, Some(newest.id));
    assert_eq!(t.queued_release_deliveries().await, [newest.id.to_string()]);

    let other = t.evaluation(FinishedEvaluation {
        branch: "refs/heads/next",
        ..main_commit(3)
    });
    let other = other.await;
    let to_other_branch = ProductRequest {
        next_release_branch: Some(Some("next".to_owned())),
        ..Default::default()
    };
    update_product_and_reset_latest_release(
        &t.ctx,
        t.project().await,
        created.product.id,
        to_other_branch,
    )
    .await
    .expect("the branch is changed");
    let next = t.release(&created.product, None).await;
    assert_eq!(next.next_release_build, Some(other.id));

    let without_build = t
        .create(
            new_product("cli", Some("feature/x")),
            "1",
            &build,
            &[GATEWAY],
        )
        .await
        .expect("the release is created");
    let next = t.release(&without_build.product, None).await;
    assert_eq!((next.next_release_build, next.evaluation), (None, None));
    t.db.finish().await;
}

#[tokio::test]
async fn packages_ticked_for_one_release_do_not_change_an_existing_product() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let tagged = FinishedEvaluation {
        built: &[GATEWAY, CLI],
        ..tag("refs/tags/v2.4.0", 1)
    };
    let build = t.evaluation(tagged).await;
    let existing = ReleaseProduct::Existing(product.id);
    let created = t
        .create(existing.clone(), "2.4.0", &build, &[GATEWAY, CLI, GATEWAY])
        .await
        .expect("the release is created");
    assert!(!created.is_new_product);
    assert_eq!(created.release.packages, [GATEWAY, CLI]);
    assert_eq!(created.release.git_tag_name.as_deref(), Some("v2.4.0"));
    assert_eq!(
        t.db.find::<EProduct>(product.id).await,
        Some(product.clone())
    );
    let beta = t.create(existing, "2.4.0-b", &build, &[GATEWAY]).await;
    let beta = beta.expect("the release is created").release;
    assert_eq!(
        beta.git_tag_name, None,
        "the tag belongs to the first release"
    );
    t.db.finish().await;
}

#[tokio::test]
async fn a_refused_release_leaves_no_new_product_behind() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t
        .evaluation(FinishedEvaluation {
            status: EvaluationStatus::Failed,
            failed: &[CLI],
            ..main_commit(1)
        })
        .await;
    let running = FinishedEvaluation {
        status: EvaluationStatus::Building,
        ..main_commit(2)
    };
    let running = t.evaluation(running).await;
    let pull_request = t
        .evaluation(FinishedEvaluation {
            branch: "pull/7",
            ..main_commit(3)
        })
        .await;
    let update = FinishedEvaluation {
        kind: EvaluationKind::InputUpdate,
        ..main_commit(4)
    };
    let update = t.evaluation(update).await;
    let of_other_task = EvaluationId::now_v7();
    shape()
        .evaluation(of_other_task)
        .insert_into(&t.db.connection())
        .await;
    let of_other_task =
        t.db.find::<EEvaluation>(of_other_task)
            .await
            .expect("the evaluation");
    let long = "1".repeat(200);
    let long_name = "a".repeat(201);

    let not_possible = "This evaluation doesn't qualify for a release.";
    for (name, version, build, packages, message) in [
        (
            "new",
            "1",
            &build,
            &["packages.x86_64-linux.docs"][..],
            "no package packages.x86_64-linux.docs",
        ),
        ("new", "1", &build, &[CLI], "gateway-cli was not built"),
        ("new", "1", &build, &[], "packages can't be empty"),
        ("new", "1", &build, &[" "], "packages can't be empty"),
        ("new", "", &build, &[GATEWAY], "version can't be empty"),
        (
            "new",
            "1/2",
            &build,
            &[GATEWAY],
            "A version can contain only",
        ),
        (
            "new",
            &long,
            &build,
            &[GATEWAY],
            "A version can contain only",
        ),
        ("", "1", &build, &[GATEWAY], "name can't be empty"),
        ("a\nb", "1", &build, &[GATEWAY], "no control characters"),
        (
            &long_name,
            "1",
            &build,
            &[GATEWAY],
            "A product name can have at most 200 characters",
        ),
        (
            "gateway",
            "1",
            &build,
            &[GATEWAY],
            "already has a product named gateway",
        ),
        (
            "new",
            "1",
            &running,
            &[GATEWAY],
            "The evaluation is incomplete.",
        ),
        ("new", "1", &pull_request, &[GATEWAY], not_possible),
        ("new", "1", &update, &[GATEWAY], not_possible),
        (
            "new",
            "1",
            &of_other_task,
            &[GATEWAY],
            "Evaluation not found",
        ),
    ] {
        let refused = text(
            t.create(new_product(name, Some("main")), version, build, packages)
                .await,
        );
        assert!(
            refused.contains(message),
            "{refused:?} does not contain {message:?}"
        );
    }
    let without_name = ReleaseProduct::New(ProductRequest::default());
    assert_eq!(
        text(t.create(without_name, "1", &build, &[GATEWAY]).await),
        "name can't be empty"
    );
    let queue = new_product("new", Some("gh-readonly-queue/main/pr-1"));
    let refused = text(t.create(queue, "1", &build, &[GATEWAY]).await);
    assert!(refused.contains("merge queue"), "{refused}");
    let missing = ReleaseProduct::Existing(ProductId::now_v7());
    assert_eq!(
        text(t.create(missing, "1", &build, &[GATEWAY]).await),
        "Product not found"
    );

    assert_eq!(
        t.db.rows::<EProduct>().await,
        std::slice::from_ref(&product)
    );
    assert!(t.releases(&product).await.is_empty());
    t.db.finish().await;
}

#[tokio::test]
async fn a_product_of_another_task_gets_no_release() {
    let t = TestProductDatabase::new().await;
    let build = t.evaluation(main_commit(1)).await;
    let elsewhere = EvaluationId::now_v7();
    shape()
        .evaluation(elsewhere)
        .insert_into(&t.db.connection())
        .await;
    let product = t.gateway().await;
    let other_task = t.db.task_of(elsewhere).await;
    let move_product = format!("UPDATE product SET task = '{other_task}'");
    t.db.execute(&move_product).await;
    let existing = ReleaseProduct::Existing(product.id);
    assert_eq!(
        text(t.create(existing, "1", &build, &[GATEWAY]).await),
        "Product not found"
    );
    assert!(t.releases(&product).await.is_empty());
    t.db.finish().await;
}

#[tokio::test]
async fn a_reason_without_another_build_is_refused() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(tag("refs/tags/v1", 1)).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let release = t.release(&product, Some("1")).await;
    let expected =
        "A reason is only possible together with another build or other packages for the release.";
    for request in [
        ReleasePatchRequest::default(),
        select_build(&build),
        ReleasePatchRequest {
            version: Some("2".to_owned()),
            ..Default::default()
        },
    ] {
        let request = ReleasePatchRequest {
            reason: Some("wrong build".to_owned()),
            ..request
        };
        assert_eq!(text(t.edit(&release, request).await), expected);
    }
    assert_eq!(t.release(&product, Some("1")).await, release);
    t.db.finish().await;
}

#[tokio::test]
async fn two_requests_create_a_version_once() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(main_commit(1)).await;
    let create = || {
        t.create(
            ReleaseProduct::Existing(product.id),
            "2.4.0",
            &build,
            &[GATEWAY],
        )
    };
    let (first, second) = tokio::join!(create(), create());
    let (created, refused) = match (first, second) {
        (Ok(created), Err(refused)) | (Err(refused), Ok(created)) => (created, refused),
        (first, second) => panic!("{} {}", first.is_ok(), second.is_ok()),
    };
    assert!(matches!(
        refused,
        RefusedChangeError::ExistingVersion { release, .. } if release == created.release.id
    ));
    assert_eq!(t.releases(&product).await.len(), 1);
    t.db.finish().await;
}

#[tokio::test]
async fn a_release_of_an_existing_product_copies_the_answers_of_the_release_before_it() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(main_commit(1)).await;
    let existing = || ReleaseProduct::Existing(product.id);
    let first = t
        .create(existing(), "2.3.1", &build, &[GATEWAY])
        .await
        .expect("created");
    t.answer(Some(first.release.id), "MIT").await;
    let second = t
        .create(existing(), "2.3.2", &build, &[GATEWAY])
        .await
        .expect("created");
    assert_eq!(t.answers(&second.release).await, ["\"MIT\""]);
    t.db.finish().await;
}

#[tokio::test]
async fn changing_the_packages_reads_the_next_release_again_and_leaves_numbered_ones_alone() {
    let t = TestProductDatabase::new().await;
    let build = FinishedEvaluation {
        built: &[GATEWAY, CLI],
        ..main_commit(1)
    };
    let build = t.evaluation(build).await;
    let product = t.gateway().await;
    let existing = ReleaseProduct::Existing(product.id);
    t.create(existing, "2.4.0", &build, &[GATEWAY])
        .await
        .expect("created");
    t.test_finished_evaluation_updates_releases(&build).await;
    t.read(&build).await;
    let numbered = t.release(&product, Some("2.4.0")).await;
    let next = t.release(&product, None).await;
    t.answer(Some(next.id), "MIT").await;
    assert!(next.open_question_keys.is_some());

    let both = ProductRequest {
        packages: Some(list(&[GATEWAY, CLI])),
        ..Default::default()
    };
    let changed = update_product_and_reset_latest_release(
        &t.ctx,
        t.project().await,
        product.id,
        both.clone(),
    )
    .await
    .expect("the packages are changed");
    assert_eq!(changed.packages, [GATEWAY, CLI]);
    let next = t.release(&product, None).await;
    assert_eq!(next.packages, [GATEWAY, CLI]);
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (None, Some(build.id))
    );
    assert_eq!(next.open_question_keys, None);
    assert_eq!(t.answers(&next).await, ["\"MIT\""]);
    let after = t.release(&product, Some("2.4.0")).await;
    assert_eq!(
        (&after.packages, after.evaluation),
        (&numbered.packages, numbered.evaluation)
    );
    assert_eq!(after.open_question_keys, numbered.open_question_keys);

    t.read(&build).await;
    let read = t.release(&product, None).await;
    assert_eq!(read.evaluation, Some(build.id));
    let same =
        update_product_and_reset_latest_release(&t.ctx, t.project().await, product.id, both).await;
    assert_eq!(same.expect("nothing to change"), changed);
    assert_eq!(t.release(&product, None).await, read);
    t.db.finish().await;
}

#[tokio::test]
async fn clearing_the_branch_deletes_the_next_release_and_keeps_the_answers_of_the_project() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    t.answer(None, "MIT").await;
    let cleared = ProductRequest {
        next_release_branch: Some(None),
        ..Default::default()
    };
    update_product_and_reset_latest_release(&t.ctx, t.project().await, product.id, cleared)
        .await
        .expect("the branch is cleared");
    assert!(t.releases(&product).await.is_empty());
    assert_eq!(t.db.rows::<EPackageFieldOverride>().await.len(), 1);
    t.db.finish().await;
}

#[tokio::test]
async fn renaming_a_product_counts_its_releases_again_and_keeps_their_answers() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    t.product("cli", &[CLI], &[], None).await;
    let build = t.evaluation(tag("refs/tags/v1", 1)).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    t.read(&build).await;
    let release = t.release(&product, Some("1")).await;
    t.answer(Some(release.id), "MIT").await;
    let name = |name: &str| ProductRequest {
        name: Some(name.to_owned()),
        ..Default::default()
    };
    let refused =
        update_product_and_reset_latest_release(&t.ctx, t.project().await, product.id, name("cli"))
            .await;
    assert_eq!(text(refused), "This task already has a product named cli");
    let renamed = update_product_and_reset_latest_release(
        &t.ctx,
        t.project().await,
        product.id,
        name("edge"),
    )
    .await;
    assert_eq!(renamed.expect("the product is renamed").name, "edge");
    assert_eq!(t.answers(&release).await, ["\"MIT\""]);
    let sbom = release.sbom_evaluation.expect("the packages were read");
    apply_sbom_evaluation(&t.ctx, sbom, DatabaseErrorAction::ReturnError)
        .await
        .expect("counted again");
    let counted = t.release(&product, Some("1")).await;
    assert_ne!(counted.numbers_key, release.numbers_key);
    t.db.finish().await;
}

#[tokio::test]
async fn a_managed_product_and_published_sboms_are_not_changed_or_deleted() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(tag("refs/tags/v1", 1)).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let release = t.release(&product, Some("1")).await;
    t.db.insert_released_sbom(release.id).await;
    let published = "No one can delete a published SBOM. Hide the release from customers instead.";
    assert_eq!(
        text(delete_product_with_releases(&t.ctx, t.project().await, product.id).await),
        published
    );
    let refused =
        delete_release_unless_next_or_published_sbom(&t.ctx, t.project().await, release.id).await;
    assert_eq!(text(refused), published);

    t.db.execute("UPDATE product SET managed = true").await;
    let managed = "The server configuration is responsible for this product.";
    assert_eq!(
        text(delete_product_with_releases(&t.ctx, t.project().await, product.id).await),
        managed
    );
    let request = ProductRequest {
        public_page: Some(true),
        ..Default::default()
    };
    let refused =
        update_product_and_reset_latest_release(&t.ctx, t.project().await, product.id, request)
            .await;
    assert_eq!(text(refused), managed);
    assert_eq!(t.releases(&product).await, [release]);
    t.db.finish().await;
}

#[tokio::test]
async fn only_numbered_releases_without_a_published_sbom_are_deleted() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let main = t.evaluation(main_commit(1)).await;
    let tagged = t.evaluation(tag("refs/tags/v1", 1)).await;
    for build in [&main, &tagged] {
        t.test_finished_evaluation_updates_releases(build).await;
    }
    let next = t.release(&product, None).await;
    let refused =
        delete_release_unless_next_or_published_sbom(&t.ctx, t.project().await, next.id).await;
    assert!(text(refused).contains("Clear the branch"));
    let release = t.release(&product, Some("1")).await;
    delete_release_unless_next_or_published_sbom(&t.ctx, t.project().await, release.id)
        .await
        .expect("deleted");
    assert_eq!(t.versions(&product).await, [None]);
    let again =
        delete_release_unless_next_or_published_sbom(&t.ctx, t.project().await, release.id).await;
    assert_eq!(text(again), "Release not found");
    delete_product_with_releases(&t.ctx, t.project().await, product.id)
        .await
        .expect("deleted");
    assert!(t.db.rows::<EProductRelease>().await.is_empty());
    t.db.finish().await;
}

#[tokio::test]
async fn another_build_repairs_a_removed_build_and_a_renamed_package() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let first = t.evaluation(tag("refs/tags/v1", 1)).await;
    t.test_finished_evaluation_updates_releases(&first).await;
    t.read(&first).await;
    let release = t.release(&product, Some("1")).await;
    t.db.execute(&format!(
        "DELETE FROM evaluation WHERE previous = '{}'",
        first.id
    ))
    .await;
    t.db.execute(&format!("DELETE FROM evaluation WHERE id = '{}'", first.id))
        .await;
    let removed = "The build for this release was deleted. Please select another build.";
    assert_eq!(text(t.reread(&product, Some(&release)).await), removed);
    let only_packages = ReleasePatchRequest {
        packages: Some(list(&[CLI])),
        ..Default::default()
    };
    assert_eq!(text(t.edit(&release, only_packages).await), removed);

    let failed = FinishedEvaluation {
        built: &[CLI],
        failed: &[GATEWAY],
        ..main_commit(2)
    };
    let failed = t.evaluation(failed).await;
    assert_eq!(
        text(t.edit(&release, select_build(&failed)).await),
        "gateway was not built"
    );
    let renamed = ReleasePatchRequest {
        packages: Some(list(&[CLI])),
        ..select_build(&failed)
    };
    let repaired = t
        .edit(&release, renamed.clone())
        .await
        .expect("the build is changed");
    assert_eq!(
        (repaired.evaluation, &repaired.packages),
        (Some(failed.id), &list(&[CLI]))
    );
    assert_eq!((repaired.failure, &repaired.git_tag_name), (None, &None));
    assert_eq!(repaired.open_question_keys, None);
    assert_eq!(
        t.edit(&release, renamed).await.expect("nothing to change"),
        repaired
    );
    assert_eq!(t.sbom_evaluations(&failed).await.len(), 1);
    t.db.finish().await;
}

#[tokio::test]
async fn another_build_keeps_the_tag_only_for_the_same_commit() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let tagged = t.evaluation(tag("refs/tags/v1", 1)).await;
    t.test_finished_evaluation_updates_releases(&tagged).await;
    let release = t.release(&product, Some("1")).await;
    for (commit, tag_name) in [(1, Some("v1")), (2, None)] {
        let build = t.evaluation(main_commit(commit)).await;
        let changed = t
            .edit(&release, select_build(&build))
            .await
            .expect("changed");
        assert_eq!(changed.git_tag_name.as_deref(), tag_name);
        assert_eq!(changed.exchange_reason, None);
    }
    let changed = t
        .edit(&release, select_build(&tagged))
        .await
        .expect("changed");
    assert_eq!(changed.git_tag_name.as_deref(), Some("v1"));
    t.db.finish().await;
}

#[tokio::test]
async fn another_build_for_a_published_release_needs_a_reason_and_keeps_the_files() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let first = t.evaluation(tag("refs/tags/v1", 1)).await;
    t.test_finished_evaluation_updates_releases(&first).await;
    let release = t.release(&product, Some("1")).await;
    t.db.insert_released_sbom(release.id).await;
    let files = t.db.rows::<EReleasedSbom>().await;
    let second = t.evaluation(main_commit(2)).await;
    let refused = text(t.edit(&release, select_build(&second)).await);
    assert_eq!(
        refused,
        "This release has a published SBOM. Give a reason for the other build."
    );
    let new_version = ReleasePatchRequest {
        version: Some("2".to_owned()),
        ..Default::default()
    };
    let refused = text(t.edit(&release, new_version).await);
    assert_eq!(
        refused,
        "The version can't change after the first published SBOM."
    );
    let with_reason = ReleasePatchRequest {
        reason: Some(" wrong build ".to_owned()),
        ..select_build(&second)
    };
    let changed = t
        .edit(&release, with_reason)
        .await
        .expect("the build is changed");
    assert_eq!(changed.evaluation, Some(second.id));
    assert_eq!(changed.exchange_reason.as_deref(), Some("wrong build"));
    assert_eq!(t.db.rows::<EReleasedSbom>().await, files);

    t.test_finished_evaluation_updates_releases(&second).await;
    let next = t.release(&product, None).await;
    let refused = text(t.edit(&next, select_build(&second)).await);
    assert!(refused.contains("follows the branch"), "{refused}");
    t.db.finish().await;
}

#[tokio::test]
async fn a_version_changes_until_the_first_published_sbom() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    for name in ["refs/tags/v1", "refs/tags/v2"] {
        let build = t.evaluation(tag(name, 1)).await;
        t.test_finished_evaluation_updates_releases(&build).await;
    }
    let first = t.release(&product, Some("1")).await;
    let version = |version: &str| ReleasePatchRequest {
        version: Some(version.to_owned()),
        ..Default::default()
    };
    let other = t.release(&product, Some("2")).await.id;
    assert!(matches!(
        t.edit(&first, version("2")).await,
        Err(RefusedChangeError::ExistingVersion { release, .. }) if release == other
    ));
    let changed = t
        .edit(&first, version("1.0.1"))
        .await
        .expect("the version is changed");
    assert_eq!(changed.version.as_deref(), Some("1.0.1"));
    assert_eq!(changed.evaluation, first.evaluation);
    t.db.finish().await;
}

#[tokio::test]
async fn only_published_releases_are_hidden() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(tag("refs/tags/v1", 1)).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let release = t.release(&product, Some("1")).await;
    let project = t.project().await;
    let hide = || {
        set_release_hidden_reason(
            &t.ctx,
            project,
            release.id,
            Some("wrong license".to_owned()),
        )
    };
    let refused = text(hide().await);
    assert_eq!(
        refused,
        "Only a release with a published SBOM can be hidden from customers."
    );
    t.db.insert_released_sbom(release.id).await;
    let hidden = hide().await.expect("the release is hidden");
    assert_eq!(hidden.unlisted_reason.as_deref(), Some("wrong license"));
    let shown = set_release_hidden_reason(&t.ctx, t.project().await, release.id, None)
        .await
        .expect("shown");
    assert_eq!(shown.unlisted_reason, None);
    t.db.finish().await;
}

#[tokio::test]
async fn try_again_reads_the_waiting_build_of_the_next_release_again() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let good = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&good).await;
    t.read(&good).await;
    let newer = t.evaluation(main_commit(2)).await;
    t.test_finished_evaluation_updates_releases(&newer).await;
    t.test_stores_finished_sbom_evaluation_on_releases(&newer, EvaluationStatus::Failed)
        .await;
    let failed = t.release(&product, None).await;
    assert_eq!(failed.failure, Some(ReleaseReadFailure::ReadingError));

    t.reread(&product, Some(&failed))
        .await
        .expect("the reading starts");
    t.reread(&product, None)
        .await
        .expect("the running evaluation is used");
    assert_eq!(t.sbom_evaluations(&newer).await.len(), 2);
    assert_eq!(t.sbom_evaluations(&good).await.len(), 1);
    let next = t.release(&product, None).await;
    assert_eq!((next.failure, &next.error), (None, &None));
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(good.id), Some(newer.id))
    );
    t.read(&newer).await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(newer.id), None)
    );
    t.db.finish().await;
}

#[tokio::test]
async fn read_again_starts_a_new_evaluation_for_a_completed_one_and_keeps_its_numbers() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(tag("refs/tags/v1", 1)).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    t.read(&build).await;
    let release = t.release(&product, Some("1")).await;
    t.db.insert_released_sbom(release.id).await;
    let files = t.db.rows::<EReleasedSbom>().await;
    t.reread(&product, Some(&release))
        .await
        .expect("the reading starts");
    let again = t.release(&product, Some("1")).await;
    assert_ne!(again.sbom_evaluation, release.sbom_evaluation);
    assert_eq!(again.open_question_keys, release.open_question_keys);
    t.read(&build).await;
    let read = t.release(&product, Some("1")).await;
    assert_eq!(read.changed_since_published, Some(true));
    assert_eq!(t.db.rows::<EReleasedSbom>().await, files);
    let events = t.release_collection_finished_events_as_json().await;
    assert_eq!(
        events.len(),
        1,
        "a second reading without a failure sends no event"
    );
    t.db.finish().await;
}

#[tokio::test]
async fn read_again_uses_the_shown_build_while_the_newest_one_lacks_a_package() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let shown = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&shown).await;
    t.read(&shown).await;
    let broken = FinishedEvaluation {
        built: &[],
        failed: &[GATEWAY],
        ..main_commit(2)
    };
    let broken = t.evaluation(broken).await;
    t.test_finished_evaluation_updates_releases(&broken).await;
    let before = t.release(&product, None).await;
    assert_eq!(before.failure, Some(ReleaseReadFailure::NotBuilt));

    t.reread(&product, Some(&before))
        .await
        .expect("the reading starts");
    t.reread(&product, None)
        .await
        .expect("the running evaluation is used");
    assert_eq!(t.sbom_evaluations(&shown).await.len(), 2);
    assert!(t.sbom_evaluations(&broken).await.is_empty());
    let reading = t.release(&product, None).await;
    assert_ne!(reading.sbom_evaluation, before.sbom_evaluation);

    t.db.execute("UPDATE product_release SET numbers_key = 'old'")
        .await;
    t.read(&shown).await;
    let read = t.release(&product, None).await;
    assert_ne!(read.numbers_key.as_deref(), Some("old"));
    assert_eq!(
        (read.evaluation, read.next_release_build),
        (Some(shown.id), Some(broken.id))
    );
    assert_eq!((read.failure, read.error), (before.failure, before.error));
    t.db.finish().await;
}

#[tokio::test]
async fn a_package_that_was_not_built_is_not_read_again() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let refused = t.reread(&product, None).await;
    assert_eq!(text(refused), "There is no build to read.");
    let failed = FinishedEvaluation {
        built: &[],
        failed: &[GATEWAY],
        ..tag("refs/tags/v1", 1)
    };
    let failed = t.evaluation(failed).await;
    t.test_finished_evaluation_updates_releases(&failed).await;
    let release = t.release(&product, Some("1")).await;
    assert_eq!(
        text(t.reread(&product, Some(&release)).await),
        "gateway was not built"
    );
    assert_eq!(
        text(t.reread(&product, None).await),
        "There is no build to read."
    );
    let other = MProductRelease {
        id: ProductReleaseId::now_v7(),
        ..release
    };
    assert_eq!(
        text(t.reread(&product, Some(&other)).await),
        "Release not found"
    );
    t.db.finish().await;
}

#[tokio::test]
async fn the_initial_branch_comes_from_a_trigger_before_the_newest_build() {
    let t = TestProductDatabase::new().await;
    let task = t.task_row().await;
    assert_eq!(initial_branch(&t.ctx, &task).await.expect("a query"), None);
    for branch in [
        "refs/heads/feature/x",
        "refs/heads/gh-readonly-queue/main/pr-1",
        "pull/3",
    ] {
        t.evaluation(FinishedEvaluation {
            branch,
            ..main_commit(1)
        })
        .await;
    }
    let from_build = initial_branch(&t.ctx, &task).await.expect("a query");
    assert_eq!(from_build.as_deref(), Some("feature/x"));
    let now = now();
    for (active, trigger_type, config) in [
        (
            false,
            TriggerType::ReporterPush,
            json!({ "branches": ["release/*", "off"] }),
        ),
        (
            true,
            TriggerType::ReporterPullRequest,
            json!({ "branches": ["staging"] }),
        ),
        (
            true,
            TriggerType::ReporterPullRequestComment,
            json!({ "word": "nightly", "branches": ["staging"] }),
        ),
        (
            true,
            TriggerType::ReporterPush,
            json!({ "branches": ["stable"], "releases_only": true }),
        ),
        (
            true,
            TriggerType::ReporterPush,
            json!({ "branches": ["gh-readonly-queue/main"] }),
        ),
        (
            true,
            TriggerType::ReporterPush,
            json!({ "branches": ["release/*", "main"] }),
        ),
    ] {
        MTaskTrigger {
            id: TaskTriggerId::now_v7(),
            task: t.task,
            trigger_type,
            config,
            active,
            created_at: now,
            updated_at: now,
            ..Default::default()
        }
        .into_active_model()
        .insert(&t.db.connection())
        .await
        .expect("the trigger is inserted");
    }
    let from_trigger = initial_branch(&t.ctx, &task).await.expect("a query");
    assert_eq!(from_trigger.as_deref(), Some("main"));
    t.db.finish().await;
}
