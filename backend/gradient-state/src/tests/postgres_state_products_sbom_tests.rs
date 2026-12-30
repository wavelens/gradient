/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::fixtures::CapturedLogs;
use super::postgres_state_apply_account_identity_tests::TemporaryCredentialsDirectoryAndCryptSecretWithStateApply;
use crate::StateConfiguration;
use crate::export::PATH_PLACEHOLDER;
use gradient_db::rows::insert;
use gradient_db::sbom::{LockFileToRead, ReleaseReadLimits, load_release_lock_packages};
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_entity::package_field_override::PackageField;
use gradient_entity::pending_delivery::PendingDeliveryKind;
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_fixtures::TEST_PGP_PUBLIC_KEY;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_fixtures::shape::shape;
use gradient_sbom_wasm::SingleUploadCheckGuard;
use gradient_types::*;
use sea_orm::prelude::Uuid;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, DatabaseConnection, IntoActiveModel};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tempfile::TempDir;

const GATEWAY: &str = "packages.x86_64-linux.gateway";
const LICENSE_TEXT: &str = "All rights reserved.\n";

fn wasm_reporting_one_package(package: &str) -> Vec<u8> {
    let output = json!({ "packages": [{ "name": package, "version": "1" }] }).to_string();
    let program = format!(
        r#"(module
          (memory (export "memory") 1)
          (data (i32.const 8) "{}")
          (func (export "alloc") (param i32) (result i32) (i32.const 1024))
          (func (export "parse") (param i32 i32 i32 i32) (result i64) (i64.const {})))"#,
        output.replace('"', "\\\""),
        (8_u64 << 32) | output.len() as u64,
    );
    wat::parse_str(program).unwrap()
}

struct DeclaredProducts {
    test_db: TestDatabase,
    db: DatabaseConnection,
    state: TemporaryCredentialsDirectoryAndCryptSecretWithStateApply,
    files: TempDir,
}

impl DeclaredProducts {
    async fn new() -> Self {
        Self::on(TestDatabase::create().await).await
    }

    async fn on(test_db: TestDatabase) -> Self {
        let db = test_db.connection();
        if test_db.rows::<ERole>().await.is_empty() {
            let role = rows::admin_role().into_active_model();
            role.insert(&db).await.unwrap();
        }
        let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
        state.write_project_private_key("acme");
        let files = TempDir::new().unwrap();
        std::fs::write(files.path().join("license.txt"), LICENSE_TEXT).unwrap();
        std::fs::write(
            files.path().join("reader.wasm"),
            wasm_reporting_one_package("libacme"),
        )
        .unwrap();
        Self {
            test_db,
            db,
            state,
            files,
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.files.path().join(name)
    }

    fn declared(&self) -> Value {
        json!({
            "users": {
                "admin": { "username": "admin", "name": "Admin", "email": "admin@x.io" }
            },
            "projects": {
                "acme": {
                    "name": "acme", "display_name": "ACME", "private_key_file": "k",
                    "public": false, "created_by": "admin",
                    "sbom": {
                        "manufacturer": {
                            "name": "Acme GmbH",
                            "contact": "sbom@acme.example",
                            "security_contact": "https://acme.example/security",
                            "report_encryption_key": TEST_PGP_PUBLIC_KEY,
                            "signing_cache": null
                        },
                        "custom_licenses": [{
                            "license_ref": "LicenseRef-Acme",
                            "name": "Acme License",
                            "text_file": self.file("license.txt")
                        }],
                        "lock_file_parsers": [
                            {
                                "name": "Acme columns",
                                "file_pattern": "acme.lock",
                                "pname": null,
                                "settings": {
                                    "separator": { "text": ";" },
                                    "columns": ["name", "version"],
                                    "comment_prefixes": ["#"],
                                    "dependency_line_prefix": null,
                                    "ecosystem": "npm",
                                    "without_versions": false
                                },
                                "wasm_path": null
                            },
                            {
                                "name": "Acme program",
                                "file_pattern": "*.acme",
                                "pname": "gateway",
                                "settings": null,
                                "wasm_path": self.file("reader.wasm")
                            }
                        ],
                        "file_patterns": [
                            { "file_pattern": "*.img", "executable": false, "archive": true }
                        ]
                    }
                }
            },
            "tasks": {
                "web": {
                    "name": "web", "project": "acme", "display_name": "Web",
                    "repository": "https://github.com/acme/web", "created_by": "admin",
                    "products": [gateway_product()]
                }
            }
        })
    }

    async fn apply(&self, state: &Value) {
        self.try_apply(state).await.expect("the state applies");
    }

    async fn try_apply(&self, state: &Value) -> Result<(), String> {
        let applied = self.state.apply(&self.db, &state.to_string(), true).await;
        applied.map_err(|error| error.to_string())
    }

    async fn apply_and_keep_undeclared(&self, state: &Value) {
        let applied = self.state.apply(&self.db, &state.to_string(), false).await;
        applied.expect("the state applies");
    }

    async fn project(&self) -> MProject {
        let projects = self.test_db.rows::<EProject>().await;
        let mut projects = projects.into_iter();
        projects.find(|project| project.name == "acme").unwrap()
    }

    async fn web_task(&self) -> Option<MTask> {
        let tasks = self.test_db.rows::<ETask>().await;
        tasks.into_iter().find(|task| task.name == "web")
    }

    async fn product(&self, name: &str) -> Option<MProduct> {
        let products = self.test_db.rows::<EProduct>().await;
        products.into_iter().find(|product| product.name == name)
    }

    async fn apply_and_capture_logs(&self, state: &Value) -> String {
        let logs = CapturedLogs::default();
        let _guard = logs.install_thread_subscriber();
        self.apply(state).await;
        logs.text()
    }

    fn replace_file_placeholders(&self, exported: &Value) -> Value {
        let mut state = exported.clone();
        let sbom = sbom_of(&mut state);
        for (list, option, file) in [
            ("custom_licenses", "text_file", "license.txt"),
            ("lock_file_parsers", "wasm_path", "reader.wasm"),
        ] {
            for entry in sbom[list].as_array_mut().unwrap() {
                if entry[option] == PATH_PLACEHOLDER {
                    entry[option] = json!(self.file(file));
                }
            }
        }
        assert!(!state.to_string().contains(PATH_PLACEHOLDER));
        state
    }

    async fn insert_cache_and_subscription(
        &self,
        mode: CacheSubscriptionMode,
    ) -> (MCache, MProjectCache) {
        let owner = self.test_db.rows::<EUser>().await.remove(0).id;
        let cache = rows::cache_with_id(CacheId::now_v7(), "store", owner);
        let cache = insert::<ECache, _>(&self.db, cache).await.unwrap();
        let project = self.project().await.id;
        let subscription =
            rows::project_cache_link(ProjectCacheId::now_v7(), project, cache.id, mode);
        let subscription = insert::<EProjectCache, _>(&self.db, subscription).await;
        (cache, subscription.unwrap())
    }

    async fn insert_project_manufacturer(&self, signing_cache: Option<CacheId>) -> MManufacturer {
        let manufacturer = MManufacturer {
            project: self.project().await.id,
            name: Some("Own GmbH".into()),
            contact: Some("own@acme.example".into()),
            security_contact: Some("security@acme.example".into()),
            report_encryption_key: Some(TEST_PGP_PUBLIC_KEY.into()),
            signing_cache,
            managed: false,
        };
        insert::<EManufacturer, _>(&self.db, manufacturer)
            .await
            .unwrap()
    }

    async fn insert_published_sbom(&self, product: ProductId) {
        let release = self.insert_unpublished_release(product, "1.0").await;
        self.test_db.insert_released_sbom(release.id).await;
    }

    async fn insert_unpublished_release(
        &self,
        product: ProductId,
        version: &str,
    ) -> MProductRelease {
        let release = MProductRelease {
            id: ProductReleaseId::now_v7(),
            product,
            version: Some(version.into()),
            packages: vec![GATEWAY.into()],
            serial: Uuid::now_v7(),
            created_at: now(),
            ..Default::default()
        };
        insert::<EProductRelease, _>(&self.db, release)
            .await
            .unwrap()
    }

    async fn read_release_lock_package_names(&self, path: &str) -> Vec<String> {
        self.try_read_release_lock_package_names(path)
            .await
            .unwrap()
    }

    async fn try_read_release_lock_package_names(&self, path: &str) -> Result<Vec<String>, String> {
        let text = Uuid::now_v7().to_string();
        let sha256 = Sha256::digest(&text).to_vec();
        self.test_db
            .execute(&format!(
                "INSERT INTO sbom_file_text (sha256, text) VALUES ('\\x{}', '\\x{}')",
                hex::encode(&sha256),
                hex::encode(&text),
            ))
            .await;
        let file = LockFileToRead {
            path: path.to_owned(),
            pname: "gateway".to_owned(),
            size: i64::try_from(text.len()).ok(),
            sha256,
            ..Default::default()
        };
        let (project, limits) = (self.project().await.id, ReleaseReadLimits::default());
        let read = load_release_lock_packages(&self.db, project, vec![file], limits).await;
        let packages = read.unwrap().remove(0).1;
        let packages = packages.map_err(|reason| format!("{reason:?}"))?.packages;
        Ok(packages.into_iter().map(|package| package.name).collect())
    }

    async fn deliveries(&self, kind: PendingDeliveryKind) -> usize {
        let deliveries = self.test_db.rows::<EPendingDelivery>().await;
        let of_kind = |delivery: &&MPendingDelivery| delivery.kind == kind;
        deliveries.iter().filter(of_kind).count()
    }

    async fn sbom_rows(&self) -> String {
        format!(
            "{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}",
            self.test_db.rows::<EManufacturer>().await,
            self.test_db.rows::<ECustomLicense>().await,
            self.test_db.rows::<ELockFileParser>().await,
            self.test_db.rows::<EProjectFilePattern>().await,
            self.test_db.rows::<EProduct>().await,
            self.test_db.rows::<EProductRelease>().await,
            self.test_db.rows::<EPendingDelivery>().await,
            self.test_db.rows::<EEvaluation>().await,
        )
    }
}

fn gateway_product() -> Value {
    json!({
        "name": "gateway",
        "packages": [GATEWAY],
        "tag_patterns": ["v*"],
        "next_release_branch": "main",
        "publish_only_when_complete": true,
        "attach_to_git_host_release": true,
        "public_page": true
    })
}

fn sbom_of(state: &mut Value) -> &mut Value {
    &mut state["projects"]["acme"]["sbom"]
}

fn error_fields(state: &Value) -> Vec<String> {
    let config: StateConfiguration = serde_json::from_value(state.clone()).unwrap();
    let errors = config.validate().errors;
    errors.into_iter().map(|error| error.field).collect()
}

#[tokio::test]
async fn a_project_sbom_block_is_provisioned_and_exported() {
    let t = DeclaredProducts::new().await;
    let declared = t.declared();

    t.apply(&declared).await;
    let manufacturers = t.test_db.rows::<EManufacturer>().await;
    let licenses = t.test_db.rows::<ECustomLicense>().await;
    let readers = t.test_db.rows::<ELockFileParser>().await;
    let patterns = t.test_db.rows::<EProjectFilePattern>().await;
    let exported = crate::export::export_state(&t.db).await.unwrap();

    let project = t.project().await.id;
    assert_eq!(
        manufacturers,
        [MManufacturer {
            project,
            name: Some("Acme GmbH".into()),
            contact: Some("sbom@acme.example".into()),
            security_contact: Some("https://acme.example/security".into()),
            report_encryption_key: Some(TEST_PGP_PUBLIC_KEY.into()),
            signing_cache: None,
            managed: true,
        }]
    );
    let license = &licenses[0];
    assert_eq!(
        (license.license_ref.as_str(), license.text.as_str()),
        ("LicenseRef-Acme", LICENSE_TEXT)
    );
    assert!(licenses.len() == 1 && license.managed);
    let program = readers.iter().find(|reader| reader.wasm.is_some()).unwrap();
    assert_eq!(program.wasm, Some(wasm_reporting_one_package("libacme")));
    assert_eq!(program.pname.as_deref(), Some("gateway"));
    assert!(readers.len() == 2 && readers.iter().all(|reader| reader.managed));
    assert_eq!(
        patterns,
        [MProjectFilePattern {
            project,
            file_pattern: "*.img".into(),
            executable: false,
            archive: true,
            managed: true,
        }]
    );

    let configuration = serde_json::to_value(&exported.configuration).unwrap();
    let mut expected = declared["projects"]["acme"]["sbom"].clone();
    expected["custom_licenses"][0]["text_file"] = "REPLACE_WITH_PATH".into();
    expected["lock_file_parsers"][1]["wasm_path"] = "REPLACE_WITH_PATH".into();
    assert_eq!(configuration["projects"]["acme"]["sbom"], expected);
    assert_eq!(
        configuration["tasks"]["web"]["products"],
        json!([gateway_product()])
    );
    let notes = exported.omission_notes_for_admin;
    assert!(
        notes
            .iter()
            .any(|note| note.starts_with("projects.acme.sbom")),
        "{notes:?}"
    );
    t.test_db.finish().await;
}

#[tokio::test]
async fn the_export_notes_products_of_a_task_from_gradient_toml() {
    let t = DeclaredProducts::new().await;
    t.apply(&t.declared()).await;
    let task = t.web_task().await.unwrap();
    let source = gradient_db::project_git_repository::insert(
        &t.db,
        task.project,
        &task.repository,
        None,
        false,
        None,
    )
    .await
    .unwrap();
    let mut task = task.into_active_model();
    task.source_repository = Set(Some(source.id));
    task.update(&t.db).await.unwrap();

    let exported = crate::export::export_state(&t.db).await.unwrap();

    assert!(exported.configuration.tasks.is_empty());
    let notes = exported.omission_notes_for_admin;
    let about_products = notes
        .iter()
        .filter(|note| note.starts_with("tasks.web.products: "));
    assert_eq!(about_products.count(), 1, "{notes:?}");
    t.test_db.finish().await;
}

#[tokio::test]
async fn task_products_are_managed_and_read_only() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();

    t.apply(&declared).await;
    let created = t.product("gateway").await.expect("the declared product");
    let own = MProduct {
        id: ProductId::now_v7(),
        task: created.task,
        name: "own".into(),
        packages: vec![GATEWAY.into()],
        ..Default::default()
    };
    let own = own.into_active_model().insert(&t.db).await.unwrap();
    declared["tasks"]["web"]["products"][0]["public_page"] = false.into();
    declared["tasks"]["web"]["products"][0]["next_release_branch"] = Value::Null;
    t.apply(&declared).await;
    let changed = t.product("gateway").await.expect("the declared product");

    assert_eq!(
        created,
        MProduct {
            id: created.id,
            task: t.web_task().await.unwrap().id,
            name: "gateway".into(),
            packages: vec![GATEWAY.into()],
            tag_patterns: vec!["v*".into()],
            next_release_branch: Some("main".into()),
            publish_only_when_complete: true,
            attach_to_git_host_release: true,
            public_page: true,
            managed: true,
        }
    );
    assert_eq!(
        changed,
        MProduct {
            next_release_branch: None,
            public_page: false,
            ..created
        }
    );
    assert_eq!(t.product("own").await, Some(own));
    assert!(t.test_db.rows::<EProductRelease>().await.is_empty());
    t.test_db.finish().await;
}

#[tokio::test]
async fn licenses_and_readers_of_users_survive_a_server_start() {
    let t = DeclaredProducts::new().await;
    let declared = t.declared();
    t.apply(&declared).await;
    let project = t.project().await.id;
    let license = MCustomLicense {
        id: CustomLicenseId::now_v7(),
        project,
        license_ref: "LicenseRef-Own".into(),
        name: "Own".into(),
        text: "Own text".into(),
        managed: false,
    };
    let reader = MLockFileParser {
        id: LockFileParserId::now_v7(),
        project,
        name: "Own".into(),
        file_pattern: "own.lock".into(),
        ..Default::default()
    };
    let pattern = MProjectFilePattern {
        project,
        file_pattern: "*.own".into(),
        archive: true,
        ..Default::default()
    };
    let inserted = license.clone().into_active_model().insert(&t.db).await;
    inserted.unwrap();
    let inserted = reader.clone().into_active_model().insert(&t.db).await;
    inserted.unwrap();
    let inserted = pattern.clone().into_active_model().insert(&t.db).await;
    inserted.unwrap();

    t.apply(&declared).await;

    let licenses = t.test_db.rows::<ECustomLicense>().await;
    let readers = t.test_db.rows::<ELockFileParser>().await;
    let patterns = t.test_db.rows::<EProjectFilePattern>().await;
    assert!(licenses.len() == 2 && licenses.contains(&license));
    assert!(readers.len() == 3 && readers.contains(&reader));
    assert!(patterns.len() == 2 && patterns.contains(&pattern));
    t.test_db.finish().await;
}

#[tokio::test]
async fn a_removed_license_is_deleted_and_a_used_one_becomes_unmanaged() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();
    let mut used = sbom_of(&mut declared)["custom_licenses"][0].clone();
    used["license_ref"] = "LicenseRef-Used".into();
    let licenses = sbom_of(&mut declared)["custom_licenses"].as_array_mut();
    licenses.unwrap().push(used);
    t.apply(&declared).await;
    let answer = MPackageFieldOverride {
        id: PackageFieldOverrideId::now_v7(),
        project: t.project().await.id,
        release: None,
        answer_key: "gateway".into(),
        field: PackageField::License,
        question: None,
        expected_text: None,
        other_package_questions: serde_json::json!([]),
        value: json!("MIT AND LicenseRef-Used"),
        reason: None,
        answer_group_id: Uuid::now_v7(),
        replaced_by: None,
        created_at: now(),
        created_by: None,
        undone_at: None,
        undone_by: None,
    };
    answer.into_active_model().insert(&t.db).await.unwrap();
    for list in ["custom_licenses", "lock_file_parsers", "file_patterns"] {
        sbom_of(&mut declared)[list] = json!([]);
    }
    sbom_of(&mut declared)["manufacturer"] = Value::Null;

    t.apply_and_keep_undeclared(&declared).await;

    let licenses = t.test_db.rows::<ECustomLicense>().await;
    let left: Vec<_> = licenses
        .iter()
        .map(|license| (license.license_ref.as_str(), license.managed))
        .collect();
    assert_eq!(left, [("LicenseRef-Used", false)]);
    assert!(t.test_db.rows::<ELockFileParser>().await.is_empty());
    assert!(t.test_db.rows::<EProjectFilePattern>().await.is_empty());
    let manufacturer = t.test_db.rows::<EManufacturer>().await.remove(0);
    assert_eq!(
        (manufacturer.managed, manufacturer.name.as_deref()),
        (false, Some("Acme GmbH"))
    );
    t.test_db.finish().await;
}

#[tokio::test]
async fn removing_a_product_task_or_project_with_published_sboms_keeps_it_unmanaged_and_the_server_starts()
 {
    let t = DeclaredProducts::new().await;
    let declared = t.declared();
    let mut with_unpublished = declared.clone();
    let mut unpublished = gateway_product();
    unpublished["name"] = "unpublished".into();
    let products = with_unpublished["tasks"]["web"]["products"].as_array_mut();
    products.unwrap().push(unpublished);
    t.apply(&with_unpublished).await;
    let product = t.product("gateway").await.unwrap();
    t.insert_published_sbom(product.id).await;

    let mut without_product = declared.clone();
    without_product["tasks"]["web"]["products"] = json!([]);
    t.apply(&without_product).await;
    let kept_product = t.product("gateway").await.unwrap();
    let deleted_product = t.product("unpublished").await;

    t.apply(&declared).await;
    let declared_again = t.product("gateway").await.unwrap();
    let mut without_task = declared.clone();
    without_task["tasks"] = json!({});
    t.apply(&without_task).await;
    let kept_task = t.web_task().await.unwrap();
    let product_of_kept_task = t.product("gateway").await.unwrap();

    t.apply(&declared).await;
    t.apply(&json!({ "users": declared["users"] })).await;
    let kept_project = t.project().await;
    let licenses = t.test_db.rows::<ECustomLicense>().await;
    let manufacturer = t.test_db.rows::<EManufacturer>().await.remove(0);

    assert!(!kept_product.managed);
    assert_eq!(kept_product.id, product.id);
    assert_eq!(deleted_product, None);
    assert!(declared_again.managed);
    assert!(!kept_task.managed);
    assert!(!product_of_kept_task.managed);
    assert!(!kept_project.managed);
    assert!(!t.web_task().await.unwrap().managed);
    assert!(licenses.iter().all(|license| !license.managed));
    assert!(!manufacturer.managed);
    assert_eq!(t.test_db.rows::<EReleasedSbom>().await.len(), 1);
    t.test_db.finish().await;
}

#[tokio::test]
async fn a_removed_project_without_published_sboms_is_deleted_with_its_products() {
    let t = DeclaredProducts::new().await;
    let declared = t.declared();
    t.apply(&declared).await;

    t.apply(&json!({ "users": declared["users"] })).await;

    assert!(t.test_db.rows::<EProject>().await.is_empty());
    assert!(t.test_db.rows::<EProduct>().await.is_empty());
    t.test_db.finish().await;
}

#[tokio::test]
async fn a_removed_task_or_project_warns_about_the_deleted_releases() {
    for (kind, name) in [("task", "acme/web"), ("project", "acme")] {
        let t = DeclaredProducts::new().await;
        let mut declared = t.declared();
        declared["tasks"]["web"]["products"][0]["next_release_branch"] = Value::Null;
        t.apply(&declared).await;
        let gateway = t.product("gateway").await.unwrap();
        t.insert_unpublished_release(gateway.id, "1.0").await;
        declared["tasks"] = json!({});
        if kind == "project" {
            declared = json!({ "users": declared["users"] });
        }

        let logs = t.apply_and_capture_logs(&declared).await;

        let is_warning = |line: &&str| {
            [" WARN ", "deleted_releases=1", "versions=\"1.0\""]
                .iter()
                .all(|text| line.contains(text))
                && line.contains(&format!("kind=\"{kind}\" name=\"{name}\""))
        };
        assert_eq!(logs.lines().filter(is_warning).count(), 1, "{logs}");
        t.test_db.finish().await;
    }
}

#[tokio::test]
async fn a_removed_product_stays_editable_when_the_state_deletes_nothing() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();
    t.apply(&declared).await;

    declared["tasks"]["web"]["products"] = json!([]);
    t.apply_and_keep_undeclared(&declared).await;

    assert!(!t.product("gateway").await.unwrap().managed);
    t.test_db.finish().await;
}

#[tokio::test]
async fn a_project_with_deletion_in_progress_does_not_stop_the_server_start() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();
    t.apply(&declared).await;
    t.test_db
        .execute("UPDATE project SET deleting_server_instance = gen_random_uuid()")
        .await;

    declared["tasks"]["web"]["products"] = json!([]);
    sbom_of(&mut declared)["custom_licenses"] = json!([]);
    t.apply(&declared).await;

    assert!(t.product("gateway").await.unwrap().managed);
    assert!(!t.test_db.rows::<ECustomLicense>().await.is_empty());
    t.test_db.finish().await;
}

#[tokio::test]
async fn an_invalid_contact_names_the_option() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();
    assert_eq!(error_fields(&declared), Vec::<String>::new());

    let sbom = sbom_of(&mut declared);
    sbom["manufacturer"]["contact"] = "Jane Doe".into();
    sbom["manufacturer"]["report_encryption_key"] =
        TEST_PGP_PUBLIC_KEY.replace("PUBLIC", "PRIVATE").into();
    sbom["custom_licenses"][0]["license_ref"] = "Acme".into();
    sbom["lock_file_parsers"][0]["settings"]["columns"] = json!([]);
    sbom["lock_file_parsers"][1]["settings"] =
        json!({ "separator": "whitespace", "columns": ["name", "version"] });
    sbom["file_patterns"][0]["file_pattern"] = "a/b".into();
    declared["tasks"]["web"]["products"][0]["packages"] = json!([]);
    let mut errors = error_fields(&declared);
    errors.sort();

    assert_eq!(
        errors,
        [
            "projects.acme.sbom.custom_licenses.Acme.license_ref",
            "projects.acme.sbom.file_patterns.a/b.file_pattern",
            "projects.acme.sbom.lock_file_parsers.Acme columns.settings",
            "projects.acme.sbom.lock_file_parsers.Acme program.wasm_path",
            "projects.acme.sbom.manufacturer.contact",
            "projects.acme.sbom.manufacturer.report_encryption_key",
            "tasks.web.products.gateway",
        ]
    );
    t.test_db.finish().await;
}

#[tokio::test]
async fn entries_declared_twice_name_the_option() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();
    for list in ["custom_licenses", "lock_file_parsers", "file_patterns"] {
        let entries = sbom_of(&mut declared)[list].as_array_mut().unwrap();
        entries.push(entries[0].clone());
    }
    let products = declared["tasks"]["web"]["products"].as_array_mut();
    products.unwrap().push(gateway_product());
    let mut errors = error_fields(&declared);
    errors.sort();

    assert_eq!(
        errors,
        [
            "projects.acme.sbom.custom_licenses.LicenseRef-Acme.license_ref",
            "projects.acme.sbom.file_patterns.*.img.file_pattern",
            "projects.acme.sbom.lock_file_parsers.Acme columns.file_pattern",
            "tasks.web.products.gateway.name",
        ]
    );
    t.test_db.finish().await;
}

#[tokio::test]
async fn a_signing_cache_without_a_write_subscription_names_the_option() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();
    t.apply(&declared).await;
    let (cache, subscription) = t
        .insert_cache_and_subscription(CacheSubscriptionMode::ReadOnly)
        .await;
    let mut subscription = subscription.into_active_model();
    sbom_of(&mut declared)["manufacturer"]["signing_cache"] = "store".into();

    let refused = t.try_apply(&declared).await.unwrap_err();
    let deliveries_after_refusal = t.deliveries(PendingDeliveryKind::SignPublishedSboms).await;
    subscription.mode = Set(CacheSubscriptionMode::ReadWrite);
    subscription.update(&t.db).await.unwrap();
    t.apply(&declared).await;
    let manufacturer = t.test_db.rows::<EManufacturer>().await.remove(0);
    let deliveries = t.deliveries(PendingDeliveryKind::SignPublishedSboms).await;

    assert!(
        refused.contains("'projects.acme.sbom.manufacturer.signing_cache'"),
        "{refused}"
    );
    assert_eq!(deliveries_after_refusal, 0);
    assert_eq!(manufacturer.signing_cache, Some(cache.id));
    assert_eq!(deliveries, 1);
    t.test_db.finish().await;
}

#[tokio::test]
async fn an_unusable_file_names_the_option_and_changes_nothing() {
    let t = DeclaredProducts::new().await;
    std::fs::write(t.file("text.wasm"), "not a program").unwrap();
    std::fs::write(t.file("binary.txt"), [0xff, 0xfe]).unwrap();
    let license = "projects.acme.sbom.custom_licenses.LicenseRef-Acme.text_file'";
    let program = "projects.acme.sbom.lock_file_parsers.Acme program.wasm_path'";
    let cases = [
        ("custom_licenses", 0, "text_file", "missing.txt", license),
        ("custom_licenses", 0, "text_file", "binary.txt", license),
        ("lock_file_parsers", 1, "wasm_path", "missing.wasm", program),
        ("lock_file_parsers", 1, "wasm_path", "text.wasm", program),
    ];
    for (list, entry, option, file, expected) in cases {
        let mut declared = t.declared();
        sbom_of(&mut declared)[list][entry][option] = json!(t.file(file));

        let refused = t.try_apply(&declared).await.unwrap_err();

        assert!(refused.contains(expected), "{refused}");
        assert!(t.test_db.rows::<EProject>().await.is_empty());
    }
    t.test_db.finish().await;
}

#[tokio::test]
async fn program_compiles_and_reads_lock_file() {
    let t = DeclaredProducts::new().await;
    let declared = t.declared();
    t.apply(&declared).await;
    let names = t.read_release_lock_package_names("src/gateway.acme").await;
    assert_eq!(names, ["libacme"]);

    let project = t.project().await.id.into_inner();
    let other_check = SingleUploadCheckGuard::try_acquire(project).unwrap();
    let logs = t.apply_and_capture_logs(&declared).await;
    drop(other_check);
    assert!(!logs.contains("server is busy"), "{logs}");

    std::fs::write(t.file("reader.wasm"), wasm_reporting_one_package("newer")).unwrap();
    t.apply(&declared).await;
    let names = t.read_release_lock_package_names("src/gateway.acme").await;
    assert_eq!(names, ["newer"]);
    t.test_db.finish().await;
}

#[tokio::test]
async fn a_program_that_a_busy_server_cannot_check_is_stored_and_checked_at_its_first_use() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();
    t.apply(&declared).await;
    let readers = &mut sbom_of(&mut declared)["lock_file_parsers"];
    let mut same_program = readers[1].clone();
    same_program["name"] = "Acme copy".into();
    same_program["file_pattern"] = "*.copy".into();
    readers.as_array_mut().unwrap().push(same_program);
    let project = t.project().await.id.into_inner();
    let without_memory = b"\0asm\x01\0\0\0".to_vec();
    let cases = [
        (
            wasm_reporting_one_package("newer"),
            Ok(vec!["newer".to_owned()]),
        ),
        (without_memory, Err("memory")),
    ];
    for (program, first_use) in cases {
        std::fs::write(t.file("reader.wasm"), &program).unwrap();
        let other_check = SingleUploadCheckGuard::try_acquire(project).unwrap();
        let logs = t.apply_and_capture_logs(&declared).await;
        drop(other_check);

        assert!(logs.contains("server is busy"), "{logs}");
        let option = "projects.acme.sbom.lock_file_parsers.Acme program.wasm_path";
        assert_eq!(logs.matches(option).count(), 1, "{logs}");
        let readers = t.test_db.rows::<ELockFileParser>().await;
        let stored = readers
            .iter()
            .filter(|row| row.wasm.as_ref() == Some(&program));
        assert_eq!(stored.count(), 2);
        let read = t
            .try_read_release_lock_package_names("src/gateway.acme")
            .await;
        match (read, first_use) {
            (Ok(names), Ok(expected)) => assert_eq!(names, expected),
            (Err(reason), Err(expected)) => {
                assert!(reason.contains(expected), "{reason}");
            }
            (read, _) => panic!("{read:?}"),
        }
    }
    t.test_db.finish().await;
}

#[tokio::test]
async fn a_refused_wasm_program_names_the_option_and_changes_nothing() {
    let t = DeclaredProducts::new().await;
    std::fs::write(t.file("reader.wasm"), b"\0asm\x01\0\0\0").unwrap();

    let refused = t.try_apply(&t.declared()).await.unwrap_err();

    let option = "projects.acme.sbom.lock_file_parsers.Acme program.wasm_path'";
    assert!(refused.contains(option), "{refused}");
    assert!(refused.contains("memory"), "{refused}");
    assert!(t.test_db.rows::<EProject>().await.is_empty());
    t.test_db.finish().await;
}

#[tokio::test]
async fn a_restart_reads_releases_again_only_after_a_changed_reader_or_pattern() {
    let evaluation = EvaluationId::now_v7();
    let test_db = shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Completed)
        .wildcard("packages.*.*")
        .branch("refs/heads/main")
        .evaluation_option(|evaluation| evaluation.commit_was_branch_head = true)
        .derivation("a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1-gateway-1.0.drv")
        .pname("gateway")
        .output("b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1")
        .job()
        .entry_point(GATEWAY)
        .build_status(BuildStatus::Completed)
        .into_database()
        .await;
    let t = DeclaredProducts::on(test_db).await;
    let mut declared = t.declared();
    let mut without_products = declared.clone();
    without_products["tasks"]["web"]["products"] = json!([]);
    t.apply_and_keep_undeclared(&without_products).await;
    let web = t.web_task().await.unwrap().id;
    t.test_db.move_evaluation_to_task(evaluation, web).await;
    t.test_db
        .insert_release_for_evaluation(evaluation, Some("1.0"))
        .await;
    let is_sbom = |evaluation: &&MEvaluation| evaluation.kind == EvaluationKind::Sbom;
    t.apply_and_keep_undeclared(&declared).await;
    let rows = t.sbom_rows().await;
    let started = t.test_db.rows::<EEvaluation>().await;
    let created = t.deliveries(PendingDeliveryKind::CreateReleases).await;

    t.apply_and_keep_undeclared(&declared).await;
    let rows_after_restart = t.sbom_rows().await;

    sbom_of(&mut declared)["lock_file_parsers"][0]["settings"]["ecosystem"] = "cargo".into();
    t.apply_and_keep_undeclared(&declared).await;
    let after_reader = t.test_db.rows::<EEvaluation>().await;
    let readers = t.test_db.rows::<ELockFileParser>().await;
    let revisions: Vec<i32> = readers.iter().map(|reader| reader.revision).collect();

    assert_eq!(started.iter().filter(is_sbom).count(), 0);
    assert_eq!(created, 1, "the new product reads the newest build");
    assert_eq!(rows_after_restart, rows);
    assert_eq!(after_reader.iter().filter(is_sbom).count(), 1);
    assert_eq!(revisions.iter().sum::<i32>(), 1, "{revisions:?}");
    t.test_db.finish().await;
}

#[tokio::test]
async fn an_entry_of_a_user_with_the_same_key_becomes_managed() {
    let t = DeclaredProducts::new().await;
    let declared = t.declared();
    let mut without_sbom = declared.clone();
    *sbom_of(&mut without_sbom) = json!({});
    without_sbom["tasks"]["web"]["products"] = json!([]);
    t.apply(&without_sbom).await;
    let license = MCustomLicense {
        id: CustomLicenseId::now_v7(),
        project: t.project().await.id,
        license_ref: "LicenseRef-Acme".into(),
        name: "Own".into(),
        text: "Own text".into(),
        managed: false,
    };
    let license = license.into_active_model().insert(&t.db).await.unwrap();
    let product = MProduct {
        id: ProductId::now_v7(),
        task: t.web_task().await.unwrap().id,
        name: "gateway".into(),
        packages: vec!["packages.x86_64-linux.old".into()],
        ..Default::default()
    };
    let product = product.into_active_model().insert(&t.db).await.unwrap();

    t.apply(&declared).await;

    let licenses = t.test_db.rows::<ECustomLicense>().await;
    assert_eq!(
        licenses,
        [MCustomLicense {
            name: "Acme License".into(),
            text: LICENSE_TEXT.into(),
            managed: true,
            ..license
        }]
    );
    let taken = t.product("gateway").await.unwrap();
    assert_eq!((taken.id, taken.managed), (product.id, true));
    assert_eq!(taken.packages, [GATEWAY]);
    t.test_db.finish().await;
}

#[tokio::test]
async fn a_partial_manufacturer_is_refused_and_keeps_the_values_of_users() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();
    sbom_of(&mut declared)["manufacturer"] = Value::Null;
    t.apply(&declared).await;
    t.insert_cache_and_subscription(CacheSubscriptionMode::ReadWrite)
        .await;
    let saved = t.insert_project_manufacturer(None).await;
    sbom_of(&mut declared)["manufacturer"] = json!({ "signing_cache": "store" });

    let config: StateConfiguration = serde_json::from_value(declared.clone()).unwrap();
    let errors: Vec<String> = config
        .validate()
        .errors
        .into_iter()
        .map(|error| format!("{}: {}", error.field, error.message))
        .collect();
    let applied = t.try_apply(&declared).await;

    assert_eq!(
        errors,
        [
            "projects.acme.sbom.manufacturer.name: The name must not be empty",
            "projects.acme.sbom.manufacturer.contact: The contact must not be empty",
        ]
    );
    assert!(applied.is_err());
    assert_eq!(t.test_db.rows::<EManufacturer>().await, [saved]);
    t.test_db.finish().await;
}

#[tokio::test]
async fn the_log_names_saved_values_that_a_declaration_deletes() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();
    let mut without_entries = declared.clone();
    *sbom_of(&mut without_entries) = json!({});
    without_entries["tasks"]["web"]["products"] = json!([]);
    t.apply(&without_entries).await;
    let project = t.project().await.id;
    let (cache, _) = t
        .insert_cache_and_subscription(CacheSubscriptionMode::ReadWrite)
        .await;
    t.insert_project_manufacturer(Some(cache.id)).await;
    let reader = MLockFileParser {
        id: LockFileParserId::now_v7(),
        project,
        name: "Own".into(),
        file_pattern: "acme.lock".into(),
        text_settings: Some(json!({ "separator": "whitespace", "columns": ["name"] })),
        ..Default::default()
    };
    insert::<ELockFileParser, _>(&t.db, reader).await.unwrap();
    let pattern = MProjectFilePattern {
        project,
        file_pattern: "*.img".into(),
        executable: true,
        archive: true,
        managed: false,
    };
    insert::<EProjectFilePattern, _>(&t.db, pattern)
        .await
        .unwrap();
    let product = MProduct {
        id: ProductId::now_v7(),
        task: t.web_task().await.unwrap().id,
        name: "gateway".into(),
        packages: vec![GATEWAY.into()],
        tag_patterns: vec!["v*".into()],
        next_release_branch: Some("main".into()),
        publish_only_when_complete: true,
        attach_to_git_host_release: true,
        public_page: true,
        managed: false,
    };
    insert::<EProduct, _>(&t.db, product).await.unwrap();
    let sbom = sbom_of(&mut declared);
    sbom["manufacturer"] = json!({ "name": "Acme GmbH", "contact": "sbom@acme.example" });
    sbom["lock_file_parsers"][0]["settings"] = Value::Null;
    declared["tasks"]["web"]["products"] = json!([{ "name": "gateway", "packages": [GATEWAY] }]);

    let first_logs = t.apply_and_capture_logs(&declared).await;
    let second_logs = t.apply_and_capture_logs(&declared).await;

    for (option, deleted) in [
        (
            "projects.acme.sbom.manufacturer",
            "security_contact, report_encryption_key, signing_cache",
        ),
        (
            "projects.acme.sbom.lock_file_parsers.Acme columns",
            "settings",
        ),
        ("projects.acme.sbom.file_patterns.*.img", "executable"),
        (
            "tasks.web.products.gateway",
            "tag_patterns, next_release_branch, publish_only_when_complete, attach_to_git_host_release, public_page",
        ),
    ] {
        let is_warning = |line: &&str| {
            line.contains(" WARN ")
                && line.contains(&format!("option=\"{option}\""))
                && line.contains(&format!("deleted_values=\"{deleted}\""))
        };
        let warnings = first_logs.lines().filter(is_warning).count();
        assert_eq!(warnings, 1, "{option}\n{first_logs}");
    }
    assert!(!second_logs.contains("deleted_values"), "{second_logs}");
    t.test_db.finish().await;
}

#[tokio::test]
async fn a_renamed_product_warns_about_the_deleted_releases() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();
    let product = &mut declared["tasks"]["web"]["products"][0];
    product["next_release_branch"] = Value::Null;
    t.apply(&declared).await;
    let gateway = t.product("gateway").await.unwrap();
    for number in 0..21 {
        t.insert_unpublished_release(gateway.id, &format!("1.{number}"))
            .await;
    }
    declared["tasks"]["web"]["products"][0]["name"] = "edge gateway".into();

    let logs = t.apply_and_capture_logs(&declared).await;
    let products = t.test_db.rows::<EProduct>().await;
    declared["tasks"]["web"]["products"] = json!([]);
    let logs_without_releases = t.apply_and_capture_logs(&declared).await;

    let warning = logs.lines().find(|line| line.contains(" WARN ")).unwrap();
    for expected in ["name=\"web/gateway\"", "deleted_releases=21"] {
        assert!(warning.contains(expected), "{warning}");
    }
    let (_, versions) = warning.split_once("versions=").unwrap();
    assert_eq!(versions.matches("1.").count(), 20, "{warning}");
    let [renamed] = products.as_slice() else {
        panic!("{products:?}");
    };
    assert_eq!(renamed.name, "edge gateway");
    assert!(t.test_db.rows::<EProductRelease>().await.is_empty());
    assert!(
        !logs_without_releases.contains(" WARN "),
        "{logs_without_releases}"
    );
    t.test_db.finish().await;
}

#[tokio::test]
async fn state_file_failure_rolls_back_without_deleted_release_warnings() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();
    t.apply(&declared).await;
    let gateway = t.product("gateway").await.unwrap();
    t.insert_unpublished_release(gateway.id, "1.0").await;
    t.test_db
        .execute("UPDATE manufacturer SET managed = false")
        .await;
    declared["tasks"]["web"]["products"][0]["name"] = "edge gateway".into();
    let sbom = sbom_of(&mut declared);
    sbom["manufacturer"] = json!({ "name": "Acme GmbH", "contact": "sbom@acme.example" });
    sbom["custom_licenses"][0]["text_file"] = json!(t.file("missing.txt"));
    let releases_before = t.test_db.rows::<EProductRelease>().await.len();

    let logs = CapturedLogs::default();
    let guard = logs.install_thread_subscriber();
    let refused = t.try_apply(&declared).await.unwrap_err();
    drop(guard);
    let releases_after = t.test_db.rows::<EProductRelease>().await.len();
    sbom_of(&mut declared)["custom_licenses"][0]["text_file"] = json!(t.file("license.txt"));
    let saved_logs = t.apply_and_capture_logs(&declared).await;

    assert!(refused.contains("missing.txt"), "{refused}");
    assert_eq!(releases_after, releases_before);
    for warning in [
        "deleted_releases=2",
        "deleted_values=\"security_contact, report_encryption_key\"",
    ] {
        assert!(!logs.text().contains(warning), "{}", logs.text());
        assert!(saved_logs.contains(warning), "{saved_logs}");
    }
    t.test_db.finish().await;
}

#[tokio::test]
async fn an_exported_file_applies_to_the_same_and_to_an_empty_database() {
    let source = DeclaredProducts::new().await;
    let mut declared = source.declared();
    source.apply(&declared).await;
    let (cache, subscription) = source
        .insert_cache_and_subscription(CacheSubscriptionMode::ReadWrite)
        .await;
    sbom_of(&mut declared)["manufacturer"]["signing_cache"] = "store".into();
    source.apply(&declared).await;
    let with_access = crate::export::export_state(&source.db).await.unwrap();
    let mut subscription = subscription.into_active_model();
    subscription.mode = Set(CacheSubscriptionMode::ReadOnly);
    subscription.sign_outputs = Set(false);
    subscription.update(&source.db).await.unwrap();

    let logs = CapturedLogs::default();
    let guard = logs.install_thread_subscriber();
    let without_access = crate::export::export_state(&source.db).await.unwrap();
    drop(guard);
    let logs = logs.text();
    let option = "option=\"projects.acme.sbom.manufacturer.signing_cache\"";
    assert!(logs.contains(" WARN ") && logs.contains(option), "{logs}");

    let target = DeclaredProducts::new().await;
    for (exported, signing_cache) in [
        (&with_access, json!("store")),
        (&without_access, json!(null)),
    ] {
        let exported = serde_json::to_value(&exported.configuration).unwrap();
        let sbom = &exported["projects"]["acme"]["sbom"];
        assert_eq!(sbom["manufacturer"]["signing_cache"], signing_cache);
        for database in [&source, &target] {
            database
                .state
                .write("cache", "store", "signing_key", &"A".repeat(88));
            let applied = database.replace_file_placeholders(&exported);

            assert_eq!(error_fields(&applied), Vec::<String>::new());
            database.apply(&applied).await;

            let again = crate::export::export_state(&database.db).await.unwrap();
            let again = serde_json::to_value(&again.configuration).unwrap();
            for part in ["projects", "tasks"] {
                assert_eq!(again[part], exported[part]);
            }
            let licenses = database.test_db.rows::<ECustomLicense>().await;
            assert_eq!(licenses[0].text, LICENSE_TEXT);
            let program = Some(wasm_reporting_one_package("libacme"));
            let readers = database.test_db.rows::<ELockFileParser>().await;
            assert!(readers.iter().any(|row| row.wasm == program));
        }
    }
    let manufacturer = source.test_db.rows::<EManufacturer>().await.remove(0);
    assert_eq!(manufacturer.signing_cache, None);
    assert_eq!(
        with_access.omission_notes_for_admin.len() + 1,
        without_access.omission_notes_for_admin.len()
    );
    let note = without_access
        .omission_notes_for_admin
        .iter()
        .find(|note| note.starts_with("projects.acme.sbom.manufacturer.signing_cache"));
    assert!(note.is_some_and(|note| note.contains(&format!("\"{}\"", cache.name))));
    source.test_db.finish().await;
    target.test_db.finish().await;
}

#[tokio::test]
async fn the_export_leaves_out_an_incomplete_manufacturer_and_unreadable_settings_with_notes() {
    let t = DeclaredProducts::new().await;
    let mut declared = t.declared();
    sbom_of(&mut declared)["manufacturer"] = Value::Null;
    t.apply(&declared).await;
    let saved = t.insert_project_manufacturer(None).await;
    let mut saved = saved.into_active_model();
    saved.contact = Set(None);
    let saved = saved.update(&t.db).await.unwrap();
    t.test_db
        .execute(
            r#"UPDATE lock_file_parser SET text_settings = '{"columns": 7}' WHERE wasm IS NULL"#,
        )
        .await;

    let logs = CapturedLogs::default();
    let guard = logs.install_thread_subscriber();
    let exported = crate::export::export_state(&t.db).await.unwrap();
    drop(guard);
    let logs = logs.text();
    let option = "option=\"projects.acme.sbom.manufacturer\"";
    assert!(logs.contains(" WARN ") && logs.contains(option), "{logs}");

    let configuration = serde_json::to_value(&exported.configuration).unwrap();
    let sbom = &configuration["projects"]["acme"]["sbom"];
    assert_eq!(sbom["manufacturer"], Value::Null);
    assert_eq!(sbom["lock_file_parsers"][0]["settings"], Value::Null);
    let notes = &exported.omission_notes_for_admin;
    for expected in [
        "projects.acme.sbom.manufacturer:",
        "projects.acme.sbom.lock_file_parsers.Acme columns.settings",
    ] {
        let matching = notes.iter().filter(|note| note.starts_with(expected));
        assert_eq!(matching.count(), 1, "{notes:?}");
    }
    t.apply(&t.replace_file_placeholders(&configuration)).await;
    assert_eq!(t.test_db.rows::<EManufacturer>().await, [saved]);
    t.test_db.finish().await;
}

#[tokio::test]
async fn a_file_that_is_not_regular_or_missing_is_refused_with_a_hint() {
    let t = DeclaredProducts::new().await;
    let pipe = t.file("pipe");
    let created = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(created.unwrap().success());
    let mut declared = t.declared();

    sbom_of(&mut declared)["custom_licenses"][0]["text_file"] = json!(pipe);
    let refused_pipe = t.try_apply(&declared).await.unwrap_err();
    sbom_of(&mut declared)["custom_licenses"][0]["text_file"] = json!(t.file("missing.txt"));
    let refused_missing = t.try_apply(&declared).await.unwrap_err();

    assert!(refused_pipe.contains("regular file"), "{refused_pipe}");
    assert!(
        refused_missing.contains("/home") && refused_missing.contains("/tmp"),
        "{refused_missing}"
    );
    t.test_db.finish().await;
}
