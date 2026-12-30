/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::io::Write;
use std::sync::Arc;

use gradient_api_types::ReleaseAttachmentStatus;
use gradient_db::sbom::publish::queue_tagged_sbom_uploads;
use gradient_db::sbom::sbom_zstd::compress;
use gradient_entity::pending_delivery::{self, PendingDeliveryKind};
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_fixtures::rows;
use gradient_sources::sbom_publish::sign_unsigned_sboms;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::actions::encrypt_secret_with_file;
use crate::actions::tests::fixtures::make_ci_context_from_worker_and_web_databases;

const TAG_PATH: &str = "/api/v1/repos/acme/infra/releases/tags/v2.4.0";
const ASSETS_PATH: &str = "/api/v1/repos/acme/infra/releases/7/assets";
const PAGE: &str = "https://git.example.com/acme/infra/releases/tag/v2.4.0";

struct TestGitHostUpload {
    t: TestProductDatabase,
    git_host: MockServer,
    connection: GitHostConnectionId,
    crypt_file: tempfile::NamedTempFile,
    project: ProjectId,
    product: MProduct,
}

impl TestGitHostUpload {
    async fn new() -> Self {
        let mut t = TestProductDatabase::new().await;
        let db = t.db.connection();
        let git_host = MockServer::start().await;
        let mut crypt_file = tempfile::NamedTempFile::new().expect("a temporary file");
        crypt_file
            .write_all(b"MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=")
            .expect("the secret is written");
        let secret = crypt_file.path().display().to_string();
        t.ctx = make_ci_context_from_worker_and_web_databases(db.clone(), db.clone());
        let mut config = (*t.ctx.db.config).clone();
        config.secrets.crypt_file = secret.clone();
        t.ctx.db.config = Arc::new(config);

        let mut task = t.db.find::<ETask>(t.task).await.expect("the task");
        let connection = GitHostConnectionId::now_v7();
        MGitHostConnection {
            id: connection,
            project: Some(task.project),
            name: "gitea".into(),
            display_name: "Gitea".into(),
            git_host_type: GitHostType::Gitea,
            base_url: Some(git_host.uri()),
            access_token: Some(encrypt_secret_with_file(&secret, "s3cret").expect("a token")),
            ..Default::default()
        }
        .into_active_model()
        .insert(&db)
        .await
        .expect("the connection is stored");
        task.repository = format!("{}/acme/infra", git_host.uri());
        task.git_host_connection = Some(connection);
        let project = task.project;
        task.into_active_model()
            .reset_all()
            .update(&db)
            .await
            .expect("the task is stored");
        let mut product = t.gateway().await;
        product.attach_to_git_host_release = true;
        let product = product
            .into_active_model()
            .reset_all()
            .update(&db)
            .await
            .expect("the product is stored");
        Self {
            t,
            git_host,
            connection,
            crypt_file,
            project,
            product,
        }
    }

    async fn release_of_tag(&self) -> ProductReleaseId {
        let build = self.t.evaluation(tag("refs/tags/v2.4.0", 1)).await;
        self.t
            .test_finished_evaluation_updates_releases(&build)
            .await;
        self.t.release(&self.product, Some("2.4.0")).await.id
    }

    async fn publish(&self, release: ProductReleaseId, number: i32) -> ReleasedSbomId {
        let [cyclonedx, spdx] = files(number).map(|(_, text)| compress(text.as_bytes()).unwrap());
        let of_release = self.t.db.find::<EProductRelease>(release).await;
        let of_release = of_release.expect("the release");
        let build = of_release.evaluation.or(of_release.next_release_build);
        let build = self.t.db.find::<EEvaluation>(build.expect("a build")).await;
        let commit = build.expect("the build").commit;
        let commit = self.t.db.find::<ECommit>(commit).await.expect("the commit");
        let sbom = MReleasedSbom {
            id: ReleasedSbomId::now_v7(),
            release,
            document_version: number,
            commit_hash: commit.hash,
            build_git_tag_name: of_release.git_tag_name,
            cyclonedx,
            spdx,
            complete: true,
            ..Default::default()
        };
        let (db, row) = (self.t.db.connection(), sbom.into_active_model());
        row.insert(&db).await.expect("the files are stored").id
    }

    async fn change_release_build(
        &self,
        release: ProductReleaseId,
        commit: u8,
        new_tag: Option<&str>,
    ) -> MEvaluation {
        let branch = new_tag.map_or("refs/heads/main".to_owned(), |tag| {
            format!("refs/tags/{tag}")
        });
        let build = self.t.evaluation(tag(&branch, commit)).await;
        let new_tag = new_tag.map_or("NULL".to_owned(), |tag| format!("'{tag}'"));
        let change = format!(
            "UPDATE product_release SET git_tag_name = {new_tag}, evaluation = '{}' WHERE id = '{release}'",
            build.id
        );
        self.t.db.execute(&change).await;
        build
    }

    async fn disable_release_sbom_attach(&self) {
        let off = "UPDATE product SET attach_to_git_host_release = false";
        self.t.db.execute(off).await;
    }

    async fn send_release_created_webhook(&self, repository: &str, tag: &str) -> usize {
        let urls = [format!("https://git.example.com/{repository}.git")];
        queue_sbom_upload_after_release_created(&self.t.ctx, self.connection, &urls, tag)
            .await
            .expect("the uploads are queued")
    }

    async fn queue(&self, release: ProductReleaseId) -> Vec<ProductReleaseId> {
        let tx = self.t.db.connection().begin().await.expect("a transaction");
        let queued = queue_tagged_sbom_uploads(&tx, self.project, &[release]).await;
        tx.commit().await.expect("the commit");
        queued.expect("the uploads are queued")
    }

    async fn queued_release_ids(&self) -> Vec<String> {
        let rows = self.t.db.rows::<pending_delivery::Entity>().await;
        rows.into_iter()
            .filter(|row| row.kind == PendingDeliveryKind::UploadPublishedSboms)
            .map(|row| row.key)
            .collect()
    }

    async fn upload(&self, release: ProductReleaseId) -> anyhow::Result<()> {
        let action = UploadTemporaryErrorAction::ReturnError;
        upload_release_sbom(&self.t.ctx, release, action).await
    }

    async fn sbom(&self, id: ReleasedSbomId) -> MReleasedSbom {
        self.t.db.find::<EReleasedSbom>(id).await.expect("the SBOM")
    }

    async fn status(
        &self,
        id: ReleasedSbomId,
    ) -> (Option<ReleaseAttachmentStatus>, Option<String>) {
        let sbom = self.sbom(id).await;
        (sbom.attachment_status, sbom.attachment_message)
    }

    async fn answer_uploads(&self, answer: ResponseTemplate) {
        self.git_host.reset().await;
        self.mount_release_lookup_and_upload(answer).await;
    }

    async fn mount_release_lookup_and_upload(&self, answer: ResponseTemplate) {
        let release = json!({ "id": 7, "draft": false, "html_url": PAGE });
        for (request, answered_path, answer) in [
            (
                "GET",
                TAG_PATH,
                ResponseTemplate::new(200).set_body_json(release),
            ),
            (
                "GET",
                ASSETS_PATH,
                ResponseTemplate::new(200).set_body_json(json!([])),
            ),
            ("POST", ASSETS_PATH, answer),
        ] {
            Mock::given(method(request))
                .and(path(answered_path))
                .respond_with(answer)
                .mount(&self.git_host)
                .await;
        }
    }

    async fn accept_uploads(&self) {
        let answer = ResponseTemplate::new(201).set_body_json(json!({ "id": 1 }));
        self.answer_uploads(answer).await;
    }

    async fn uploaded_files(&self) -> Vec<(String, String)> {
        let requests = self.git_host.received_requests().await.expect("requests");
        requests
            .into_iter()
            .filter(|request| request.method.as_str() == "POST")
            .map(|request| {
                let name = request.url.query_pairs().find(|(key, _)| key == "name");
                let body = String::from_utf8(request.body.clone()).expect("a text body");
                let (_, content) = body.split_once("\r\n\r\n").expect("a multipart header");
                let (content, _) = content.split_once("\r\n--").expect("a multipart end");
                (name.expect("a name").1.into_owned(), content.to_owned())
            })
            .collect()
    }

    async fn requested_release_tags(&self) -> Vec<String> {
        let requests = self.git_host.received_requests().await.expect("requests");
        let tag = |path: &str| Some(path.split_once("/releases/tags/")?.1.to_owned());
        let paths = requests.iter().map(|request| request.url.path());
        paths.filter_map(tag).collect()
    }

    async fn use_signing_cache(&self, private_key: Option<String>) {
        let secret = self.crypt_file.path().display().to_string();
        let (generated, public_key) =
            gradient_sources::generate_signing_key(&secret).expect("a new signing key");
        let cache = MCache {
            private_key: private_key.unwrap_or(generated),
            public_key,
            ..rows::cache()
        };
        let db = self.t.db.connection();
        let signing_cache = Some(cache.id);
        let mode = CacheSubscriptionMode::WriteOnly;
        let link = rows::project_cache_link(ProjectCacheId::now_v7(), self.project, cache.id, mode);
        let manufacturer = MManufacturer {
            project: self.project,
            signing_cache,
            ..Default::default()
        };
        cache.into_active_model().insert(&db).await.expect("cache");
        link.into_active_model().insert(&db).await.expect("link");
        let manufacturer = manufacturer.into_active_model().insert(&db).await;
        manufacturer.expect("the manufacturer is stored");
    }

    async fn finish(self) {
        drop(self.t.ctx);
        self.t.db.finish().await;
    }
}

fn files(number: i32) -> [(String, String); 2] {
    let component = json!({ "name": "gateway", "version": "2.4.0" });
    let cyclonedx = json!({ "version": number, "metadata": { "component": component } });
    [
        ("gateway-2.4.0.cdx.json".into(), cyclonedx.to_string()),
        ("gateway-2.4.0.spdx.json".into(), format!("spdx {number}")),
    ]
}

#[tokio::test]
async fn a_git_host_release_created_after_publishing_gets_the_files() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let sbom = host.publish(release, 1).await;
    host.upload(release).await.expect("the failure is stored");
    let (status, message) = host.status(sbom).await;
    assert_eq!(status, Some(ReleaseAttachmentStatus::Failed));
    let message = message.expect("a message");
    assert!(message.contains("no such repository"), "{message}");

    Mock::given(method("GET"))
        .and(path("/api/v1/repos/acme/infra"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": 1 })))
        .mount(&host.git_host)
        .await;
    host.upload(release).await.expect("no release is no error");
    let no_release = (Some(ReleaseAttachmentStatus::NoRelease), None);
    assert_eq!(host.status(sbom).await, no_release);

    host.accept_uploads().await;
    for (repository, tag, queued) in [
        ("acme/infra", "v2.5.0", 0),
        ("acme/other", "v2.4.0", 0),
        ("Acme/Infra", "v2.4.0", 1),
    ] {
        assert!(host.queued_release_ids().await.is_empty());
        let answer = host.send_release_created_webhook(repository, tag).await;
        assert_eq!(answer, queued, "{repository} {tag}");
    }
    assert_eq!(host.queued_release_ids().await, [release.to_string()]);
    let waiting = (Some(ReleaseAttachmentStatus::Waiting), None);
    assert_eq!(host.status(sbom).await, waiting);

    host.upload(release).await.expect("the upload");

    let attached = (Some(ReleaseAttachmentStatus::Attached), None);
    assert_eq!(host.status(sbom).await, attached);
    assert_eq!(host.sbom(sbom).await.attachment_url.as_deref(), Some(PAGE));
    assert_eq!(host.uploaded_files().await, files(1));
    host.finish().await;
}

#[tokio::test]
async fn a_release_built_from_a_branch_has_no_attachment_status() {
    let host = TestGitHostUpload::new().await;
    let build = host.t.evaluation(main_commit(1)).await;
    host.t
        .test_finished_evaluation_updates_releases(&build)
        .await;
    let release = host.t.release(&host.product, None).await.id;
    let sbom = host.publish(release, 1).await;

    assert!(host.queue(release).await.is_empty());
    host.upload(release).await.expect("nothing to upload");

    assert_eq!(host.status(sbom).await, (None, None));
    let requests = host.git_host.received_requests().await;
    assert!(requests.expect("requests").is_empty());
    host.finish().await;
}

#[tokio::test]
async fn a_tag_pushed_after_publishing_queues_the_upload() {
    let host = TestGitHostUpload::new().await;
    let build = host.t.evaluation(main_commit(1)).await;
    host.t
        .test_finished_evaluation_updates_releases(&build)
        .await;
    let release = host.t.release(&host.product, None).await.id;
    let named = format!(
        "UPDATE product_release SET version = '2.4.0', evaluation = '{}' WHERE id = '{release}'",
        build.id
    );
    host.t.db.execute(&named).await;
    let sbom = host.publish(release, 1).await;

    assert_eq!(host.release_of_tag().await, release);

    let waiting = (Some(ReleaseAttachmentStatus::Waiting), None);
    assert_eq!(host.status(sbom).await, waiting);
    assert_eq!(host.queued_release_ids().await, [release.to_string()]);
    host.finish().await;
}

#[tokio::test]
async fn a_tag_reaches_the_sbom_of_its_commit_after_another_build_was_chosen() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    host.change_release_build(release, 1, None).await;
    let sbom = host.publish(release, 1).await;
    let chosen = host.change_release_build(release, 2, None).await;

    assert_eq!(host.release_of_tag().await, release);

    let current = host.t.release(&host.product, Some("2.4.0")).await;
    assert_eq!(current.git_tag_name, None);
    assert_eq!(current.evaluation, Some(chosen.id));
    let tagged = host.sbom(sbom).await.build_git_tag_name;
    assert_eq!(tagged.as_deref(), Some("v2.4.0"));
    let waiting = (Some(ReleaseAttachmentStatus::Waiting), None);
    assert_eq!(host.status(sbom).await, waiting);
    assert_eq!(host.queued_release_ids().await, [release.to_string()]);
    host.finish().await;
}

#[tokio::test]
async fn second_build_of_same_tag_keeps_sbom_attached_and_queues_no_upload() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let sbom = host.publish(release, 1).await;
    host.accept_uploads().await;
    host.upload(release).await.expect("the upload");
    let attached = host.sbom(sbom).await;
    assert_eq!(attached.attachment_url.as_deref(), Some(PAGE));

    assert_eq!(host.release_of_tag().await, release);

    assert_eq!(host.sbom(sbom).await, attached);
    assert!(host.queued_release_ids().await.is_empty());

    host.git_host.reset().await;
    host.upload(release).await.expect("the failure is stored");
    let failed = host.sbom(sbom).await;
    let status = failed.attachment_status;
    assert_eq!(status, Some(ReleaseAttachmentStatus::Failed));

    assert_eq!(host.release_of_tag().await, release);

    assert_eq!(host.sbom(sbom).await, failed);
    assert!(host.queued_release_ids().await.is_empty());
    host.finish().await;
}

#[tokio::test]
async fn tag_on_older_sbom_queues_no_upload_when_newest_has_another_tag() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    host.change_release_build(release, 1, None).await;
    let older = host.publish(release, 1).await;
    host.change_release_build(release, 2, Some("v2.5.0")).await;
    let newest = host.publish(release, 2).await;

    assert_eq!(host.release_of_tag().await, release);

    let tagged = host.sbom(older).await.build_git_tag_name;
    assert_eq!(tagged.as_deref(), Some("v2.4.0"));
    assert_eq!(host.status(newest).await, (None, None));
    assert!(host.queued_release_ids().await.is_empty());
    host.finish().await;
}

#[tokio::test]
async fn the_webhook_of_an_old_tag_queues_nothing_after_a_newer_sbom() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    host.publish(release, 1).await;
    host.change_release_build(release, 2, Some("v2.5.0")).await;
    let newest = host.publish(release, 2).await;

    let webhook = async |tag| host.send_release_created_webhook("acme/infra", tag).await;
    assert_eq!(webhook("v2.4.0").await, 0);
    assert_eq!(host.status(newest).await, (None, None));
    assert!(host.queued_release_ids().await.is_empty());
    assert_eq!(webhook("v2.5.0").await, 1);
    host.finish().await;
}

#[tokio::test]
async fn only_the_newest_published_sbom_waits_for_the_upload() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let first = host.publish(release, 1).await;
    host.queue(release).await;
    let second = host.publish(release, 2).await;
    host.queue(release).await;
    let waiting = (Some(ReleaseAttachmentStatus::Waiting), None);
    assert_eq!(host.status(first).await, (None, None));
    assert_eq!(host.status(second).await, waiting);

    host.accept_uploads().await;
    host.upload(release).await.expect("the upload");

    assert_eq!(host.status(first).await, (None, None));
    assert_eq!(host.uploaded_files().await, files(2));
    host.finish().await;
}

#[tokio::test]
async fn nothing_is_uploaded_while_the_switch_of_the_product_is_off() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let sbom = host.publish(release, 1).await;
    host.queue(release).await;
    host.disable_release_sbom_attach().await;

    assert!(host.queue(release).await.is_empty());
    host.upload(release).await.expect("nothing to upload");

    assert_eq!(host.status(sbom).await, (None, None));
    let requests = host.git_host.received_requests().await;
    assert!(requests.expect("requests").is_empty());
    host.finish().await;
}

#[tokio::test]
async fn a_host_error_is_tried_again_and_the_last_try_stores_the_failure() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let sbom = host.publish(release, 1).await;
    let answer = ResponseTemplate::new(502).set_body_string("s3cret page of a proxy");
    host.answer_uploads(answer).await;

    let error = host.upload(release).await.expect_err("a temporary error");
    let (status, message) = host.status(sbom).await;
    assert_eq!(status, Some(ReleaseAttachmentStatus::Waiting));
    assert!(message.is_some_and(|message| message.contains("502")));
    assert!(!format!("{error:#}").contains("s3cret"), "{error:#}");

    let last_try = UploadTemporaryErrorAction::StoreFailure;
    let stored = upload_release_sbom(&host.t.ctx, release, last_try).await;
    stored.expect("the failure is stored");
    let (status, _) = host.status(sbom).await;
    assert_eq!(status, Some(ReleaseAttachmentStatus::Failed));
    host.finish().await;
}

#[tokio::test]
async fn a_missing_permission_is_stored_without_another_try() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let sbom = host.publish(release, 1).await;
    host.answer_uploads(ResponseTemplate::new(403)).await;

    host.upload(release).await.expect("the failure is stored");

    let (status, message) = host.status(sbom).await;
    assert_eq!(status, Some(ReleaseAttachmentStatus::Failed));
    let message = message.expect("a message");
    assert!(message.contains("write:repository"), "{message}");
    host.finish().await;
}

#[tokio::test]
async fn a_repository_without_a_grant_gets_no_request() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let sbom = host.publish(release, 1).await;
    host.accept_uploads().await;
    let instance_wide = "UPDATE git_host_connection SET project = NULL";
    host.t.db.execute(instance_wide).await;

    host.upload(release).await.expect("the refusal is stored");

    let (status, message) = host.status(sbom).await;
    assert_eq!(status, Some(ReleaseAttachmentStatus::Failed));
    let message = message.expect("a message");
    assert!(
        message.contains("no grant for this repository"),
        "{message}"
    );
    assert!(host.uploaded_files().await.is_empty());
    host.finish().await;
}

#[tokio::test]
async fn files_get_their_signature_before_the_upload() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let sbom = host.publish(release, 1).await;
    host.accept_uploads().await;
    host.use_signing_cache(None).await;

    host.upload(release).await.expect("the files are signed");

    assert!(host.uploaded_files().await.is_empty());
    assert_eq!(host.queued_release_ids().await, [release.to_string()]);
    let waiting = (Some(ReleaseAttachmentStatus::Waiting), None);
    assert_eq!(host.status(sbom).await, waiting);

    host.upload(release).await.expect("the upload");

    let signed = host.sbom(sbom).await;
    let signatures = [signed.cyclonedx_signature, signed.spdx_signature];
    let mut expected = Vec::new();
    for ((name, content), signature) in files(1).into_iter().zip(signatures) {
        let signature = signature.expect("a signature");
        expected.extend([(name.clone(), content), (format!("{name}.sig"), signature)]);
    }
    assert_eq!(host.uploaded_files().await, expected);
    host.finish().await;
}

#[tokio::test]
async fn only_the_last_try_uploads_files_without_a_signature() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let sbom = host.publish(release, 1).await;
    host.accept_uploads().await;
    host.use_signing_cache(Some("not a key".into())).await;

    host.upload(release).await.expect_err("no signature yet");

    let (status, message) = host.status(sbom).await;
    assert_eq!(status, Some(ReleaseAttachmentStatus::Waiting));
    let message = message.expect("a message");
    assert!(message.contains("signature"), "{message}");
    assert!(host.uploaded_files().await.is_empty());

    let last_try = UploadTemporaryErrorAction::StoreFailure;
    let uploaded = upload_release_sbom(&host.t.ctx, release, last_try).await;
    uploaded.expect("the upload");
    assert_eq!(host.uploaded_files().await, files(1));
    let attached = (Some(ReleaseAttachmentStatus::Attached), None);
    assert_eq!(host.status(sbom).await, attached);
    host.finish().await;
}

#[tokio::test]
async fn an_sbom_goes_only_to_the_release_of_its_own_tag_after_the_build_changed() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let sbom = host.publish(release, 1).await;
    host.answer_uploads(ResponseTemplate::new(502)).await;
    host.queue(release).await;
    host.upload(release).await.expect_err("a temporary error");
    host.change_release_build(release, 2, Some("v2.5.0")).await;

    host.accept_uploads().await;
    host.upload(release).await.expect("the retry");
    assert_eq!(host.requested_release_tags().await, ["v2.4.0"]);

    let webhook = async |tag| host.send_release_created_webhook("acme/infra", tag).await;
    assert_eq!(webhook("v2.5.0").await, 0);
    assert_eq!(webhook("v2.4.0").await, 1);

    host.accept_uploads().await;
    host.use_signing_cache(None).await;
    let signed = sign_unsigned_sboms(&host.t.ctx.db, host.project).await;
    signed.expect("the files are signed");
    assert_eq!(host.queued_release_ids().await, [release.to_string()]);
    host.upload(release).await.expect("the signed files");
    assert_eq!(host.requested_release_tags().await, ["v2.4.0"]);
    let attached = (Some(ReleaseAttachmentStatus::Attached), None);
    assert_eq!(host.status(sbom).await, attached);
    host.finish().await;
}

#[tokio::test]
async fn an_sbom_of_a_build_without_a_tag_stays_off_the_release_of_a_later_tagged_build() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    host.change_release_build(release, 1, None).await;
    let sbom = host.publish(release, 1).await;
    host.change_release_build(release, 2, None).await;

    let tagged = host.t.evaluation(tag("refs/tags/v2.4.0", 2)).await;
    host.t
        .test_finished_evaluation_updates_releases(&tagged)
        .await;

    let current = host.t.release(&host.product, Some("2.4.0")).await;
    assert_eq!(current.git_tag_name.as_deref(), Some("v2.4.0"));
    let webhook = host.send_release_created_webhook("acme/infra", "v2.4.0");
    assert_eq!(webhook.await, 0);
    host.upload(release).await.expect("nothing to upload");
    assert_eq!(host.status(sbom).await, (None, None));
    assert!(host.queued_release_ids().await.is_empty());
    assert!(host.requested_release_tags().await.is_empty());

    let update = host.publish(release, 2).await;
    assert_eq!(host.queue(release).await, [release]);
    let waiting = (Some(ReleaseAttachmentStatus::Waiting), None);
    assert_eq!(host.status(update).await, waiting);
    host.finish().await;
}

#[tokio::test]
async fn a_newer_sbom_without_an_upload_ends_the_waiting_of_the_older_one() {
    for has_tag in [true, false] {
        let host = TestGitHostUpload::new().await;
        let release = host.release_of_tag().await;
        let first = host.publish(release, 1).await;
        host.queue(release).await;
        if has_tag {
            host.disable_release_sbom_attach().await;
        } else {
            host.change_release_build(release, 2, None).await;
        }

        let second = host.publish(release, 2).await;
        assert!(host.queue(release).await.is_empty());

        for sbom in [first, second] {
            assert_eq!(host.status(sbom).await, (None, None), "tag: {has_tag}");
        }
        host.finish().await;
    }
}

#[tokio::test]
async fn a_late_signature_ends_the_waiting_after_the_switch_is_off() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let sbom = host.publish(release, 1).await;
    host.queue(release).await;
    host.use_signing_cache(None).await;
    host.disable_release_sbom_attach().await;

    let signed = sign_unsigned_sboms(&host.t.ctx.db, host.project).await;
    signed.expect("the files are signed");

    assert!(host.sbom(sbom).await.public_key.is_some());
    assert_eq!(host.status(sbom).await, (None, None));
    host.finish().await;
}

#[tokio::test]
async fn an_upload_without_anything_to_attach_ends_the_waiting_of_every_sbom() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let first = host.publish(release, 1).await;
    host.queue(release).await;
    let second = host.publish(release, 2).await;
    host.disable_release_sbom_attach().await;

    host.upload(release).await.expect("nothing to upload");

    for sbom in [first, second] {
        assert_eq!(host.status(sbom).await, (None, None));
    }
    host.finish().await;
}

#[tokio::test]
async fn a_removed_connection_ends_the_waiting_with_a_failure() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let sbom = host.publish(release, 1).await;
    host.queue(release).await;
    let removed = "UPDATE task SET git_host_connection = NULL; DELETE FROM git_host_connection";
    host.t.db.execute(removed).await;

    host.upload(release).await.expect("the failure is stored");

    let (status, message) = host.status(sbom).await;
    assert_eq!(status, Some(ReleaseAttachmentStatus::Failed));
    assert!(message.is_some());
    host.finish().await;
}

#[tokio::test]
async fn an_upload_deletes_signature_files_only_after_a_signed_sbom() {
    let host = TestGitHostUpload::new().await;
    let release = host.release_of_tag().await;
    let first = host.publish(release, 1).await;
    let signature_path = format!("{ASSETS_PATH}/9");
    let deletes = async |product: &str| {
        let signature = format!("{product}-2.4.0.cdx.json.sig");
        let attached_signature = json!([{ "id": 9, "name": signature }]);
        host.git_host.reset().await;
        for (request, answered_path, answer) in [
            (
                "GET",
                ASSETS_PATH,
                ResponseTemplate::new(200).set_body_json(&attached_signature),
            ),
            (
                "DELETE",
                signature_path.as_str(),
                ResponseTemplate::new(204),
            ),
        ] {
            Mock::given(method(request))
                .and(path(answered_path))
                .respond_with(answer)
                .with_priority(1)
                .mount(&host.git_host)
                .await;
        }
        host.mount_release_lookup_and_upload(
            ResponseTemplate::new(201).set_body_json(json!({ "id": 1 })),
        )
        .await;
        host.upload(release).await.expect("the upload");
        let requests = host.git_host.received_requests().await.expect("requests");
        let is_delete = |request: &&wiremock::Request| request.method.as_str() == "DELETE";
        requests.iter().filter(is_delete).count()
    };

    let of_other_people = "the file belongs to other people";
    assert_eq!(deletes("gateway").await, 0, "{of_other_people}");

    host.publish(release, 2).await;
    host.t
        .db
        .execute(&format!(
            "UPDATE released_sbom SET public_key = 'key' WHERE id = '{first}'"
        ))
        .await;
    assert_eq!(deletes("gateway").await, 1);

    let renamed = "UPDATE product SET name = 'edge'";
    host.t.db.execute(renamed).await;
    assert_eq!(deletes("edge").await, 0, "{of_other_people}");
    host.finish().await;
}
