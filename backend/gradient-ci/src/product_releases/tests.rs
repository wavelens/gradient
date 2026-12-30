/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod lock_order;
mod release_commands;
mod store_results;
mod upload_release_sbom;

use std::sync::atomic::{AtomicU8, Ordering};

use gradient_db::evaluations::sbom::newest_sbom_evaluation;
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::shape;
use gradient_types::events::Event;
use gradient_types::triggers::TriggerConfig;
use gradient_types::*;
use sea_orm::prelude::Uuid;
use sea_orm::{ActiveModelTrait, IntoActiveModel, TransactionTrait};
use serde_json::Value;

use super::*;
use crate::actions::tests::fixtures::make_ctx_with_database_connection;

const GATEWAY: &str = "packages.x86_64-linux.gateway";
const CLI: &str = "packages.x86_64-linux.gateway-cli";

struct FinishedEvaluation<'a> {
    branch: &'a str,
    commit: u8,
    status: EvaluationStatus,
    kind: EvaluationKind,
    built: &'a [&'a str],
    failed: &'a [&'a str],
}

impl Default for FinishedEvaluation<'_> {
    fn default() -> Self {
        Self {
            branch: "refs/heads/main",
            commit: 1,
            status: EvaluationStatus::Completed,
            kind: EvaluationKind::Normal,
            built: &[GATEWAY],
            failed: &[],
        }
    }
}

fn main_commit(commit: u8) -> FinishedEvaluation<'static> {
    FinishedEvaluation {
        commit,
        ..Default::default()
    }
}

fn tag(branch: &str, commit: u8) -> FinishedEvaluation<'_> {
    FinishedEvaluation {
        branch,
        commit,
        ..Default::default()
    }
}

struct TestProductDatabase {
    db: TestDatabase,
    ctx: CiContext,
    task: TaskId,
    next_hash: AtomicU8,
}

impl TestProductDatabase {
    async fn new() -> Self {
        let first = EvaluationId::now_v7();
        let db = shape()
            .evaluation(first)
            .evaluation_status(EvaluationStatus::Completed)
            .branch("none")
            .into_database()
            .await;
        Self {
            ctx: make_ctx_with_database_connection(db.connection()),
            task: db.task_of(first).await,
            db,
            next_hash: AtomicU8::new(1),
        }
    }

    async fn evaluation(&self, finished: FinishedEvaluation<'_>) -> MEvaluation {
        let id = EvaluationId::now_v7();
        let mut declared = shape()
            .evaluation(id)
            .evaluation_status(finished.status)
            .evaluation_kind(finished.kind)
            .wildcard("packages.*.*")
            .branch(finished.branch)
            .commit_hash(&[finished.commit; 20])
            .evaluation_option(|evaluation| {
                evaluation.commit_was_branch_head = finished.kind == EvaluationKind::Normal;
            });
        let built = finished
            .built
            .iter()
            .map(|attr| (attr, BuildStatus::Completed));
        let failed = finished
            .failed
            .iter()
            .map(|attr| (attr, BuildStatus::FailedPermanent));
        for (attr, status) in built.chain(failed) {
            let hash = format!("{:032}", self.next_hash.fetch_add(1, Ordering::Relaxed));
            let name = attr.rsplit('.').next().unwrap_or(attr);
            declared = declared
                .derivation(&format!("{hash}-{name}-1.0.drv"))
                .pname(name)
                .output(&hash.replace('0', "a"))
                .job()
                .entry_point(attr)
                .build_status(status);
        }
        declared.insert_into(&self.db.connection()).await;
        self.db.move_evaluation_to_task(id, self.task).await;
        self.db
            .find::<EEvaluation>(id)
            .await
            .expect("the evaluation")
    }

    async fn product(
        &self,
        name: &str,
        packages: &[&str],
        tag_patterns: &[&str],
        next_release_branch: Option<&str>,
    ) -> MProduct {
        let texts = |texts: &[&str]| texts.iter().map(|text| (*text).to_owned()).collect();
        MProduct {
            id: ProductId::now_v7(),
            task: self.task,
            name: name.to_owned(),
            packages: texts(packages),
            tag_patterns: texts(tag_patterns),
            next_release_branch: next_release_branch.map(str::to_owned),
            ..Default::default()
        }
        .into_active_model()
        .insert(&self.db.connection())
        .await
        .expect("the product is inserted")
    }

    async fn gateway(&self) -> MProduct {
        self.product("gateway", &[GATEWAY], &["v*"], Some("main"))
            .await
    }

    async fn releases(&self, product: &MProduct) -> Vec<MProductRelease> {
        gradient_db::product_releases::of_products(&self.db.connection(), &[product.id])
            .await
            .expect("the releases")
    }

    async fn release(&self, product: &MProduct, version: Option<&str>) -> MProductRelease {
        self.releases(product)
            .await
            .into_iter()
            .find(|release| release.version.as_deref() == version)
            .unwrap_or_else(|| panic!("no release {version:?}"))
    }

    async fn versions(&self, product: &MProduct) -> Vec<Option<String>> {
        let releases = self.releases(product).await;
        let mut versions: Vec<_> = releases
            .into_iter()
            .map(|release| release.version)
            .collect();
        versions.sort();
        versions
    }

    async fn test_finished_evaluation_updates_releases(&self, evaluation: &MEvaluation) {
        create_product_releases_on_tag_match(&self.ctx, evaluation, evaluation.status)
            .await
            .expect("the releases of the tag");
        update_next_product_release_sbom(&self.ctx, evaluation, evaluation.status)
            .await
            .expect("the next release");
    }

    async fn sbom_evaluations(&self, build: &MEvaluation) -> Vec<MEvaluation> {
        let evaluations = self.db.rows::<EEvaluation>().await;
        evaluations
            .into_iter()
            .filter(|evaluation| {
                evaluation.kind == EvaluationKind::Sbom && evaluation.previous == Some(build.id)
            })
            .collect()
    }

    async fn end_sbom_evaluation(
        &self,
        build: &MEvaluation,
        status: EvaluationStatus,
    ) -> EvaluationId {
        let sbom = newest_sbom_evaluation(&self.db.connection(), build.id)
            .await
            .expect("the query runs")
            .expect("the SBOM evaluation exists")
            .id;
        self.db
            .execute(&format!(
                "UPDATE evaluation SET status = {} WHERE id = '{sbom}'",
                i32::from(status)
            ))
            .await;
        sbom
    }

    async fn test_stores_finished_sbom_evaluation_on_releases(
        &self,
        build: &MEvaluation,
        status: EvaluationStatus,
    ) {
        let sbom = self.end_sbom_evaluation(build, status).await;
        apply_sbom_evaluation(&self.ctx, sbom, DatabaseErrorAction::ReturnError)
            .await
            .expect("the result is stored");
    }

    async fn read(&self, build: &MEvaluation) {
        self.test_stores_finished_sbom_evaluation_on_releases(build, EvaluationStatus::Completed)
            .await;
    }

    async fn release_collection_finished_events_as_json(&self) -> Vec<Value> {
        let payloads = self
            .db
            .texts("SELECT payload::text FROM pending_delivery WHERE payload::text LIKE '%open_questions%' ORDER BY created_at, id")
            .await;
        let parse = |text: String| serde_json::from_str::<Value>(&text).expect("the event is JSON");
        payloads.into_iter().map(parse).collect()
    }

    async fn answer(&self, release: Option<ProductReleaseId>, value: &str) {
        let release = release.map_or("NULL".to_owned(), |id| format!("'{id}'"));
        self.db
            .execute(&format!(
                "INSERT INTO package_field_override \
                   (id, answer_group_id, project, release, answer_key, field, value, expected_text, created_at) \
                 SELECT gen_random_uuid(), gen_random_uuid(), t.project, {release}, 'nix:gateway', 1, '\"{value}\"', '', now() \
                 FROM task t WHERE t.id = '{}'",
                self.task
            ))
            .await;
    }

    async fn answers(&self, release: &MProductRelease) -> Vec<String> {
        self.db
            .texts(&format!(
                "SELECT value::text FROM package_field_override WHERE release = '{}' AND undone_at IS NULL ORDER BY 1",
                release.id
            ))
            .await
    }
}

fn list(patterns: &[&str]) -> Vec<String> {
    patterns
        .iter()
        .map(|pattern| (*pattern).to_owned())
        .collect()
}

#[test]
fn no_pattern_or_only_excluding_patterns_match_no_tag() {
    for (patterns, matches) in [
        (&[][..], false),
        (&["!*-rc*"], false),
        (&["v*"], true),
        (&["v*", "!*-rc*"], false),
        (&["gateway-*"], false),
    ] {
        let tag = "v2.5.0-rc1";
        assert_eq!(
            tag_matches_patterns(tag, &list(patterns)),
            matches,
            "{patterns:?}"
        );
    }
}

#[test]
fn a_trigger_has_to_build_an_example_of_every_tag_pattern() {
    let trigger = |tags: &[&str], releases_only| TriggerConfig::ReporterPush {
        branches: Vec::new(),
        tags: list(tags),
        releases_only,
        include_flake_inputs: false,
        path_filter: Default::default(),
    };
    for (patterns, triggers, builds) in [
        (
            &["gateway-cli-v*"][..],
            vec![trigger(&["v*"], false)],
            false,
        ),
        (&["gateway-cli-v*"], vec![trigger(&[], false)], true),
        (&["v*", "!*-rc*"], vec![trigger(&["v*"], true)], true),
        (&["v*", "cli-*"], vec![trigger(&["v*"], false)], false),
        (
            &["v*", "cli-*"],
            vec![trigger(&["v*"], false), trigger(&["cli-*"], true)],
            true,
        ),
        (&["v*"], Vec::new(), false),
    ] {
        assert_eq!(
            any_trigger_builds_all_tag_patterns(&list(patterns), &triggers),
            builds,
            "{patterns:?} {triggers:?}"
        );
    }
}

#[tokio::test]
async fn tag_v2_4_0_creates_release_2_4_0_for_each_matching_product() {
    let t = TestProductDatabase::new().await;
    let gateway = t.gateway().await;
    let cli = t.product("cli", &[CLI], &["*"], None).await;
    let other = t.product("other", &[GATEWAY], &["other-*"], None).await;
    let no_pattern = t.product("no pattern", &[GATEWAY], &[], None).await;
    let build = t
        .evaluation(FinishedEvaluation {
            built: &[GATEWAY, CLI],
            ..tag("refs/tags/v2.4.0", 1)
        })
        .await;
    let mut events = t.ctx.db.events.subscribe();
    t.test_finished_evaluation_updates_releases(&build).await;
    t.test_finished_evaluation_updates_releases(&build).await;

    let [sbom] = &t.sbom_evaluations(&build).await[..] else {
        panic!("one evaluation reads both packages");
    };
    assert_eq!(
        t.db.rows::<gradient_entity::sbom_evaluation_entry_point::Entity>()
            .await
            .len(),
        2
    );
    for (product, version) in [(&gateway, "2.4.0"), (&cli, "2.4.0")] {
        assert_eq!(t.versions(product).await, [Some(version.to_owned())]);
        let release = t.release(product, Some(version)).await;
        assert_eq!(release.git_tag_name.as_deref(), Some("v2.4.0"));
        assert_eq!(release.evaluation, Some(build.id));
        assert_eq!(release.sbom_evaluation, Some(sbom.id));
        assert_eq!(release.packages, product.packages);
        assert_eq!(release.failure, None);
    }
    assert!(t.releases(&other).await.is_empty());
    assert!(t.releases(&no_pattern).await.is_empty());
    let published = events.recv().await.expect("a live event");
    assert!(matches!(published.event, Event::ReleaseStateChanged(_)));
    t.db.finish().await;
}

#[tokio::test]
async fn a_release_candidate_or_a_running_or_aborted_tag_creates_nothing() {
    let t = TestProductDatabase::new().await;
    let product = t
        .product("gateway", &[GATEWAY], &["v*", "!*-rc*"], None)
        .await;
    let candidate = t.evaluation(tag("refs/tags/v2.5.0-rc1", 1)).await;
    t.test_finished_evaluation_updates_releases(&candidate)
        .await;
    for status in [EvaluationStatus::Building, EvaluationStatus::Aborted] {
        let build = t
            .evaluation(FinishedEvaluation {
                status,
                ..tag("refs/tags/v2.5.0", 1)
            })
            .await;
        t.test_finished_evaluation_updates_releases(&build).await;
    }
    assert!(t.releases(&product).await.is_empty());
    t.db.finish().await;
}

#[tokio::test]
async fn two_servers_create_the_release_of_a_tag_once() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(tag("refs/tags/v2.4.0", 1)).await;
    let run = || create_product_releases_on_tag_match(&t.ctx, &build, build.status);
    let results = futures::future::join_all([run(), run(), run(), run()]).await;
    for result in results {
        result.expect("each server succeeds");
    }
    assert_eq!(t.versions(&product).await, [Some("2.4.0".to_owned())]);
    assert_eq!(t.sbom_evaluations(&build).await.len(), 1);
    t.db.finish().await;
}

#[tokio::test]
async fn a_failed_evaluation_with_a_built_gateway_still_creates_its_release() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t
        .evaluation(FinishedEvaluation {
            status: EvaluationStatus::Failed,
            failed: &[CLI],
            ..tag("refs/tags/v2.4.0", 1)
        })
        .await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let release = t.release(&product, Some("2.4.0")).await;
    assert_eq!(release.failure, None);
    assert!(release.sbom_evaluation.is_some());
    t.db.finish().await;
}

#[tokio::test]
async fn a_tag_without_a_built_gateway_creates_a_failed_release_and_a_retry_repairs_it() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t
        .evaluation(FinishedEvaluation {
            status: EvaluationStatus::Failed,
            built: &[CLI],
            failed: &[GATEWAY],
            ..tag("refs/tags/v2.4.0", 1)
        })
        .await;
    t.test_finished_evaluation_updates_releases(&build).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let release = t.release(&product, Some("2.4.0")).await;
    assert_eq!(release.failure, Some(ReleaseReadFailure::NotBuilt));
    assert_eq!(release.error.as_deref(), Some("gateway was not built"));
    assert_eq!(release.sbom_evaluation, None);
    assert!(t.sbom_evaluations(&build).await.is_empty());
    let events = t.release_collection_finished_events_as_json().await;
    assert_eq!(events.len(), 1, "{events:?}");
    let text = events[0].to_string();
    for expected in [
        "gateway was not built",
        "\"failed\":true",
        "2.4.0",
        &release.id.to_string(),
    ] {
        assert!(text.contains(expected), "{expected} in {text}");
    }

    let retry = t
        .evaluation(FinishedEvaluation {
            kind: EvaluationKind::Retry,
            ..tag("refs/tags/v2.4.0", 1)
        })
        .await;
    t.test_finished_evaluation_updates_releases(&retry).await;
    let repaired = t.release(&product, Some("2.4.0")).await;
    assert_eq!(repaired.id, release.id);
    assert_eq!(
        (repaired.evaluation, repaired.failure),
        (Some(retry.id), None)
    );
    assert_eq!(repaired.error, None);
    t.db.finish().await;
}

#[tokio::test]
async fn a_recovery_of_a_stuck_tag_build_creates_its_release() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t
        .evaluation(FinishedEvaluation {
            kind: EvaluationKind::DrvRecovery,
            ..tag("refs/tags/v2.4.0", 1)
        })
        .await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let release = t.release(&product, Some("2.4.0")).await;
    assert_eq!(release.evaluation, Some(build.id));
    t.db.finish().await;
}

#[tokio::test]
async fn a_newer_build_of_the_tag_moves_an_unpublished_release_also_after_its_version_was_changed()
{
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let first = t.evaluation(tag("refs/tags/v2.5.0", 1)).await;
    let retry = t
        .evaluation(FinishedEvaluation {
            kind: EvaluationKind::Retry,
            ..tag("refs/tags/v2.5.0", 1)
        })
        .await;
    let moved_tag = t.evaluation(tag("refs/tags/v2.5.0", 2)).await;
    t.test_finished_evaluation_updates_releases(&first).await;
    let release = t.release(&product, Some("2.5.0")).await;
    t.db.execute("UPDATE product_release SET version = '2.5.0.1'")
        .await;

    for (build, expected) in [
        (&retry, &retry),
        (&first, &retry),
        (&moved_tag, &moved_tag),
        (&retry, &moved_tag),
    ] {
        t.test_finished_evaluation_updates_releases(build).await;
        let current = t.release(&product, Some("2.5.0.1")).await;
        assert_eq!(
            (current.id, current.evaluation),
            (release.id, Some(expected.id))
        );
        assert!(current.sbom_evaluation.is_some());
    }
    assert_eq!(t.releases(&product).await.len(), 1);
    t.db.finish().await;
}

#[tokio::test]
async fn a_newer_build_of_the_tag_leaves_a_published_release_alone() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let first = t.evaluation(tag("refs/tags/v2.5.0", 1)).await;
    t.test_finished_evaluation_updates_releases(&first).await;
    let release = t.release(&product, Some("2.5.0")).await;
    t.db.insert_released_sbom(release.id).await;
    for commit in [1, 2] {
        let next = t.evaluation(tag("refs/tags/v2.5.0", commit)).await;
        t.test_finished_evaluation_updates_releases(&next).await;
        assert_eq!(t.releases(&product).await, std::slice::from_ref(&release));
    }
    t.db.finish().await;
}

#[tokio::test]
async fn a_tag_pushed_later_is_stored_only_for_the_same_commit() {
    for (commit, tag_name) in [(1, Some("v2.5.0")), (2, None)] {
        for published in [false, true] {
            let t = TestProductDatabase::new().await;
            let product = t.gateway().await;
            let build = t.evaluation(main_commit(1)).await;
            let release =
                t.db.insert_release_for_evaluation(build.id, Some("2.5.0"))
                    .await;
            t.db.execute(&format!(
                "UPDATE product_release SET product = '{}'",
                product.id
            ))
            .await;
            if published {
                t.db.insert_released_sbom(release).await;
            }
            let tagged = t.evaluation(tag("refs/tags/v2.5.0", commit)).await;
            t.test_finished_evaluation_updates_releases(&tagged).await;
            let release = t.release(&product, Some("2.5.0")).await;
            assert_eq!(
                release.git_tag_name.as_deref(),
                tag_name,
                "{commit} {published}"
            );
            let moves = tag_name.is_some() && !published;
            let expected = if moves { tagged.id } else { build.id };
            assert_eq!(release.evaluation, Some(expected), "{commit} {published}");
            t.db.finish().await;
        }
    }
}

#[tokio::test]
async fn a_new_release_copies_the_answers_of_the_release_before_it() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let main = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&main).await;
    let next = t.release(&product, None).await;
    t.answer(Some(next.id), "MIT").await;
    t.answer(None, "Apache-2.0").await;

    let build = t.evaluation(tag("refs/tags/v2.4.0", 1)).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let release = t.release(&product, Some("2.4.0")).await;
    assert_eq!(
        t.answers(&release).await,
        ["\"MIT\""],
        "only answers of the release"
    );

    t.answer(Some(next.id), "BSD-3-Clause").await;
    let patch = t.evaluation(tag("refs/tags/v2.4.1", 2)).await;
    t.db.execute(&format!(
        "DELETE FROM package_field_override WHERE release = '{}'",
        release.id
    ))
    .await;
    t.db.execute(&format!(
        "DELETE FROM product_release WHERE id = '{}'",
        next.id
    ))
    .await;
    t.test_finished_evaluation_updates_releases(&patch).await;
    let patch = t.release(&product, Some("2.4.1")).await;
    assert!(t.answers(&patch).await.is_empty(), "copied from 2.4.0");
    t.db.finish().await;
}

#[tokio::test]
async fn copied_answers_leave_out_undone_and_replaced_ones_and_keep_their_groups() {
    let t = TestProductDatabase::new().await;
    let build = t.evaluation(main_commit(1)).await;
    let from =
        t.db.insert_release_for_evaluation(build.id, Some("1"))
            .await;
    let to =
        t.db.insert_release_for_evaluation(build.id, Some("2"))
            .await;
    for value in [
        "undone",
        "replaced",
        "newest",
        "group a",
        "group b",
        "newer was undone",
        "undone newer",
    ] {
        t.answer(Some(from), value).await;
    }
    let id = |value: &str| {
        format!("(SELECT id FROM package_field_override WHERE value::text = '\"{value}\"')")
    };
    let set = |change: String, value: &str| {
        format!("UPDATE package_field_override SET {change} WHERE value::text = '\"{value}\"'")
    };
    let group = Uuid::now_v7();
    for change in [
        set("undone_at = now()".into(), "undone"),
        set("undone_at = now()".into(), "undone newer"),
        set(format!("replaced_by = {}", id("newest")), "replaced"),
        set(
            format!("replaced_by = {}", id("undone newer")),
            "newer was undone",
        ),
        set(format!("answer_group_id = '{group}'"), "group a"),
        set(format!("answer_group_id = '{group}'"), "group b"),
    ] {
        t.db.execute(&change).await;
    }
    let [from, to] = [
        t.db.find::<EProductRelease>(from).await.expect("from"),
        t.db.find::<EProductRelease>(to).await.expect("to"),
    ];
    let db = t.db.connection();
    let tx = db.begin().await.expect("a transaction");
    copy_answers_to_new_release(&tx, &from, &to)
        .await
        .expect("the copies");
    tx.commit().await.expect("the commit");
    assert_eq!(
        t.answers(&to).await,
        [
            "\"group a\"",
            "\"group b\"",
            "\"newer was undone\"",
            "\"newest\""
        ]
    );
    let groups = t
        .db
        .texts(&format!("SELECT count(DISTINCT answer_group_id)::text FROM package_field_override WHERE release = '{}' AND answer_group_id <> '{group}' AND replaced_by IS NULL", to.id))
        .await;
    assert_eq!(
        groups,
        ["3"],
        "one new group for the two answers of one group"
    );
    t.db.finish().await;
}

#[tokio::test]
async fn a_push_to_the_branch_moves_the_next_release_and_other_builds_do_not() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let older = t.evaluation(main_commit(1)).await;
    let newer = t.evaluation(main_commit(2)).await;
    let pull_request = branch_key::pull_request(7);
    let other = [
        t.evaluation(tag(&pull_request, 3)).await,
        t.evaluation(tag("refs/heads/feature", 3)).await,
        t.evaluation(tag("refs/tags/unrelated", 3)).await,
    ];
    for build in &other {
        t.test_finished_evaluation_updates_releases(build).await;
    }
    assert!(t.releases(&product).await.is_empty());

    for build in [&newer, &older] {
        t.test_finished_evaluation_updates_releases(build).await;
        let next = t.release(&product, None).await;
        assert_eq!(next.next_release_build, Some(newer.id));
        assert_eq!(next.evaluation, None);
    }
    t.read(&newer).await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(newer.id), None)
    );
    assert!(next.sbom_evaluation.is_some());
    assert!(next.open_question_keys.is_some());

    t.test_finished_evaluation_updates_releases(&older).await;
    assert_eq!(t.release(&product, None).await, next);
    assert_eq!(t.sbom_evaluations(&older).await.len(), 0);
    assert_eq!(t.sbom_evaluations(&newer).await.len(), 1);
    assert!(
        t.release_collection_finished_events_as_json()
            .await
            .is_empty()
    );
    t.db.finish().await;
}

#[tokio::test]
async fn three_pushes_while_reading_read_only_the_newest_after_it() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let mut builds = Vec::new();
    for commit in 1..=4 {
        let build = t.evaluation(main_commit(commit)).await;
        t.test_finished_evaluation_updates_releases(&build).await;
        builds.push(build);
        let next = t.release(&product, None).await;
        assert_eq!(next.next_release_build, Some(builds[0].id));
    }
    t.read(&builds[0]).await;
    let next = t.release(&product, None).await;
    assert_eq!(
        next.evaluation,
        Some(builds[0].id),
        "shown until the newest is read"
    );
    assert_eq!(next.next_release_build, Some(builds[3].id));
    for skipped in &builds[1..3] {
        assert!(t.sbom_evaluations(skipped).await.is_empty());
    }
    t.read(&builds[3]).await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(builds[3].id), None)
    );
    t.db.finish().await;
}

#[tokio::test]
async fn a_newer_build_without_the_package_keeps_the_last_read_build_of_the_next_release() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let good = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&good).await;
    t.read(&good).await;
    let bad = t
        .evaluation(FinishedEvaluation {
            status: EvaluationStatus::Failed,
            built: &[],
            failed: &[GATEWAY],
            ..main_commit(2)
        })
        .await;
    t.test_finished_evaluation_updates_releases(&bad).await;
    t.test_finished_evaluation_updates_releases(&bad).await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(good.id), Some(bad.id))
    );
    assert_eq!(next.failure, Some(ReleaseReadFailure::NotBuilt));
    assert_eq!(next.error.as_deref(), Some("gateway was not built"));
    assert!(next.open_question_keys.is_some());
    assert!(t.sbom_evaluations(&bad).await.is_empty());

    let repaired = t.evaluation(main_commit(3)).await;
    t.test_finished_evaluation_updates_releases(&repaired).await;
    t.read(&repaired).await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(repaired.id), None)
    );
    assert_eq!((next.failure, next.error), (None, None));
    assert!(
        t.release_collection_finished_events_as_json()
            .await
            .is_empty()
    );
    t.db.finish().await;
}

#[tokio::test]
async fn a_failed_reading_of_a_newer_build_keeps_the_last_read_build_of_the_next_release() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let good = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&good).await;
    t.read(&good).await;
    let read = t.release(&product, None).await;
    let newer = t.evaluation(main_commit(2)).await;
    t.test_finished_evaluation_updates_releases(&newer).await;
    t.test_stores_finished_sbom_evaluation_on_releases(&newer, EvaluationStatus::Failed)
        .await;

    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(good.id), Some(newer.id))
    );
    assert_eq!(next.failure, Some(ReleaseReadFailure::ReadingError));
    assert_eq!(next.error.as_deref(), Some("Failed to read the packages."));
    assert_eq!(next.open_question_keys, read.open_question_keys);
    t.test_finished_evaluation_updates_releases(&newer).await;
    assert_eq!(
        t.release(&product, None).await,
        next,
        "waits for the user to try again"
    );
    assert!(
        t.release_collection_finished_events_as_json()
            .await
            .is_empty()
    );

    let db = t.db.connection();
    let entry_points = t.db.entry_point_ids_of(newer.id).await;
    gradient_db::evaluations::sbom::start_new_sbom_evaluation(&db, newer.id, &entry_points, None)
        .await
        .expect("the second reading starts");
    t.read(&newer).await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(newer.id), None)
    );
    assert_eq!((next.failure, next.error), (None, None));
    t.db.finish().await;
}

#[tokio::test]
async fn a_failed_repeated_reading_shows_the_last_older_build_that_was_read_completely() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let good = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&good).await;
    t.read(&good).await;
    let of_good = t.release(&product, None).await;
    let partly = t.evaluation(main_commit(2)).await;
    t.test_finished_evaluation_updates_releases(&partly).await;
    t.test_stores_finished_sbom_evaluation_on_releases(&partly, EvaluationStatus::Failed)
        .await;
    let shown = t.evaluation(main_commit(3)).await;
    t.test_finished_evaluation_updates_releases(&shown).await;
    t.read(&shown).await;
    let before = t.release(&product, None).await;
    assert_eq!(
        (before.evaluation, before.next_release_build),
        (Some(shown.id), None)
    );

    t.reread(&product, None)
        .await
        .expect("the packages are read again");
    t.test_stores_finished_sbom_evaluation_on_releases(&shown, EvaluationStatus::Failed)
        .await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(good.id), Some(shown.id))
    );
    assert_eq!(next.sbom_evaluation, of_good.sbom_evaluation);
    assert_eq!(next.numbers_key, of_good.numbers_key);
    assert_eq!(next.failure, Some(ReleaseReadFailure::ReadingError));
    assert_eq!(next.error.as_deref(), Some("Failed to read the packages."));
    t.test_finished_evaluation_updates_releases(&shown).await;
    assert_eq!(
        t.release(&product, None).await,
        next,
        "waits for the user to try again"
    );

    t.reread(&product, None)
        .await
        .expect("the user tries again");
    t.read(&shown).await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(shown.id), None)
    );
    assert_eq!((next.failure, next.error), (None, None));
    t.db.finish().await;
}

#[tokio::test]
async fn a_failed_repeated_reading_without_an_older_read_build_shows_the_failure() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let shown = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&shown).await;
    t.read(&shown).await;
    t.reread(&product, None)
        .await
        .expect("the packages are read again");
    t.test_stores_finished_sbom_evaluation_on_releases(&shown, EvaluationStatus::Failed)
        .await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(shown.id), None)
    );
    assert_eq!(next.failure, Some(ReleaseReadFailure::ReadingError));
    t.db.finish().await;
}

#[tokio::test]
async fn a_failed_first_reading_without_a_shown_build_shows_the_older_read_build() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let good = t.evaluation(main_commit(1)).await;
    t.test_finished_evaluation_updates_releases(&good).await;
    t.read(&good).await;
    let newer = t.evaluation(main_commit(2)).await;
    t.test_finished_evaluation_updates_releases(&newer).await;
    t.db.execute(
        "UPDATE product_release SET evaluation = NULL, sbom_evaluation = NULL, \
         open_question_keys = NULL, numbers_key = NULL",
    )
    .await;
    t.test_stores_finished_sbom_evaluation_on_releases(&newer, EvaluationStatus::Failed)
        .await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(good.id), Some(newer.id))
    );
    assert_eq!(next.failure, Some(ReleaseReadFailure::ReadingError));
    assert!(next.open_question_keys.is_some());
    t.db.finish().await;
}

#[tokio::test]
async fn a_failed_repeated_reading_keeps_a_newer_build_that_is_being_read() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let mut builds = Vec::new();
    for commit in 1..=2 {
        let build = t.evaluation(main_commit(commit)).await;
        t.test_finished_evaluation_updates_releases(&build).await;
        t.read(&build).await;
        builds.push(build);
    }
    let newest = t.evaluation(main_commit(3)).await;
    t.test_finished_evaluation_updates_releases(&newest).await;
    t.reread(&product, None)
        .await
        .expect("both builds are read again");
    t.test_stores_finished_sbom_evaluation_on_releases(&builds[1], EvaluationStatus::Failed)
        .await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.evaluation, next.next_release_build),
        (Some(builds[0].id), Some(newest.id))
    );
    assert_eq!((next.failure, next.error), (None, None));
    t.read(&newest).await;
    assert_eq!(t.release(&product, None).await.evaluation, Some(newest.id));
    t.db.finish().await;
}

#[tokio::test]
async fn the_first_reading_that_fails_stays_without_a_read_build() {
    for (status, error) in [
        (EvaluationStatus::Failed, "Failed to read the packages."),
        (
            EvaluationStatus::Aborted,
            "Reading the packages was aborted.",
        ),
    ] {
        let t = TestProductDatabase::new().await;
        let product = t.gateway().await;
        let build = t.evaluation(main_commit(1)).await;
        t.test_finished_evaluation_updates_releases(&build).await;
        t.test_stores_finished_sbom_evaluation_on_releases(&build, status)
            .await;
        let next = t.release(&product, None).await;
        assert_eq!(
            (next.evaluation, next.next_release_build),
            (None, Some(build.id))
        );
        assert_eq!(next.failure, Some(ReleaseReadFailure::ReadingError));
        assert_eq!(next.error.as_deref(), Some(error));
        t.db.finish().await;
    }
}

#[tokio::test]
async fn numbered_releases_send_one_event_for_a_build_and_one_for_each_first_failure() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let mut builds = Vec::new();
    for number in 1..=30 {
        let build = t
            .evaluation(tag(&format!("refs/tags/v1.{number}"), number))
            .await;
        t.test_finished_evaluation_updates_releases(&build).await;
        t.read(&build).await;
        t.read(&build).await;
        builds.push(build);
    }
    let events = t.release_collection_finished_events_as_json().await;
    assert_eq!(events.len(), 30);
    assert!(events[0].to_string().contains("\"failed\":false"));

    let db = t.db.connection();
    for (at, build) in builds.iter().enumerate() {
        let entry_points = t.db.entry_point_ids_of(build.id).await;
        gradient_db::evaluations::sbom::start_new_sbom_evaluation(
            &db,
            build.id,
            &entry_points,
            None,
        )
        .await
        .expect("the build is read again");
        let status = if at == 4 {
            EvaluationStatus::Failed
        } else {
            EvaluationStatus::Completed
        };
        t.test_stores_finished_sbom_evaluation_on_releases(build, status)
            .await;
        t.test_stores_finished_sbom_evaluation_on_releases(build, status)
            .await;
    }
    let events = t.release_collection_finished_events_as_json().await;
    assert_eq!(events.len(), 31, "only the failed one sends an event");
    assert!(events[30].to_string().contains("\"failed\":true"));
    let failed = t.release(&product, Some("1.5")).await;
    assert_eq!(failed.failure, Some(ReleaseReadFailure::ReadingError));
    t.db.finish().await;
}

#[tokio::test]
async fn a_failed_reading_stores_the_first_error_of_the_evaluation() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(tag("refs/tags/v1", 1)).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let sbom = t
        .end_sbom_evaluation(&build, EvaluationStatus::Failed)
        .await;
    for (level, message, second) in [
        (1, "a warning", 1),
        (0, "the flake has no outputs", 2),
        (0, "later", 3),
    ] {
        t.db.execute(&format!(
            "INSERT INTO evaluation_message (id, evaluation, level, message, created_at) \
             VALUES (gen_random_uuid(), '{sbom}', {level}, '{message}', timestamp '2026-01-01' + interval '{second} s')"
        ))
        .await;
    }
    apply_sbom_evaluation(&t.ctx, sbom, DatabaseErrorAction::ReturnError)
        .await
        .expect("the result is stored");
    let release = t.release(&product, Some("1")).await;
    assert_eq!(release.error.as_deref(), Some("the flake has no outputs"));
    assert_eq!(release.failure, Some(ReleaseReadFailure::ReadingError));
    t.db.finish().await;
}

#[tokio::test]
async fn a_project_that_cannot_read_any_file_of_the_build_gets_a_failed_release() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(tag("refs/tags/v1", 1)).await;
    let hash =
        t.db.texts("SELECT hash FROM derivation_output")
            .await
            .remove(0);
    shape()
        .evaluation(EvaluationId::now_v7())
        .cached_path(&hash, "gateway-1.0")
        .insert_into(&t.db.connection())
        .await;
    t.test_finished_evaluation_updates_releases(&build).await;
    t.read(&build).await;
    let release = t.release(&product, Some("1")).await;
    assert_eq!(release.failure, Some(ReleaseReadFailure::FilesNotReadable));
    assert_eq!(
        release.error.as_deref(),
        Some("This project cannot read the files of the build")
    );
    assert_eq!(release.open_question_keys, None);
    let events = t.release_collection_finished_events_as_json().await;
    assert_eq!(events.len(), 1);
    t.db.finish().await;
}

#[tokio::test]
async fn a_larger_evaluation_of_a_second_product_sends_no_failure_for_the_first() {
    let t = TestProductDatabase::new().await;
    let gateway = t.gateway().await;
    let build = t
        .evaluation(FinishedEvaluation {
            built: &[GATEWAY, CLI],
            ..tag("refs/tags/v1", 1)
        })
        .await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let small = t.release(&gateway, Some("1")).await.sbom_evaluation;
    let cli = t.product("cli", &[GATEWAY, CLI], &["v*"], None).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let [of_gateway, of_cli] = [
        t.release(&gateway, Some("1")).await,
        t.release(&cli, Some("1")).await,
    ];
    assert_eq!(of_gateway.sbom_evaluation, of_cli.sbom_evaluation);
    assert_ne!(of_gateway.sbom_evaluation, small);

    let small = small.expect("the first evaluation");
    apply_sbom_evaluation(&t.ctx, small, DatabaseErrorAction::ReturnError)
        .await
        .expect("nothing to store");
    assert!(
        t.release_collection_finished_events_as_json()
            .await
            .is_empty()
    );
    assert_eq!(t.release(&gateway, Some("1")).await.failure, None);
    t.read(&build).await;
    assert_eq!(
        t.release_collection_finished_events_as_json().await.len(),
        2
    );
    t.db.finish().await;
}

#[tokio::test]
async fn a_product_with_a_new_branch_takes_its_newest_finished_build() {
    let t = TestProductDatabase::new().await;
    let on_main = t.evaluation(main_commit(1)).await;
    t.evaluation(FinishedEvaluation {
        status: EvaluationStatus::Building,
        ..main_commit(2)
    })
    .await;
    let product = t.gateway().await;
    start_next_release(&t.ctx, &[product.id])
        .await
        .expect("the next release starts");
    let next = t.release(&product, None).await;
    assert_eq!(next.next_release_build, Some(on_main.id));

    let without_build = t.product("other", &[GATEWAY], &[], Some("feature/x")).await;
    start_next_release(&t.ctx, &[without_build.id])
        .await
        .expect("an empty next release");
    start_next_release(&t.ctx, &[without_build.id])
        .await
        .expect("only one");
    let next = t.releases(&without_build).await;
    assert_eq!(next.len(), 1);
    assert_eq!(
        (next[0].evaluation, next[0].next_release_build),
        (None, None)
    );
    t.db.finish().await;
}

#[tokio::test]
async fn an_evaluation_of_other_packages_is_not_read_for_the_next_release() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let full = t.evaluation(main_commit(1)).await;
    let docs_only = t
        .evaluation(FinishedEvaluation {
            built: &[],
            ..main_commit(2)
        })
        .await;
    t.db.execute(&format!(
        "UPDATE evaluation SET wildcard = 'packages.x86_64-linux.docs' WHERE id = '{}'",
        docs_only.id
    ))
    .await;
    t.test_finished_evaluation_updates_releases(&docs_only)
        .await;
    let next = t.release(&product, None).await;
    assert_eq!(
        (next.next_release_build, next.failure),
        (Some(full.id), None)
    );
    t.db.finish().await;
}

#[tokio::test]
async fn a_removed_build_during_the_reading_changes_nothing() {
    let t = TestProductDatabase::new().await;
    let product = t.gateway().await;
    let build = t.evaluation(tag("refs/tags/v1", 1)).await;
    t.test_finished_evaluation_updates_releases(&build).await;
    let sbom = t
        .end_sbom_evaluation(&build, EvaluationStatus::Completed)
        .await;
    t.db.execute(&format!(
        "UPDATE evaluation SET previous = NULL WHERE id = '{sbom}'"
    ))
    .await;
    apply_sbom_evaluation(&t.ctx, sbom, DatabaseErrorAction::ReturnError)
        .await
        .expect("no error");
    assert_eq!(
        t.release(&product, Some("1")).await.open_question_keys,
        None
    );
    apply_sbom_evaluation(
        &t.ctx,
        EvaluationId::now_v7(),
        DatabaseErrorAction::ReturnError,
    )
    .await
    .expect("no error");
    t.db.finish().await;
}
