/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum_test::TestResponse;
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_compact::{PublicKey, Signature};
use gradient_api_types::{HashAlgorithm, SeenRelease};
use gradient_core::ServerState;
use gradient_db::products::lock_project_rows;
use gradient_db::sbom::SbomComparisonPermit;
use gradient_db::sbom::publish::lock_project_product_release_rows;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_sbom_wasm::ReleaseReadGuard;
use gradient_sources::sbom_publish::{
    CannotPublishReason, freeze_release_sbom, sign_unsigned_sboms,
};
use gradient_types::consts::BASE_ROLE_VIEW_ID;
use gradient_types::permissions::Permission;
use sea_orm::ActiveValue::Set;
use sea_orm::{ConnectionTrait, EntityTrait, TransactionTrait};
use tempfile::NamedTempFile;
use tokio::time::timeout;

use super::super::releases::{insert, refused};
use super::PARSE_LIBACME_2_1_WASM;
use super::page::{complete_sbom_evaluation, wasm_with_never_ending_lock_parse};
use super::task_move::TaskMove;
use super::*;

mod public_customer_page_downloads;

async fn start_app_with_signing_key_file() -> (SbomApp, NamedTempFile) {
    let mut file = NamedTempFile::new().expect("a temporary file");
    let secret = STANDARD.encode([7; 64]);
    file.write_all(secret.as_bytes())
        .expect("the secret is written");
    let path = file.path().display().to_string();
    let app =
        SbomApp::with_state(|state| state.config(move |config| config.secrets.crypt_file = path));
    let app = app.await;
    app.wait_for_packages_and_set_manufacturer().await;
    (app, file)
}

fn verify_ed25519_signature(public_key: &str, signature: &Value, bytes: &[u8]) -> bool {
    let signature = signature.as_str().expect("a signature");
    let (key_name, key) = public_key.split_once(':').expect("a key with its name");
    let (name, signature) = signature.split_once(':').expect("a signature with a name");
    assert_eq!(name, key_name);
    let decode = |text: &str| STANDARD.decode(text).expect("base64");
    let key = PublicKey::from_slice(&decode(key)).expect("an Ed25519 key");
    let signature = Signature::from_slice(&decode(signature)).expect("an Ed25519 signature");
    key.verify(bytes, &signature).is_ok()
}

fn json_of(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).expect("the file is JSON")
}

impl SbomApp {
    async fn with_publishable_sbom() -> Self {
        let app = Self::new().await;
        let reader = app
            .reader_body_from_wat("Acme program", "acme.lock", PARSE_LIBACME_2_1_WASM)
            .await;
        success(
            app.app
                .post(&app.project_path("lock-file-parsers"), reader)
                .await,
        );
        app.wait_for_packages_and_set_manufacturer().await;
        app
    }

    pub(super) async fn wait_for_packages_and_set_manufacturer(&self) {
        self.app
            .db
            .execute("UPDATE evaluation SET status = 5")
            .await;
        let body = json!({ "name": "Acme GmbH", "contact": "info@example.com" });
        success(self.app.put(&self.project_path("manufacturer"), body).await);
    }

    async fn answer_open_questions(&self) {
        let algorithm = HashAlgorithm::Sha512 as i16;
        for insert in [
            format!(
                "INSERT INTO nar_file_hash (cached_path, file_path, algorithm, digest) \
                 SELECT cached_path, file_path, {algorithm}, repeat('ab', 64) FROM nar_file_kind"
            ),
            format!(
                "INSERT INTO nar_file_hash_complete (cached_path, algorithm) \
                 SELECT id, {algorithm} FROM cached_path"
            ),
        ] {
            self.app.db.execute(&insert).await;
        }
        for _ in 0..5 {
            let sbom = self.sbom().await;
            let questions = sbom["questions"].as_array().expect("questions");
            if questions.is_empty() {
                assert_eq!(sbom["state"]["all_packages_known"], true);
                return;
            }
            let answers = questions.iter().map(|question| {
                let value = match question["field"].as_str().expect("a field") {
                    "license" => json!("MIT"),
                    "creator" => json!("info@example.org"),
                    "added_packages" => json!([]),
                    _ => match question["kind"]["type"].as_str().expect("a kind") {
                        "unknown_lock_file" => json!("lists_no_packages"),
                        "static_libraries_linked" => json!({ "libraries": [] }),
                        _ => json!("no_other_packages"),
                    },
                };
                json!({
                    "package": question["package"],
                    "field": question["field"],
                    "question": question["question"],
                    "value": value,
                    "reason": "Checked by hand",
                })
            });
            self.save(answers.collect()).await;
        }
        panic!("open questions: {:#?}", self.sbom().await["questions"]);
    }

    async fn use_signing_cache(&self, secret: &NamedTempFile) -> String {
        let secret = secret.path().display().to_string();
        let (private_key, public_key) =
            gradient_sources::generate_signing_key(&secret).expect("a new signing key");
        let change =
            format!("UPDATE cache SET private_key = '{private_key}', public_key = '{public_key}'");
        self.app.db.execute(&change).await;
        let cache = self.app.db.rows::<ECache>().await.remove(0);
        let name = cache.name.clone();
        let body = json!({ "signing_cache": name });
        success(self.app.put(&self.project_path("manufacturer"), body).await);
        let serve_url = self.state(&secret).config.server.serve_url.clone();
        gradient_sources::format_cache_public_key(&secret, cache, serve_url)
            .expect("the public key")
    }

    fn state(&self, secret: &str) -> Arc<ServerState> {
        let connection = || self.app.db.connection();
        let secret = secret.to_owned();
        TestState::new()
            .web_db(connection())
            .worker_db(connection())
            .cache_db(connection())
            .config(move |config| config.secrets.crypt_file = secret)
            .build()
    }

    async fn replace_reader_program(&self, reader: &Value) {
        let program = STANDARD
            .decode(reader["wasm"].as_str().expect("a program"))
            .expect("base64");
        let change = format!(
            "UPDATE lock_file_parser SET wasm = decode('{}', 'hex'), revision = revision + 1",
            hex::encode(program)
        );
        self.app.db.execute(&change).await;
    }

    async fn add_vendored_file_to_read_lock_files_again(&self) {
        let release = self.app.db.find::<EProductRelease>(self.release).await;
        let sbom = release.expect("the release").sbom_evaluation;
        let added = file("source-registry-0/added-1.0.0/LICENSE", LICENSE_TEXT);
        let path = format!("{VENDOR}-vendor");
        let sbom = sbom.expect("the sbom evaluation");
        self.store_report(sbom, GATEWAY, &path, vec![], vec![added])
            .await;
    }

    async fn try_publish(&self, body: Value) -> TestResponse {
        self.app.post(&self.path("published"), body).await
    }

    async fn publish_with_reason(&self) -> Value {
        let body = json!({ "reason": "The supplier does not answer." });
        success(self.try_publish(body).await)
    }

    async fn assert_publish_conflict_code(&self, body: Value) -> String {
        let response = self.try_publish(body).await;
        response.assert_status(StatusCode::CONFLICT);
        let code = response.json::<Value>()["code"].clone();
        code.as_str().expect("a code").to_owned()
    }

    async fn changes_of_current_sbom(&self) -> Value {
        success(self.app.get(&self.path("sbom/changes")).await)
    }

    async fn list_published_sboms(&self) -> Vec<Value> {
        let rows = success(self.app.get(&self.path("published")).await);
        rows.as_array().expect("a list").clone()
    }

    async fn download_file_bytes(&self, number: usize, format: &str) -> Vec<u8> {
        let path = self.path(&format!("published/{number}/{format}"));
        let response = self.app.get(&path).await;
        response.assert_status_ok();
        response.as_bytes().to_vec()
    }

    async fn download_path_without_sign_in(&self, path: &str) -> TestResponse {
        self.app.server.get(&format!("/api/v1{path}")).await
    }

    async fn patch_product_settings(&self, body: Value) {
        let product = self.app.db.rows::<EProduct>().await.remove(0).id;
        let (project, task) = (&self.app.project.name, &self.app.task.name);
        let path = format!("/tasks/{project}/{task}/products/{product}");
        success(self.app.patch(&path, body).await);
    }

    async fn public_sbom_path(&self, rest: &str) -> String {
        let product = self.app.db.rows::<EProduct>().await.remove(0).id;
        format!("/published-sboms/{product}{rest}")
    }
}

#[tokio::test]
async fn publishing_writes_an_audit_entry_with_the_reason() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let published = app.publish_with_reason().await;
    assert_eq!(published["document_version"], 1);
    assert_eq!(published["published_by"], user_name());
    assert_eq!(published["reason"], "The supplier does not answer.");
    assert_eq!(published["complete"], false);
    assert_eq!(published["attachment_status"], Value::Null);
    assert_eq!(published["changes"], Value::Null);
    let audit = app.audit("release.sbom.publish").await;
    assert_eq!(audit.len(), 1);
    let metadata = &audit[0]["metadata"];
    assert_eq!(metadata["reason"], "The supplier does not answer.");
    assert_eq!(metadata["document_version"], 1);
    assert_eq!(metadata["complete"], false);
    app.finish().await;
}

#[tokio::test]
async fn a_project_key_with_edit_products_creates_and_publishes_a_release() {
    let mut app = SbomApp::with_publishable_sbom().await;
    let task = format!("/tasks/{}/{}", app.app.project.name, app.app.task.name);
    let permissions = [Permission::ViewProject, Permission::EditProducts];
    app.app.use_project_api_key(&permissions).await;
    let named_commit = "UPDATE commit SET hash = decode(repeat('ab', 20), 'hex')";
    app.app.db.execute(named_commit).await;

    let products = success(app.app.get(&format!("{task}/products")).await);
    let product = products["products"][0]["id"].as_str().expect("a product");
    success(app.app.get(&format!("/products/{product}/releases")).await);
    success(app.app.get(&format!("/releases/{}", app.release)).await);
    app.sbom().await;
    let draft = app.app.get(&app.path("sbom/cyclonedx")).await;
    draft.assert_status_ok();

    let published = app.publish_with_reason().await;
    assert_eq!(published["published_by"], Value::Null);
    assert_eq!(published["published_by_key"], "release-ci");
    let listed = app.list_published_sboms().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["published_by_key"], "release-ci");
    let audit = app.audit("release.sbom.publish").await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0]["user_id"], Value::Null);
    let metadata = &audit[0]["metadata"];
    assert!(metadata["api_key_id"].is_string(), "{metadata}");
    assert_eq!(metadata["api_key_name"], "release-ci");
    app.download_file_bytes(1, "spdx").await;

    let body = json!({
        "product": { "existing": product },
        "version": "9.9.9",
        "evaluation": app.build,
        "packages": [GATEWAY_ATTR],
    });
    let created = success(app.app.post(&format!("{task}/releases"), body).await);
    assert_eq!(created["version"], "9.9.9");
    assert_eq!(created["created_by"], Value::Null);
    assert_eq!(created["created_by_key"], "release-ci");
    let audit = app.audit("release.create").await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0]["metadata"]["api_key_name"], "release-ci");
    let evaluations = app
        .app
        .db
        .rows::<gradient_entity::evaluation::Entity>()
        .await;
    let of_key = evaluations
        .iter()
        .filter(|row| row.kind == EvaluationKind::Sbom && row.started_by_api_key_id.is_some());
    assert_eq!(of_key.count(), 1);
    app.app.db.finish().await;
}

#[tokio::test]
async fn a_published_sbom_survives_a_renamed_unreadable_or_deleted_key() {
    let mut app = SbomApp::with_publishable_sbom().await;
    let user = app.app.auth.clone();
    let permissions = [Permission::ViewProject, Permission::EditProducts];
    app.app.use_project_api_key(&permissions).await;
    app.publish_with_reason().await;
    app.app.auth = user;
    let file = app.download_file_bytes(1, "cyclonedx").await;
    for (change, expected) in [
        ("UPDATE api SET name = 'new-ci'", json!("new-ci")),
        ("ALTER TABLE api RENAME COLUMN name TO unread", Value::Null),
        (
            "ALTER TABLE api RENAME COLUMN unread TO name",
            json!("new-ci"),
        ),
        ("DELETE FROM api WHERE name = 'new-ci'", Value::Null),
    ] {
        app.app.db.execute(change).await;
        let listed = app.list_published_sboms().await;
        assert_eq!(listed[0]["published_by_key"], expected, "{change}");
        assert_eq!(app.download_file_bytes(1, "cyclonedx").await, file);
    }
    app.app.db.finish().await;
}

#[tokio::test]
async fn a_key_of_another_project_and_a_revoked_key_cannot_publish_a_release() {
    let mut app = SbomApp::with_publishable_sbom().await;
    assert!(!app.app.project.public);
    let permissions = [Permission::ViewProject, Permission::EditProducts];
    app.app.use_project_api_key(&permissions).await;
    let other = MProject {
        id: ProjectId::now_v7(),
        name: "other".into(),
        ..app.app.project.clone()
    };
    let (own, other_id) = (app.app.project.id, other.id);
    insert::<EProject>(&app.app.db, other).await;
    let move_key = |project| {
        [
            format!("UPDATE api SET revoked_at = NULL, owned_by_project = '{project}'"),
            format!("UPDATE api_key_project_cache_permission SET project = '{project}'"),
        ]
    };
    let revoke = "UPDATE api SET revoked_at = now()".to_owned();
    for (changes, status) in [
        (vec![revoke], StatusCode::UNAUTHORIZED),
        (move_key(other_id).into(), StatusCode::NOT_FOUND),
        (move_key(own).into(), StatusCode::OK),
    ] {
        for change in changes {
            app.app.db.execute(&change).await;
        }
        let published = app.try_publish(json!({ "reason": "none" })).await;
        published.assert_status(status);
    }
    let sboms = app.app.db.rows::<gradient_entity::released_sbom::Entity>();
    assert_eq!(sboms.await.len(), 1);
    assert_eq!(app.audit("release.sbom.publish").await.len(), 1);
    app.app.db.finish().await;
}

#[tokio::test]
async fn a_project_key_without_edit_products_cannot_create_or_publish_a_release() {
    let mut app = SbomApp::with_publishable_sbom().await;
    let task = format!("/tasks/{}/{}", app.app.project.name, app.app.task.name);
    app.app
        .use_project_api_key(&[Permission::ViewProject])
        .await;
    let body = json!({
        "product": { "new": { "name": "other" } },
        "version": "9.9.9",
        "evaluation": app.build,
        "packages": [GATEWAY_ATTR],
    });
    let created = app.app.post(&format!("{task}/releases"), body).await;
    created.assert_status(StatusCode::FORBIDDEN);
    let published = app.try_publish(json!({ "reason": "none" })).await;
    published.assert_status(StatusCode::FORBIDDEN);
    assert!(app.list_published_sboms().await.is_empty());
    app.app.db.finish().await;
}

#[tokio::test]
async fn publishing_twice_without_a_change_is_409() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    for body in [json!({}), json!({ "reason": "Another reason" })] {
        assert_eq!(
            app.assert_publish_conflict_code(body).await,
            "nothing_changed"
        );
    }
    assert_eq!(app.list_published_sboms().await.len(), 1);
    assert_eq!(app.audit("release.sbom.publish").await.len(), 1);
    app.finish().await;
}

#[tokio::test]
async fn publishing_after_an_answer_it_is_number_2_with_the_same_serial() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    app.save(vec![answer(&crate_id(0), "license", "MIT".into())])
        .await;
    app.publish_with_reason().await;
    let numbers: Vec<Value> = app
        .list_published_sboms()
        .await
        .iter()
        .map(|row| row["document_version"].clone())
        .collect();
    assert_eq!(numbers, [2, 1]);
    let first = json_of(&app.download_file_bytes(1, "cyclonedx").await);
    let second = json_of(&app.download_file_bytes(2, "cyclonedx").await);
    assert!(first["serialNumber"].is_string());
    assert_eq!(first["serialNumber"], second["serialNumber"]);
    assert_eq!(
        (&first["version"], &second["version"]),
        (&json!(1), &json!(2))
    );
    app.finish().await;
}

#[tokio::test]
async fn publishing_with_open_questions_needs_a_reason_and_the_reason_is_in_both_files() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    for body in [json!({}), json!({ "reason": "  " })] {
        let code = app.assert_publish_conflict_code(body).await;
        assert_eq!(code, "publish_reason_required");
    }
    refused(
        app.try_publish(json!({ "reason": "x".repeat(1001) })).await,
        StatusCode::BAD_REQUEST,
    );
    app.publish_with_reason().await;
    for format in ["cyclonedx", "spdx"] {
        let file = String::from_utf8(app.download_file_bytes(1, format).await).unwrap();
        assert!(file.contains("The supplier does not answer."), "{format}");
        assert!(!file.contains("draft"), "{format}");
    }
    app.finish().await;
}

#[tokio::test]
async fn a_complete_sbom_needs_no_reason_and_drops_a_given_one() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.answer_open_questions().await;
    let published = app.publish_with_reason().await;
    assert_eq!(published["complete"], true);
    assert_eq!(published["open_questions"], 0);
    assert_eq!(published["reason"], Value::Null);
    let file = json_of(&app.download_file_bytes(1, "cyclonedx").await);
    let properties = file["metadata"]["properties"].as_array().unwrap();
    let complete = json!({ "name": "gradient:complete", "value": "true" });
    assert!(properties.contains(&complete), "{properties:#?}");
    let page = app.sbom().await;
    let rows = page["packages"].as_array().unwrap().iter();
    let unknown = rows.filter(|row| row["dependencies_unknown"] == true);
    let unknown = unknown.count();
    assert_eq!(published["unknown_dependency_package_count"], unknown);
    app.finish().await;
}

#[tokio::test]
async fn publishing_a_commit_that_is_not_the_one_of_the_release_is_refused() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let sha =
        "SELECT encode(c.hash, 'hex') FROM commit c JOIN evaluation e ON e.commit = c.id LIMIT 1";
    let sha = app.app.db.texts(sha).await.remove(0);
    let body = |commit: &str| json!({ "commit": commit, "reason": "Later" });
    for wrong in ["0123456789012345678901234567890123456789", &sha[..12], ""] {
        let code = app.assert_publish_conflict_code(body(wrong)).await;
        assert_eq!(code, "commit_mismatch", "{wrong}");
    }
    success(app.try_publish(body(&sha.to_uppercase())).await);
    app.finish().await;
}

#[tokio::test]
async fn published_files_are_for_signed_in_viewers_while_the_customer_page_is_off() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    app.app.sign_in_with_role(Some(BASE_ROLE_VIEW_ID)).await;
    let file = json_of(&app.download_file_bytes(1, "cyclonedx").await);
    assert_eq!(file["bomFormat"], "CycloneDX");
    app.download_file_bytes(1, "spdx").await;
    assert_eq!(app.list_published_sboms().await.len(), 1);
    for body in [json!({}), json!({ "reason": "x" })] {
        app.try_publish(body)
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }
    app.app.sign_in_with_role(None).await;
    for rest in ["published", "published/1/cyclonedx", "published/1/spdx.sig"] {
        refused(app.app.get(&app.path(rest)).await, StatusCode::NOT_FOUND);
    }
    app.finish().await;
}

#[tokio::test]
async fn published_files_are_for_an_anonymous_visitor_only_for_a_public_task() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    let paths = ["published", "published/1/cyclonedx", "published/1/spdx"];
    app.app
        .db
        .execute("UPDATE project SET public = false")
        .await;
    for rest in paths {
        let response = app.download_path_without_sign_in(&app.path(rest)).await;
        response.assert_status_not_ok();
    }
    app.app.db.execute("UPDATE project SET public = true").await;
    for rest in paths {
        let response = app.download_path_without_sign_in(&app.path(rest)).await;
        response.assert_status_ok();
    }
    let path = format!("/api/v1{}", app.path("published"));
    let publish = app.app.server.post(&path).json(&json!({})).await;
    publish.assert_status(StatusCode::FORBIDDEN);
    app.finish().await;
}

#[tokio::test]
async fn publish_only_when_complete_refuses_open_questions_also_with_a_reason() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let setting = json!({ "publish_only_when_complete": true });
    app.patch_product_settings(setting).await;
    for body in [json!({}), json!({ "reason": "Later" })] {
        let code = app.assert_publish_conflict_code(body).await;
        assert_eq!(code, "publish_only_complete");
    }
    app.answer_open_questions().await;
    success(app.try_publish(json!({})).await);
    app.finish().await;
}

#[tokio::test]
async fn an_sbom_without_questions_but_with_an_unknown_package_is_incomplete_everywhere() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.answer_open_questions().await;
    let db = &app.app.db;
    let sbom = complete_sbom_evaluation(&app).await;
    let count_questions = async || {
        apply_sbom_evaluation(&app.app.ci, sbom, DatabaseErrorAction::ReturnError)
            .await
            .expect("the count runs");
    };
    let ready = |all_packages_known: bool| {
        json!({
            "type": "ready",
            "open_questions": 0,
            "open_questions_can_change": false,
            "has_unread_lock_files": false,
            "all_packages_known": all_packages_known,
        })
    };
    let (project, task) = (&app.app.project.name, &app.app.task.name);
    let states = async || {
        let release = success(app.app.get(&format!("/releases/{}", app.release)).await);
        let of_task = success(
            app.app
                .get(&format!("/tasks/{project}/{task}/products"))
                .await,
        );
        let of_project = success(app.app.get(&format!("/projects/{project}/products")).await);
        [
            app.sbom().await["state"].clone(),
            release["state"].clone(),
            of_task["products"][0]["releases"][0]["state"].clone(),
            of_project[0]["newest_release"]["state"].clone(),
        ]
    };
    count_questions().await;
    assert_eq!(states().await, [(); 4].map(|()| ready(true)));

    db.execute(
        "UPDATE product_release SET packages = packages || 'packages.x86_64-linux.gone'::text",
    )
    .await;
    count_questions().await;
    assert_eq!(states().await, [(); 4].map(|()| ready(false)));

    for only_complete in [false, true] {
        let setting = json!({ "publish_only_when_complete": only_complete });
        app.patch_product_settings(setting).await;
        let code = app.assert_publish_conflict_code(json!({})).await;
        let expected = match only_complete {
            true => "publish_only_complete",
            false => "publish_reason_required",
        };
        assert_eq!(code, expected);
    }
    app.patch_product_settings(json!({ "publish_only_when_complete": false }))
        .await;
    app.publish_with_reason().await;
    assert_eq!(states().await, [(); 4].map(|()| ready(false)));
    app.finish().await;
}

#[tokio::test]
async fn the_next_release_cannot_be_published() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let next = app.add_release(None).await;
    let path = format!("/releases/{next}/published");
    let response = app.app.post(&path, json!({ "reason": "Later" })).await;
    response.assert_status(StatusCode::CONFLICT);
    assert_eq!(response.json::<Value>()["code"], "next_release");
    assert_eq!(success(app.app.get(&path).await), json!([]));
    app.finish().await;
}

#[tokio::test]
async fn published_without_a_manufacturer_it_is_refused_with_and_without_a_reason() {
    let app = SbomApp::new().await;
    app.app.db.execute("UPDATE evaluation SET status = 5").await;
    for manufacturer in [None, Some(json!({ "name": "Acme GmbH" }))] {
        if let Some(body) = manufacturer {
            success(app.app.put(&app.project_path("manufacturer"), body).await);
        }
        for body in [json!({}), json!({ "reason": "Later" })] {
            let code = app.assert_publish_conflict_code(body).await;
            assert_eq!(code, "manufacturer_missing");
        }
    }
    app.finish().await;
}

#[tokio::test]
async fn unread_failed_and_collected_builds_cannot_be_published() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let body = json!({ "reason": "Later" });
    let code_after = async |change: &str| {
        app.app.db.execute(change).await;
        app.assert_publish_conflict_code(body.clone()).await
    };
    let reading = "UPDATE evaluation SET status = 3 WHERE id IN (SELECT sbom_evaluation FROM product_release)";
    let linked = "SELECT count(*)::text FROM product_release WHERE sbom_evaluation IS NOT NULL";
    assert_eq!(app.app.db.texts(linked).await, ["1"]);
    assert_eq!(code_after(reading).await, "release_still_reading");
    let unread = "UPDATE product_release SET sbom_evaluation = NULL, open_question_keys = NULL";
    assert_eq!(code_after(unread).await, "release_still_reading");
    app.mark_read().await;
    let removed = "UPDATE product_release SET evaluation = NULL";
    assert_eq!(code_after(removed).await, "release_build_removed");
    assert!(app.list_published_sboms().await.is_empty());
    app.finish().await;
}

#[tokio::test]
async fn a_failed_or_aborted_reading_with_older_values_can_not_be_published_or_downloaded() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    for (status, message) in [
        (EvaluationStatus::Failed, "Failed to read the packages."),
        (
            EvaluationStatus::Aborted,
            "Reading the packages was aborted.",
        ),
    ] {
        let ended = format!(
            "UPDATE evaluation SET status = {} \
             WHERE id = (SELECT sbom_evaluation FROM product_release)",
            i32::from(status)
        );
        app.app.db.execute(&ended).await;
        let response = app.try_publish(json!({ "reason": "Later" })).await;
        response.assert_status(StatusCode::CONFLICT);
        let body = response.json::<Value>();
        assert_eq!(body["code"], "release_read_failed", "{body}");
        assert!(body["message"].to_string().contains(message), "{body}");

        let state = app.sbom().await["state"].clone();
        assert_eq!(state["type"], "failed", "{state}");
        assert_eq!(state["message"], message, "{state}");
        let draft = app.app.get(&app.path("sbom/cyclonedx")).await;
        draft.assert_status(StatusCode::CONFLICT);
    }
    assert!(app.list_published_sboms().await.is_empty());
    app.finish().await;
}

#[tokio::test]
async fn published_while_its_product_is_deleted_it_is_404() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let db = &app.app.db;
    let connection = db.connection();
    let tx = connection.begin().await.expect("a transaction");
    lock_project_product_release_rows(&tx, app.app.project.id, app.release)
        .await
        .expect("the rows are locked")
        .expect("the release exists");
    let delete_while_publishing = async {
        db.wait_for_row_lock_waiter().await;
        EProduct::delete_many()
            .exec(&tx)
            .await
            .expect("the product is deleted");
        tx.commit().await.expect("the deletion is committed");
    };
    let publish = app.try_publish(json!({ "reason": "Later" }));
    let (response, ()) = tokio::join!(publish, delete_while_publishing);
    refused(response, StatusCode::NOT_FOUND);
    assert!(app.audit("release.sbom.publish").await.is_empty());
    app.finish().await;
}

#[tokio::test]
async fn the_published_signature_verifies_with_the_public_key_of_the_cache() {
    let (app, secret) = start_app_with_signing_key_file().await;
    let public_key = app.use_signing_cache(&secret).await;
    let published = app.publish_with_reason().await;
    assert_eq!(published["public_key"], public_key);
    for format in ["cyclonedx", "spdx"] {
        let bytes = app.download_file_bytes(1, format).await;
        let signature = &published[format!("{format}_signature")];
        assert!(verify_ed25519_signature(&public_key, signature, &bytes));
        assert!(!verify_ed25519_signature(&public_key, signature, b"{}"));
        let file = app.download_file_bytes(1, &format!("{format}.sig")).await;
        assert_eq!(file, signature.as_str().unwrap().as_bytes());
    }
    app.finish().await;
}

#[tokio::test]
async fn files_of_two_published_sboms_of_one_release_have_different_names() {
    let (app, secret) = start_app_with_signing_key_file().await;
    app.use_signing_cache(&secret).await;
    app.publish_with_reason().await;
    app.save(vec![answer(&crate_id(0), "license", "MIT".into())])
        .await;
    app.publish_with_reason().await;
    for number in [1, 2] {
        for (file, ending) in [
            ("cyclonedx", "cdx.json"),
            ("cyclonedx.sig", "cdx.json.sig"),
            ("spdx", "spdx.json"),
            ("spdx.sig", "spdx.json.sig"),
        ] {
            let path = app.path(&format!("published/{number}/{file}"));
            let response = app.app.get(&path).await;
            response.assert_status_ok();
            let header = response.header("content-disposition");
            let end = format!("-1.2-sbom-{number}.{ending}\"");
            assert!(header.to_str().unwrap().ends_with(&end), "{header:?}");
        }
    }
    app.finish().await;
}

#[tokio::test]
async fn a_published_file_is_the_same_with_every_accepted_compression() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    let plain = app.download_file_bytes(1, "cyclonedx").await;
    let path = format!("/api/v1{}", app.path("published/1/cyclonedx"));
    for encoding in ["gzip", "zstd", "br", "gzip, deflate, br, zstd"] {
        let request = app.app.server.get(&path);
        let request = request.add_header("authorization", app.app.auth.clone());
        let response = request.add_header("accept-encoding", encoding).await;
        response.assert_status_ok();
        let sent = response.as_bytes().to_vec();
        let bytes = match response.maybe_header("content-encoding") {
            None => sent,
            Some(used) if used == "zstd" => zstd::decode_all(sent.as_slice()).unwrap(),
            Some(used) => {
                assert!(encoding.contains(used.to_str().unwrap()));
                continue;
            }
        };
        assert_eq!(bytes, plain, "{encoding}");
    }
    app.finish().await;
}

#[tokio::test]
async fn published_without_a_cache_the_row_has_no_signature() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let published = app.publish_with_reason().await;
    for field in ["cyclonedx_signature", "spdx_signature", "public_key"] {
        assert_eq!(published[field], Value::Null);
    }
    let signature = app.app.get(&app.path("published/1/cyclonedx.sig")).await;
    refused(signature, StatusCode::NOT_FOUND);
    app.finish().await;
}

#[tokio::test]
async fn published_after_the_subscription_ended_the_file_is_unsigned_and_the_old_signature_verifies()
 {
    let (app, secret) = start_app_with_signing_key_file().await;
    let public_key = app.use_signing_cache(&secret).await;
    app.publish_with_reason().await;
    app.app.db.execute("DELETE FROM project_cache").await;
    app.save(vec![answer(&crate_id(0), "license", "MIT".into())])
        .await;
    app.publish_with_reason().await;
    let rows = app.list_published_sboms().await;
    assert_eq!(rows[0]["public_key"], Value::Null);
    assert_eq!(rows[0]["cyclonedx_signature"], Value::Null);
    assert_eq!(rows[1]["public_key"], public_key);
    let bytes = app.download_file_bytes(1, "cyclonedx").await;
    let signature = &rows[1]["cyclonedx_signature"];
    assert!(verify_ed25519_signature(&public_key, signature, &bytes));
    app.finish().await;
}

#[tokio::test]
async fn published_files_stay_the_same_after_answers_readers_and_the_manufacturer_change() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    let files = async || {
        let cyclonedx = app.download_file_bytes(1, "cyclonedx").await;
        (cyclonedx, app.download_file_bytes(1, "spdx").await)
    };
    let before = files().await;
    let rows = app.list_published_sboms().await;

    app.save(vec![answer(&crate_id(0), "license", "ISC".into())])
        .await;
    let settings = json!({ "separator": "whitespace", "columns": ["name", "version", "license"] });
    let reader = json!({ "name": "Acme", "file_pattern": "acme.lock", "settings": settings });
    success(
        app.app
            .post(&app.project_path("lock-file-parsers"), reader)
            .await,
    );
    let manufacturer = json!({ "name": "Other AG", "contact": "info@example.net" });
    success(
        app.app
            .put(&app.project_path("manufacturer"), manufacturer)
            .await,
    );
    app.patch_product_settings(json!({ "name": "other" })).await;
    app.app.db.execute("UPDATE evaluation SET status = 5").await;
    app.mark_read().await;
    assert_eq!(files().await, before);
    assert_eq!(app.list_published_sboms().await, rows);
    app.publish_with_reason().await;
    assert_eq!(files().await, before);
    let changes = app.list_published_sboms().await[0]["changes"].clone();
    let manufacturer = json!({
        "before": "Acme GmbH (info@example.com)",
        "after": "Other AG (info@example.net)",
    });
    assert_eq!(changes["manufacturer"], manufacturer, "{changes:#}");
    assert!(changes["added_count"].as_u64().unwrap() >= 2, "{changes:#}");
    app.finish().await;
}

#[tokio::test]
async fn published_files_survive_the_collection_of_the_evaluation() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    let before = app.download_file_bytes(1, "spdx").await;
    app.app.db.execute("DELETE FROM evaluation").await;
    assert!(app.app.db.rows::<EEvaluation>().await.is_empty());
    assert_eq!(app.download_file_bytes(1, "spdx").await, before);
    let code = app
        .assert_publish_conflict_code(json!({ "reason": "Later" }))
        .await;
    assert_eq!(code, "release_build_removed");
    app.finish().await;
}

#[tokio::test]
async fn a_new_signing_cache_signs_only_unsigned_published_files_and_creates_no_new_number() {
    let (app, secret) = start_app_with_signing_key_file().await;
    app.publish_with_reason().await;
    let bytes = app.download_file_bytes(1, "cyclonedx").await;
    let public_key = app.use_signing_cache(&secret).await;
    let project = app.app.project.id;
    assert_eq!(
        app.projects_with_queued_signing().await,
        [project.to_string()]
    );
    let state = app.state(&secret.path().display().to_string());
    let sign = async || {
        sign_unsigned_sboms(&state.db(), project)
            .await
            .expect("the files are signed");
    };
    sign().await;
    let signed = app.list_published_sboms().await;
    assert_eq!(signed.len(), 1);
    assert_eq!(app.download_file_bytes(1, "cyclonedx").await, bytes);
    let signature = &signed[0]["cyclonedx_signature"];
    assert!(verify_ed25519_signature(&public_key, signature, &bytes));

    let other_key = app.use_signing_cache(&secret).await;
    assert_ne!(other_key, public_key);
    sign().await;
    assert_eq!(app.list_published_sboms().await, signed);
    let code = app.assert_publish_conflict_code(json!({})).await;
    assert_eq!(code, "nothing_changed");
    app.finish().await;
}

#[tokio::test]
async fn a_signing_key_that_changes_during_the_signing_leaves_the_files_unsigned() {
    let (app, secret) = start_app_with_signing_key_file().await;
    app.publish_with_reason().await;
    app.use_signing_cache(&secret).await;
    let state = app.state(&secret.path().display().to_string());
    let sign = async || {
        sign_unsigned_sboms(&state.db(), app.app.project.id)
            .await
            .expect("the signing ends");
    };
    let db = &app.app.db;
    let tx = db.connection().begin().await.expect("a transaction");
    tx.execute_unprepared("LOCK TABLE released_sbom IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("the published files are locked");
    let change_key = async {
        db.wait_for_row_lock_waiter().await;
        let new_key = app.use_signing_cache(&secret).await;
        tx.commit().await.expect("the lock is released");
        new_key
    };
    let ((), new_key) = tokio::join!(sign(), change_key);
    let unsigned = app.list_published_sboms().await;
    assert_eq!(unsigned[0]["cyclonedx_signature"], Value::Null);

    sign().await;
    let signature = &app.list_published_sboms().await[0]["cyclonedx_signature"];
    let bytes = app.download_file_bytes(1, "cyclonedx").await;
    assert!(verify_ed25519_signature(&new_key, signature, &bytes));
    app.finish().await;
}

#[tokio::test]
async fn a_corrected_creator_is_named_in_the_published_changes() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let creator = |value: &str| vec![answer(&crate_id(0), "creator", value.into())];
    app.save(creator("jane@example.org")).await;
    app.publish_with_reason().await;
    app.save(creator("joe@example.org")).await;
    let changes = app.publish_with_reason().await["changes"].clone();
    assert_eq!(changes["changed_count"], 1);
    let changed = &changes["changed"][0];
    assert_eq!(changed["name"], "crate-00");
    let change =
        json!([{ "field": "creator", "before": "jane@example.org", "after": "joe@example.org" }]);
    assert_eq!(changed["values"], change);
    let packages_by_change = json!([{ "field": "creator", "change": "changed", "count": 1 }]);
    assert_eq!(changes["packages_by_change"], packages_by_change);
    assert_eq!(
        (&changed["files"], &changed["dependencies"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(
        (&changes["added"], &changes["removed"]),
        (&json!([]), &json!([]))
    );
    app.finish().await;
}

#[tokio::test]
async fn the_first_sbom_of_a_release_has_the_changes_since_the_previous_release() {
    let mut app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let nothing_published = json!({ "compared_with": null, "changes": null });
    assert_eq!(app.changes_of_current_sbom().await, nothing_published);

    let creator = |value: &str| vec![answer(&crate_id(0), "creator", value.into())];
    app.save(creator("jane@example.org")).await;
    app.publish_with_reason().await;
    let current = app.changes_of_current_sbom().await;
    let compared = |version: &str| json!({ "version": version, "document_version": 1 });
    assert_eq!(current["compared_with"], compared("1.2"));
    for list in ["added_count", "removed_count", "changed_count"] {
        assert_eq!(current["changes"][list], 0, "{current:#}");
    }

    let first = app.release;
    let hide = json!({ "reason": "Withdrawn" });
    success(app.app.put(&app.path("unlisted-reason"), hide).await);
    let highest = app.add_release(Some("1.10")).await;
    let middle = app.add_release(Some("1.3")).await;
    let next = app.add_release(None).await;
    app.save(creator("joe@example.org")).await;
    for release in [first, middle, highest, next] {
        app.release = release;
        let current = app.changes_of_current_sbom().await;
        assert_eq!(current["compared_with"], compared("1.2"));
        assert_eq!(current["changes"]["changed_count"], 1, "{current:#}");
        assert_eq!(current["changes"]["changed"][0]["name"], "crate-00");
    }

    for (release, previous, changed) in [(middle, "1.2", 1), (highest, "1.3", 0)] {
        app.release = release;
        let expected = app.changes_of_current_sbom().await["changes"].clone();
        let published = app.publish_with_reason().await;
        assert_eq!(published["document_version"], 1);
        assert_eq!(published["previous_release_version"], previous);
        assert_eq!(published["changes"], expected);
        assert_eq!(published["changes"]["changed_count"], changed);
        assert_eq!(app.list_published_sboms().await, [published]);
    }
    app.release = next;
    let current = app.changes_of_current_sbom().await;
    assert_eq!(current["compared_with"], compared("1.10"));

    app.release = first;
    let published = app.publish_with_reason().await;
    assert_eq!(published["document_version"], 2);
    assert_eq!(published["previous_release_version"], Value::Null);
    assert_eq!(published["changes"]["changed_count"], 1);
    app.finish().await;
}

#[tokio::test]
async fn a_comparison_waits_ten_seconds_at_most_and_only_with_a_published_sbom() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let path = app.path("sbom/changes");
    let get_within = async |seconds, path: &str| {
        timeout(Duration::from_secs(seconds), app.app.get(path))
            .await
            .expect("an answer in time")
    };
    let running = SbomComparisonPermit::acquire().await.expect("a permit");
    let nothing_published = json!({ "compared_with": null, "changes": null });
    assert_eq!(success(get_within(5, &path).await), nothing_published);

    drop(running);
    app.publish_with_reason().await;
    let sbom = app.app.db.rows::<EReleasedSbom>().await.remove(0).id;
    let published = app.path(&format!("published/1/changes?compare_to_sbom_id={sbom}"));
    let running = SbomComparisonPermit::acquire().await.expect("a permit");
    let answers = tokio::join!(get_within(20, &path), get_within(20, &published));
    for busy in [answers.0, answers.1] {
        assert_eq!(busy.header("retry-after"), "10");
        refused(busy, StatusCode::SERVICE_UNAVAILABLE);
    }

    drop(running);
    let compared = success(get_within(5, &path).await);
    assert_eq!(compared["changes"]["changed_count"], 0);
    app.finish().await;
}

#[tokio::test]
async fn two_published_sboms_of_a_product_are_compared_in_both_directions() {
    let mut app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    let first = app.release;
    let next = app.add_release(Some("1.3")).await;
    app.release = next;
    app.save(vec![answer(
        &crate_id(0),
        "creator",
        "joe@example.org".into(),
    )])
    .await;
    app.publish_with_reason().await;

    let product = app.app.db.rows::<EProduct>().await.remove(0).id;
    let list = format!("/products/{product}/published-sboms");
    let listed = success(app.app.get(&list).await);
    let versions: Vec<_> = listed
        .as_array()
        .expect("a list")
        .iter()
        .map(|sbom| (sbom["version"].clone(), sbom["document_version"].clone()))
        .collect();
    assert_eq!(
        versions,
        [("1.3".into(), 1.into()), ("1.2".into(), 1.into())]
    );

    let path = |release: ProductReleaseId, other: &Value| {
        let other = other.as_str().expect("an id");
        format!("/releases/{release}/published/1/changes?compare_to_sbom_id={other}")
    };
    let [newer, older] = [&listed[0]["id"], &listed[1]["id"]];
    for (release, other) in [(next, older), (first, newer)] {
        let changes = success(app.app.get(&path(release, other)).await);
        assert_eq!(changes["changed_count"], 1, "{changes:#}");
        assert_eq!(changes["changed"][0]["name"], "crate-00");
    }

    for path in [list, path(next, older)] {
        let response = app.download_path_without_sign_in(&path).await;
        refused(response, StatusCode::NOT_FOUND);
    }
    let unknown = ReleasedSbomId::now_v7().to_string().into();
    let response = app.app.get(&path(next, &unknown)).await;
    refused(response, StatusCode::NOT_FOUND);
    app.finish().await;
}

#[tokio::test]
async fn a_published_sbom_of_another_product_is_not_compared() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    let db = &app.app.db;
    let own = db.rows::<EProduct>().await.remove(0);
    let other = MProduct {
        id: ProductId::now_v7(),
        name: "other".into(),
        ..own
    };
    insert::<EProduct>(db, other.clone()).await;
    let release = MProductRelease {
        id: ProductReleaseId::now_v7(),
        product: other.id,
        serial: uuid::Uuid::now_v7(),
        ..db.rows::<EProductRelease>().await.remove(0)
    };
    insert::<EProductRelease>(db, release.clone()).await;
    let sbom = db.insert_released_sbom(release.id).await;
    let path = format!("published/1/changes?compare_to_sbom_id={sbom}");
    refused(app.app.get(&app.path(&path)).await, StatusCode::NOT_FOUND);
    app.finish().await;
}

#[tokio::test]
async fn a_waiting_comparison_does_not_load_the_published_file() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    let running = SbomComparisonPermit::acquire().await.expect("a permit");
    let path = app.path("sbom/changes");
    let remove_file_during_the_wait = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        EReleasedSbom::delete_many()
            .exec(&app.app.db.connection())
            .await
            .expect("delete the file");
        drop(running);
    };
    let (compared, ()) = tokio::join!(app.app.get(&path), remove_file_during_the_wait);
    let nothing_published = json!({ "compared_with": null, "changes": null });
    assert_eq!(success(compared), nothing_published);
    app.finish().await;
}

#[tokio::test]
async fn a_final_version_is_compared_with_its_pre_release() {
    let mut app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    let candidate = app.add_release(Some("2.0.0-rc.1")).await;
    let last = app.add_release(Some("2.0.0")).await;
    let next = app.add_release(None).await;
    for (release, previous) in [(candidate, "1.2"), (last, "2.0.0-rc.1")] {
        app.release = release;
        let published = app.publish_with_reason().await;
        assert_eq!(published["previous_release_version"], previous);
    }
    app.release = next;
    let current = app.changes_of_current_sbom().await;
    assert_eq!(current["compared_with"]["version"], "2.0.0");
    app.finish().await;
}

#[tokio::test]
async fn published_updates_of_three_releases_publish_two_and_name_the_one_that_needs_a_reason() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.answer_open_questions().await;
    let open = app.add_release(Some("1.3")).await;
    let complete = app.add_release(Some("1.4")).await;
    let delivered = json!({ "package": "product", "field": "added_packages", "question": "not-delivered", "value": [] });
    let answers = [answer("product", "license", "MIT".into()), delivered];
    let path = format!("/releases/{complete}/answers");
    let body = json!({ "evaluation": app.build, "answers": answers });
    success(app.app.post(&path, body).await);
    let product = app.app.db.rows::<EProduct>().await.remove(0).id;
    let path = format!("/products/{product}/published-updates");
    let unknown = ProductReleaseId::now_v7();
    let releases = json!([app.release, open, complete, unknown]);
    let body = json!({ "releases": releases });
    let results = success(app.app.post(&path, body).await);
    let codes: Vec<Value> = results
        .as_array()
        .unwrap()
        .iter()
        .map(
            |result| match result["published"]["document_version"].clone() {
                Value::Null => result["failure"]["code"].clone(),
                number => number,
            },
        )
        .collect();
    let expected = json!([1, "publish_reason_required", 1, "not_found"]);
    assert_eq!(json!(codes), expected, "{results:#}");
    assert_eq!(results[1]["release"], open.to_string());

    let with_reason = json!({ "releases": [open], "reason": "Later" });
    let results = success(app.app.post(&path, with_reason).await);
    assert_eq!(results[0]["published"]["reason"], "Later");
    for wrong in [vec![], vec![app.release; 21]] {
        let sent = app.app.post(&path, json!({ "releases": wrong })).await;
        refused(sent, StatusCode::BAD_REQUEST);
    }
    app.finish().await;
}

#[tokio::test]
async fn published_by_two_users_at_the_same_time_it_gets_one_number() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let publish = || app.try_publish(json!({ "reason": "Later" }));
    let responses = tokio::join!(publish(), publish(), publish(), publish());
    let responses = [responses.0, responses.1, responses.2, responses.3];
    let mut codes = Vec::new();
    for response in responses {
        match response.status_code() {
            StatusCode::OK => codes.push("published".to_owned()),
            _ => codes.push(
                response.json::<Value>()["code"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            ),
        }
    }
    codes.sort_unstable();
    assert_eq!(codes[3], "published", "{codes:?}");
    assert!(
        codes[..3].iter().all(|code| code == "nothing_changed"),
        "{codes:?}"
    );
    assert_eq!(app.list_published_sboms().await.len(), 1);
    app.finish().await;
}

#[tokio::test]
async fn published_files_contain_a_change_that_was_saved_while_the_files_were_written() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let db = &app.app.db;
    let connection = db.connection();
    let tx = connection.begin().await.expect("a transaction");
    lock_project_rows(&tx, &[app.app.project.id])
        .await
        .expect("the project is locked");
    let save_while_publishing = async {
        db.wait_for_row_lock_waiter().await;
        EManufacturer::update_many()
            .set(AManufacturer {
                name: Set(Some("Saved Later AG".to_owned())),
                ..Default::default()
            })
            .exec(&tx)
            .await
            .expect("the manufacturer is saved");
        tx.commit().await.expect("the change is committed");
    };
    let (published, ()) = tokio::join!(app.publish_with_reason(), save_while_publishing);
    assert_eq!(published["document_version"], 1);
    for format in ["cyclonedx", "spdx"] {
        let file = String::from_utf8(app.download_file_bytes(1, format).await).unwrap();
        assert!(file.contains("Saved Later AG"), "{format}");
        assert!(!file.contains("Acme GmbH"), "{format}");
    }
    assert_eq!(
        app.assert_publish_conflict_code(json!({})).await,
        "nothing_changed"
    );
    app.finish().await;
}

#[tokio::test]
async fn published_files_have_an_answer_in_both_or_in_none_and_the_next_one_has_it() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    for license in ["ISC", "Zlib", "0BSD", "MIT", "BSL-1.0"] {
        let save = app.save(vec![answer(&crate_id(0), "license", license.into())]);
        let (response, _) = tokio::join!(app.try_publish(json!({ "reason": "Later" })), save);
        let response_code = response.status_code();
        let changed = app.try_publish(json!({ "reason": "Later" })).await;
        let newest = app.list_published_sboms().await;
        let number = newest.len();
        let numbers: Vec<_> = newest.iter().map(|row| &row["document_version"]).collect();
        assert_eq!(
            json!(numbers),
            json!((1..=number).rev().collect::<Vec<_>>())
        );
        assert!(
            response_code == StatusCode::OK || changed.status_code() == StatusCode::OK,
            "{license}"
        );
        for format in ["cyclonedx", "spdx"] {
            let file = String::from_utf8(app.download_file_bytes(number, format).await).unwrap();
            assert!(file.contains(license), "{license} {format} {number}");
        }
        app.assert_publish_conflict_code(json!({ "reason": "Later" }))
            .await;
    }
    for number in 1..=app.list_published_sboms().await.len() {
        let cyclonedx = json_of(&app.download_file_bytes(number, "cyclonedx").await);
        let components = cyclonedx["components"].as_array().unwrap();
        let first = components
            .iter()
            .find(|component| component["name"] == "crate-00")
            .expect("the package");
        let license = first["licenses"].to_string();
        let spdx = json_of(&app.download_file_bytes(number, "spdx").await);
        let graph = spdx["@graph"].as_array().unwrap();
        for id in ["ISC", "Zlib", "0BSD", "BSL-1.0"] {
            let in_spdx = graph
                .iter()
                .any(|element| element["simplelicensing_licenseExpression"] == id);
            assert_eq!(in_spdx, license.contains(id), "{number} {id} {license}");
        }
    }
    app.finish().await;
}

#[tokio::test]
async fn published_while_its_task_moves_to_another_project_it_is_refused() {
    let task = TaskMove::new().await;
    let app = &task.app;
    app.wait_for_packages_and_set_manufacturer().await;
    let manufacturer = json!({ "name": "Other AG", "contact": "info@example.net" });
    let path = "/projects/other/manufacturer";
    success(app.app.put(path, manufacturer).await);
    let db = &app.app.db;
    let connection = db.connection();
    let tx = connection.begin().await.expect("a transaction");
    lock_project_rows(&tx, &[app.app.project.id])
        .await
        .expect("the project is locked");
    let move_while_publishing = async {
        db.wait_for_row_lock_waiter().await;
        ETask::update_many()
            .set(ATask {
                project: Set(task.other),
                ..Default::default()
            })
            .exec(&tx)
            .await
            .expect("the task is moved");
        tx.commit().await.expect("the move is committed");
    };
    let publish = app.assert_publish_conflict_code(json!({ "reason": "Later" }));
    let (code, ()) = tokio::join!(publish, move_while_publishing);
    assert_eq!(code, "release_changed_meanwhile");
    assert!(app.list_published_sboms().await.is_empty());
    app.publish_with_reason().await;
    task.app.finish().await;
}

#[tokio::test]
async fn published_never_with_another_build_than_the_one_the_user_saw() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let state = app.state("unused");
    let seen = SeenRelease {
        release: app.release,
        evaluation: Some(EvaluationId::now_v7()),
        change_key: None,
    };
    let reason = Some("Later".to_owned());
    let project = app.app.project.id;
    let without_permit = async || Ok(());
    let refused =
        freeze_release_sbom(&state.db(), project, &seen, None, reason, without_permit).await;
    assert!(matches!(
        refused,
        Err(CannotPublishReason::BuildChangedAfterLoad)
    ));

    let seen = app.sbom().await["evaluation"].clone();
    let body = |seen: Value| json!({ "evaluation": seen, "reason": "Later" });
    let other = json!(EvaluationId::now_v7());
    let code = app.assert_publish_conflict_code(body(other)).await;
    assert_eq!(code, "release_changed_meanwhile");
    assert!(app.list_published_sboms().await.is_empty());
    assert!(seen.is_string());
    success(app.try_publish(body(seen)).await);
    app.finish().await;
}

#[tokio::test]
async fn published_with_an_old_change_key_it_is_refused_after_an_answer_or_other_packages() {
    let app = SbomApp::new().await;
    let partly_read = app.sbom().await;
    assert_eq!(partly_read["packages_being_read"], true);
    app.wait_for_packages_and_set_manufacturer().await;
    let body = |seen: &Value| {
        json!({
            "evaluation": seen["evaluation"],
            "change_key": seen["change_key"],
            "reason": "Later",
        })
    };
    let code = app.assert_publish_conflict_code(body(&partly_read)).await;
    assert_eq!(code, "release_changed_meanwhile");
    let seen = app.sbom().await;
    app.save(vec![answer(&crate_id(0), "license", "MIT".into())])
        .await;
    let code = app.assert_publish_conflict_code(body(&seen)).await;
    assert_eq!(code, "release_changed_meanwhile");

    let seen = app.sbom().await;
    let packages = [GATEWAY_ATTR, TOOLS_ATTR].join(",");
    let change = format!("UPDATE product_release SET packages = '{{{packages}}}'");
    app.app.db.execute(&change).await;
    let changed = app.sbom().await;
    assert_eq!(changed["evaluation"], seen["evaluation"]);
    let code = app.assert_publish_conflict_code(body(&seen)).await;
    assert_eq!(code, "release_changed_meanwhile");
    assert!(app.list_published_sboms().await.is_empty());
    success(app.try_publish(body(&changed)).await);
    app.finish().await;
}

#[tokio::test]
async fn published_sbom_refusal_names_unread_lock_files() {
    let app = SbomApp::with_publishable_sbom().await;
    let other_reads = ReleaseReadGuard::acquire(app.app.project.id.into_inner()).await;
    let refused = app.try_publish(json!({ "reason": "Later" })).await;
    drop(other_reads);
    refused.assert_status(StatusCode::CONFLICT);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "lock_files_not_read", "{refused}");
    let message = refused["message"].as_str().expect("a text");
    assert!(message.contains("src/acme.lock"), "{message}");
    assert!(app.list_published_sboms().await.is_empty());
    app.finish().await;
}

#[tokio::test]
async fn refuses_publish_when_page_missed_packages_of_unread_lock_files() {
    let app = SbomApp::with_publishable_sbom().await;
    let other_reads = ReleaseReadGuard::acquire(app.app.project.id.into_inner()).await;
    let (incomplete, same_page) = tokio::join!(app.sbom(), app.sbom());
    drop(other_reads);
    assert_eq!(incomplete["unread_lock_files"], json!(["src/acme.lock"]));
    assert_eq!(incomplete["packages_being_read"], false);
    assert_eq!(incomplete["change_key"], same_page["change_key"]);

    let body = |seen: &Value| {
        json!({
            "evaluation": seen["evaluation"],
            "change_key": seen["change_key"],
            "reason": "Later",
        })
    };
    let code = app.assert_publish_conflict_code(body(&incomplete)).await;
    assert_eq!(code, "release_changed_meanwhile");
    let complete = app.sbom().await;
    assert!(has_package(&complete, "libacme"));
    assert_eq!(complete["unread_lock_files"], json!([]));
    assert_ne!(complete["change_key"], incomplete["change_key"]);
    assert!(app.list_published_sboms().await.is_empty());
    success(app.try_publish(body(&complete)).await);
    app.finish().await;
}

#[tokio::test]
async fn a_release_with_a_reader_that_always_times_out_can_be_published() {
    let app = SbomApp::new().await;
    let readers = app.project_path("lock-file-parsers");
    success(
        app.app
            .post(&readers, wasm_with_never_ending_lock_parse(&app).await)
            .await,
    );
    app.wait_for_packages_and_set_manufacturer().await;
    let page = app.sbom().await;
    assert!(asks_file(&page, "acme.lock"));
    let key = page["change_key"].as_str().expect("a key").to_owned();
    let body = |key: &str| json!({ "evaluation": app.build, "change_key": key, "reason": "Later" });

    let parts: Vec<&str> = key.split('-').collect();
    let of_read_file = [parts[0], "0", parts[2]].join("-");
    let code = app.assert_publish_conflict_code(body(&of_read_file)).await;
    assert_eq!(code, "release_changed_meanwhile");

    let published = success(app.try_publish(body(&key)).await);
    assert_eq!(published["open_questions"], page["state"]["open_questions"]);
    let stored = async || {
        let release = app.app.db.find::<EProductRelease>(app.release).await;
        release.expect("the release")
    };
    let after = stored().await;
    assert_eq!(after.numbers_key.as_deref(), Some("lock_reader_timed_out"));
    assert_eq!(after.changed_since_published, Some(false));

    let typed = json!({ "packages": [{ "name": "typed-by-hand", "version": "2.1" }] });
    let by_hand = contents("nix:gateway@1.2.0", "src/acme.lock", typed);
    app.save(vec![by_hand]).await;
    let answered = app.sbom().await;
    assert!(!asks_file(&answered, "acme.lock"));
    assert!(has_package(&answered, "typed-by-hand"));
    assert_eq!(answered["unread_lock_files"], json!([]));
    assert_eq!(answered["state"]["open_questions_can_change"], true);
    let key = answered["change_key"].as_str().expect("a key");
    success(app.try_publish(body(key)).await);
    app.finish().await;
}

async fn assert_answered_lock_file_blocks_publishing_until_read_again(path: &str) {
    let app = SbomApp::with_source_files(vec![file(path, ACME_LOCK)]).await;
    let readers = app.project_path("lock-file-parsers");
    let endless = wasm_with_never_ending_lock_parse(&app).await;
    success(app.app.post(&readers, endless).await);
    app.wait_for_packages_and_set_manufacturer().await;
    let timed_out = app.sbom().await;
    assert!(asks_file(&timed_out, path), "{timed_out:#}");
    let mut answer = contents(
        "nix:gateway@1.2.0",
        &format!("src/{path}"),
        "lists_no_packages".into(),
    );
    answer["reason"] = "Checked by hand".into();
    app.save(vec![answer]).await;

    let working = app
        .reader_body_from_wat("Acme program", "acme.lock", PARSE_LIBACME_2_1_WASM)
        .await;
    app.replace_reader_program(&working).await;
    let shown = app.sbom().await;
    assert!(has_package(&shown, "libacme"), "{shown:#}");
    assert_eq!(shown["unread_lock_files"], json!([]));
    let body = json!({
        "evaluation": shown["evaluation"],
        "change_key": shown["change_key"],
        "reason": "Later",
    });

    app.add_vendored_file_to_read_lock_files_again().await;
    let other_reads = ReleaseReadGuard::acquire(app.app.project.id.into_inner()).await;
    let (refused, while_busy) = tokio::join!(app.try_publish(body.clone()), app.sbom());
    drop(other_reads);
    assert_eq!(refused.status_code(), StatusCode::CONFLICT, "{path}");
    let code = refused.json::<Value>()["code"].clone();
    assert_eq!(code, "lock_files_not_read");
    assert_eq!(
        while_busy["unread_lock_files"],
        json!([format!("src/{path}")])
    );
    assert_ne!(while_busy["change_key"], shown["change_key"]);
    assert!(app.list_published_sboms().await.is_empty());

    success(app.try_publish(body).await);
    let published = json_of(&app.download_file_bytes(1, "cyclonedx").await);
    let components = published["components"].as_array().expect("components");
    let mut names = components.iter().map(|component| &component["name"]);
    assert!(names.any(|name| name == "libacme"), "{components:#?}");
    app.finish().await;
}

#[tokio::test]
async fn an_answered_subfolder_lock_file_that_is_unread_again_blocks_publishing() {
    assert_answered_lock_file_blocks_publishing_until_read_again("frontend/acme.lock").await;
}

#[tokio::test]
async fn an_answered_top_level_lock_file_that_is_unread_again_blocks_publishing() {
    assert_answered_lock_file_blocks_publishing_until_read_again("acme.lock").await;
}

async fn assert_answer_typed_while_the_lock_file_is_busy_is_kept(path: &str) {
    let app = SbomApp::with_source_files(vec![file(path, ACME_LOCK)]).await;
    let readers = app.project_path("lock-file-parsers");
    let endless = wasm_with_never_ending_lock_parse(&app).await;
    success(app.app.post(&readers, endless).await);
    app.wait_for_packages_and_set_manufacturer().await;
    let asked = app.sbom().await;
    assert!(asks_file(&asked, path), "{asked:#}");

    app.add_vendored_file_to_read_lock_files_again().await;
    let other_reads = ReleaseReadGuard::acquire(app.app.project.id.into_inner()).await;
    let question = format!("src/{path}");
    let typed = json!({ "packages": [{ "name": "typed-by-hand", "version": "2.1" }] });
    let answer = contents("nix:gateway@1.2.0", &question, typed);
    app.save(vec![answer]).await;
    let while_busy = app.sbom().await;
    let refused = app.try_publish(json!({ "reason": "Later" })).await;
    drop(other_reads);
    assert_eq!(while_busy["unread_lock_files"], json!([question]));
    assert!(!has_package(&while_busy, "typed-by-hand"));
    assert_eq!(refused.status_code(), StatusCode::CONFLICT, "{path}");
    assert_eq!(refused.json::<Value>()["code"], "lock_files_not_read");

    let timed_out = app.sbom().await;
    assert_eq!(timed_out["unread_lock_files"], json!([]));
    assert!(!asks_file(&timed_out, path), "{timed_out:#}");
    assert!(has_package(&timed_out, "typed-by-hand"), "{timed_out:#}");
    let key = timed_out["change_key"].as_str().expect("a key");
    let body = json!({ "evaluation": app.build, "change_key": key, "reason": "Later" });
    success(app.try_publish(body).await);
    app.finish().await;
}

#[tokio::test]
async fn an_answer_typed_while_a_subfolder_lock_file_is_busy_is_kept() {
    assert_answer_typed_while_the_lock_file_is_busy_is_kept("frontend/acme.lock").await;
}

#[tokio::test]
async fn an_answer_typed_while_a_top_level_lock_file_is_busy_is_kept() {
    assert_answer_typed_while_the_lock_file_is_busy_is_kept("acme.lock").await;
}

#[tokio::test]
async fn packages_read_after_a_busy_time_replace_the_answer_typed_meanwhile() {
    let app = SbomApp::with_publishable_sbom().await;
    let other_reads = ReleaseReadGuard::acquire(app.app.project.id.into_inner()).await;
    let typed = json!({ "packages": [{ "name": "typed-by-hand", "version": "2.1" }] });
    let answer = contents("nix:gateway@1.2.0", "src/acme.lock", typed);
    let saved = app.save(vec![answer]).await;
    drop(other_reads);
    assert_eq!(saved["sbom"]["unread_lock_files"], json!(["src/acme.lock"]));

    let read = app.sbom().await;
    assert_eq!(read["unread_lock_files"], json!([]));
    assert!(!asks_file(&read, "acme.lock"), "{read:#}");
    assert!(has_package(&read, "libacme"), "{read:#}");
    assert!(!has_package(&read, "typed-by-hand"), "{read:#}");
    let key = read["change_key"].as_str().expect("a key");
    let body = json!({ "evaluation": app.build, "change_key": key, "reason": "Later" });
    success(app.try_publish(body).await);
    app.finish().await;
}

#[tokio::test]
async fn published_updates_name_the_release_that_changed_and_publish_the_others() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let other_build = app.add_release(Some("1.3")).await;
    let other_answers = app.add_release(Some("1.4")).await;
    let unseen = app.add_release(Some("1.5")).await;
    let seen = async |release: ProductReleaseId| {
        let sbom = app.sbom_of(release).await;
        json!({
            "release": release,
            "evaluation": sbom["evaluation"],
            "change_key": sbom["change_key"],
        })
    };
    let first = seen(app.release).await;
    let mut second = seen(other_build).await;
    second["evaluation"] = json!(EvaluationId::now_v7());
    let third = seen(other_answers).await;
    let body = json!({
        "evaluation": app.build,
        "answers": [answer("product", "license", "MIT".into())],
    });
    let path = format!("/releases/{other_answers}/answers");
    success(app.app.post(&path, body).await);

    let product = app.app.db.rows::<EProduct>().await.remove(0).id;
    let path = format!("/products/{product}/published-updates");
    let mut body = json!({
        "releases": [app.release, other_build, other_answers, unseen],
        "seen_releases": [first, second, third],
        "reason": "Later",
    });
    let results = success(app.app.post(&path, body.clone()).await);
    let code = |at: usize| results[at]["failure"]["code"].clone();
    assert_eq!(code(0), Value::Null, "{results:#}");
    assert_eq!(code(1), "release_changed_meanwhile", "{results:#}");
    assert_eq!(code(2), "release_changed_meanwhile", "{results:#}");
    assert_eq!(code(3), Value::Null, "{results:#}");
    assert_eq!(app.list_published_sboms().await.len(), 1);

    let mut twice = body.clone();
    let stale = twice["seen_releases"][2].clone();
    let fresh = seen(other_answers).await;
    twice["seen_releases"] = json!([stale, fresh]);
    let message = refused(app.app.post(&path, twice).await, StatusCode::BAD_REQUEST);
    assert!(message.contains(&other_answers.to_string()), "{message}");

    body["releases"] = json!([app.release]);
    let message = refused(app.app.post(&path, body).await, StatusCode::BAD_REQUEST);
    assert!(message.contains("seen_releases"), "{message}");
    app.finish().await;
}

#[tokio::test]
async fn published_updates_of_a_busy_server_ask_to_try_again_without_naming_a_header() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let permits = Arc::clone(&app.app.dependency_closure_permits);
    let all = u32::try_from(permits.available_permits()).unwrap();
    let _all_permits = permits.acquire_many_owned(all).await.expect("all permits");
    let product = app.app.db.rows::<EProduct>().await.remove(0).id;
    let path = format!("/products/{product}/published-updates");
    let body = json!({ "releases": [app.release], "reason": "Later" });
    let results = success(app.app.post(&path, body).await);
    let failure = &results[0]["failure"];
    assert_eq!(failure["code"], "service_unavailable", "{results:#}");
    assert_eq!(
        failure["message"],
        "The server is busy with other SBOMs. Try again in a few minutes."
    );
    app.finish().await;
}

#[tokio::test]
async fn a_published_release_counts_as_changed_after_an_answer_and_a_new_manufacturer_and_not_after_undo()
 {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    let published = app.publish_with_reason().await;
    let db = &app.app.db;
    let kind = i16::from(PendingDeliveryKind::FinishReleaseSbom);
    let release_path = format!("/releases/{}", app.release);
    let recount = async || {
        let counted = app.run_queued_finish_sbom_jobs().await;
        assert_eq!(counted, 1, "one recount waits");
        let release = success(app.app.get(&release_path).await);
        release["changed_since_published"].clone()
    };
    db.execute("DELETE FROM pending_delivery").await;
    let release = success(app.app.get(&release_path).await);
    assert_eq!(release["changed_since_published"], false);
    assert_eq!(
        release["published"]["open_questions"],
        published["open_questions"]
    );
    assert!(db.rows::<EPendingDelivery>().await.is_empty());

    let answer = answer(&crate_id(0), "license", "ISC".into());
    let saved = app.save(vec![answer]).await;
    assert_eq!(recount().await, true);
    success(app.undo(&saved).await);
    assert_eq!(recount().await, false);

    let manufacturer = json!({ "name": "Other AG", "contact": "info@example.com" });
    let path = app.project_path("manufacturer");
    success(app.app.put(&path, manufacturer).await);
    db.execute(&format!("DELETE FROM pending_delivery WHERE kind = {kind}"))
        .await;
    success(app.app.get(&release_path).await);
    assert_eq!(recount().await, true);
    app.finish().await;
}

#[tokio::test]
async fn attaching_a_published_sbom_again_queues_the_upload_with_an_audit_entry() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.patch_product_settings(json!({ "attach_to_git_host_release": true }))
        .await;
    let db = &app.app.db;
    db.execute("UPDATE product_release SET git_tag_name = 'v2.4.0'")
        .await;
    let published = app.publish_with_reason().await;
    assert_eq!(published["attachment_status"], "Waiting");
    assert_eq!(published["build_git_tag_name"], "v2.4.0");
    let of_same_commit = "SELECT s.id::text FROM released_sbom s \
        JOIN product_release r ON r.id = s.release JOIN evaluation e ON e.id = r.evaluation \
        JOIN commit c ON c.id = e.commit AND c.hash = s.commit_hash";
    assert_eq!(db.texts(of_same_commit).await.len(), 1);
    let kind = i16::from(PendingDeliveryKind::UploadPublishedSboms);
    let take_queued = format!("DELETE FROM pending_delivery WHERE kind = {kind} RETURNING key");
    assert_eq!(db.texts(&take_queued).await, [app.release.to_string()]);
    db.execute(
        "UPDATE released_sbom SET attachment_status = 3, attachment_message = 'No permission.'",
    )
    .await;
    let failed = app.list_published_sboms().await.remove(0);
    assert_eq!(failed["attachment_status"], "Failed");
    assert_eq!(failed["attachment_message"], "No permission.");

    db.execute("UPDATE product_release SET git_tag_name = NULL")
        .await;
    let path = app.path("published/1/attachment");
    let waiting = success(app.app.post(&path, json!({})).await);

    assert_eq!(waiting["document_version"], 1);
    assert_eq!(waiting["attachment_status"], "Waiting");
    assert_eq!(waiting["attachment_message"], Value::Null);
    assert_eq!(db.texts(&take_queued).await, [app.release.to_string()]);
    let audit = app.audit("release.sbom.attach").await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0]["metadata"]["document_version"], 1);
    assert_eq!(
        audit[0]["metadata"]["release_id"],
        json!(app.release.to_string())
    );
    app.finish().await;
}

#[tokio::test]
async fn only_the_newest_sbom_of_a_tagged_release_can_be_attached_again() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    let db = &app.app.db;
    let attach = |number: u32| app.path(&format!("published/{number}/attachment"));
    let attach_first = async || {
        refused(
            app.app.post(&attach(1), json!({})).await,
            StatusCode::CONFLICT,
        )
    };

    db.execute("UPDATE product_release SET git_tag_name = 'v2.4.0'")
        .await;
    app.patch_product_settings(json!({ "attach_to_git_host_release": true }))
        .await;
    assert!(attach_first().await.contains("Git tag"));
    db.execute("UPDATE released_sbom SET build_git_tag_name = 'v2.4.0'")
        .await;
    app.patch_product_settings(json!({ "attach_to_git_host_release": false }))
        .await;
    assert!(attach_first().await.contains("product settings"));
    app.patch_product_settings(json!({ "attach_to_git_host_release": true }))
        .await;
    db.execute("UPDATE released_sbom SET document_version = 2")
        .await;
    db.insert_released_sbom(app.release).await;
    db.execute("UPDATE released_sbom SET build_git_tag_name = 'v2.4.0'")
        .await;
    assert!(attach_first().await.contains("newer published SBOM"));

    refused(
        app.app.post(&attach(3), json!({})).await,
        StatusCode::NOT_FOUND,
    );
    app.app.sign_in_with_role(Some(BASE_ROLE_VIEW_ID)).await;
    let sent = app.app.post(&attach(2), json!({})).await;
    sent.assert_status(StatusCode::FORBIDDEN);
    assert!(app.audit("release.sbom.attach").await.is_empty());
    let kind = PendingDeliveryKind::UploadPublishedSboms;
    let queued = db.rows::<EPendingDelivery>().await;
    assert!(queued.iter().all(|row| row.kind != kind), "{queued:?}");
    app.finish().await;
}
