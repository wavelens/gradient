/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::io::Write;
use std::sync::Arc;

use gradient_ci::abort::{AbortKind, abort_evaluation};
use gradient_db::deliveries::pending::PendingDelivery;
use gradient_db::deliveries::release_sbom::enqueue_sign_release_sboms;
use gradient_db::sbom::publish::queue_tagged_sbom_uploads;
use gradient_db::sbom::sbom_zstd::compress;
use gradient_db::status::{
    EvaluationAbortReasonWithUserIdAndReplacementId, update_evaluation_status,
};
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationKind;
use gradient_entity::pending_delivery;
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_entity::released_sbom::ReleaseAttachmentStatus;
use gradient_entity::webhook::WebhookScope;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_fixtures::shape::shape;
use gradient_types::events::release::CollectionFinished;
use sea_orm::ActiveValue::Set;
use sea_orm::{ActiveModelTrait, IntoActiveModel, TransactionTrait};
use serde_json::json;

use super::*;

const GATEWAY: &str = "packages.x86_64-linux.gateway";

struct PendingDeliveryTest {
    db: TestDatabase,
    ctx: Arc<EffectsCtx>,
    evaluation: EvaluationId,
    task: TaskId,
    project: ProjectId,
}

impl PendingDeliveryTest {
    async fn new() -> Self {
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Completed)
            .wildcard("packages.*.*")
            .branch("refs/tags/v2.4.0")
            .commit_hash(&[7; 20])
            .derivation(&format!("{:032}-gateway-2.4.0.drv", 1))
            .pname("gateway")
            .output(&"a".repeat(32))
            .job()
            .entry_point(GATEWAY)
            .build_status(BuildStatus::Completed)
            .into_database()
            .await;
        let state = gradient_test_support::state::TestState::new()
            .worker_db(db.connection())
            .build();
        let scheduler = gradient_scheduler::Scheduler::new(Arc::clone(&state));
        Self {
            ctx: EffectsCtx::new(state.ci(), Arc::new(scheduler)),
            task: db.task_of(evaluation).await,
            project: db.project_of(evaluation).await,
            evaluation,
            db,
        }
    }

    async fn insert<M>(&self, row: M)
    where
        M: IntoActiveModel<<M::Entity as EntityTrait>::ActiveModel> + sea_orm::ModelTrait,
        <M::Entity as EntityTrait>::ActiveModel:
            ActiveModelTrait<Entity = M::Entity> + sea_orm::ActiveModelBehavior + Send,
        <M::Entity as EntityTrait>::Model: IntoActiveModel<<M::Entity as EntityTrait>::ActiveModel>,
    {
        row.into_active_model()
            .insert(&self.db.connection())
            .await
            .expect("the row is stored");
    }

    async fn insert_product(&self) {
        self.insert(MProduct {
            id: ProductId::now_v7(),
            task: self.task,
            name: "gateway".into(),
            packages: vec![GATEWAY.into()],
            tag_patterns: vec!["v*".into()],
            next_release_branch: Some("main".into()),
            ..Default::default()
        })
        .await;
    }

    async fn insert_event(&self, event: impl Into<Event>) {
        self.insert(pending_delivery::Model {
            id: PendingDeliveryId::now_v7(),
            kind: PendingDeliveryKind::Event,
            key: PendingDeliveryId::now_v7().to_string(),
            payload: serde_json::to_value(event.into()).expect("the event is JSON"),
            ..Default::default()
        })
        .await;
    }

    async fn insert_finished_evaluation_event(&self) {
        self.insert_event(evaluation::Reported {
            evaluation_id: self.evaluation,
            status: i16::try_from(i32::from(EvaluationStatus::Completed)).unwrap(),
            task: Some(self.task),
            project: Some(self.project),
            ..Default::default()
        })
        .await;
    }

    async fn undelivered(&self, kind: PendingDeliveryKind) -> Vec<pending_delivery::Model> {
        let rows = self.db.rows::<pending_delivery::Entity>().await;
        rows.into_iter()
            .filter(|row| row.kind == kind && row.delivered_at.is_none())
            .collect()
    }

    async fn consume_undelivered_rows_of_kind(&self, kind: PendingDeliveryKind) -> Vec<Outcome> {
        let mut outcomes = Vec::new();
        for row in self.undelivered(kind).await {
            let row = PendingDelivery {
                id: row.id,
                kind: row.kind,
                key: row.key,
                payload: row.payload,
                attempts: row.attempts,
                revision: row.revision,
            };
            let work = ConsumedDeliveryWork::SinglePendingDelivery(row);
            let consumed = consume_delivery_job_with_row_outcomes(&self.ctx, work).await;
            outcomes.extend(consumed.into_iter().map(|(_, outcome)| outcome));
        }
        outcomes
    }

    async fn releases(&self) -> Vec<MProductRelease> {
        self.db.rows::<EProductRelease>().await
    }

    async fn finish(self) {
        drop(self.ctx);
        self.db.finish().await;
    }
}

fn failed_release(test: &PendingDeliveryTest) -> CollectionFinished {
    CollectionFinished {
        release: ProductReleaseId::now_v7(),
        product: ProductId::now_v7(),
        version: Some("2.4.0".into()),
        project: test.project,
        task: test.task,
        link: "https://gradient.example.com/project/acme/task/web/releases/1".into(),
        open_questions: 0,
        open_questions_can_change: false,
        all_packages_known: false,
        failed: true,
        error: Some("gateway was not built".into()),
    }
}

#[tokio::test]
async fn a_mail_action_of_the_task_gets_a_delivery_for_a_finished_release() {
    let test = PendingDeliveryTest::new().await;
    let action = TaskActionId::now_v7();
    for (id, events) in [
        (action, json!(["release.collection_finished"])),
        (TaskActionId::now_v7(), json!(["build.completed"])),
    ] {
        test.insert(MTaskAction {
            id,
            task: test.task,
            name: id.to_string(),
            action_type: ActionType::SendMail,
            config: json!({}),
            events,
            active: true,
            ..Default::default()
        })
        .await;
    }
    test.insert_event(failed_release(&test)).await;

    let outcomes = test
        .consume_undelivered_rows_of_kind(PendingDeliveryKind::Event)
        .await;

    assert_eq!(outcomes, [Outcome::Delivered]);
    let deliveries = test.undelivered(PendingDeliveryKind::ActionDelivery).await;
    let [delivery] = &deliveries[..] else {
        panic!("one delivery: {deliveries:?}");
    };
    assert_eq!(delivery.payload["action"], json!(action));
    test.finish().await;
}

#[tokio::test]
async fn a_project_webhook_gets_project_link_and_error() {
    let test = PendingDeliveryTest::new().await;
    test.insert(MWebhook {
        id: WebhookId::now_v7(),
        scope: WebhookScope::Project,
        project: Some(test.project),
        name: "releases".into(),
        url: "https://example.com/hook".into(),
        events: json!(["release.collection_finished"]),
        active: true,
        ..Default::default()
    })
    .await;
    let event = failed_release(&test);
    test.insert_event(event.clone()).await;

    test.consume_undelivered_rows_of_kind(PendingDeliveryKind::Event)
        .await;

    let deliveries = test.undelivered(PendingDeliveryKind::WebhookDelivery).await;
    let [delivery] = &deliveries[..] else {
        panic!("one delivery: {deliveries:?}");
    };
    let sent = delivery.payload["envelope"].to_string();
    for text in [
        test.project.to_string(),
        event.link,
        "gateway was not built".to_owned(),
    ] {
        assert!(sent.contains(&text), "{text} is missing in {sent}");
    }
    test.finish().await;
}

#[tokio::test]
async fn only_a_finished_evaluation_of_a_task_with_products_plans_releases() {
    let test = PendingDeliveryTest::new().await;
    test.insert_finished_evaluation_event().await;
    test.consume_undelivered_rows_of_kind(PendingDeliveryKind::Event)
        .await;
    assert_eq!(
        test.undelivered(PendingDeliveryKind::CreateReleases).await,
        []
    );

    test.insert_product().await;
    let reported = |status: EvaluationStatus, created| evaluation::Reported {
        evaluation_id: test.evaluation,
        status: i16::try_from(i32::from(status)).unwrap(),
        task: Some(test.task),
        project: Some(test.project),
        created,
        ..Default::default()
    };
    for (event, planned) in [
        (reported(EvaluationStatus::Completed, false), true),
        (reported(EvaluationStatus::Failed, false), true),
        (reported(EvaluationStatus::Completed, true), false),
        (reported(EvaluationStatus::Aborted, false), false),
        (reported(EvaluationStatus::Building, false), false),
    ] {
        let delivery = plan_release_delivery(&test.ctx.ci(), &event)
            .await
            .expect("the plan");
        assert_eq!(delivery.is_some(), planned, "{event:?}");
    }
    test.finish().await;
}

#[tokio::test]
async fn a_database_error_is_tried_again_and_creates_the_release_once() {
    let test = PendingDeliveryTest::new().await;
    test.insert_product().await;
    test.insert_finished_evaluation_event().await;
    test.consume_undelivered_rows_of_kind(PendingDeliveryKind::Event)
        .await;

    test.db
        .execute("ALTER TABLE product_release RENAME TO unavailable_release")
        .await;
    let failed = test
        .consume_undelivered_rows_of_kind(PendingDeliveryKind::CreateReleases)
        .await;
    test.db
        .execute("ALTER TABLE unavailable_release RENAME TO product_release")
        .await;
    assert!(matches!(&failed[..], [Outcome::Retry(_)]), "{failed:?}");
    assert_eq!(test.releases().await, []);

    for _ in 0..2 {
        let outcomes = test
            .consume_undelivered_rows_of_kind(PendingDeliveryKind::CreateReleases)
            .await;
        assert_eq!(outcomes, [Outcome::Delivered]);
    }
    let releases = test.releases().await;
    let [release] = &releases[..] else {
        panic!("one release: {releases:?}");
    };
    assert_eq!(release.version.as_deref(), Some("2.4.0"));
    test.finish().await;
}

async fn release_with_running_sbom_evaluation() -> (PendingDeliveryTest, MEvaluation) {
    let test = PendingDeliveryTest::new().await;
    test.insert_product().await;
    test.insert_finished_evaluation_event().await;
    test.consume_undelivered_rows_of_kind(PendingDeliveryKind::Event)
        .await;
    test.consume_undelivered_rows_of_kind(PendingDeliveryKind::CreateReleases)
        .await;
    let evaluations = test.db.rows::<EEvaluation>().await;
    let sbom = evaluations
        .into_iter()
        .find(|evaluation| evaluation.kind == EvaluationKind::Sbom)
        .expect("the SBOM evaluation");
    (test, sbom)
}

async fn stored_row_alone_finishes_the_release(end: EvaluationStatus) {
    let (test, sbom) = release_with_running_sbom_evaluation().await;
    test.db
        .execute(&format!(
            "UPDATE product_release SET version = NULL, git_tag_name = NULL, \
               next_release_build = evaluation, evaluation = NULL, sbom_evaluation = NULL; \
             UPDATE pending_delivery SET delivered_at = now(); \
             UPDATE evaluation SET status = {} WHERE id = '{}'",
            i32::from(EvaluationStatus::Building),
            sbom.id,
        ))
        .await;

    let context = &test.ctx.ci().db;
    if end == EvaluationStatus::Aborted {
        abort_evaluation(
            &context.worker_db,
            &context.events,
            sbom.id,
            AbortKind::Soft,
            EvaluationAbortReasonWithUserIdAndReplacementId::by_user(None),
        )
        .await
        .expect("the abort runs");
    } else {
        update_evaluation_status(context, sbom, end)
            .await
            .expect("the status is stored");
    }
    assert!(test.releases().await[0].evaluation.is_none());

    let outcomes = test
        .consume_undelivered_rows_of_kind(PendingDeliveryKind::FinishReleaseSbom)
        .await;

    assert_eq!(outcomes, [Outcome::Delivered]);
    let release = test.releases().await.remove(0);
    if end == EvaluationStatus::Completed {
        assert_eq!(release.evaluation, Some(test.evaluation));
        assert_eq!(release.next_release_build, None);
        assert!(release.open_question_keys.is_some());
    } else {
        assert_eq!(release.next_release_build, Some(test.evaluation));
        assert!(release.failure.is_some());
    }
    test.finish().await;
}

#[tokio::test]
async fn a_queued_row_signs_the_published_sboms_of_the_project() {
    let mut test = PendingDeliveryTest::new().await;
    let mut secret = tempfile::NamedTempFile::new().expect("a temporary file");
    let key = "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=";
    secret
        .write_all(key.as_bytes())
        .expect("the secret is written");
    let secret = secret.path().display().to_string();
    let path = secret.clone();
    let state = gradient_test_support::state::TestState::new()
        .worker_db(test.db.connection())
        .config(move |config| config.secrets.crypt_file = path)
        .build();
    let scheduler = gradient_scheduler::Scheduler::new(Arc::clone(&state));
    test.ctx = EffectsCtx::new(state.ci(), Arc::new(scheduler));
    let (private_key, public_key) =
        gradient_sources::generate_signing_key(&secret).expect("a new signing key");
    let cache = MCache {
        private_key,
        public_key: public_key.clone(),
        ..rows::cache()
    };
    let (project, signing_cache) = (test.project, Some(cache.id));
    let link = rows::project_cache_link(
        ProjectCacheId::now_v7(),
        project,
        cache.id,
        CacheSubscriptionMode::WriteOnly,
    );
    test.insert(cache).await;
    test.insert(link).await;
    test.insert(MManufacturer {
        project,
        signing_cache,
        ..Default::default()
    })
    .await;
    let release = test
        .db
        .insert_release_for_evaluation(test.evaluation, Some("1.0"))
        .await;
    let sbom = test.db.insert_released_sbom(release).await;
    let stored = compress(b"{}").expect("compressed bytes");
    EReleasedSbom::update(AReleasedSbom {
        id: Set(sbom),
        cyclonedx: Set(stored.clone()),
        spdx: Set(stored),
        ..Default::default()
    })
    .exec(&test.db.connection())
    .await
    .expect("the files are stored");
    enqueue_sign_release_sboms(&test.db.connection(), project)
        .await
        .expect("the row is queued");

    let outcomes = test
        .consume_undelivered_rows_of_kind(PendingDeliveryKind::SignPublishedSboms)
        .await;

    assert_eq!(outcomes, [Outcome::Delivered]);
    let signed = test.db.rows::<EReleasedSbom>().await.remove(0);
    assert_eq!(signed.document_version, 1);
    assert!(
        signed
            .public_key
            .is_some_and(|key| key.ends_with(&public_key))
    );
    assert!(signed.cyclonedx_signature.is_some());
    assert_eq!(signed.cyclonedx_signature, signed.spdx_signature);
    test.finish().await;
}

#[tokio::test]
async fn a_server_stop_after_the_terminal_status_still_finishes_the_release_and_moves_the_next_one()
{
    stored_row_alone_finishes_the_release(EvaluationStatus::Completed).await;
}

#[tokio::test]
async fn the_same_for_an_aborted_evaluation() {
    stored_row_alone_finishes_the_release(EvaluationStatus::Aborted).await;
}

#[tokio::test]
async fn the_last_try_stores_a_database_error_on_the_release() {
    let (test, sbom) = release_with_running_sbom_evaluation().await;
    let sql = format!(
        "UPDATE evaluation SET status = {} WHERE id = '{}'; \
         ALTER TABLE package_field_override RENAME TO unavailable_override",
        i32::from(EvaluationStatus::Completed),
        sbom.id,
    );
    test.db.execute(&sql).await;
    let connection = test.db.connection();
    gradient_db::deliveries::release_sbom::enqueue_finish_release_sbom(&connection, sbom.id)
        .await
        .expect("the delivery is stored");

    let kind = PendingDeliveryKind::FinishReleaseSbom;
    let outcomes = test.consume_undelivered_rows_of_kind(kind).await;
    assert!(matches!(&outcomes[..], [Outcome::Retry(_)]), "{outcomes:?}");
    assert_eq!(test.releases().await[0].failure, None);

    test.db
        .execute(
            "UPDATE pending_delivery SET attempts = 90, \
               first_failed_at = (now() AT TIME ZONE 'UTC') - interval '23 hours 50 minutes'",
        )
        .await;
    let outcomes = test.consume_undelivered_rows_of_kind(kind).await;
    assert_eq!(outcomes, [Outcome::Delivered]);
    let release = test.releases().await.remove(0);
    assert_eq!(release.failure, Some(ReleaseReadFailure::ReadingError));
    assert!(release.error.is_some());
    test.finish().await;
}

#[tokio::test]
async fn the_last_try_of_an_upload_shows_the_failure_on_the_published_sbom() {
    let test = PendingDeliveryTest::new().await;
    let release = test
        .db
        .insert_release_for_evaluation(test.evaluation, Some("2.4.0"))
        .await;
    let sbom = test.db.insert_released_sbom(release).await;
    let stored = compress(b"{}").expect("compressed bytes");
    let db = test.db.connection();
    EReleasedSbom::update(AReleasedSbom {
        id: Set(sbom),
        cyclonedx: Set(stored.clone()),
        spdx: Set(stored),
        ..Default::default()
    })
    .exec(&db)
    .await
    .expect("the files are stored");
    let tagged = "UPDATE product SET attach_to_git_host_release = true; \
                  UPDATE released_sbom SET build_git_tag_name = 'v2.4.0'";
    test.db.execute(tagged).await;
    let unreachable = "http://127.0.0.1:1";
    let connection = MGitHostConnection {
        id: GitHostConnectionId::now_v7(),
        project: Some(test.project),
        name: "gitea".into(),
        display_name: "Gitea".into(),
        git_host_type: GitHostType::Gitea,
        base_url: Some(unreachable.into()),
        ..Default::default()
    };
    let used = format!(
        "UPDATE task SET git_host_connection = '{}', repository = '{unreachable}/acme/infra'",
        connection.id
    );
    test.insert(connection).await;
    test.db.execute(&used).await;
    let tx = db.begin().await.expect("a transaction");
    let queued = queue_tagged_sbom_uploads(&tx, test.project, &[release]).await;
    tx.commit().await.expect("the commit");
    assert_eq!(queued.expect("the upload is queued"), [release]);

    let kind = PendingDeliveryKind::UploadPublishedSboms;
    let outcomes = test.consume_undelivered_rows_of_kind(kind).await;
    assert!(matches!(&outcomes[..], [Outcome::Retry(_)]), "{outcomes:?}");
    let waiting = test.db.rows::<EReleasedSbom>().await.remove(0);
    assert_eq!(
        waiting.attachment_status,
        Some(ReleaseAttachmentStatus::Waiting)
    );
    assert!(waiting.attachment_message.is_some());

    test.db
        .execute(
            "UPDATE pending_delivery SET attempts = 90, \
               first_failed_at = (now() AT TIME ZONE 'UTC') - interval '23 hours 50 minutes'",
        )
        .await;
    let outcomes = test.consume_undelivered_rows_of_kind(kind).await;
    assert_eq!(outcomes, [Outcome::Delivered]);
    let failed = test.db.rows::<EReleasedSbom>().await.remove(0);
    assert_eq!(
        failed.attachment_status,
        Some(ReleaseAttachmentStatus::Failed)
    );
    assert_eq!(failed.attachment_message, waiting.attachment_message);
    test.finish().await;
}
