/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum_test::multipart::{MultipartForm, Part};
use futures::future::join_all;
use gradient_ci::product_releases::{
    LockReadersBusy, apply_sbom_evaluation, queue_release_open_question_recount,
};
use gradient_db::evaluations::sbom::newest_sbom_evaluation;
use gradient_db::sbom::release_values::hash_release_dependencies;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::pending_delivery::PendingDeliveryKind;
use gradient_fixtures::shape::shape;
use gradient_sbom_wasm::{ReleaseReadGuard, SingleUploadCheckGuard};
use gradient_types::consts::{BASE_ROLE_ADMIN_ID, BASE_ROLE_VIEW_ID};
use gradient_types::events::names::RELEASE_STATE_CHANGED;

use super::super::releases::{insert, refused};
use super::answers::upload;
use super::*;

const LIBRARY: &str = "lhi1x58fiwwzk7f6p9mpwddwrrsikynh-library-1.0.drv";
const LIBRARY_OUT: &str = "e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1";

fn columns() -> Value {
    json!({
        "separator": "whitespace",
        "columns": ["name", "version", "license"],
    })
}

pub(super) async fn package_values(app: &SbomApp, id: &str) -> Value {
    success(app.app.get(&app.path(&format!("packages?id={id}"))).await)
}

const RUN_TIME_ERROR: &str =
    "The program did not finish within 10 seconds. Try again or make the program faster.";

pub(super) async fn wasm_with_never_ending_lock_parse(app: &SbomApp) -> Value {
    let parse = r#"(func (export "parse") (param i32 i32 i32 i32) (result i64)
        (loop $again (br $again)) (i64.const 0))"#;
    app.reader_body_from_wat("Endless", "acme.lock", parse)
        .await
}

fn timed_out_question_error(page: &Value) -> &str {
    let mut questions = questions_of(page, "nix:gateway@1.2.0").into_iter();
    let of_file = questions.find(|question| question["file"] == "src/acme.lock");
    let kind = &of_file.expect("a question about the file")["kind"];
    assert_eq!(kind["type"], "failed_lock_file");
    kind["error"].as_str().expect("a reason")
}

async fn insert_read_release_in_new_project(app: &SbomApp) -> ProductReleaseId {
    let db = &app.app.db;
    let build = EvaluationId::now_v7();
    shape()
        .evaluation(build)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(LIBRARY)
        .pname("library")
        .output(LIBRARY_OUT)
        .job()
        .build_status(BuildStatus::Completed)
        .entry_point(GATEWAY_ATTR)
        .cached_output(LIBRARY)
        .references(&[])
        .insert_into(&db.connection())
        .await;
    let project = db.project_of(build).await;
    assert_ne!(project, app.app.project.id);
    let member = MProjectUser {
        id: ProjectUserId::now_v7(),
        project,
        ..rows::project_member(BASE_ROLE_ADMIN_ID)
    };
    insert::<EProjectUser>(db, member).await;
    let release = db.insert_release_for_evaluation(build, Some("1.0")).await;

    let entry_points = format!("SELECT id::text FROM entry_point WHERE evaluation = '{build}'");
    let entry_point = db.texts(&entry_points).await[0].parse().expect("an id");
    let sbom = start_sbom_evaluation(&db.connection(), build, &[entry_point])
        .await
        .expect("the sbom evaluation starts");
    db.set_evaluation_building_after_derivations_read(sbom)
        .await;
    let path = format!("{LIBRARY_OUT}-library-1.0");
    let texts = vec![file("Cargo.lock", &cargo_lock(1))];
    app.store_report(sbom, LIBRARY, &path, vec![], texts).await;
    app.mark_read().await;
    release
}

#[tokio::test]
async fn pages_of_a_never_ending_reader_leave_the_pages_of_other_projects_usable() {
    let app = SbomApp::new().await;
    let other = insert_read_release_in_new_project(&app).await;
    assert!(has_package(&app.sbom_of(other).await, &crate_name(0)));
    let reader = wasm_with_never_ending_lock_parse(&app).await;
    success(
        app.app
            .post(&app.project_path("lock-file-parsers"), reader)
            .await,
    );

    let load_other_page = async || {
        let page = app.sbom_of(other).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        page
    };
    let mut loads_of_other = 0;
    let pages = {
        let mut pages = pin!(join_all((0..16).map(|_| app.sbom())));
        loop {
            tokio::select! {
                pages = &mut pages => break pages,
                page = load_other_page() => {
                    assert!(has_package(&page, &crate_name(0)));
                    loads_of_other += 1;
                }
            }
        }
    };
    assert!(loads_of_other > 0);
    for page in &pages {
        let unread = match asks_file(page, "acme.lock") {
            true => json!([]),
            false => json!(["src/acme.lock"]),
        };
        assert_eq!(page["unread_lock_files"], unread);
        let has_unread = &page["state"]["has_unread_lock_files"];
        assert_eq!(*has_unread, unread != json!([]));
        assert!(has_package(page, &crate_name(0)));
        assert_eq!(page["state"]["all_packages_known"], false);
        assert_eq!(page["state"]["open_questions_can_change"], true);
    }
    assert_eq!(timed_out_question_error(&app.sbom().await), RUN_TIME_ERROR);
    app.finish().await;
}

pub(super) async fn complete_sbom_evaluation(app: &SbomApp) -> EvaluationId {
    let db = &app.app.db;
    let sbom = newest_sbom_evaluation(&db.connection(), app.build)
        .await
        .expect("the query runs")
        .expect("the SBOM evaluation exists")
        .id;
    let completed = i32::from(EvaluationStatus::Completed);
    db.execute(&format!(
        "UPDATE evaluation SET status = {completed} WHERE id = '{sbom}'"
    ))
    .await;
    db.execute(&format!(
        "UPDATE product_release SET sbom_evaluation = '{sbom}', open_question_keys = NULL, numbers_key = NULL"
    ))
    .await;
    sbom
}

#[tokio::test]
async fn a_reader_that_times_out_after_a_final_count_starts_a_new_count_once() {
    let app = SbomApp::new().await;
    let db = &app.app.db;
    let readers = app.project_path("lock-file-parsers");
    success(
        app.app
            .post(&readers, wasm_with_never_ending_lock_parse(&app).await)
            .await,
    );
    let sbom = complete_sbom_evaluation(&app).await;
    let stored = async || {
        let release = db.find::<EProductRelease>(app.release).await;
        release.expect("the release")
    };
    let hashes = hash_release_dependencies(&db.connection(), &[stored().await]).await;
    let hash = hashes.expect("the query runs")[&app.release].clone();
    db.execute(&format!(
        "UPDATE product_release SET open_question_keys = '{{}}', numbers_key = '{hash}'"
    ))
    .await;
    db.execute("DELETE FROM pending_delivery").await;

    assert_eq!(timed_out_question_error(&app.sbom().await), RUN_TIME_ERROR);
    assert_eq!(stored().await.numbers_key, None);
    let queued = format!(
        "SELECT id::text FROM pending_delivery WHERE kind = {} AND next_attempt_at <= (now() AT TIME ZONE 'UTC')",
        i32::from(i16::from(PendingDeliveryKind::FinishReleaseSbom))
    );
    assert_eq!(db.texts(&queued).await.len(), 1);

    let context = &app.app.ci;
    let count = apply_sbom_evaluation(context, sbom, DatabaseErrorAction::ReturnError);
    count.await.expect("the count runs");
    db.execute("DELETE FROM pending_delivery").await;
    let page = app.sbom().await;
    let counted = stored().await;
    let saved_count = counted.open_question_keys.expect("the count").len();
    assert_eq!(page["state"]["open_questions"], saved_count);
    assert_eq!(
        counted.numbers_key.as_deref(),
        Some("lock_reader_timed_out")
    );
    assert_eq!(db.texts(&queued).await.len(), 0);
    app.finish().await;
}

#[tokio::test]
async fn numbers_counted_while_a_reader_times_out_are_counted_again() {
    let app = SbomApp::new().await;
    let db = &app.app.db;
    let readers = app.project_path("lock-file-parsers");
    let reader = success(
        app.app
            .post(&readers, wasm_with_never_ending_lock_parse(&app).await)
            .await,
    );
    let sbom = complete_sbom_evaluation(&app).await;
    let mut events = app.app.ci.db.events.subscribe();
    let mut count_and_get_changes = async || {
        while apply_sbom_evaluation(&app.app.ci, sbom, DatabaseErrorAction::ReturnError)
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        std::iter::from_fn(|| events.try_recv().ok())
            .filter(|sent| sent.event.name() == RELEASE_STATE_CHANGED)
            .count()
    };
    let stored = async || {
        let release = db.find::<EProductRelease>(app.release).await;
        release.expect("the release")
    };
    let state = async |field: &str| {
        let release = success(app.app.get(&format!("/releases/{}", app.release)).await);
        release["state"][field].clone()
    };

    let opened_page = ReleaseReadGuard::acquire(app.app.project.id.into_inner()).await;
    let context = &app.app.ci;
    let count = apply_sbom_evaluation(context, sbom, DatabaseErrorAction::ReturnError);
    let count = tokio::time::timeout(Duration::from_secs(5), count).await;
    let refused = count.expect("the count does not wait for the opened page");
    let refused = refused.expect_err("the queue counts again later");
    assert!(refused.is::<LockReadersBusy>(), "{refused:#}");
    let count_of = |questions: Option<Vec<String>>| questions.expect("a count").len();
    let unread = count_of(stored().await.open_question_keys);
    assert_eq!(state("has_unread_lock_files").await, true);
    drop(opened_page);
    let changes = count_and_get_changes().await;
    assert_eq!(changes, 2, "the unread file and the question about it");
    let timed_out = stored().await;
    let stored_key = timed_out.numbers_key.as_deref();
    assert_eq!(stored_key, Some("lock_reader_timed_out"));
    assert_eq!(count_of(timed_out.open_question_keys), unread + 1);
    assert_eq!(state("has_unread_lock_files").await, false);
    let finished = "SELECT payload::text FROM pending_delivery \
        WHERE payload::text LIKE '%\"open_questions_can_change\": true%'";
    assert_eq!(db.texts(finished).await.len(), 1);
    assert_eq!(count_and_get_changes().await, 0);

    let queued = format!(
        "SELECT id::text FROM pending_delivery WHERE kind = {}",
        i32::from(i16::from(PendingDeliveryKind::FinishReleaseSbom))
    );
    db.execute("DELETE FROM pending_delivery").await;
    assert_eq!(state("open_questions_can_change").await, true);
    let not_before = "next_attempt_at > (now() AT TIME ZONE 'UTC') + interval '4 minutes'";
    assert_eq!(
        db.texts(&format!("{queued} AND {not_before}")).await.len(),
        1
    );
    let release = db.find::<EProductRelease>(app.release).await;
    queue_release_open_question_recount(&db.connection(), &[release.expect("the release")])
        .await
        .expect("the changed answers are queued");
    assert_eq!(db.texts(&queued).await.len(), 1);
    let due = "next_attempt_at <= (now() AT TIME ZONE 'UTC')";
    assert_eq!(db.texts(&format!("{queued} AND {due}")).await.len(), 1);

    let own = format!("{readers}/{}", reader["id"].as_str().unwrap());
    success(app.app.delete(&own).await);
    assert_eq!(count_and_get_changes().await, 1);
    let final_key = stored().await.numbers_key.expect("a hash");
    assert_ne!(final_key, "lock_reader_timed_out");
    assert_eq!(state("open_questions_can_change").await, false);
    app.finish().await;
}

#[tokio::test]
async fn an_undo_is_never_refused_after_it_was_saved() {
    let app = SbomApp::new().await;
    let license = answer(&crate_id(0), "license", "MIT".into());
    let saved = app.save(vec![license]).await;
    let reader = wasm_with_never_ending_lock_parse(&app).await;
    success(
        app.app
            .post(&app.project_path("lock-file-parsers"), reader)
            .await,
    );

    let permits = Arc::clone(&app.app.dependency_closure_permits);
    let all_but_one = u32::try_from(permits.available_permits() - 1).unwrap();
    let _other_pages = permits.acquire_many(all_but_one).await.unwrap();
    let next_page = async {
        while permits.available_permits() > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        permits.acquire().await.unwrap()
    };
    let undone = {
        let group = saved["answer_group_id"].as_str().expect("a group");
        let path = app.path(&format!("answers/{group}/undo"));
        let without_seen_page = json!({ "evaluation": app.build });
        let mut undo = pin!(app.app.post(&path, without_seen_page).into_future());
        tokio::select! {
            undone = &mut undo => undone,
            _permit = next_page => undo.await,
        }
    };
    let undone = &success(undone)["sbom"];
    assert!(asks(undone, &crate_id(0), "license"));
    assert_eq!(undone["unread_lock_files"], json!(["src/acme.lock"]));
    assert_eq!(undone["state"]["open_questions_can_change"], true);
    app.finish().await;
}

#[tokio::test]
async fn the_page_counts_packages_and_open_questions() {
    let app = SbomApp::new().await;
    let sbom = app.sbom().await;
    let packages = sbom["packages"].as_array().unwrap().len();
    assert_eq!(packages, CRATE_COUNT + 3);
    assert_eq!(sbom["state"]["type"], "ready");
    let questions = sbom["questions"].as_array().unwrap().len();
    assert_eq!(sbom["state"]["open_questions"], questions);
    assert_eq!(sbom["roots"], json!(["nix:gateway@1.2.0"]));
    let totals = json!({ "done": 0, "total": packages });
    assert_eq!(sbom["totals"]["licenses"], totals);
    assert_eq!(package(&sbom, &crate_id(0))["question_count"], 2);
    app.save(vec![answer(&crate_id(0), "license", "MIT".into())])
        .await;
    let sbom = app.sbom().await;
    assert_eq!(sbom["totals"]["licenses"]["done"], 1);
    assert_eq!(package(&sbom, &crate_id(0))["question_count"], 1);
    app.finish().await;
}

#[tokio::test]
async fn a_package_names_the_reason_for_its_unknown_dependencies() {
    let app = SbomApp::new().await;
    let added = |question: &str, package: Value| {
        let mut added = answer("product", "added_packages", json!([package]));
        added["question"] = question.into();
        added
    };
    let required = json!({ "name": "postgresql", "version": "17", "delivered": false });
    let inside = json!({ "name": "openssl", "version": "3.4.0" });
    app.save(vec![
        added("not-delivered", required),
        added("inside", inside),
    ])
    .await;

    let sbom = app.sbom().await;
    let packages = sbom["packages"].as_array().unwrap().iter();
    let mut reasons = BTreeMap::new();
    for row in packages {
        let id = row["id"].as_str().expect("an id");
        let reason = package_values(&app, id).await["unknown_dependency_reason"].take();
        assert_eq!(row["dependencies_unknown"], !reason.is_null(), "{id}");
        reasons.insert(row["name"].as_str().expect("a name").to_owned(), reason);
    }
    assert_eq!(reasons["postgresql"], json!({ "type": "not_delivered" }));
    assert_eq!(reasons["openssl"], json!({ "type": "typed_in_form" }));
    assert_eq!(reasons["gateway"], Value::Null);

    let file = json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "metadata": { "component": { "bom-ref": "app", "name": "app" } },
        "components": [{ "bom-ref": "a", "name": "a", "version": "1.0" }],
        "dependencies": [{ "ref": "app", "dependsOn": ["a"] }, { "ref": "a" }],
        "compositions": [{ "aggregate": "unknown", "dependencies": ["app"] }],
    });
    app.app
        .db
        .execute(
            "INSERT INTO nar_file_hash (cached_path, file_path, algorithm, digest) \
             SELECT cached_path, file_path, 1, repeat('ab', 64) FROM nar_file_kind",
        )
        .await;
    let (id, other) = package_id_of_file(&app.sbom().await, "other.lock");
    let mut only_settings = contents(&id, &other, "lists_no_packages".into());
    only_settings["reason"] = "only settings".into();
    app.save(vec![only_settings]).await;
    let bytes = file.to_string().into_bytes();
    success(upload(&app, "uploaded-contents", bytes, "a.json").await);
    let reason = package_values(&app, &id).await["unknown_dependency_reason"].take();
    assert_eq!(reason, json!({ "type": "uploaded_sbom" }));
    app.finish().await;
}

#[tokio::test]
async fn a_typed_cpe_makes_a_package_findable_for_vulnerability_scanners() {
    let app = SbomApp::new().await;
    let lacking = async || {
        let sbom = app.sbom().await;
        let packages = sbom["packages"].as_array().expect("packages");
        let lacking = packages
            .iter()
            .filter(|row| row["lacks_cpe_and_registry"] == true);
        let names = lacking.map(|row| row["name"].as_str().expect("a name").to_owned());
        names.collect::<Vec<_>>()
    };
    assert_eq!(lacking().await, ["gateway", "glibc"]);
    let typed = |cpe: &str| answer("nix:gateway@1.2.0", "cpe", cpe.into());
    let sent = app.try_save(vec![typed("cpe:hello")]).await;
    let message = refused(sent, StatusCode::BAD_REQUEST);
    assert!(message.contains("a complete CPE name such as"), "{message}");
    assert_eq!(lacking().await, ["gateway", "glibc"]);
    app.save(vec![typed("cpe:2.3:a:acme:gateway:1.2.0+1:*:*:*:*:*:*:*")])
        .await;
    let values = package_values(&app, "nix:gateway@1.2.0").await;
    assert_eq!(
        values["cpe"],
        r"cpe:2.3:a:acme:gateway:1.2.0\+1:*:*:*:*:*:*:*"
    );
    assert_eq!(lacking().await, ["glibc"]);
    app.finish().await;
}

#[tokio::test]
async fn a_package_shows_its_values_with_source_its_path_and_its_license_file() {
    let app = SbomApp::new().await;
    let mut named = answer(&crate_id(0), "creator", "jane@example.com".into());
    named["reason"] = "asked her".into();
    app.save(vec![named]).await;

    let values = package_values(&app, &crate_id(0)).await;
    assert_eq!(
        values["creator"],
        json!({
            "name": null,
            "email_or_url": "jane@example.com",
            "source": { "type": "answer", "user": user_name(), "reason": "asked her" },
        })
    );
    assert_eq!(values["version"]["source"]["type"], "lock_file");
    assert_eq!(
        values["path_from_product"],
        json!(["nix:gateway@1.2.0", crate_id(0)])
    );
    let license_files = values["license_files"].as_array().unwrap();
    assert_eq!(license_files.len(), 1);
    assert_eq!(license_files[0]["text"], LICENSE_TEXT);
    for number in [0, 1] {
        let values = package_values(&app, &crate_id(number)).await;
        let path = values["license_files"][0]["path"].as_str().expect("a path");
        let own_path = format!("/{}-1.0.0/LICENSE", crate_name(number));
        assert!(path.ends_with(&own_path), "{path}");
    }
    assert_eq!(values["answers"].as_array().unwrap().len(), 1);

    let gateway = package_values(&app, "nix:gateway@1.2.0").await;
    assert_eq!(gateway["file_count"], 1);
    let path = gateway["files"][0]["path"].as_str().expect("a path");
    assert!(path.ends_with("bin/gateway"), "{path}");
    let unknown = app.app.get(&app.path("packages?id=cargo:none@1")).await;
    refused(unknown, StatusCode::NOT_FOUND);
    app.finish().await;
}

#[tokio::test]
async fn package_without_id_returns_json_bad_request() {
    let app = SbomApp::new().await;
    let response = app.app.get(&app.path("packages")).await;
    response.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(response.json::<Value>()["code"], "bad_request");
    app.finish().await;
}

#[tokio::test]
async fn name_and_contact_of_a_creator_are_separate_and_can_be_sent_back() {
    let app = SbomApp::new().await;
    let typed = json!({ "name": "Acme <EU>", "email_or_url": "https://acme.example" });
    app.save(vec![answer(&crate_id(0), "creator", typed.clone())])
        .await;
    let creator = package_values(&app, &crate_id(0)).await["creator"].clone();
    assert_eq!(creator["name"], typed["name"]);
    assert_eq!(creator["email_or_url"], typed["email_or_url"]);
    app.finish().await;
}

#[tokio::test]
async fn added_packages_are_returned_as_the_user_typed_them() {
    let app = SbomApp::new().await;
    let typed = json!([
        {
            "name": "PostgreSQL",
            "version": "17",
            "license": "PostgreSQL",
            "purl": "pkg:generic/postgresql@17",
        },
        { "name": "openssl", "version": "" },
    ]);
    let mut added = answer("nix:gateway@1.2.0", "added_packages", typed.clone());
    added["question"] = "inside".into();
    app.save(vec![added]).await;
    let values = package_values(&app, "nix:gateway@1.2.0").await;
    let answers = values["answers"].as_array().expect("answers");
    let added = answers
        .iter()
        .find(|answer| answer["field"] == "added_packages")
        .expect("the added packages");
    assert_eq!(added["full_typed_value"], typed);
    app.finish().await;
}

#[tokio::test]
async fn the_preview_returns_50_lines_and_the_count_of_all_packages() {
    let app = SbomApp::new().await;
    let lines: String = (0..120).map(|n| format!("lib{n} 1.{n} MIT\n")).collect();
    let preview = async |file: &str, settings: Option<Value>| {
        let mut form = MultipartForm::new().add_part(
            "file",
            Part::bytes(file.as_bytes().to_vec()).file_name("a.lock"),
        );
        if let Some(settings) = settings {
            form = form.add_text("settings", settings.to_string());
        }
        let path = format!("/api/v1{}", app.project_path("lock-file-preview"));
        let request = app.app.server.post(&path).multipart(form);
        request
            .add_header("authorization", app.app.auth.clone())
            .await
    };
    let read = success(preview(&lines, Some(columns())).await);
    assert_eq!(read["lines"].as_array().unwrap().len(), 50);
    assert_eq!(read["packages"].as_array().unwrap().len(), 50);
    assert_eq!(read["package_count"], 120);
    assert_eq!(read["packages"][0]["name"], "lib0");
    assert_eq!(read["packages"][0]["license"], "MIT");
    assert_eq!(read["error"], Value::Null);

    let guessed = success(preview(&lines, None).await);
    assert_eq!(guessed["package_count"], 120);
    let sent_back = success(preview(&lines, Some(guessed["guess"].clone())).await);
    assert_eq!(sent_back["packages"], guessed["packages"]);

    let without_name = json!({ "separator": "whitespace", "columns": ["version"] });
    let read = success(preview(&lines, Some(without_name)).await);
    assert!(read["error"].is_string(), "{read}");
    success(preview("", Some(columns())).await);
    success(preview(&"x".repeat(1_000_000), None).await);
    refused(
        preview(&lines, Some(json!({ "columns": "x" }))).await,
        StatusCode::BAD_REQUEST,
    );
    assert!(app.app.db.rows::<ELockFileParser>().await.is_empty());
    app.finish().await;
}

#[tokio::test]
async fn a_reader_program_reads_a_sample_file_with_the_limits_of_a_release() {
    let app = SbomApp::new().await;
    let sample_form = |program: Vec<u8>, file: &str| {
        let sample = Part::bytes(file.as_bytes().to_vec()).file_name("a.lock");
        MultipartForm::new()
            .add_part("file", sample)
            .add_part("program", Part::bytes(program).file_name("reader.wasm"))
    };
    let send = async |form: MultipartForm| {
        let path = format!("/api/v1{}", app.project_path("lock-file-preview"));
        let request = app.app.server.post(&path).multipart(form);
        request
            .add_header("authorization", app.app.auth.clone())
            .await
    };
    let preview = async |program: Vec<u8>, file: &str| send(sample_form(program, file)).await;
    let echo = include_str!("../../../../gradient-sbom-wasm/fixtures/echo.wat");
    let echo = wat::parse_str(echo).expect("a program");
    let packages: Vec<Value> = (0..60)
        .map(|n| json!({ "name": format!("lib{n:02}"), "version": "1.0" }))
        .collect();
    let file = json!({ "packages": packages, "unread_lines": [3] }).to_string();
    let read = success(preview(echo.clone(), &file).await);
    assert_eq!(read["package_count"], 60);
    let settings = columns().to_string();
    let form = sample_form(echo.clone(), &file).add_text("settings", settings);
    let both = send(form).await;
    let message = refused(both, StatusCode::BAD_REQUEST);
    assert!(message.contains("settings or a program"), "{message}");
    assert_eq!(read["packages"].as_array().unwrap().len(), 50);
    assert_eq!(read["packages"][0]["name"], "lib00");
    assert_eq!(read["unread_lines"], json!([3]));
    assert_eq!(read["error"], Value::Null);

    let endless = wasm_with_never_ending_lock_parse(&app).await["wasm"].clone();
    let endless = STANDARD.decode(endless.as_str().unwrap()).unwrap();
    let too_large = vec![0; gradient_sbom_wasm::MAX_PROGRAM_BYTES + 1];
    for (program, reason) in [
        (echo.clone(), "expected value"),
        (endless, "10 seconds"),
        (b"no program".to_vec(), ""),
        (too_large, "10 MiB"),
    ] {
        let read = success(preview(program, "x").await);
        let error = read["error"].as_str().expect("a reason");
        assert!(error.contains(reason), "{error}");
        assert_eq!(read["package_count"], 0);
    }

    let project = app.app.project.id.into_inner();
    let running = SingleUploadCheckGuard::try_acquire(project).expect("the only check");
    let busy = preview(echo.clone(), &file).await;
    assert_eq!(busy.header("retry-after"), "10");
    refused(busy, StatusCode::SERVICE_UNAVAILABLE);
    drop(running);

    assert!(app.app.db.rows::<ELockFileParser>().await.is_empty());
    let viewer = format!("UPDATE project_user SET role = '{BASE_ROLE_VIEW_ID}'");
    app.app.db.execute(&viewer).await;
    refused(preview(echo, &file).await, StatusCode::FORBIDDEN);
    app.finish().await;
}

#[tokio::test]
async fn a_file_of_the_release_has_a_preview_and_of_an_unreadable_path_is_404() {
    let app = SbomApp::new().await;
    let (package, file) = package_id_of_file(&app.sbom().await, "acme.lock");
    let ask = async |package: &str, file: &str| {
        let body = json!({ "package": package, "file": file, "settings": columns() });
        app.app.post(&app.path("lock-file-preview"), body).await
    };
    let read = success(ask(&package, &file).await);
    assert_eq!(read["package_count"], 2);
    assert_eq!(read["packages"][0]["name"], "libacme");
    assert_eq!(read["lines"][0], "libacme 2.1 MIT");

    for (package, file) in [
        (&*package, "src/../../etc/passwd"),
        (&*package, "src/a\0b"),
        (&*crate_id(0), &*file),
        ("none", &*file),
    ] {
        refused(ask(package, file).await, StatusCode::NOT_FOUND);
    }

    let paths_of_others = "UPDATE store_path_content_producer SET worker_registration = NULL";
    app.app.db.execute(paths_of_others).await;
    refused(ask(&package, &file).await, StatusCode::NOT_FOUND);
    app.finish().await;
}

#[tokio::test]
#[ignore = "measures time, only useful in a release build"]
async fn the_page_of_5000_packages_and_50000_files_loads_in_a_second() {
    let size = BuildSize {
        source_files: default_source_files(5000),
        vendored: 5000,
        files: 50_000,
    };
    let app = SbomApp::with_state_and_size(|state| state, size).await;
    app.sbom().await;
    for path in ["sbom", "packages?id=cargo:crate-4999@1.0.0", "answers"] {
        let started = Instant::now();
        let response = app.app.get(&app.path(path)).await;
        let elapsed = started.elapsed();
        assert_eq!(response.status_code(), StatusCode::OK);
        println!("{path}: {elapsed:?}, {} bytes", response.as_bytes().len());
        assert!(elapsed < Duration::from_secs(1), "{path} took {elapsed:?}");
    }
    let license = answer(&crate_id(0), "license", "MIT".into());
    let body = app.answers_body(vec![license]).await;
    let started = Instant::now();
    let saved = success(app.app.post(&app.path("answers"), body).await);
    let bytes = saved.to_string().len();
    println!("save an answer: {:?}, {bytes} bytes", started.elapsed());
    assert_eq!(saved["sbom"]["packages"].as_array().unwrap().len(), 1);
    app.finish().await;
}
