/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use gradient_db::status::update_evaluation_status;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_fixtures::TEST_PGP_PUBLIC_KEY;
use gradient_types::consts::{BASE_ROLE_VIEW_ID, BASE_ROLE_WRITE_ID};
use gradient_types::events::Event;
use gradient_types::permissions::{Permission, mask_from};
use sha2::{Digest as _, Sha256};

use super::super::releases::{insert, refused};
use super::*;

fn reader(name: &str) -> Value {
    json!({
        "name": name,
        "file_pattern": "acme.lock",
        "settings": { "separator": "whitespace", "columns": ["name", "version", "license"] },
    })
}

fn license() -> Value {
    json!({ "license_ref": "LicenseRef-acme-eula", "name": "Acme EULA", "text": "All rights." })
}

async fn reading_builds(app: &SbomApp) -> Vec<String> {
    app.app
        .db
        .texts("SELECT id::text FROM evaluation WHERE status NOT IN (5, 6, 7)")
        .await
}

#[tokio::test]
async fn the_manufacturer_answers_its_question_and_is_audited() {
    let app = SbomApp::new().await;
    assert!(asks(&app.sbom().await, "product", "creator"));
    let path = app.project_path("manufacturer");
    let empty = success(app.app.get(&path).await);
    assert_eq!(empty["name"], Value::Null);
    assert_eq!(empty["managed"], false);

    let body = json!({ "name": "Acme GmbH", "contact": "info@example.com" });
    let saved = success(app.app.put(&path, body.clone()).await);
    assert_eq!(saved["name"], "Acme GmbH");
    assert_eq!(success(app.app.get(&path).await), saved);
    assert!(!asks(&app.sbom().await, "product", "creator"));
    success(app.app.put(&path, body).await);
    assert_eq!(app.audit("project.manufacturer.update").await.len(), 1);

    let changed = success(app.app.put(&path, json!({ "contact": null })).await);
    assert_eq!(changed["name"], "Acme GmbH");
    assert_eq!(changed["contact"], Value::Null);
    for wrong in [
        json!({ "contact": "no address" }),
        json!({ "name": "" }),
        json!({ "name": "a\0b" }),
        json!({ "name": "x".repeat(1000) }),
    ] {
        refused(app.app.put(&path, wrong).await, StatusCode::BAD_REQUEST);
    }
    let registry = json!({ "contact": "https://pypi.org" });
    let message = refused(app.app.put(&path, registry).await, StatusCode::BAD_REQUEST);
    assert!(message.contains("package registry"), "{message}");
    app.finish().await;
}

#[tokio::test]
async fn the_pgp_public_key_is_saved_and_removed_and_a_private_key_is_refused_without_its_text() {
    let app = SbomApp::new().await;
    let path = app.project_path("manufacturer");
    let key = |text: &str| json!({ "report_encryption_key": text });
    let saved = success(app.app.put(&path, key(TEST_PGP_PUBLIC_KEY)).await);
    assert_eq!(saved["report_encryption_key"], TEST_PGP_PUBLIC_KEY);
    let audit_after_save = app.audit("project.manufacturer.update").await;

    let private = TEST_PGP_PUBLIC_KEY.replace("PUBLIC", "PRIVATE");
    let two_keys = format!("{TEST_PGP_PUBLIC_KEY}\n{TEST_PGP_PUBLIC_KEY}");
    let lines: Vec<&str> = TEST_PGP_PUBLIC_KEY.lines().collect();
    let [begin, _, base64 @ .., _, end] = lines.as_slice() else {
        panic!("the key has lines")
    };
    let mut packets = STANDARD.decode(base64.concat()).expect("base64");
    packets.extend([0x9d, 0, 9, 4, 0, 0, 0, 1, 1, 0, 1, 1]);
    let with_secret_subkey = format!("{begin}\n\n{}\n{end}", STANDARD.encode(packets));
    for (wrong, expected) in [
        (private.as_str(), "private key"),
        (&with_secret_subkey, "private key"),
        (&two_keys, "exactly one"),
        ("no key", "exactly one"),
        (&"x".repeat(65 * 1024), "64 KiB"),
    ] {
        let sent = app.app.put(&path, key(wrong)).await;
        let message = refused(sent, StatusCode::BAD_REQUEST);
        assert!(message.contains(expected), "{message}");
        assert!(!message.contains("mDMEazRsVBYJ"), "{message}");
    }
    assert_eq!(success(app.app.get(&path).await), saved);
    let audit = app.audit("project.manufacturer.update").await;
    assert_eq!(audit, audit_after_save);

    let removed = json!({ "report_encryption_key": null });
    let removed = success(app.app.put(&path, removed).await);
    assert_eq!(removed["report_encryption_key"], Value::Null);
    let audit = app.audit("project.manufacturer.update").await;
    let checksum = hex::encode(Sha256::digest(TEST_PGP_PUBLIC_KEY));
    let with_checksum = |side: &str| {
        let sides = audit.iter().map(|row| &row["metadata"][side]);
        sides
            .filter(|side| side["report_encryption_key_sha256"] == checksum.as_str())
            .count()
    };
    assert_eq!((audit.len(), with_checksum("manufacturer")), (2, 1));
    assert_eq!(with_checksum("before"), 1);
    assert!(!format!("{audit:?}").contains("mDMEazRsVBYJ"));
    app.finish().await;
}

#[tokio::test]
async fn a_cache_without_a_write_subscription_of_the_project_is_400() {
    let app = SbomApp::new().await;
    let db = &app.app.db;
    let path = app.project_path("manufacturer");
    let cache = db.texts("SELECT name FROM cache").await.remove(0);
    let body = json!({ "signing_cache": cache });
    for (mode, status) in [
        (0, StatusCode::OK),
        (1, StatusCode::BAD_REQUEST),
        (2, StatusCode::OK),
    ] {
        db.execute(&format!(
            "UPDATE project_cache SET mode = {mode}, sign_outputs = false"
        ))
        .await;
        let sent = app.app.put(&path, body.clone()).await;
        sent.assert_status(status);
    }
    assert_eq!(success(app.app.get(&path).await)["signing_cache"], cache);
    let unknown = json!({ "signing_cache": "no-such-cache" });
    refused(app.app.put(&path, unknown).await, StatusCode::BAD_REQUEST);
    app.finish().await;
}

#[tokio::test]
async fn edit_products_changes_settings_and_the_signing_cache_needs_manage_project_settings() {
    let app = SbomApp::new().await;
    insert::<ERole>(&app.app.db, rows::write_role()).await;
    let manufacturer = app.project_path("manufacturer");
    let cache = app.app.db.texts("SELECT name FROM cache").await.remove(0);
    let name = || json!({ "name": "Acme" });
    let signing = || json!({ "signing_cache": cache });

    app.app.sign_in_with_role(Some(BASE_ROLE_WRITE_ID)).await;
    success(app.app.put(&manufacturer, name()).await);
    refused(
        app.app.put(&manufacturer, signing()).await,
        StatusCode::FORBIDDEN,
    );
    success(
        app.app
            .post(&app.project_path("custom-licenses"), license())
            .await,
    );
    success(
        app.app
            .post(&app.project_path("lock-file-parsers"), reader("Acme"))
            .await,
    );

    let only_settings = mask_from(&[Permission::ManageProjectSettings, Permission::ViewProject]);
    app.app
        .db
        .execute(&format!(
            "UPDATE role SET permission = {only_settings} WHERE id = '{BASE_ROLE_WRITE_ID}'"
        ))
        .await;
    success(app.app.put(&manufacturer, signing()).await);
    refused(
        app.app.put(&manufacturer, name()).await,
        StatusCode::FORBIDDEN,
    );
    let sent = app
        .app
        .post(&app.project_path("custom-licenses"), license())
        .await;
    refused(sent, StatusCode::FORBIDDEN);

    app.app.sign_in_with_role(Some(BASE_ROLE_VIEW_ID)).await;
    for path in [
        "manufacturer",
        "custom-licenses",
        "lock-file-parsers",
        "file-patterns",
    ] {
        success(app.app.get(&app.project_path(path)).await);
    }
    refused(
        app.app.put(&manufacturer, name()).await,
        StatusCode::FORBIDDEN,
    );
    app.finish().await;
}

#[tokio::test]
async fn a_custom_license_in_use_cannot_be_deleted() {
    let app = SbomApp::new().await;
    let path = app.project_path("custom-licenses");
    let created = success(app.app.post(&path, license()).await);
    let own = format!("{path}/{}", created["id"].as_str().unwrap());
    let mut upper = license();
    upper["license_ref"] = "LicenseRef-ACME-eula".into();
    for again in [license(), upper] {
        refused(app.app.post(&path, again).await, StatusCode::CONFLICT);
    }
    for (field, wrong) in [
        ("license_ref", "MIT".to_owned()),
        ("license_ref", "LicenseRef-a b".to_owned()),
        ("license_ref", "LicenseRef-a\0".to_owned()),
        ("name", String::new()),
        ("text", "a\0b".to_owned()),
        ("text", "x".repeat(200_001)),
    ] {
        let mut body = license();
        body[field] = wrong.into();
        refused(app.app.post(&path, body).await, StatusCode::BAD_REQUEST);
    }

    let used = answer(
        &crate_id(0),
        "license",
        "MIT OR LicenseRef-acme-eula".into(),
    );
    let saved = app.save(vec![used]).await;
    let message = refused(app.app.delete(&own).await, StatusCode::CONFLICT);
    assert!(message.contains("crate-00"), "{message}");
    let changed = json!({ "text": "Some rights." });
    let changed = success(app.app.patch(&own, changed).await);
    assert_eq!(changed["text"], "Some rights.");
    let replaced = app
        .save(vec![answer(&crate_id(0), "license", "ISC".into())])
        .await;
    refused(app.app.delete(&own).await, StatusCode::CONFLICT);
    success(app.undo(&replaced).await);
    success(app.undo(&saved).await);
    success(app.app.delete(&own).await);
    refused(app.app.delete(&own).await, StatusCode::NOT_FOUND);
    for event in ["create", "update", "delete"] {
        let event = format!("project.custom_license.{event}");
        assert_eq!(app.audit(&event).await.len(), 1, "{event}");
    }
    app.finish().await;
}

#[tokio::test]
async fn a_reader_reads_its_file_and_a_new_pattern_starts_reading_again_for_open_releases() {
    let app = SbomApp::new().await;
    app.app
        .db
        .execute("UPDATE evaluation SET status = 5 WHERE status NOT IN (5, 6, 7)")
        .await;
    let published = app.add_release(Some("1.1")).await;
    app.app.db.insert_released_sbom(published).await;
    let path = app.project_path("lock-file-parsers");
    let created = success(app.app.post(&path, reader("Acme columns")).await);
    let sbom = app.sbom().await;
    assert!(!asks_file(&sbom, "acme.lock"));
    assert!(has_package(&sbom, "libacme"));
    assert_eq!(reading_builds(&app).await.len(), 1);

    let own = format!("{path}/{}", created["id"].as_str().unwrap());
    let other = json!({ "file_pattern": "*.acme" });
    success(app.app.patch(&own, other).await);
    assert!(asks_file(&app.sbom().await, "acme.lock"));
    let row = app.app.db.rows::<ELockFileParser>().await.remove(0);
    assert_eq!(row.revision, 1);
    success(app.app.delete(&own).await);
    for event in ["create", "update", "delete"] {
        let event = format!("project.lock_file_parser.{event}");
        assert_eq!(app.audit(&event).await.len(), 1, "{event}");
    }
    app.finish().await;
}

#[tokio::test]
async fn a_second_reader_for_one_file_name_is_409_and_names_the_first() {
    let app = SbomApp::new().await;
    let path = app.project_path("lock-file-parsers");
    success(app.app.post(&path, reader("Acme columns")).await);
    let sent = app.app.post(&path, reader("Second")).await;
    let message = refused(sent, StatusCode::CONFLICT);
    assert!(message.contains("Acme columns"), "{message}");

    let mut for_one_package = reader("Second");
    for_one_package["pname"] = "gateway".into();
    success(app.app.post(&path, for_one_package).await);

    let zeros_of_10_mib = "A".repeat((10 << 20) / 3 * 4);
    let program_of_10_mib =
        json!({ "name": "Fourth", "file_pattern": "fourth.lock", "wasm": zeros_of_10_mib });
    let message = refused(
        app.app.post(&path, program_of_10_mib).await,
        StatusCode::BAD_REQUEST,
    );
    assert!(message.contains("WebAssembly"), "{message}");
    for (field, wrong) in [
        ("file_pattern", json!("a/b.lock")),
        ("file_pattern", json!("a\0.lock")),
        ("file_pattern", json!("")),
        ("file_pattern", json!(".")),
        ("file_pattern", json!(" .. ")),
        ("file_pattern", json!("*".repeat(300))),
        ("name", json!("")),
        (
            "settings",
            json!({ "separator": "whitespace", "columns": ["version"] }),
        ),
        (
            "settings",
            json!({ "separator": { "text": "\0" }, "columns": ["name"] }),
        ),
        (
            "settings",
            json!({ "separator": "whitespace", "columns": vec!["name"; 10_000] }),
        ),
    ] {
        let mut body = reader("Wrong");
        body[field] = wrong;
        let sent = app.app.post(&path, body).await;
        assert!(sent.status_code().is_client_error(), "{field}");
    }
    app.finish().await;
}

#[tokio::test]
async fn an_uploaded_program_reads_its_file_and_settings_replace_it() {
    let app = SbomApp::new().await;
    let path = app.project_path("lock-file-parsers");
    let body = app
        .reader_body_from_wat("Acme program", "acme.lock", PARSE_LIBACME_2_1_WASM)
        .await;
    let check = json!({ "wasm": body["wasm"] });
    let checked = success(app.app.post(&format!("{path}/check"), check).await);
    assert_eq!(checked["file_names"], json!(["*.acme"]));

    assert!(asks_file(&app.sbom().await, "acme.lock"));
    let created = success(app.app.post(&path, body.clone()).await);
    assert_eq!(created["is_wasm"], true);
    let sbom = app.sbom().await;
    assert!(!asks_file(&sbom, "acme.lock"));
    assert!(has_package(&sbom, "libacme"));
    assert!(!has_package(&sbom, "liblog"));

    let own = format!("{path}/{}", created["id"].as_str().unwrap());
    let settings = json!({ "settings": reader("Acme")["settings"] });
    let changed = success(app.app.patch(&own, settings).await);
    assert_eq!(changed["is_wasm"], false);
    assert!(has_package(&app.sbom().await, "liblog"));
    let changed = success(app.app.patch(&own, json!({ "wasm": body["wasm"] })).await);
    assert_eq!(changed["settings"], Value::Null);
    assert!(!has_package(&app.sbom().await, "liblog"));

    let events = app.audit("project.lock_file_parser.create").await;
    assert_eq!(events.len(), 1);
    app.finish().await;
}

#[tokio::test]
async fn built_in_readers_come_first_and_a_reader_of_the_project_wins() {
    let app = SbomApp::new().await;
    let path = app.project_path("lock-file-parsers");
    assert!(has_package(&app.sbom().await, &crate_name(0)));
    let body = app
        .reader_body_from_wat("Own", "Cargo.lock", PARSE_LIBACME_2_1_WASM)
        .await;
    success(app.app.post(&path, body).await);

    let readers = success(app.app.get(&path).await);
    let readers = readers.as_array().unwrap();
    let (own, built_in) = readers.split_last().unwrap();
    assert_eq!(
        (&own["name"], &own["built_in"]),
        (&json!("Own"), &json!(false))
    );
    assert_eq!(built_in.len(), 15);
    for reader in built_in {
        assert_eq!(reader["built_in"], true);
        assert_eq!(reader["is_wasm"], true);
        assert_eq!(reader["id"], Value::Null);
    }
    assert_eq!(built_in[0]["file_pattern"], "Cargo.lock");

    let sbom = app.sbom().await;
    assert!(has_package(&sbom, "libacme"));
    assert!(!has_package(&sbom, "internal"));
    app.finish().await;
}

#[tokio::test]
async fn a_trap_becomes_a_question_and_the_page_still_loads() {
    let app = SbomApp::new().await;
    let path = app.project_path("lock-file-parsers");
    let parse = |body: &str| {
        format!(r#"(func (export "parse") (param i32 i32 i32 i32) (result i64) {body})"#)
    };
    let endless_growth =
        "(loop $again (drop (memory.grow (i32.const 256))) (br $again)) (i64.const 0)";
    let not_json = r#"(i64.const 0x00000400_00000004)"#;
    let mut own = String::new();
    for (functions, reason) in [
        (parse("unreachable"), "stopped with an error"),
        (parse(endless_growth), "256 MiB"),
        (parse(not_json), "not valid JSON"),
    ] {
        let mut body = app
            .reader_body_from_wat("Broken", "acme.lock", &functions)
            .await;
        if own.is_empty() {
            let created = success(app.app.post(&path, body).await);
            own = format!("{path}/{}", created["id"].as_str().unwrap());
        } else {
            body.as_object_mut().unwrap().remove("file_pattern");
            success(app.app.patch(&own, body).await);
        }
        let sbom = app.sbom().await;
        assert!(has_package(&sbom, &crate_name(0)));
        let questions = sbom["questions"].as_array().unwrap();
        let question = questions
            .iter()
            .find(|question| {
                question["file"]
                    .as_str()
                    .is_some_and(|file| file.ends_with("acme.lock"))
            })
            .unwrap();
        assert!(
            question.to_string().contains(reason),
            "{reason}: {question}"
        );
    }
    app.finish().await;
}

#[tokio::test]
async fn a_stored_program_that_was_never_checked_is_refused_with_the_reason_at_its_first_use() {
    let app = SbomApp::new().await;
    let path = app.project_path("lock-file-parsers");
    let body = app
        .reader_body_from_wat("Unchecked", "acme.lock", PARSE_LIBACME_2_1_WASM)
        .await;
    success(app.app.post(&path, body).await);
    let import = r#"(module (import "env" "clock" (func (result i64))))"#;
    let import = hex::encode(wat::parse_str(import).expect("a program"));
    let store = format!(
        "UPDATE lock_file_parser SET wasm = decode('{import}', 'hex'), revision = revision + 1"
    );
    app.app.db.execute(&store).await;

    let refusal = async || {
        let readers = success(app.app.get(&path).await);
        let readers = readers.as_array().expect("readers").clone();
        assert!(readers.len() > 1, "built-in readers are listed too");
        let (own, built_in): (Vec<_>, Vec<_>) = readers
            .into_iter()
            .partition(|reader| reader["built_in"] == false);
        let is_null = |reader: &Value| reader["compile_refusal_reason"].is_null();
        assert!(built_in.iter().all(is_null));
        own[0]["compile_refusal_reason"].clone()
    };
    assert_eq!(refusal().await, Value::Null);

    let page = app.sbom().await;
    let questions = questions_of(&page, "nix:gateway@1.2.0");
    let mut of_file = questions
        .iter()
        .filter(|question| question["file"] == "src/acme.lock");
    let kind = &of_file.next().expect("a question about the file")["kind"];
    assert_eq!(kind["type"], "failed_lock_file");
    let reason = kind["error"].as_str().expect("a reason");
    assert!(reason.contains("`env.clock`"), "{reason}");
    assert_eq!(refusal().await, reason);
    app.finish().await;
}

fn wat_with_many_results_calls() -> String {
    let results = "i64 ".repeat(1000);
    let calls = "(call $many) ".repeat(80_000);
    format!("(func $many (result {results}) unreachable) (func {calls} unreachable)")
}

#[tokio::test]
async fn a_program_that_is_expensive_to_compile_is_400_with_the_limit() {
    let app = SbomApp::new().await;
    let path = app.project_path("lock-file-parsers");
    let body = app
        .reader_body_from_wat("Expensive", "acme.lock", &wat_with_many_results_calls())
        .await;
    let message = refused(app.app.post(&path, body).await, StatusCode::BAD_REQUEST);
    assert!(message.contains("The program needs more than"), "{message}");
    assert!(message.contains("split large functions"), "{message}");
    assert!(app.app.db.rows::<ELockFileParser>().await.is_empty());
    app.finish().await;
}

#[tokio::test]
async fn a_refused_program_is_400_with_the_reason_and_is_not_saved() {
    let app = SbomApp::new().await;
    let path = app.project_path("lock-file-parsers");
    let import = r#"(import "env" "clock" (func (result i64)))"#;
    let import = format!("(module {import})");
    let import = STANDARD.encode(wat::parse_str(import).unwrap());
    let too_large = STANDARD.encode(vec![0; 10 * 1024 * 1024 + 1]);
    for (wasm, reason) in [
        (import, "`env.clock`"),
        (too_large, "larger than 10 MiB"),
        ("no base64!".to_owned(), "base64"),
        (STANDARD.encode("text"), "program is damaged"),
    ] {
        let body = json!({ "name": "Wrong", "file_pattern": "acme.lock", "wasm": wasm });
        let message = refused(app.app.post(&path, body).await, StatusCode::BAD_REQUEST);
        assert!(message.contains(reason), "{message}");
        let check_path = format!("{path}/check");
        let response = app.app.post(&check_path, json!({ "wasm": wasm })).await;
        let message = refused(response, StatusCode::BAD_REQUEST);
        assert!(message.contains(reason), "{message}");
    }
    let mut both = app
        .reader_body_from_wat("Both", "acme.lock", PARSE_LIBACME_2_1_WASM)
        .await;
    both["settings"] = reader("Both")["settings"].clone();
    refused(app.app.post(&path, both).await, StatusCode::BAD_REQUEST);
    assert!(app.app.db.rows::<ELockFileParser>().await.is_empty());

    app.app.sign_in_with_role(Some(BASE_ROLE_VIEW_ID)).await;
    let body = app
        .reader_body_from_wat("Viewer", "acme.lock", PARSE_LIBACME_2_1_WASM)
        .await;
    let check = json!({ "wasm": body["wasm"] });
    for sent in [
        app.app.post(&path, body).await,
        app.app.post(&format!("{path}/check"), check).await,
    ] {
        refused(sent, StatusCode::FORBIDDEN);
    }
    app.finish().await;
}

#[tokio::test]
async fn a_second_upload_of_a_project_is_503_while_the_first_is_checked() {
    let app = SbomApp::new().await;
    let endless = r#"(func (export "file_names") (result i64)
            (loop $again (br $again)) (i64.const 0))
        (func (export "parse") (param i32 i32 i32 i32) (result i64) (i64.const 0))"#;
    let body = app
        .reader_body_from_wat("Endless", "acme.lock", endless)
        .await;
    let path = app.project_path("lock-file-parsers/check");
    let check = json!({ "wasm": body["wasm"] });
    let first = app.app.post(&path, check.clone());
    let second = app.app.post(&path, check);
    let (first, second) = tokio::join!(first, second);
    let (first, second) = if first.status_code() == StatusCode::SERVICE_UNAVAILABLE {
        (second, first)
    } else {
        (first, second)
    };

    assert_eq!(first.status_code(), StatusCode::BAD_REQUEST);
    assert_eq!(second.status_code(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(second.header("retry-after"), "10");
    let program = app
        .reader_body_from_wat("Acme", "acme.lock", PARSE_LIBACME_2_1_WASM)
        .await;
    let check = json!({ "wasm": program["wasm"] });
    success(app.app.post(&path, check).await);
    app.finish().await;
}

#[tokio::test]
async fn a_file_pattern_changes_which_files_are_programs() {
    let app = SbomApp::new().await;
    let path = app.project_path("file-patterns");
    let is_program = async || {
        let values = app
            .app
            .get(&app.path("packages?id=nix:gateway@1.2.0"))
            .await;
        !success(values)["files"].as_array().unwrap().is_empty()
    };
    assert!(is_program().await);
    let body = json!({ "file_pattern": "gate*", "executable": false, "archive": false });
    success(app.app.post(&path, body.clone()).await);
    assert!(!is_program().await);
    refused(app.app.post(&path, body).await, StatusCode::CONFLICT);
    let own = format!("{path}/gate*");
    success(app.app.patch(&own, json!({ "executable": true })).await);
    assert!(is_program().await);
    success(app.app.delete(&own).await);
    refused(app.app.delete(&own).await, StatusCode::NOT_FOUND);
    for event in ["create", "update", "delete"] {
        let event = format!("project.file_pattern.{event}");
        assert_eq!(app.audit(&event).await.len(), 1, "{event}");
    }
    app.finish().await;
}

#[tokio::test]
async fn managed_manufacturer_license_reader_and_pattern_refuse_changes_with_403() {
    let app = SbomApp::new().await;
    let post =
        async |rest: &str, body: Value| success(app.app.post(&app.project_path(rest), body).await);
    success(
        app.app
            .put(&app.project_path("manufacturer"), json!({ "name": "Acme" }))
            .await,
    );
    let saved_license = post("custom-licenses", license()).await;
    let saved_reader = post("lock-file-parsers", reader("Acme")).await;
    let pattern = json!({ "file_pattern": "*.rom", "executable": true, "archive": false });
    post("file-patterns", pattern).await;
    for table in [
        "manufacturer",
        "custom_license",
        "lock_file_parser",
        "project_file_pattern",
        "project",
    ] {
        app.app
            .db
            .execute(&format!("UPDATE {table} SET managed = true"))
            .await;
    }

    let id = |row: &Value| row["id"].as_str().unwrap().to_owned();
    let license_path = app.project_path(&format!("custom-licenses/{}", id(&saved_license)));
    let reader_path = app.project_path(&format!("lock-file-parsers/{}", id(&saved_reader)));
    let pattern_path = app.project_path("file-patterns/*.rom");
    let manufacturer = app.project_path("manufacturer");
    for sent in [
        app.app.put(&manufacturer, json!({ "name": "B" })).await,
        app.app.patch(&license_path, json!({ "name": "B" })).await,
        app.app.delete(&license_path).await,
        app.app.patch(&reader_path, json!({ "name": "B" })).await,
        app.app.delete(&reader_path).await,
        app.app
            .patch(&pattern_path, json!({ "archive": true }))
            .await,
        app.app.delete(&pattern_path).await,
    ] {
        let message = refused(sent, StatusCode::FORBIDDEN);
        assert!(message.contains("state-managed"), "{message}");
    }

    let mut own_license = license();
    own_license["license_ref"] = "LicenseRef-own".into();
    let created = post("custom-licenses", own_license).await;
    assert_eq!(created["managed"], false);
    let mut own_reader = reader("Own");
    own_reader["file_pattern"] = "own.lock".into();
    post("lock-file-parsers", own_reader).await;
    app.finish().await;
}

#[tokio::test]
async fn settings_of_another_project_are_404() {
    let app = SbomApp::new().await;
    let post =
        async |rest: &str, body: Value| success(app.app.post(&app.project_path(rest), body).await);
    let created = post("custom-licenses", license()).await;
    let read = post("lock-file-parsers", reader("Acme")).await;
    app.app
        .db
        .execute(
            "WITH other AS (INSERT INTO project SELECT (jsonb_populate_record(p, \
               jsonb_build_object('id', gen_random_uuid(), 'name', 'other'))).* FROM project p RETURNING id), \
             moved AS (UPDATE custom_license SET project = (SELECT id FROM other)) \
             UPDATE lock_file_parser SET project = (SELECT id FROM other)",
        )
        .await;
    for (table, row) in [("custom-licenses", created), ("lock-file-parsers", read)] {
        let path = app.project_path(&format!("{table}/{}", row["id"].as_str().unwrap()));
        refused(
            app.app.patch(&path, json!({ "name": "B" })).await,
            StatusCode::NOT_FOUND,
        );
        refused(app.app.delete(&path).await, StatusCode::NOT_FOUND);
    }
    app.finish().await;
}

pub(super) async fn finish_evaluation_and_check_release_event(
    app: &SbomApp,
    status: EvaluationStatus,
) {
    let reading = reading_builds(app).await;
    assert_eq!(reading.len(), 1, "{reading:?}");
    let reading: EvaluationId = reading[0].parse().expect("an evaluation id");
    let db = &app.app.db;
    let evaluation = db.find::<EEvaluation>(reading).await.expect("a row");
    let context = &app.app.ci.db;
    let mut events = context.events.subscribe();
    update_evaluation_status(context, evaluation, status)
        .await
        .expect("the status is stored");
    let mut is_published = false;
    while let Ok(published) = events.try_recv() {
        is_published |= matches!(published.event, Event::ReleaseStateChanged(_));
    }
    assert!(is_published, "{status:?}");
}

#[tokio::test]
async fn the_page_says_that_packages_are_read_again_until_the_reading_ends_or_fails() {
    let app = SbomApp::new().await;
    finish_evaluation_and_check_release_event(&app, EvaluationStatus::Completed).await;
    let before = app.sbom().await;
    assert_eq!(before["packages_being_read"], false);

    let path = app.project_path("lock-file-parsers");
    let mut answered = false;
    for (pattern, end) in [
        ("first.none", EvaluationStatus::Completed),
        ("second.none", EvaluationStatus::Failed),
    ] {
        let mut reader = reader(pattern);
        reader["file_pattern"] = pattern.into();
        success(app.app.post(&path, reader).await);
        let page = app.sbom().await;
        assert_eq!(page["state"]["type"], "ready");
        assert_eq!(page["packages_being_read"], true, "{pattern}");
        if !answered {
            let saved = app
                .save(vec![answer(&crate_id(0), "license", "MIT".into())])
                .await;
            assert_eq!(saved["sbom"]["packages_being_read"], true);
            let undone = success(app.undo(&saved).await);
            assert_eq!(undone["sbom"]["packages_being_read"], true);
            answered = true;
        }
        let reading = reading_builds(&app).await[0].parse().expect("an id");
        app.read_files_of(reading, app.app.project.id).await;
        finish_evaluation_and_check_release_event(&app, end).await;
        let mut page = app.sbom().await;
        assert_eq!(page["packages_being_read"], false, "{end:?}");
        if end == EvaluationStatus::Failed {
            assert_eq!(page["state"]["type"], "failed");
            assert_eq!(page["state"]["message"], "Failed to read the packages.");
        } else {
            page["change_key"] = before["change_key"].clone();
            assert_eq!(page, before);
        }
    }
    app.finish().await;
}
