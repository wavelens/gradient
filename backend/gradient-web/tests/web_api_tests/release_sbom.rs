/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::fmt::Write;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gradient_ci::product_releases::{DatabaseErrorAction, apply_sbom_evaluation};
use gradient_db::evaluations::compute_pipeline::store_compute_result;
use gradient_db::evaluations::sbom::start_sbom_evaluation;
use gradient_db::evaluations::sbom_store_paths::StorePathRole;
use gradient_db::sbom::release_values::newest_published_fields;
use gradient_db::sbom::{SbomPurpose, load_release_inputs, sbom_zstd, write_merged_sbom};
use gradient_db::scheduling::assignment_record::SbomJobKeyParts;
use gradient_entity::build::BuildStatus;
use gradient_entity::pending_delivery::PendingDeliveryKind;
use gradient_fixtures::ids::cache_id;
use gradient_fixtures::rows;
use gradient_sbom::write_cyclonedx_json;
use gradient_test_support::state::TestState;
use gradient_types::*;
use gradient_wire::constants::BUILT_IN_PATTERNS_MARKER;
use gradient_wire::types::{LockOrLicenseFile, OutputFile, OutputFileReport, StepResult};
use sea_orm::sea_query::LockType;
use sea_orm::{ConnectionTrait, EntityTrait, QuerySelect, TransactionTrait};
use serde_json::{Value, json};
use tokio::sync::{Mutex, MutexGuard, OnceCell};

use super::releases::{TestApp, success};

mod answers;
mod member_visibility;
mod moved_or_deleted_task;
mod page;
mod published;
mod questions;
mod settings;
mod task_move;

const GATEWAY: &str = "q1q1q1q1q1q1q1q1q1q1q1q1q1q1q1q1-gateway-1.2.0.drv";
const GLIBC: &str = "q2q2q2q2q2q2q2q2q2q2q2q2q2q2q2q2-glibc-2.40.drv";
const GATEWAY_OUT: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
const GLIBC_OUT: &str = "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1";
const TOOLS: &str = "d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2-tools-3.1.drv";
const TOOLS_OUT: &str = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1";
const TOOLS_ATTR: &str = "packages.x86_64-linux.tools";
const SOURCE: &str = "h1h1h1h1h1h1h1h1h1h1h1h1h1h1h1h1";
const VENDOR: &str = "i1i1i1i1i1i1i1i1i1i1i1i1i1i1i1i1";
const GATEWAY_ATTR: &str = "packages.x86_64-linux.gateway";
const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";
const CRATE_COUNT: usize = 12;
const LICENSE_TEXT: &str = "The company keeps all rights to this software.\n";
const ACME_LOCK: &str = "libacme 2.1 MIT\nliblog 0.4 ISC\n";
const PARSE_LIBACME_2_1_WASM: &str = r#"
    (data (i32.const 0) "{\"packages\":[{\"name\":\"libacme\",\"version\":\"2.1\"}]}")
    (data (i32.const 64) "[\"*.acme\"]")
    (func (export "file_names") (result i64) (i64.const 0x00000040_0000000a))
    (func (export "parse") (param i32 i32 i32 i32) (result i64) (i64.const 49))"#;

static SINGLE_UPLOAD_SLOT_LOCK: Mutex<()> = Mutex::const_new(());

struct BuildSize {
    source_files: Vec<LockOrLicenseFile>,
    vendored: usize,
    files: usize,
}

struct SbomApp {
    app: TestApp,
    size: BuildSize,
    build: EvaluationId,
    release: ProductReleaseId,
    uploaded_program_lock: OnceCell<MutexGuard<'static, ()>>,
}

fn file(path: &str, text: &str) -> LockOrLicenseFile {
    LockOrLicenseFile {
        path: path.to_owned(),
        text: text.as_bytes().to_vec(),
    }
}

fn default_source_files(crates: usize) -> Vec<LockOrLicenseFile> {
    vec![
        file("Cargo.lock", &cargo_lock(crates)),
        file("acme.lock", ACME_LOCK),
        file("other.lock", "something else\n"),
    ]
}

fn cargo_lock(crates: usize) -> String {
    let mut lock = "version = 4\n".to_owned();
    let mut add = |name: &str, version: &str, source: &str| {
        let _ = write!(
            lock,
            "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"{source}\"\n"
        );
    };
    for number in 0..crates {
        add(&crate_name(number), "1.0.0", CRATES_IO);
    }
    add(
        "internal",
        "0.1.0",
        "git+https://git.example.org/internal#abababababababababababababababababababab",
    );
    lock
}

fn crate_name(number: usize) -> String {
    format!("crate-{number:02}")
}

fn crate_id(number: usize) -> String {
    format!("cargo:{}@1.0.0", crate_name(number))
}

fn crate_ids() -> Vec<String> {
    (0..CRATE_COUNT).map(crate_id).collect()
}

fn answer(package: &str, field: &str, value: Value) -> Value {
    json!({ "package": package, "field": field, "value": value })
}

fn contents(package: &str, question: &str, value: Value) -> Value {
    json!({ "package": package, "field": "contents", "question": question, "value": value })
}

fn questions_of<'v>(sbom: &'v Value, package: &str) -> Vec<&'v Value> {
    let questions = sbom["questions"].as_array().expect("questions").iter();
    questions
        .filter(|question| question["package"] == package)
        .collect()
}

fn asks(sbom: &Value, package: &str, field: &str) -> bool {
    questions_of(sbom, package)
        .iter()
        .any(|question| question["field"] == field)
}

fn asks_file(sbom: &Value, file: &str) -> bool {
    let questions = sbom["questions"].as_array().expect("questions");
    let mut files = questions
        .iter()
        .filter_map(|question| question["file"].as_str());
    files.any(|asked| asked.ends_with(file))
}

fn package<'v>(sbom: &'v Value, id: &str) -> &'v Value {
    let packages = sbom["packages"].as_array().expect("packages");
    let found = packages.iter().find(|package| package["id"] == id);
    found.unwrap_or_else(|| panic!("no package {id} in {packages:#?}"))
}

fn has_package(sbom: &Value, name: &str) -> bool {
    let packages = sbom["packages"].as_array().expect("packages");
    packages.iter().any(|package| package["name"] == name)
}

fn package_id_of_file(sbom: &Value, file: &str) -> (String, String) {
    let questions = sbom["questions"].as_array().expect("questions");
    let question = questions
        .iter()
        .find(|question| question["file"].as_str().is_some_and(|f| f.ends_with(file)))
        .unwrap_or_else(|| panic!("no question for {file} in {questions:#?}"));
    let text = |field: &str| question[field].as_str().expect("a text").to_owned();
    (text("package"), text("question"))
}

impl SbomApp {
    async fn new() -> Self {
        Self::with_state(|state| state).await
    }

    async fn with_state(change: impl FnOnce(TestState) -> TestState) -> Self {
        let size = BuildSize {
            source_files: default_source_files(CRATE_COUNT),
            vendored: 2,
            files: 1,
        };
        Box::pin(Self::with_state_and_size(change, size)).await
    }

    async fn with_source_files(source_files: Vec<LockOrLicenseFile>) -> Self {
        let size = BuildSize {
            source_files,
            vendored: 0,
            files: 1,
        };
        Self::with_state_and_size(|state| state, size).await
    }

    async fn with_state_and_size(
        change: impl FnOnce(TestState) -> TestState,
        size: BuildSize,
    ) -> Self {
        let app = TestApp::with_build(
            |shape| {
                shape
                    .repository("https://example.org/acme/gateway.git")
                    .derivation(GATEWAY)
                    .pname("gateway")
                    .output(GATEWAY_OUT)
                    .job()
                    .build_status(BuildStatus::Completed)
                    .into_cache(cache_id())
                    .entry_point(GATEWAY_ATTR)
                    .cached_output(GATEWAY)
                    .references(&[(GLIBC_OUT, "glibc-2.40")])
                    .derivation(GLIBC)
                    .pname("glibc")
                    .output(GLIBC_OUT)
                    .job()
                    .build_status(BuildStatus::Completed)
                    .cached_output(GLIBC)
                    .references(&[])
                    .derivation(TOOLS)
                    .pname("tools")
                    .output(TOOLS_OUT)
                    .job()
                    .build_status(BuildStatus::Completed)
                    .into_cache(cache_id())
                    .entry_point(TOOLS_ATTR)
                    .cached_output(TOOLS)
                    .references(&[])
                    .cached_path(SOURCE, "source")
                    .cached_path(VENDOR, "vendor")
            },
            change,
        )
        .await;
        let build = app.db.texts("SELECT id::text FROM evaluation").await;
        let build: EvaluationId = build[0].parse().expect("the id of the build");
        let release = app
            .db
            .insert_release_for_evaluation(build, Some("1.2"))
            .await;
        let app = Self {
            app,
            size,
            build,
            release,
            uploaded_program_lock: OnceCell::new(),
        };
        app.read_files().await;
        app.mark_read().await;
        app
    }

    async fn reader_body_from_wat(&self, name: &str, file_pattern: &str, functions: &str) -> Value {
        let lock = self
            .uploaded_program_lock
            .get_or_init(|| SINGLE_UPLOAD_SLOT_LOCK.lock());
        lock.await;
        let program = format!(
            r#"(module
                (memory (export "memory") 1)
                (func (export "alloc") (param i32) (result i32) (i32.const 1024))
                {functions})"#
        );
        let program = wat::parse_str(program).expect("a program");
        json!({ "name": name, "file_pattern": file_pattern, "wasm": STANDARD.encode(program) })
    }

    async fn read_files(&self) {
        let db = &self.app.db;
        let entry_points = [self.entry_point_id(GATEWAY_ATTR).await];
        let sbom = start_sbom_evaluation(&db.connection(), self.build, &entry_points)
            .await
            .expect("the sbom evaluation starts");
        self.read_files_of(sbom, self.app.project.id).await;
    }

    async fn entry_point_id(&self, attribute: &str) -> EntryPointId {
        let sql = format!("SELECT id::text FROM entry_point WHERE eval = '{attribute}'");
        let ids = self.app.db.texts(&sql).await;
        ids[0].parse().expect("the id of the entry point")
    }

    async fn read_files_of(&self, sbom: EvaluationId, project: ProjectId) {
        let db = &self.app.db;
        db.set_evaluation_building_after_derivations_read(sbom)
            .await;
        for (hash, name, attribute) in [(SOURCE, "source", "src"), (VENDOR, "vendor", "cargoDeps")]
        {
            db.execute(&format!(
                "INSERT INTO package_read_paths (project, derivation, hash, package, role, source_attribute) \
                 VALUES ('{}', '{}', '{hash}', '{name}', {}, '{attribute}') ON CONFLICT DO NOTHING",
                project,
                db.id_of(GATEWAY).await,
                i16::from(StorePathRole::Source),
            ))
            .await;
        }
        let vendored = |number: usize| {
            let name = crate_name(number);
            let folder = format!("source-registry-0/{name}-1.0.0");
            let mut manifest = format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\n");
            if number > 1 {
                manifest.push_str(
                    "license = \"MIT OR Apache-2.0\"\nauthors = [\"A <a@example.org>\"]\n",
                );
            }
            [
                file(&format!("{folder}/Cargo.toml"), &manifest),
                file(&format!("{folder}/LICENSE"), LICENSE_TEXT),
            ]
        };
        let program = |number: usize| OutputFile {
            path: match number {
                0 => "bin/gateway".to_owned(),
                _ => format!("libexec/gateway/program-{number}"),
            },
            size: 4096,
            executable: true,
            ..Default::default()
        };
        for (derivation, path, files, texts) in [
            (
                GATEWAY,
                format!("{GATEWAY_OUT}-gateway-1.2.0"),
                (0..self.size.files).map(program).collect(),
                vec![],
            ),
            (GLIBC, format!("{GLIBC_OUT}-glibc-2.40"), vec![], vec![]),
            (
                GATEWAY,
                format!("{SOURCE}-source"),
                vec![],
                self.size.source_files.clone(),
            ),
            (
                GATEWAY,
                format!("{VENDOR}-vendor"),
                vec![],
                (0..self.size.vendored).flat_map(vendored).collect(),
            ),
        ] {
            self.store_report(sbom, derivation, &path, files, texts)
                .await;
        }
    }

    async fn store_report(
        &self,
        evaluation: EvaluationId,
        derivation: &str,
        path: &str,
        files: Vec<OutputFile>,
        texts: Vec<LockOrLicenseFile>,
    ) {
        let db = &self.app.db;
        let report = OutputFileReport {
            store_path: format!("/nix/store/{path}"),
            nar_hash: "sha256:def".to_owned(),
            complete_patterns: vec![BUILT_IN_PATTERNS_MARKER.to_owned()],
            files,
            texts,
            ..Default::default()
        };
        let job = SbomJobKeyParts {
            evaluation,
            derivation: db.id_of(derivation).await,
            store_hash: path[..32].to_owned(),
        };
        let result = StepResult::OutputFiles(vec![report]);
        store_compute_result(&db.connection(), &job, result)
            .await
            .expect("the report is stored");
    }

    async fn mark_read(&self) {
        self.app
            .db
            .execute("UPDATE product_release SET open_question_keys = '{}', all_packages_known = true, numbers_key = ''")
            .await;
    }

    async fn add_release(&self, version: Option<&str>) -> ProductReleaseId {
        let id = ProductReleaseId::now_v7();
        let version = version.map_or("NULL".to_owned(), |version| format!("'{version}'"));
        self.app
            .db
            .execute(&format!(
                "INSERT INTO product_release \
                   (id, product, version, packages, evaluation, serial, created_at, open_question_keys, all_packages_known, numbers_key) \
                 SELECT '{id}', product, {version}, packages, evaluation, gen_random_uuid(), \
                   created_at + interval '1 minute', '{{}}', true, '' \
                 FROM product_release WHERE id = '{}'",
                self.release
            ))
            .await;
        id
    }

    fn path(&self, rest: &str) -> String {
        format!("/releases/{}/{rest}", self.release)
    }

    fn project_path(&self, rest: &str) -> String {
        format!("/projects/{}/{rest}", self.app.project.name)
    }

    async fn sbom(&self) -> Value {
        self.sbom_of(self.release).await
    }

    async fn sbom_of(&self, release: ProductReleaseId) -> Value {
        success(self.app.get(&format!("/releases/{release}/sbom")).await)
    }

    async fn try_save(&self, answers: Vec<Value>) -> axum_test::TestResponse {
        let body = self.answers_body(answers).await;
        self.app.post(&self.path("answers"), body).await
    }

    async fn answers_body(&self, answers: Vec<Value>) -> Value {
        let seen = self.sbom().await["change_key"].clone();
        json!({ "evaluation": self.build, "change_key": seen, "answers": answers })
    }

    async fn save(&self, answers: Vec<Value>) -> Value {
        success(self.try_save(answers).await)
    }

    async fn undo(&self, saved: &Value) -> axum_test::TestResponse {
        let group = saved["answer_group_id"].as_str().expect("a group");
        let path = self.path(&format!("answers/{group}/undo"));
        let seen = self.sbom().await["change_key"].clone();
        let body = json!({ "evaluation": self.build, "change_key": seen });
        self.app.post(&path, body).await
    }

    async fn run_request_while_project_row_is_locked(
        &self,
        request: impl Future<Output = axum_test::TestResponse>,
        change: &str,
    ) -> axum_test::TestResponse {
        let db = &self.app.db;
        let tx = db.connection().begin().await.expect("a transaction");
        EProject::find_by_id(self.app.project.id)
            .lock(LockType::NoKeyUpdate)
            .one(&tx)
            .await
            .expect("the project is locked");
        let change = async {
            db.wait_for_row_lock_waiter().await;
            db.execute(change).await;
            tx.commit().await.expect("the lock is released");
        };
        let (response, ()) = tokio::join!(request, change);
        response
    }

    async fn store_current_published_document(&self, release: ProductReleaseId) {
        let db = &self.app.db;
        let id = db.insert_released_sbom(release).await;
        let published = db.find::<EReleasedSbom>(id).await.expect("the document");
        let release = db
            .find::<EProductRelease>(release)
            .await
            .expect("a release");
        let context = &self.app.ci.db;
        let mapping = &context.store_path_mapping;
        let input = load_release_inputs(&context.web_db, mapping, SbomPurpose::Release(&release))
            .await
            .expect("the facts are readable")
            .expect("the build exists");
        let fields = newest_published_fields(&release, &published);
        let document = write_merged_sbom(input, move |bom| write_cyclonedx_json(bom, &fields))
            .await
            .expect("the packages are combined")
            .expect("the document is below the size limit");
        let stored = sbom_zstd::compress(&document).expect("the document is compressed");
        db.execute(&format!(
            "UPDATE released_sbom SET cyclonedx = '\\x{}' WHERE id = '{id}'",
            hex::encode(stored)
        ))
        .await;
    }

    async fn run_queued_finish_sbom_jobs(&self) -> usize {
        let kind = i16::from(PendingDeliveryKind::FinishReleaseSbom);
        let queued = format!("DELETE FROM pending_delivery WHERE kind = {kind} RETURNING key");
        let queued = self.app.db.texts(&queued).await;
        for evaluation in &queued {
            let evaluation = evaluation.parse().expect("an evaluation id");
            let context = &self.app.ci;
            apply_sbom_evaluation(context, evaluation, DatabaseErrorAction::ReturnError)
                .await
                .expect("the questions are counted");
        }
        queued.len()
    }

    async fn history(&self) -> Vec<Value> {
        let history = success(self.app.get(&self.path("answers")).await);
        history.as_array().expect("a list").clone()
    }

    async fn audit(&self, event: &str) -> Vec<Value> {
        let rows = self.app.db.rows::<gradient_entity::audit_log::Entity>();
        let rows = rows.await.into_iter();
        rows.filter(|row| row.event == event)
            .map(|row| serde_json::to_value(row).expect("the row is JSON"))
            .collect()
    }

    async fn license_of(&self, id: &str) -> Value {
        package(&self.sbom().await, id)["license"].clone()
    }

    async fn finish(self) {
        self.app.db.finish().await;
    }
}

fn user_name() -> String {
    rows::user().username
}
