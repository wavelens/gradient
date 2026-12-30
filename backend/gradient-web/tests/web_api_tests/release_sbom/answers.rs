/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::{Method, StatusCode};
use axum_test::TestResponse;
use axum_test::multipart::{MultipartForm, Part};
use futures::future::join_all;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::sbom_evaluation_entry_point::Entity as ESbomEvaluationEntryPoint;
use gradient_test_support::web::bearer_for_user;
use gradient_types::consts::{BASE_ROLE_ADMIN_ID, BASE_ROLE_VIEW_ID};
use gradient_wire::constants::MAX_REPORTED_FILE_SIZE;
use wiremock::matchers::path_regex;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::releases::{insert, refused};
use super::page::package_values;
use super::settings::finish_evaluation_and_check_release_event;
use super::*;

const NEXT: Option<&str> = None;

async fn refused_answer(app: &SbomApp, answer: Value) -> String {
    refused(app.try_save(vec![answer]).await, StatusCode::BAD_REQUEST)
}

pub(super) async fn upload(app: &SbomApp, path: &str, bytes: Vec<u8>, name: &str) -> TestResponse {
    let evaluation = app.build.to_string();
    let seen = [("evaluation", evaluation.as_str())];
    upload_with_fields(app, path, bytes, name, &seen).await
}

async fn upload_with_fields(
    app: &SbomApp,
    path: &str,
    bytes: Vec<u8>,
    name: &str,
    fields: &[(&'static str, &str)],
) -> TestResponse {
    let unread_file = package_id_of_file(&app.sbom().await, "acme.lock");
    upload_for_question(app, path, unread_file, bytes, name, fields).await
}

async fn upload_for_question(
    app: &SbomApp,
    path: &str,
    (package, question): (String, String),
    bytes: Vec<u8>,
    name: &str,
    fields: &[(&'static str, &str)],
) -> TestResponse {
    let mut form = MultipartForm::new()
        .add_part("file", Part::bytes(bytes).file_name(name))
        .add_text("package", package)
        .add_text("question", question);
    for (field, value) in fields {
        form = form.add_text(*field, (*value).to_owned());
    }
    let request = app.app.server.post(&format!("/api/v1{}", app.path(path)));
    request
        .multipart(form)
        .add_header("authorization", app.app.auth.clone())
        .await
}

#[tokio::test]
async fn an_answer_removes_the_question_and_is_in_the_history_with_the_user() {
    let app = SbomApp::new().await;
    assert!(asks(&app.sbom().await, &crate_id(0), "license"));

    let saved = app
        .save(vec![json!({
            "package": crate_id(0),
            "field": "license",
            "value": "MIT",
            "reason": "read the file",
        })])
        .await;
    let sbom = &saved["sbom"];
    assert!(!asks(sbom, &crate_id(0), "license"));
    assert_eq!(package(sbom, &crate_id(0))["license"], "MIT");
    let mut page = app.sbom().await;
    let changed = page["packages"].as_array_mut().expect("packages");
    changed.retain(|row| row["id"] == crate_id(0));
    page["removed_packages"] = json!([]);
    page["all_packages_returned"] = json!(false);
    assert_eq!(*sbom, page);

    let history = app.history().await;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["answer_group_id"], saved["answer_group_id"]);
    assert_eq!(history[0]["user"], user_name());
    assert_eq!(history[0]["undone_at"], Value::Null);
    assert_eq!(history[0]["release_scope"]["type"], "all_products");
    assert_eq!(
        history[0]["answers"],
        json!([{
            "package": "cargo:crate-00",
            "field": "license",
            "question": null,
            "value": { "type": "text", "text": "MIT" },
            "reason": "read the file",
        }])
    );
    let audit = app.audit("sbom.answer.create").await;
    assert_eq!(audit.len(), 1);
    assert_eq!(
        audit[0]["metadata"]["answer_group_id"],
        saved["answer_group_id"]
    );
    app.finish().await;
}

async fn sign_in_second_user(app: &SbomApp) -> String {
    let second = MUser {
        id: UserId::now_v7(),
        username: "second".to_owned(),
        email: "second@example.com".to_owned(),
        ..rows::user()
    };
    let user = second.id;
    let db = &app.app.db;
    insert::<EUser>(db, second).await;
    let member = MProjectUser {
        id: ProjectUserId::now_v7(),
        project: app.app.project.id,
        user,
        ..rows::project_member(BASE_ROLE_ADMIN_ID)
    };
    insert::<EProjectUser>(db, member).await;
    let session = SessionId::now_v7();
    let row = MSession {
        user_id: user,
        ..rows::live_session(session)
    };
    insert::<ESession>(db, row).await;
    bearer_for_user(user, session)
}

#[tokio::test]
async fn a_change_of_a_second_user_since_the_last_reply_returns_all_packages() {
    let app = SbomApp::new().await;
    let second_user = sign_in_second_user(&app).await;
    let change_of_second_user = async |number: usize, license: &str| {
        let body = app
            .answers_body(vec![answer(&crate_id(number), "license", license.into())])
            .await;
        let path = format!("/api/v1{}", app.path("answers"));
        let sent = app.app.server.post(&path).json(&body);
        success(sent.add_header("authorization", second_user.clone()).await)
    };
    let returned = |reply: &Value| {
        let sbom = &reply["sbom"];
        let count = sbom["packages"].as_array().expect("packages").len();
        (count, sbom["all_packages_returned"] == true)
    };
    let all = async || (app.sbom().await["packages"].as_array().unwrap().len(), true);
    let license = |number: usize| vec![answer(&crate_id(number), "license", "ISC".into())];
    let stale = app.answers_body(license(0)).await;
    change_of_second_user(1, "Zlib").await;

    let saved = success(app.app.post(&app.path("answers"), stale).await);
    assert_eq!(returned(&saved), all().await);
    let shown = &package(&saved["sbom"], &crate_id(1))["license"];
    assert_eq!(shown, "Zlib", "the page gets the change of the other user");
    let key = saved["sbom"]["change_key"].clone();
    assert_eq!(key, app.sbom().await["change_key"]);
    let next = json!({ "evaluation": app.build, "change_key": key, "answers": license(2) });
    let next = success(app.app.post(&app.path("answers"), next).await);
    assert_eq!(returned(&next), (1, false));

    let group = next["answer_group_id"].as_str().expect("a group");
    let undo = app.path(&format!("answers/{group}/undo"));
    let key = next["sbom"]["change_key"].clone();
    change_of_second_user(3, "0BSD").await;
    let body = json!({ "evaluation": app.build, "change_key": key });
    let undone = success(app.app.post(&undo, body.clone()).await);
    assert_eq!(returned(&undone), all().await);
    let again = app.app.post(&undo, body).await;
    assert_eq!(again.status_code(), StatusCode::CONFLICT);
    let again: Value = again.json();
    assert_eq!(again["code"], "answers_already_undone");

    let evaluation = app.build.to_string();
    let file = include_bytes!("../../../../gradient-sbom/fixtures/uploaded/cyclonedx-1.5.json");
    let sbom = app.sbom().await;
    let upload = async |unread_file: &str, key: &Value| {
        let fields = [
            ("evaluation", evaluation.as_str()),
            ("change_key", key.as_str().expect("a key")),
        ];
        let question = package_id_of_file(&sbom, unread_file);
        let (path, file) = ("uploaded-contents", file.to_vec());
        success(upload_for_question(&app, path, question, file, "a.json", &fields).await)
    };
    let key = undone["sbom"]["change_key"].clone();
    change_of_second_user(4, "MIT").await;
    let uploaded = upload("acme.lock", &key).await;
    assert_eq!(returned(&uploaded), all().await);
    let again = upload("other.lock", &uploaded["sbom"]["change_key"]).await;
    assert!(!returned(&again).1);

    let body = json!({ "evaluation": app.build, "answers": license(5) });
    let without_key = success(app.app.post(&app.path("answers"), body).await);
    assert_eq!(returned(&without_key), all().await);
    app.finish().await;
}

#[tokio::test]
async fn a_change_that_no_package_row_shows_returns_all_packages_and_the_own_change_never_does() {
    let app = SbomApp::new().await;
    let second_user = sign_in_second_user(&app).await;
    let licenses = app.project_path("custom-licenses");
    let license = json!({ "license_ref": "LicenseRef-acme", "name": "Acme", "text": "Old" });
    let license = success(app.app.post(&licenses, license).await);
    let license_path = format!("{licenses}/{}", license["id"].as_str().expect("an id"));
    let change_of_second_user = async |changed: &str, number: usize| {
        let answers = app.path("answers");
        let field = async |value: String| {
            let answers = vec![answer(&crate_id(1), changed, value.into())];
            app.answers_body(answers).await
        };
        let (method, path, body) = match changed {
            "license" => (
                Method::POST,
                answers,
                field(format!(
                    "LicenseRef-acme OR {}",
                    ["ISC", "MIT", "Zlib"][number % 3]
                ))
                .await,
            ),
            "cpe" => (
                Method::POST,
                answers,
                field(format!("cpe:2.3:a:acme:crate:{number}:*:*:*:*:*:*:*")).await,
            ),
            "source_url" => (
                Method::POST,
                answers,
                field(format!("https://example.com/{number}.tar.gz")).await,
            ),
            "manufacturer" => {
                let body =
                    json!({ "name": format!("Acme {number}"), "contact": "info@example.com" });
                (Method::PUT, app.project_path("manufacturer"), body)
            }
            _ => (
                Method::PATCH,
                license_path.clone(),
                json!({ "text": format!("Text {number}") }),
            ),
        };
        let request = app
            .app
            .server
            .method(method, &format!("/api/v1{path}"))
            .json(&body);
        success(
            request
                .add_header("authorization", second_user.clone())
                .await,
        );
    };
    let is_all = |reply: &Value| {
        let count = reply["sbom"]["packages"]
            .as_array()
            .expect("packages")
            .len();
        let is_all = reply["sbom"]["all_packages_returned"] == true;
        assert_eq!(is_all, count > CRATE_COUNT, "{count} packages");
        is_all
    };
    let save = async |name: &str, key: &Value| {
        let answers = [answer(&crate_id(2), "name", name.into())];
        let body = json!({ "evaluation": app.build, "change_key": key, "answers": answers });
        success(app.app.post(&app.path("answers"), body).await)
    };
    let undo = async |saved: &Value, key: &Value| {
        let group = saved["answer_group_id"].as_str().expect("a group");
        let body = json!({ "evaluation": app.build, "change_key": key });
        success(
            app.app
                .post(&app.path(&format!("answers/{group}/undo")), body)
                .await,
        )
    };
    let question = package_id_of_file(&app.sbom().await, "acme.lock");
    let evaluation = app.build.to_string();
    let upload = async |key: &Value| {
        let file = include_bytes!("../../../../gradient-sbom/fixtures/uploaded/cyclonedx-1.5.json");
        let key = key.as_str().expect("a key");
        let fields = [("evaluation", evaluation.as_str()), ("change_key", key)];
        let (question, file) = (question.clone(), file.to_vec());
        success(
            upload_for_question(&app, "uploaded-contents", question, file, "a.json", &fields).await,
        )
    };
    let key = |reply: &Value| reply["sbom"]["change_key"].clone();

    let changes = [
        "license",
        "cpe",
        "source_url",
        "manufacturer",
        "license text",
    ];
    let mut not_returned = Vec::new();
    for (number, changed) in changes.into_iter().enumerate() {
        let number = number * 3;
        let seen = app.sbom().await["change_key"].clone();
        change_of_second_user(changed, number + 1).await;
        let saved = save("first", &seen).await;
        if !is_all(&saved) {
            not_returned.push(("save", changed));
        }
        assert_eq!(key(&saved), app.sbom().await["change_key"]);
        let own = save("second", &key(&saved)).await;
        assert!(!is_all(&own), "a save after the own save, {changed}");

        change_of_second_user(changed, number + 2).await;
        let undone = undo(&own, &key(&own)).await;
        if !is_all(&undone) {
            not_returned.push(("undo", changed));
        }
        let own = undo(&saved, &key(&undone)).await;
        assert!(!is_all(&own), "an undo after the own undo, {changed}");

        change_of_second_user(changed, number + 3).await;
        let uploaded = upload(&key(&own)).await;
        if !is_all(&uploaded) {
            not_returned.push(("upload", changed));
        }
        let own = upload(&key(&uploaded)).await;
        assert!(!is_all(&own), "an upload after the own upload, {changed}");
        undo(&own, &key(&own)).await;
        undo(&uploaded, &key(&own)).await;
    }

    assert_eq!(
        not_returned,
        [],
        "changes of the second user that no reply has"
    );

    let while_reading = app.sbom().await;
    assert_eq!(while_reading["packages_being_read"], true);
    finish_evaluation_and_check_release_event(&app, EvaluationStatus::Completed).await;
    let saved = save("after the reading", &while_reading["change_key"]).await;
    assert!(is_all(&saved), "a save after the end of the reading");

    let db = &app.app.db;
    let release = db.find::<EProductRelease>(app.release).await;
    let reading = release.and_then(|release| release.sbom_evaluation);
    let reading = reading.expect("the reading of the release");
    db.set_evaluation_building_after_derivations_read(reading)
        .await;
    db.execute(&format!(
        "INSERT INTO sbom_uncached_paths (evaluation, hash) \
         SELECT '{reading}'::uuid, hash FROM derivation_output UNION SELECT '{reading}', hash FROM cached_path"
    ))
    .await;
    let while_reading = app.sbom().await;
    assert_eq!(while_reading["packages_being_read"], true);
    let connection = db.connection();
    let tx = connection.begin().await.expect("a transaction");
    tx.execute_unprepared("LOCK TABLE package_field_override IN SHARE MODE")
        .await
        .expect("the answers are locked");
    let end_reading_during_save = async {
        db.wait_for_row_lock_waiter().await;
        let completed = i32::from(EvaluationStatus::Completed);
        db.execute(&format!(
            "UPDATE evaluation SET status = {completed} WHERE id = '{reading}'"
        ))
        .await;
        tx.commit().await.expect("the lock is released");
    };
    let named = contents(&question.0, &question.1, json!({ "package": GATEWAY_ATTR }));
    let body = json!({
        "evaluation": app.build,
        "change_key": while_reading["change_key"],
        "answers": [named],
    });
    let path = app.path("answers");
    let (saved, ()) = tokio::join!(app.app.post(&path, body), end_reading_during_save);
    let saved = success(saved);
    assert_eq!(saved["sbom"]["packages_being_read"], false);
    let release = db.find::<EProductRelease>(app.release).await;
    let shown = release.and_then(|release| release.sbom_evaluation);
    assert_eq!(shown, Some(reading), "the save started no new reading");
    assert!(is_all(&saved), "a reading that ended during the save");
    app.finish().await;
}

#[tokio::test]
async fn two_unknown_files_of_one_package_keep_their_own_answers_and_undo_changes_only_one() {
    let app = SbomApp::new().await;
    let sbom = app.sbom().await;
    let (package, acme) = package_id_of_file(&sbom, "acme.lock");
    let (other_package, other) = package_id_of_file(&sbom, "other.lock");
    assert_eq!(package, other_package);

    let empty = |question: &str| {
        let mut answer = contents(&package, question, json!("lists_no_packages"));
        answer["reason"] = "only settings".into();
        answer
    };
    let first = app.save(vec![empty(&acme)]).await;
    assert!(!asks_file(&first["sbom"], &acme));
    assert!(asks_file(&first["sbom"], &other));
    let second = app.save(vec![empty(&other)]).await;
    assert!(!asks_file(&second["sbom"], &acme));
    assert!(!asks_file(&second["sbom"], &other));

    let undone = success(app.undo(&first).await)["sbom"].clone();
    assert!(asks_file(&undone, &acme));
    assert!(!asks_file(&undone, &other));
    app.finish().await;
}

#[tokio::test]
async fn one_answer_for_two_packages_with_the_same_license_file_is_two_rows() {
    let app = SbomApp::new().await;
    let sbom = app.sbom().await;
    let question = questions_of(&sbom, &crate_id(0))[0];
    assert_eq!(question["same_license_file"], json!([crate_id(1)]));

    let license = |id: &str| answer(id, "license", "ISC".into());
    let saved = app
        .save(vec![license(&crate_id(0)), license(&crate_id(1))])
        .await;
    for id in [crate_id(0), crate_id(1)] {
        assert_eq!(package(&saved["sbom"], &id)["license"], "ISC");
    }
    assert_eq!(app.app.db.rows::<EPackageFieldOverride>().await.len(), 2);
    assert_eq!(
        app.history().await[0]["answers"].as_array().unwrap().len(),
        2
    );
    app.finish().await;
}

#[tokio::test]
async fn an_answer_to_a_shared_question_is_stored_for_each_package_until_undo() {
    let folder = "kernel.org/pub/linux/libs/security/libcap";
    let lines = ["cap", "psx"].map(|name| format!("{folder}/{name} v1.2.77 h1:{name}=\n"));
    let app = SbomApp::with_source_files(vec![file("go.sum", &lines.concat())]).await;
    let [cap, psx] = ["cap", "psx"].map(|name| format!("golang:{folder}/{name}@v1.2.77"));
    let sbom = app.sbom().await;
    let open = questions_of(&sbom, &cap);
    let creator = |questions: &[&Value]| {
        let mut creators = questions.iter().filter(|open| open["field"] == "creator");
        creators
            .next()
            .map(|open| open["other_package_ids"].clone())
    };
    assert_eq!(creator(&open), Some(json!([psx])));
    assert!(!asks(&sbom, &psx, "creator"));

    let send = |id: &str, value: &str| answer(id, "creator", value.into());
    let kernel = "https://kernel.org/libcap";
    let saved = app.save(vec![send(&cap, kernel)]).await;
    for id in [&cap, &psx] {
        assert!(!asks(&saved["sbom"], id, "creator"));
        assert_eq!(package(&saved["sbom"], id)["creator"], kernel);
    }
    assert_eq!(app.app.db.rows::<EPackageFieldOverride>().await.len(), 2);

    let undone = success(app.undo(&saved).await)["sbom"].clone();
    assert_eq!(creator(&questions_of(&undone, &cap)), Some(json!([psx])));

    let saved = app.save(vec![send(&psx, kernel)]).await;
    for id in [&cap, &psx] {
        assert_eq!(package(&saved["sbom"], id)["creator"], kernel, "{id}");
    }
    success(app.undo(&saved).await);

    let other = "https://other.example";
    let saved = app.save(vec![send(&cap, kernel), send(&psx, other)]).await;
    assert_eq!(package(&saved["sbom"], &cap)["creator"], kernel);
    assert_eq!(package(&saved["sbom"], &psx)["creator"], other);
    app.finish().await;
}

#[tokio::test]
async fn answer_to_question_for_1001_packages_is_saved_for_all_and_one_undo_removes_all() {
    let folder = "kernel.org/pub/linux/libs/security/libcap";
    let line = |number: usize| format!("{folder}/part{number} v1.2.77 h1:{number}=\n");
    let lines: String = (0..1001).map(line).collect();
    let app = SbomApp::with_source_files(vec![file("go.sum", &lines)]).await;
    let [first, last] = [0, 1000].map(|number| format!("golang:{folder}/part{number}@v1.2.77"));
    let address = "https://kernel.org/libcap";
    let saved = app
        .save(vec![answer(&first, "creator", address.into())])
        .await;
    let page = app.sbom().await;
    for id in [&first, &last] {
        assert_eq!(package(&page, id)["creator"], address, "{id}");
    }
    let rows = app.app.db.rows::<EPackageFieldOverride>().await;
    assert_eq!(rows.len(), 1001);

    success(app.undo(&saved).await);
    assert!(asks(&app.sbom().await, &first, "creator"));
    app.finish().await;
}

#[tokio::test]
async fn wrong_answers_are_400_and_name_the_part() {
    let app = SbomApp::new().await;
    let id = crate_id(0);
    let license = |text: &str| answer(&id, "license", text.into());
    for (sent, named) in [
        (license("MIT AN Apache-2.0"), "AN"),
        (license("LicenseRef-acme-eula"), "LicenseRef-acme-eula"),
        (license("MI\0T"), "NUL"),
        (license(&"MIT OR ".repeat(20_000)), "10000"),
        (license(&"(".repeat(9_000)), "invalid"),
        (license(""), "invalid"),
        (answer(&id, "license", json!(7)), "SPDX"),
        (
            answer("cargo:none@1", "license", "MIT".into()),
            "no package none 1",
        ),
        (
            answer("npm:@acme/none", "license", "MIT".into()),
            "no package @acme/none",
        ),
        (
            contents("nix:gateway@1.2.0", "nix:gone", "no_other_packages".into()),
            "The question about gateway 1.2.0 disappeared",
        ),
        (answer(&"x".repeat(100_000), "license", "MIT".into()), "xxx"),
        (answer(&id, "name", "a\0b".into()), "NUL"),
        (answer(&id, "name", "x".repeat(2000).into()), "1000"),
        (answer(&id, "included", false.into()), "reason"),
        (
            contents(&id, "none.lock", "lists_no_packages".into()),
            "reason",
        ),
        (
            answer("product", "creator", "a@example.com".into()),
            "manufacturer",
        ),
    ] {
        let message = refused_answer(&app, sent.clone()).await;
        assert!(message.contains(named), "{named}: {message}");
        assert!(message.len() < 1000, "{message}");
    }
    let uploaded = json!({ "uploaded_sbom": { "packages": [] } });
    refused_answer(&app, contents(&id, "acme.lock", uploaded)).await;
    let many = vec![license("MIT"); 1001];
    refused(app.try_save(many).await, StatusCode::BAD_REQUEST);
    refused(app.try_save(Vec::new()).await, StatusCode::BAD_REQUEST);
    let twice = vec![license("MIT"), license("ISC")];
    refused(app.try_save(twice).await, StatusCode::BAD_REQUEST);
    assert!(app.history().await.is_empty());
    app.finish().await;
}

#[tokio::test]
async fn an_answer_with_a_library_the_program_no_longer_includes_is_400() {
    let app = SbomApp::new().await;
    let db = &app.app.db;
    db.execute("UPDATE nar_file_kind SET compiled_program = true")
        .await;
    db.execute(&format!(
        "INSERT INTO package_read_paths (project, derivation, hash, package, role, source_attribute) \
         VALUES ('{}', '{}', '{}', 'zlib-1.3', {}, '')",
        app.app.project.id,
        db.id_of(GATEWAY).await,
        "z".repeat(32),
        i16::from(StorePathRole::LinkedLibrary),
    ))
    .await;
    finish_evaluation_and_check_release_event(&app, EvaluationStatus::Completed).await;
    let libraries = |names: Value| {
        contents(
            "nix:gateway@1.2.0",
            "static-libraries",
            json!({ "libraries": names }),
        )
    };
    let outdated = libraries(json!(["zlib-1.3", "openssl-3.6"]));
    let message = refused_answer(&app, outdated.clone()).await;
    assert!(message.starts_with("gateway"), "{message}");
    assert!(message.contains("openssl-3.6"), "{message}");
    assert!(!message.contains("nix:"), "{message}");
    let license = answer(&crate_id(0), "license", "MIT".into());
    refused(
        app.try_save(vec![license, outdated]).await,
        StatusCode::BAD_REQUEST,
    );
    assert!(app.history().await.is_empty());
    app.save(vec![libraries(json!(["zlib-1.3"]))]).await;
    app.finish().await;
}

#[tokio::test]
async fn registry_address_as_creator_is_refused() {
    let app = SbomApp::new().await;
    for registry in [
        json!("https://pypi.org"),
        json!({ "name": "PyPI", "email_or_url": "https://pypi.org" }),
    ] {
        let message = refused_answer(&app, answer(&crate_id(0), "creator", registry)).await;
        assert!(
            message.starts_with("https://pypi.org is a package registry and not a creator."),
            "{message}"
        );
    }
    let typed = json!({
        "package": "product",
        "field": "added_packages",
        "question": "not-delivered",
        "value": [{ "name": "postgresql", "version": "17", "author": "PyPI <https://pypi.org>" }],
    });
    let message = refused_answer(&app, typed).await;
    assert!(message.contains("that made postgresql"), "{message}");
    app.finish().await;
}

#[tokio::test]
async fn a_typed_package_needs_a_creator_with_an_address_and_a_complete_cpe() {
    let app = SbomApp::new().await;
    let typed = |values: Value| {
        let mut package = json!({ "name": "postgresql", "version": "17" });
        let values = values.as_object().expect("fields").clone();
        package.as_object_mut().expect("fields").extend(values);
        json!({
            "package": "product",
            "field": "added_packages",
            "question": "not-delivered",
            "value": [package],
        })
    };
    for (wrong, expected) in [
        (json!({ "author": "Jane Doe" }), "address"),
        (json!({ "author": "" }), "address"),
        (json!({ "cpe": "cpe:hello" }), "complete CPE"),
    ] {
        let message = refused_answer(&app, typed(wrong)).await;
        assert!(message.contains(expected), "{message}");
        assert!(message.ends_with("for postgresql."), "{message}");
    }
    let cpe = "cpe:2.3:a:postgresql:postgresql:17:*:*:*:*:*:*:*";
    let complete = json!({ "author": "Jane <jane@example.com>", "cpe": cpe });
    app.save(vec![typed(complete)]).await;
    app.finish().await;
}

#[tokio::test]
async fn stored_answers_from_before_the_checks_still_load() {
    let app = SbomApp::new().await;
    let id = "nix:gateway@1.2.0";
    let cpe = "cpe:2.3:a:acme:gateway:1.2.0:*:*:*:*:*:*:*";
    let not_delivered = json!({
        "package": "product",
        "field": "added_packages",
        "question": "not-delivered",
        "value": [{ "name": "postgresql", "version": "17", "author": "Jane <jane@example.com>" }],
    });
    app.save(vec![answer(id, "cpe", cpe.into()), not_delivered])
        .await;
    for change in [
        format!("UPDATE package_field_override SET value = '\"cpe:hello\"' WHERE value::text = '\"{cpe}\"'"),
        r#"UPDATE package_field_override SET value = '[{"name": "postgresql", "version": "17", "author": "Jane", "cpe": "cpe:hello"}]' WHERE value::text LIKE '%jane@example.com%'"#.to_owned(),
    ] {
        app.app.db.execute(&change).await;
    }
    let sbom = app.sbom().await;
    for id in [id, "generic:postgresql@17"] {
        assert_eq!(package(&sbom, id)["lacks_cpe_and_registry"], true, "{id}");
        assert_eq!(package_values(&app, id).await["cpe"], Value::Null, "{id}");
    }
    app.finish().await;
}

#[tokio::test]
async fn required_software_without_license_and_creator_keeps_the_release_incomplete() {
    let app = SbomApp::new().await;
    app.save(vec![json!({
        "package": "product",
        "field": "added_packages",
        "question": "not-delivered",
        "value": [{ "name": "postgresql", "version": "17" }],
    })])
    .await;
    let id = "generic:postgresql@17";
    let fields = async || {
        let sbom = app.sbom().await;
        let questions = questions_of(&sbom, id).into_iter();
        questions
            .map(|question| question["field"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(fields().await, ["license", "creator"]);
    app.save(vec![
        answer(id, "license", "PostgreSQL".into()),
        answer(id, "creator", "https://www.postgresql.org".into()),
    ])
    .await;
    assert!(fields().await.is_empty());
    app.finish().await;
}

#[tokio::test]
async fn creator_question_accepts_email_or_url_only() {
    let app = SbomApp::new().await;
    let creator = |value: Value| answer(&crate_id(0), "creator", value);
    for wrong in [json!("Jane Doe"), json!(""), json!({ "name": "Jane" })] {
        refused_answer(&app, creator(wrong)).await;
    }
    for right in ["jane@example.com", "https://example.com/jane"] {
        let saved = app.save(vec![creator(right.into())]).await;
        let shown = &package(&saved["sbom"], &crate_id(0))["creator"];
        assert!(shown.as_str().is_some_and(|text| text.contains(right)));
    }
    app.finish().await;
}

#[tokio::test]
async fn undo_of_200_answers_saved_together_is_one_request_and_keeps_later_answers() {
    let app = SbomApp::new().await;
    let fields = [
        ("license", "MIT"),
        ("creator", "a@example.com"),
        ("name", "renamed"),
        ("version", "2.0"),
        ("source_url", "https://example.com/a.tar.gz"),
    ];
    let mut answers = Vec::new();
    for id in crate_ids() {
        for (field, value) in fields {
            answers.push(answer(&id, field, value.into()));
        }
    }
    let count = answers.len();
    let saved = app.save(answers).await;
    let later = answer(&crate_id(3), "license", "ISC".into());
    app.save(vec![later]).await;

    let undone = success(app.undo(&saved).await)["sbom"].clone();
    assert_eq!(package(&undone, &crate_id(3))["license"], "ISC");
    assert_eq!(package(&undone, &crate_id(4))["license"], Value::Null);
    let rows = app.app.db.rows::<EPackageFieldOverride>().await;
    let undone_rows = rows.iter().filter(|row| row.undone_at.is_some()).count();
    assert_eq!(undone_rows, count);
    assert_eq!(app.history().await[1]["undone_by"], user_name());
    let audit = app.audit("sbom.answer.undo").await;
    assert_eq!(audit.len(), 1);
    app.finish().await;
}

#[tokio::test]
async fn undo_restores_the_answer_before_and_a_second_undo_is_409() {
    let app = SbomApp::new().await;
    let id = crate_id(0);
    let license = |text: &str| vec![answer(&id, "license", text.into())];
    app.save(license("MIT")).await;
    let second = app.save(license("ISC")).await;
    let third = app.save(license("0BSD")).await;
    let rows = app.app.db.rows::<EPackageFieldOverride>().await;
    assert_eq!(rows.len(), 3, "both older answers stay in the table");
    assert_eq!(app.license_of(&id).await, "0BSD");

    success(app.undo(&second).await);
    assert_eq!(app.license_of(&id).await, "0BSD");
    let mut rows = app.app.db.rows::<EPackageFieldOverride>().await;
    rows.sort_unstable_by_key(|row| row.id);
    assert_eq!(rows[0].replaced_by, Some(rows[2].id));
    let undone = success(app.undo(&third).await);
    assert_eq!(undone["answer_group_id"], third["answer_group_id"]);
    let undone = &undone["sbom"];
    assert_eq!(package(undone, &id)["license"], "MIT");
    refused(app.undo(&third).await, StatusCode::CONFLICT);

    let unknown = json!({ "answer_group_id": app.release });
    refused(app.undo(&unknown).await, StatusCode::NOT_FOUND);
    app.finish().await;
}

#[tokio::test]
async fn answers_saved_at_the_same_time_are_all_kept() {
    let app = SbomApp::new().await;
    let earlier = app
        .save(vec![answer(&crate_id(0), "license", "Zlib".into())])
        .await;
    let licenses = ["MIT", "ISC", "0BSD"];
    let same = licenses.map(|license| vec![answer(&crate_id(0), "license", license.into())]);
    let others = (1..4).map(|number| vec![answer(&crate_id(number), "license", "MIT".into())]);
    let requests = same
        .into_iter()
        .chain(others)
        .map(|body| app.try_save(body));
    let (saved, undone) = tokio::join!(join_all(requests), app.undo(&earlier));
    success(undone);
    for response in saved {
        success(response);
    }

    let rows = app.app.db.rows::<EPackageFieldOverride>().await;
    assert_eq!(rows.len(), 7);
    let counts = |row: &&MPackageFieldOverride| {
        let replaced_by_live = row
            .replaced_by
            .and_then(|id| rows.iter().find(|other| other.id == id))
            .is_some_and(|other| other.undone_at.is_none());
        row.undone_at.is_none() && !replaced_by_live
    };
    let live: Vec<_> = rows.iter().filter(counts).collect();
    assert_eq!(live.len(), 4, "{rows:#?}");
    let newest = rows
        .iter()
        .filter(|row| row.answer_key == "cargo:crate-00" && row.undone_at.is_none())
        .max_by_key(|row| row.id)
        .expect("an answer");
    let shown = app.license_of(&crate_id(0)).await;
    assert_eq!(shown, newest.value);
    app.finish().await;
}

#[tokio::test]
async fn one_request_saves_the_same_answer_for_12_packages_and_one_wrong_entry_saves_none() {
    let app = SbomApp::new().await;
    let mut answers: Vec<Value> = crate_ids()
        .iter()
        .map(|id| answer(id, "license", "MIT".into()))
        .collect();
    answers.push(answer("cargo:gone@1.0.0", "license", "MIT".into()));
    refused(app.try_save(answers.clone()).await, StatusCode::BAD_REQUEST);
    assert!(app.app.db.rows::<EPackageFieldOverride>().await.is_empty());

    answers.pop();
    let sbom = app.save(answers).await["sbom"].clone();
    for id in crate_ids() {
        assert_eq!(package(&sbom, &id)["license"], "MIT");
    }
    assert_eq!(
        sbom["licenses"],
        json!([{ "expression": "MIT", "packages": CRATE_COUNT }])
    );
    app.finish().await;
}

#[tokio::test]
async fn the_answer_applies_in_another_product_of_the_project_and_not_in_another_project() {
    let app = SbomApp::new().await;
    let db = &app.app.db;
    let other = db.insert_release_for_evaluation(app.build, Some("1")).await;
    app.mark_read().await;
    app.save(vec![answer(&crate_id(0), "license", "MIT".into())])
        .await;
    let sbom = app.sbom_of(other).await;
    assert_eq!(package(&sbom, &crate_id(0))["license"], "MIT");

    db.execute(
        "WITH other AS (INSERT INTO project SELECT (jsonb_populate_record(p, \
           jsonb_build_object('id', gen_random_uuid(), 'name', 'other'))).* FROM project p RETURNING id) \
         UPDATE package_field_override SET project = (SELECT id FROM other)",
    )
    .await;
    assert_eq!(app.license_of(&crate_id(0)).await, Value::Null);
    app.finish().await;
}

fn this_and_later(below_version: Option<&str>) -> Value {
    json!({ "type": "this_release_and_later", "below_version": below_version })
}

#[tokio::test]
async fn not_part_of_the_product_added_packages_and_product_license_do_not_change_older_releases() {
    let app = SbomApp::new().await;
    let newer = app.add_release(Some("1.3")).await;
    let mut left_out = answer(&crate_id(0), "included", false.into());
    left_out["reason"] = "only for tests".into();
    let seen = app.sbom_of(newer).await["change_key"].clone();
    let body = json!({ "evaluation": app.build, "change_key": seen, "answers": [
        left_out,
        answer("product", "license", "MIT".into()),
        {
            "package": "product",
            "field": "added_packages",
            "question": "not-delivered",
            "value": [{ "name": "PostgreSQL", "version": "17" }],
        },
    ]});
    let path = format!("/releases/{newer}/answers");
    let scopes = |sbom: &Value| {
        let of = |package: &str, field: &str| {
            let mut questions = questions_of(sbom, package).into_iter();
            questions
                .find(|question| question["field"] == field)
                .unwrap_or_else(|| panic!("no question about {field} of {package}"))["release_scope"]
                .clone()
        };
        let of_questions = json!([
            of(&crate_id(0), "license"),
            of("product", "license"),
            of("product", "added_packages"),
        ]);
        (of_questions, sbom["release_scope"].clone())
    };
    let expected = |below_version: Option<&str>| {
        let all = json!({ "type": "all_products" });
        let of_release = this_and_later(below_version);
        (json!([all, of_release, of_release]), of_release)
    };
    assert_eq!(scopes(&app.sbom().await), expected(Some("1.3")));
    let highest = app.sbom_of(newer).await;
    assert_eq!(scopes(&highest), expected(None));
    let sbom = success(app.app.post(&path, body).await)["sbom"].clone();
    let listed = |sbom: &Value| {
        let packages = sbom["packages"].as_array().unwrap();
        let has = |id: &str| packages.iter().any(|package| package["id"] == id);
        (
            has(&crate_id(0)),
            packages
                .iter()
                .any(|package| package["name"] == "PostgreSQL"),
            sbom["product_license"].clone(),
        )
    };
    assert_eq!(listed(&sbom), (false, true, "MIT".into()));
    assert_eq!(sbom["removed_packages"], json!([crate_id(0)]));
    assert_eq!(listed(&app.sbom().await), (true, false, Value::Null));
    let history = app.app.get(&format!("/releases/{newer}/answers")).await;
    assert_eq!(success(history)[0]["release_scope"], this_and_later(None));
    app.finish().await;
}

#[tokio::test]
async fn on_the_release_with_the_highest_version_they_are_saved_on_the_next_release_too() {
    let app = SbomApp::new().await;
    let next = app.add_release(NEXT).await;
    let highest = app.add_release(Some("1.10")).await;
    let license = |text: &str| {
        let answers = [answer("product", "license", text.into())];
        json!({ "evaluation": app.build, "answers": answers })
    };
    let product_license = async |release| app.sbom_of(release).await["product_license"].clone();

    let saved = success(
        app.app
            .post(&format!("/releases/{highest}/answers"), license("MIT"))
            .await,
    );
    assert_eq!(product_license(highest).await, "MIT");
    assert_eq!(product_license(next).await, "MIT");
    assert_eq!(product_license(app.release).await, Value::Null);

    success(app.undo(&saved).await);
    assert_eq!(product_license(highest).await, Value::Null);
    assert_eq!(product_license(next).await, Value::Null);

    success(app.app.post(&app.path("answers"), license("ISC")).await);
    assert_eq!(product_license(app.release).await, "ISC");
    assert_eq!(product_license(next).await, Value::Null);

    let middle = app.add_release(Some("1.3")).await;
    let release = |id, version: Option<&str>| json!({ "id": id, "version": version });
    let ordered = [
        release(app.release, Some("1.2")),
        release(middle, Some("1.3")),
        release(highest, Some("1.10")),
        release(next, None),
    ];
    assert_eq!(app.sbom().await["releases_by_version"], json!(ordered));
    let mut for_highest = license("Zlib");
    for_highest["other_release_ids"] = json!([highest]);
    success(app.app.post(&app.path("answers"), for_highest).await);
    let group = success(app.app.get(&app.path("answers")).await)[0].clone();
    assert_eq!(group["release_scope"], this_and_later(Some("1.3")));
    assert_eq!(group["other_releases"], json!(["1.10", null]));
    app.finish().await;
}

#[tokio::test]
async fn history_and_undo_use_the_same_releases_after_a_higher_version_was_added() {
    let app = SbomApp::new().await;
    let next = app.add_release(NEXT).await;
    let mut removal = answer(&crate_id(0), "included", false.into());
    removal["reason"] = "only for tests".into();
    let saved = app.save(vec![removal]).await;
    let has_package = async |release| {
        let sbom = app.sbom_of(release).await;
        let packages = sbom["packages"].as_array().expect("a list").iter();
        packages
            .map(|package| &package["id"])
            .any(|id| *id == crate_id(0))
    };
    let history = async |release| {
        let path = format!("/releases/{release}/answers");
        let group = success(app.app.get(&path).await)[0].clone();
        (
            group["release_scope"].clone(),
            group["other_releases"].clone(),
        )
    };
    assert_eq!(
        history(app.release).await,
        (this_and_later(None), json!([]))
    );

    app.add_release(Some("99.0")).await;
    let expected = (this_and_later(Some("99.0")), json!([null]));
    assert_eq!(history(app.release).await, expected);
    assert_eq!(history(next).await, (this_and_later(None), json!(["1.2"])));

    for release in [app.release, next] {
        assert!(!has_package(release).await);
    }
    success(app.undo(&saved).await);
    for release in [app.release, next] {
        assert!(has_package(release).await);
    }
    app.finish().await;
}

#[tokio::test]
async fn an_answer_of_the_next_release_is_a_suggestion_on_the_open_numbered_release() {
    let app = SbomApp::new().await;
    let next = app.add_release(NEXT).await;
    let body = json!({
        "evaluation": app.build,
        "answers": [answer("product", "license", "Apache-2.0".into())],
    });
    success(
        app.app
            .post(&format!("/releases/{next}/answers"), body)
            .await,
    );

    let sbom = app.sbom().await;
    let question = questions_of(&sbom, "product")
        .into_iter()
        .find(|question| question["field"] == "license")
        .expect("the license is asked");
    let suggestion = &question["suggestions"][0];
    assert_eq!(suggestion["value"], "Apache-2.0");
    assert_eq!(suggestion["invalid_spdx_expression"], false);
    assert_eq!(question["suggestions_differ"], false);
    app.finish().await;
}

async fn clone_sbom_evaluation_for_releases(
    app: &SbomApp,
    releases: &[ProductReleaseId],
) -> Vec<EvaluationId> {
    let db = &app.app.db;
    let own = db.find::<EProductRelease>(app.release).await;
    let shared = own.and_then(|release| release.sbom_evaluation);
    let shared = shared.expect("an SBOM evaluation");
    let evaluation = db.find::<EEvaluation>(shared).await;
    let evaluation = evaluation.expect("the evaluation exists");
    let mut entry_points = db.rows::<ESbomEvaluationEntryPoint>().await;
    entry_points.retain(|row| row.evaluation == shared);
    let mut clones = Vec::new();
    for release in releases {
        let id = EvaluationId::now_v7();
        let copy = MEvaluation {
            id,
            status: EvaluationStatus::Completed,
            created_at: evaluation.created_at - chrono::Duration::minutes(1),
            ..evaluation.clone()
        };
        insert::<EEvaluation>(db, copy).await;
        for entry_point in &entry_points {
            let mut entry_point = entry_point.clone();
            entry_point.evaluation = id;
            insert::<ESbomEvaluationEntryPoint>(db, entry_point).await;
        }
        db.execute(&format!(
            "UPDATE product_release SET sbom_evaluation = '{id}' WHERE id = '{release}'"
        ))
        .await;
        clones.push(id);
    }
    clones
}

#[tokio::test]
async fn a_product_license_is_saved_for_the_ticked_releases_too() {
    let app = SbomApp::new().await;
    let mut releases = Vec::new();
    for number in 0..30 {
        releases.push(app.add_release(Some(&format!("1.{}", 30 + number))).await);
    }
    let ticked = &releases[3..6];
    for release in &releases[2..6] {
        app.store_current_published_document(*release).await;
    }
    let evaluations = clone_sbom_evaluation_for_releases(&app, &releases).await;
    for evaluation in evaluations {
        let context = &app.app.ci;
        apply_sbom_evaluation(context, evaluation, DatabaseErrorAction::ReturnError)
            .await
            .expect("the questions are counted");
    }
    let releases_changed_since_published = async || {
        let mut changed = Vec::new();
        for release in &releases {
            let release = success(app.app.get(&format!("/releases/{release}")).await);
            changed.push(release["changed_since_published"] == true);
        }
        changed
    };
    assert_eq!(releases_changed_since_published().await, [false; 30]);
    app.app.db.execute("DELETE FROM pending_delivery").await;
    let post = async |answers: Value| {
        let body = json!({
            "evaluation": app.build,
            "answers": answers,
            "other_release_ids": ticked,
        });
        app.app.post(&app.path("answers"), body).await
    };
    success(
        post(json!([
            answer("product", "license", "MIT".into()),
            {
                "package": "product",
                "field": "added_packages",
                "question": "not-delivered",
                "value": [{ "name": "PostgreSQL" }],
            },
        ]))
        .await,
    );
    let own_and_ticked = 1 + ticked.len();
    assert_eq!(app.run_queued_finish_sbom_jobs().await, own_and_ticked);
    for (at, release) in releases.iter().enumerate() {
        let sbom = app.sbom_of(*release).await;
        let is_ticked = ticked.contains(release);
        let expected = if is_ticked { "MIT".into() } else { Value::Null };
        assert_eq!(sbom["product_license"], expected, "{at}");
        let packages = sbom["packages"].as_array().unwrap();
        let has_added = packages
            .iter()
            .any(|package| package["name"] == "PostgreSQL");
        assert_eq!(has_added, is_ticked, "{at}");
    }
    let changed = releases_changed_since_published().await;
    let expected: Vec<bool> = (0..releases.len()).map(|at| (3..6).contains(&at)).collect();
    assert_eq!(changed, expected);

    let creator = json!([answer(&crate_id(0), "creator", "a@example.com".into())]);
    refused(post(creator).await, StatusCode::BAD_REQUEST);
    let foreign = app
        .app
        .db
        .insert_release_for_evaluation(app.build, Some("1"))
        .await;
    let body = json!({
        "evaluation": app.build,
        "answers": [answer("product", "license", "MIT".into())],
        "other_release_ids": [foreign],
    });
    let sent = app.app.post(&app.path("answers"), body).await;
    refused(sent, StatusCode::BAD_REQUEST);
    app.finish().await;
}

#[tokio::test]
async fn an_unknown_license_ref_is_400_until_the_project_has_the_license() {
    let app = SbomApp::new().await;
    let eula = || {
        vec![answer(
            &crate_id(0),
            "license",
            "LicenseRef-acme-eula".into(),
        )]
    };
    refused(app.try_save(eula()).await, StatusCode::BAD_REQUEST);
    let license = json!({
        "license_ref": "LicenseRef-acme-eula",
        "name": "Acme EULA",
        "text": "All rights reserved.",
    });
    success(
        app.app
            .post(&app.project_path("custom-licenses"), license)
            .await,
    );
    let saved = app.save(eula()).await;
    assert_eq!(
        package(&saved["sbom"], &crate_id(0))["license"],
        "LicenseRef-acme-eula"
    );
    app.finish().await;
}

#[tokio::test]
async fn uploaded_cyclonedx_1_5_json_1_6_xml_1_7_json_spdx_2_3_and_spdx_3_0_files_fill_the_contents()
 {
    let app = SbomApp::new().await;
    let folder = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../gradient-sbom/fixtures/uploaded"
    );
    let before = app.sbom().await;
    for (name, product, version) in [
        ("cyclonedx-1.5.json", "hexyl", "0.16.0"),
        ("cyclonedx-1.6.xml", "hexyl", "0.16.0"),
        ("cyclonedx-1.7.json", "hexyl", "0.16.0"),
        ("spdx-2.3.json", "acme-report-library", "2.4.1"),
        ("spdx-3.0.1.json", "acme-report-library", "2.4.1"),
    ] {
        let bytes = std::fs::read(format!("{folder}/{name}")).expect("the fixture exists");
        let seen = success(upload(&app, "uploaded-contents/preview", bytes.clone(), name).await);
        assert_eq!(seen["product_name"], product, "{name}");
        assert_eq!(seen["product_version"], version, "{name}");
        assert!(seen["package_count"].as_u64().unwrap() > 1, "{name}");
        let saved = success(upload(&app, "uploaded-contents", bytes, name).await);
        let sbom = &saved["sbom"];
        assert!(!asks_file(sbom, "acme.lock"), "{name}");
        let known = |row: &Value| {
            let mut before = before["packages"].as_array().unwrap().iter();
            before.any(|package| package["id"] == row["id"])
        };
        let mut packages = sbom["packages"].as_array().unwrap().iter();
        assert!(packages.any(|row| !known(row)), "{name}");
        let answers = &app.history().await[0]["answers"];
        assert_eq!(answers[0]["value"]["type"], "uploaded_sbom", "{name}");
        success(app.undo(&saved).await);
    }
    app.finish().await;
}

#[tokio::test]
async fn a_broken_file_is_400_and_names_the_accepted_formats() {
    let app = SbomApp::new().await;
    for bytes in [&b"{"[..], b"", b"\0\0", b"<bom>", b"{\"a\": 1}"] {
        for path in ["uploaded-contents", "uploaded-contents/preview"] {
            let sent = upload(&app, path, bytes.to_vec(), "a.json").await;
            let message = refused(sent, StatusCode::BAD_REQUEST);
            assert!(message.contains("CycloneDX"), "{message}");
            assert!(message.contains("SPDX"), "{message}");
        }
    }
    let too_large = vec![b' '; usize::try_from(MAX_REPORTED_FILE_SIZE).unwrap() + 1];
    let sent = upload(&app, "uploaded-contents", too_large, "a.json").await;
    refused(sent, StatusCode::PAYLOAD_TOO_LARGE);
    let form = MultipartForm::new().add_text("package", "x");
    let request = app
        .app
        .server
        .post(&format!("/api/v1{}", app.path("uploaded-contents")));
    let sent = request
        .multipart(form)
        .add_header("authorization", app.app.auth.clone())
        .await;
    let message = refused(sent, StatusCode::BAD_REQUEST);
    assert!(message.contains("\"file\""), "{message}");
    app.finish().await;
}

#[tokio::test]
async fn a_draft_before_the_first_full_reading_is_409() {
    let app = SbomApp::new().await;
    let db = &app.app.db;
    db.execute("UPDATE product_release SET open_question_keys = NULL")
        .await;
    for path in ["sbom/cyclonedx", "sbom/spdx", "packages?id=x"] {
        refused(app.app.get(&app.path(path)).await, StatusCode::CONFLICT);
    }
    let license = vec![answer(&crate_id(0), "license", "MIT".into())];
    refused(app.try_save(license).await, StatusCode::CONFLICT);
    let page = app.sbom().await;
    assert_eq!(page["packages"], json!([]));
    assert_ne!(page["state"]["type"], "ready");

    db.execute("UPDATE product_release SET failure = 2, error = 'the reading broke'")
        .await;
    let message = refused(
        app.app.get(&app.path("sbom/spdx")).await,
        StatusCode::CONFLICT,
    );
    assert!(message.contains("the reading broke"), "{message}");
    assert_eq!(app.sbom().await["state"]["type"], "failed");

    app.mark_read().await;
    db.execute("UPDATE product_release SET failure = NULL, error = NULL")
        .await;
    let cyclonedx = ("cdx.json", "application/vnd.cyclonedx+json");
    let spdx = ("spdx.json", "application/ld+json");
    for (format, (extension, mime_type)) in [("cyclonedx", cyclonedx), ("spdx", spdx)] {
        let sent = app.app.get(&app.path(&format!("sbom/{format}"))).await;
        sent.assert_status_ok();
        let name = sent.header("content-disposition");
        let suffix = format!("-1.2-draft.{extension}\"");
        assert!(name.to_str().unwrap().ends_with(&suffix), "{name:?}");
        assert_eq!(sent.header("content-type"), mime_type);
        assert_eq!(sent.header("x-content-type-options"), "nosniff");
        assert_eq!(sent.header("cache-control"), "private, no-cache");
        assert!(sent.text().contains("crate-00"));
    }
    app.finish().await;
}

async fn registry_page(app: &SbomApp, id: &str) -> Value {
    let path = app.path(&format!("packages?id={id}"));
    let details = success(app.app.get(&path).await);
    assert_eq!(details["id"], id);
    details["registry_page"].clone()
}

#[tokio::test]
async fn the_license_lookup_is_403_when_the_admin_turned_it_off() {
    let app = SbomApp::with_state(|state| {
        state.config(|config| config.sbom.license_api_address = String::new())
    })
    .await;
    let body = json!({ "packages": [crate_id(0)] });
    let sent = app.app.post(&app.path("license-lookup"), body).await;
    let message = refused(sent, StatusCode::FORBIDDEN);
    assert!(message.contains("admin"), "{message}");
    let sbom = app.sbom().await;
    assert_eq!(sbom["license_lookup_host"], Value::Null);
    let available = &package(&sbom, &crate_id(0))["license_lookup_available"];
    assert_eq!(*available, false);
    let page = json!({
        "registry": "crates.io",
        "address": "https://crates.io/crates/crate-00/1.0.0",
    });
    assert_eq!(registry_page(&app, &crate_id(0)).await, page);
    app.finish().await;
}

#[tokio::test]
async fn licenses_and_creators_come_from_the_address_that_the_admin_set() {
    let server = MockServer::start().await;
    Mock::given(path_regex(
        "^/mirror/v3/systems/cargo/packages/[^/]+/versions/[^/]+$",
    ))
    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "licenses": ["ISC"],
        "links": [{ "label": "SOURCE_REPO", "url": "https://github.com/acme/crate-00" }],
    })))
    .mount(&server)
    .await;
    let address = format!("{}/mirror/v3", server.uri());
    let app = SbomApp::with_state(|state| {
        state.config(move |config| config.sbom.license_api_address = address)
    })
    .await;
    let body = json!({ "packages": [crate_id(0)] });
    let found = success(app.app.post(&app.path("license-lookup"), body).await);
    assert_eq!(found[0]["license"], "ISC");
    assert_eq!(found[0]["creator"], "acme <https://github.com/acme>");
    assert_eq!(found[0]["creator_repository"], "github.com/acme/crate-00");

    app.save(vec![answer(&crate_id(0), "license", json!("ISC"))])
        .await;
    let body = json!({ "packages": [crate_id(0)] });
    let found = success(app.app.post(&app.path("license-lookup"), body).await);
    assert_eq!(found[0]["creator"], "acme <https://github.com/acme>");
    app.finish().await;
}

#[tokio::test]
async fn only_users_who_may_edit_products_see_the_host_of_the_license_database() {
    let app = SbomApp::with_state(|state| {
        state.config(|config| {
            config.sbom.license_api_address = "https://deps.acme.example/v3".to_owned();
        })
    })
    .await;
    let host = json!("deps.acme.example");
    assert_eq!(app.sbom().await["license_lookup_host"], host);
    let answer = answer(&crate_id(0), "license", json!("MIT"));
    let saved = success(app.try_save(vec![answer]).await);
    assert_eq!(saved["sbom"]["license_lookup_host"], host);

    app.app.sign_in_with_role(Some(BASE_ROLE_VIEW_ID)).await;
    assert_eq!(app.sbom().await["license_lookup_host"], Value::Null);

    app.app.db.execute("UPDATE project SET public = true").await;
    for path in ["/config".to_owned(), app.path("sbom")] {
        let sent = app.app.server.get(&format!("/api/v1{path}")).await;
        sent.assert_status_ok();
        assert!(!sent.text().contains("deps.acme.example"), "{path}");
    }
    app.finish().await;
}

#[tokio::test]
async fn an_outage_of_the_license_database_is_told_per_package() {
    let server = MockServer::start().await;
    Mock::given(path_regex("/packages/[^/]+/versions/[^/]+$"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let address = server.uri();
    let app = SbomApp::with_state(|state| {
        state.config(move |config| config.sbom.license_api_address = address)
    })
    .await;
    let look_up = async || {
        let body = json!({ "packages": [crate_id(0), "unknown"] });
        success(app.app.post(&app.path("license-lookup"), body).await)
    };
    let expected = |license: Value, retryable: bool| {
        json!([
            { "package": crate_id(0), "license": license, "creator": null, "creator_repository": null, "retryable": retryable },
            { "package": "unknown", "license": null, "creator": null, "creator_repository": null, "retryable": false },
        ])
    };
    assert_eq!(look_up().await, expected(Value::Null, true));

    server.reset().await;
    Mock::given(path_regex("/packages/[^/]+/versions/[^/]+$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "licenses": ["ISC"] })))
        .mount(&server)
        .await;
    assert_eq!(look_up().await, expected("ISC".into(), false));
    app.finish().await;
}

#[tokio::test]
async fn packages_that_are_not_public_are_not_looked_up() {
    let app = SbomApp::new().await;
    let sbom = app.sbom().await;
    let available = |id: &str| package(&sbom, id)["license_lookup_available"].clone();
    assert_eq!(available(&crate_id(0)), true);
    assert_eq!(available("cargo:internal@0.1.0"), false);
    assert_eq!(available("nix:glibc@2.40"), false);
    for id in ["cargo:internal@0.1.0", "nix:glibc@2.40"] {
        assert_eq!(registry_page(&app, id).await, Value::Null);
    }
    let ids = json!(["cargo:internal@0.1.0", "nix:glibc@2.40", "unknown"]);
    let lookup = async |packages: Value| {
        let body = json!({ "packages": packages });
        app.app.post(&app.path("license-lookup"), body).await
    };
    let found = success(lookup(ids).await);
    let expected = |package: &str| json!({ "package": package, "license": null, "creator": null, "creator_repository": null, "retryable": false });
    assert_eq!(
        found,
        json!([
            expected("cargo:internal@0.1.0"),
            expected("nix:glibc@2.40"),
            expected("unknown"),
        ])
    );
    refused(lookup(json!([])).await, StatusCode::BAD_REQUEST);
    let many = vec!["a"; 1001];
    refused(lookup(json!(many)).await, StatusCode::BAD_REQUEST);
    app.finish().await;
}

#[tokio::test]
async fn packages_of_a_pnpm_lock_file_can_be_looked_up() {
    let lock = concat!(
        "lockfileVersion: '9.0'\n",
        "importers:\n",
        "  .:\n",
        "    dependencies:\n",
        "      left-pad:\n",
        "        specifier: ^1.3.0\n",
        "        version: 1.3.0\n",
        "packages:\n",
        "  left-pad@1.3.0:\n",
        "    resolution: {integrity: sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQGinBN9yTQT3bFlCBy/aVx2HrNcqQGsdot8ghrjyrvMCoEA==}\n",
        "snapshots:\n",
        "  left-pad@1.3.0: {}\n",
    );
    let app = SbomApp::with_source_files(vec![file("pnpm-lock.yaml", lock)]).await;
    let sbom = app.sbom().await;
    let packages = sbom["packages"].as_array().expect("packages");
    let found = packages
        .iter()
        .find(|package| package["name"] == "left-pad")
        .unwrap_or_else(|| panic!("no pnpm package in {packages:#?}"));
    assert_eq!(found["license_lookup_available"], true);
    let id = found["id"].as_str().expect("an id");
    assert_eq!(registry_page(&app, id).await, Value::Null);
    app.finish().await;
}

#[tokio::test]
async fn only_python_packages_of_the_public_index_have_a_registry_page() {
    let lock = concat!(
        "version = 1\n",
        "requires-python = \">=3.12\"\n",
        "[[package]]\n",
        "name = \"requests\"\n",
        "version = \"2.32.0\"\n",
        "source = { registry = \"https://pypi.org/simple\" }\n",
        "[[package]]\n",
        "name = \"acme-pricing\"\n",
        "version = \"1.0.0\"\n",
        "source = { registry = \"https://pypi.acme.example/simple\" }\n",
    );
    let app = SbomApp::with_source_files(vec![file("uv.lock", lock)]).await;
    let page = json!({
        "registry": "PyPI",
        "address": "https://pypi.org/project/requests/2.32.0",
    });
    assert_eq!(registry_page(&app, "pypi:requests@2.32.0").await, page);
    let private = registry_page(&app, "pypi:acme-pricing@1.0.0").await;
    assert_eq!(private, Value::Null);
    app.finish().await;
}

#[tokio::test]
async fn the_license_database_never_gets_the_name_of_a_scoped_npm_package() {
    let server = MockServer::start().await;
    Mock::given(path_regex(".*"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let address = server.uri();
    let integrity = "sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQGinBN9yTQT3bFlCBy/aVx2HrNcqQGsdot8ghrjyrvMCoEA==";
    let entry = |name: &str, integrity: Option<&str>| {
        let file = name.rsplit('/').next().unwrap();
        let mut entry = json!({
            "version": "1.0.0",
            "resolved": format!("https://registry.npmjs.org/{name}/-/{file}-1.0.0.tgz"),
        });
        if let Some(integrity) = integrity {
            entry["integrity"] = integrity.into();
        }
        entry
    };
    let lock = json!({
        "name": "gateway",
        "lockfileVersion": 3,
        "packages": {
            "": { "name": "gateway" },
            "node_modules/@acme/billing": entry("@acme/billing", Some(integrity)),
            "node_modules/@acme/unknown": entry("@acme/unknown", None),
            "node_modules/left-pad": entry("left-pad", None),
        },
    });
    let lock = file("package-lock.json", &lock.to_string());
    let app = SbomApp::with_state_and_size(
        |state| state.config(move |config| config.sbom.license_api_address = address),
        BuildSize {
            source_files: vec![lock],
            vendored: 0,
            files: 1,
        },
    )
    .await;
    let sbom = app.sbom().await;
    let ids = [
        "npm:@acme/billing@1.0.0",
        "npm:@acme/unknown@1.0.0",
        "npm:left-pad@1.0.0",
    ];
    assert_eq!(
        ids.map(|id| package(&sbom, id)["license_lookup_available"] == true),
        [true, false, true]
    );
    let body = json!({ "packages": ids });
    success(app.app.post(&app.path("license-lookup"), body).await);

    let sent = server.received_requests().await.expect("requests");
    let sent: Vec<String> = sent.iter().map(|sent| sent.url.to_string()).collect();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(sent.iter().any(|url| url.contains("hash.type=SHA512")));
    assert!(sent.iter().any(|url| url.contains("/left-pad/")));
    assert!(!sent.iter().any(|url| url.contains("acme")), "{sent:#?}");
    app.finish().await;
}

#[tokio::test]
async fn go_modules_on_a_public_host_are_not_looked_up() {
    let checksum = "h1:7aJaZx1B85qltLMc546zn58BxxfZdR/W22ej9CFoEf0=";
    let lock = format!("github.com/spf13/cobra v1.8.0 {checksum}\n");
    let app = SbomApp::with_source_files(vec![file("go.sum", &lock)]).await;
    let sbom = app.sbom().await;
    let packages = sbom["packages"].as_array().expect("packages");
    let module = packages
        .iter()
        .find(|package| package["name"] == "github.com/spf13/cobra")
        .unwrap_or_else(|| panic!("no Go module in {packages:#?}"));
    assert_eq!(module["license_lookup_available"], false);
    let body = json!({ "packages": [module["id"]] });
    let found = success(app.app.post(&app.path("license-lookup"), body).await);
    assert_eq!(found[0]["license"], Value::Null);
    app.finish().await;
}

#[tokio::test]
async fn readers_of_the_task_see_answers_but_cannot_change_them() {
    let app = SbomApp::new().await;
    let (package_of_file, file) = package_id_of_file(&app.sbom().await, "acme.lock");
    let preview = json!({ "package": package_of_file, "file": file });
    let of_project = MultipartForm::new().add_part(
        "file",
        Part::bytes(b"libacme 2.1 MIT".to_vec()).file_name("a.lock"),
    );
    app.save(vec![answer(&crate_id(0), "license", "MIT".into())])
        .await;
    let group = json!({ "answer_group_id": app.history().await[0]["answer_group_id"] });
    app.app.sign_in_with_role(Some(BASE_ROLE_VIEW_ID)).await;
    assert_eq!(app.history().await.len(), 1);
    app.sbom().await;
    let license = vec![answer(&crate_id(1), "license", "MIT".into())];
    let body = json!({ "packages": [crate_id(0)] });
    let path = format!("/api/v1{}", app.project_path("lock-file-preview"));
    let of_project = app.app.server.post(&path).multipart(of_project);
    for sent in [
        app.app.post(&app.path("lock-file-preview"), preview).await,
        of_project
            .add_header("authorization", app.app.auth.clone())
            .await,
        app.try_save(license).await,
        app.undo(&group).await,
        app.app.post(&app.path("license-lookup"), body).await,
        upload(&app, "uploaded-contents", b"{}".to_vec(), "a.json").await,
        upload(&app, "uploaded-contents/preview", b"{}".to_vec(), "a.json").await,
    ] {
        sent.assert_status(StatusCode::FORBIDDEN);
    }

    app.app.sign_in_with_role(None).await;
    for path in ["sbom", "answers", "packages?id=x", "sbom/spdx"] {
        let sent = app.app.get(&app.path(path)).await;
        sent.assert_status(StatusCode::NOT_FOUND);
    }
    app.finish().await;
}

#[tokio::test]
async fn an_image_answered_with_another_package_reads_that_package() {
    let app = SbomApp::new().await;
    let sbom = app.sbom().await;
    let has_tools = |sbom: &Value| {
        let packages = sbom["packages"].as_array().expect("packages");
        packages.iter().any(|package| package["name"] == "tools")
    };
    assert!(!has_tools(&sbom));
    let (image, question) = package_id_of_file(&sbom, "acme.lock");

    let other = |name: &str| contents(&image, &question, json!({ "package": name }));
    let unknown = other("packages.x86_64-linux.unknown");
    assert!(refused_answer(&app, unknown).await.contains("unknown"));
    assert!(app.history().await.is_empty());

    let newest_reading = "SELECT sbom_evaluation::text FROM product_release";
    let before = app.app.db.texts(newest_reading).await;
    let saved = app.save(vec![other(TOOLS_ATTR)]).await;
    assert_eq!(saved["sbom"]["state"]["all_packages_known"], false);
    assert_eq!(saved["sbom"]["all_packages_returned"], false);
    let started = app.app.db.texts(newest_reading).await;
    assert_ne!(started, before);
    let covered = format!(
        "SELECT ep.eval FROM sbom_evaluation_entry_point covered \
         JOIN entry_point ep ON ep.id = covered.entry_point \
         WHERE covered.evaluation = '{}' ORDER BY ep.eval",
        started[0]
    );
    assert_eq!(app.app.db.texts(&covered).await, [GATEWAY_ATTR, TOOLS_ATTR]);

    let evaluation = started[0].parse().expect("an evaluation id");
    app.read_files_of(evaluation, app.app.project.id).await;
    app.store_report(
        evaluation,
        TOOLS,
        &format!("{TOOLS_OUT}-tools-3.1"),
        vec![],
        vec![],
    )
    .await;
    app.mark_read().await;
    let sbom = app.sbom().await;
    assert!(has_tools(&sbom), "{sbom:#?}");
    assert!(!asks_file(&sbom, "acme.lock"));
    app.finish().await;
}

#[tokio::test]
async fn an_answer_an_upload_and_an_undo_for_another_build_are_409() {
    let mut app = SbomApp::new().await;
    let saved = app
        .save(vec![answer(&crate_id(0), "license", "MIT".into())])
        .await;
    let shown = app.build;
    assert_eq!(app.sbom().await["evaluation"], shown.to_string());
    let license = || vec![answer(&crate_id(1), "license", "MIT".into())];
    let supplier = include_bytes!("../../../../gradient-sbom/fixtures/uploaded/cyclonedx-1.5.json");

    app.build = EvaluationId::now_v7();
    for sent in [
        app.try_save(license()).await,
        app.undo(&saved).await,
        upload(&app, "uploaded-contents", supplier.to_vec(), "a.json").await,
    ] {
        let message = refused(sent, StatusCode::CONFLICT);
        assert!(message.contains("newer build"), "{message}");
    }
    app.build = shown;

    let group = saved["answer_group_id"].as_str().unwrap();
    for (path, body) in [
        ("answers".to_owned(), json!({ "answers": license() })),
        (format!("answers/{group}/undo"), json!({})),
    ] {
        let sent = app.app.post(&app.path(&path), body).await;
        assert!(sent.status_code().is_client_error(), "{path}");
        let message = sent.text();
        assert!(message.contains("evaluation"), "{message}");
    }
    let history = app.history().await;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["undone_at"], Value::Null);
    success(app.undo(&saved).await);
    app.finish().await;
}

#[tokio::test]
async fn a_supplier_sbom_needs_the_evaluation_only_when_the_release_has_one() {
    let app = SbomApp::new().await;
    let unread_file = package_id_of_file(&app.sbom().await, "acme.lock");
    let upload_without_evaluation = async || {
        let file = include_bytes!("../../../../gradient-sbom/fixtures/uploaded/cyclonedx-1.5.json");
        let (path, file) = ("uploaded-contents", file.to_vec());
        upload_for_question(&app, path, unread_file.clone(), file, "a.json", &[]).await
    };
    let message = refused(upload_without_evaluation().await, StatusCode::BAD_REQUEST);
    assert!(message.contains("evaluation"), "{message}");

    app.app
        .db
        .execute("UPDATE product_release SET evaluation = NULL")
        .await;
    let answers = [answer(&crate_id(0), "license", "MIT".into())];
    let body = json!({ "evaluation": null, "answers": answers });
    let of_answer = app.app.post(&app.path("answers"), body).await;
    let of_answer = refused(of_answer, StatusCode::CONFLICT);
    let of_upload = refused(upload_without_evaluation().await, StatusCode::CONFLICT);
    assert_eq!(of_upload, of_answer);
    app.finish().await;
}

#[tokio::test]
async fn a_build_that_changes_while_an_answer_or_undo_waits_is_409() {
    let app = SbomApp::new().await;
    let saved = app
        .save(vec![answer(&crate_id(0), "license", "MIT".into())])
        .await;
    let changed = "UPDATE product_release SET evaluation = NULL";
    let license = vec![answer(&crate_id(1), "license", "MIT".into())];
    let sent = app
        .run_request_while_project_row_is_locked(app.try_save(license), changed)
        .await;
    let message = refused(sent, StatusCode::CONFLICT);
    assert!(message.contains("newer build"), "{message}");

    let build = app.build;
    let restored = format!("UPDATE product_release SET evaluation = '{build}'");
    app.app.db.execute(&restored).await;
    let sent = app
        .run_request_while_project_row_is_locked(app.undo(&saved), changed)
        .await;
    let message = refused(sent, StatusCode::CONFLICT);
    assert!(message.contains("newer build"), "{message}");
    let rows = app.app.db.rows::<EPackageFieldOverride>().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].undone_at, None);
    app.finish().await;
}

#[tokio::test]
async fn an_answer_that_waits_replaces_the_answer_saved_meanwhile() {
    let app = SbomApp::new().await;
    let (package, question) = package_id_of_file(&app.sbom().await, "acme.lock");
    let no_packages = || {
        let mut answer = contents(&package, &question, "lists_no_packages".into());
        answer["reason"] = "only settings".into();
        vec![answer]
    };
    let first = app.save(no_packages()).await;
    success(app.undo(&first).await);
    let saved_meanwhile = "UPDATE package_field_override SET undone_at = NULL, undone_by = NULL";
    let second = app.try_save(no_packages());
    success(
        app.run_request_while_project_row_is_locked(second, saved_meanwhile)
            .await,
    );
    let mut rows = app.app.db.rows::<EPackageFieldOverride>().await;
    rows.sort_unstable_by_key(|row| row.id);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].undone_at, None);
    assert_eq!(rows[0].replaced_by, Some(rows[1].id));
    app.finish().await;
}

#[tokio::test]
async fn packages_added_inside_a_package_apply_to_its_version_in_every_ticked_release() {
    let app = SbomApp::new().await;
    let other = app.add_release(Some("1.30")).await;
    app.app
        .db
        .execute(&format!(
            "UPDATE derivation SET pname = 'glibc', name = 'glibc-2.50' WHERE id = '{}'; \
             UPDATE product_release SET packages = '{{{TOOLS_ATTR}}}' WHERE id = '{other}'",
            app.app.db.id_of(TOOLS).await
        ))
        .await;
    let added = json!({
        "package": "nix:glibc@2.40",
        "field": "added_packages",
        "question": "inside",
        "value": [{ "name": "PostgreSQL", "version": "17" }],
    });
    let body = json!({
        "evaluation": app.build,
        "answers": [added],
        "other_release_ids": [other],
    });
    success(app.app.post(&app.path("answers"), body).await);
    let texts = "SELECT expected_text FROM package_field_override ORDER BY expected_text";
    assert_eq!(app.app.db.texts(texts).await, ["2.40", "2.50"]);
    for release in [app.release, other] {
        let sbom = app.sbom_of(release).await;
        let mut packages = sbom["packages"].as_array().unwrap().iter();
        assert!(packages.any(|package| package["name"] == "PostgreSQL"));
    }
    app.finish().await;
}

fn cargo_lock_two_versions() -> String {
    let mut lock = cargo_lock(1);
    let name = crate_name(0);
    let _ = write!(
        lock,
        "\n[[package]]\nname = \"{name}\"\nversion = \"2.0.0\"\nsource = \"{CRATES_IO}\"\n"
    );
    lock
}

#[tokio::test]
async fn two_versions_of_a_package_ask_once_and_do_not_accept_two_values() {
    let app =
        SbomApp::with_source_files(vec![file("Cargo.lock", &cargo_lock_two_versions())]).await;
    let ids = [crate_id(0), "cargo:crate-00@2.0.0".to_owned()];
    let sbom = app.sbom().await;
    let questions = sbom["questions"].as_array().unwrap();
    assert_eq!(sbom["state"]["open_questions"], questions.len());
    let creators: Vec<_> = questions
        .iter()
        .filter(|question| question["field"] == "creator")
        .filter(|question| ids.iter().any(|id| question["package"] == **id))
        .collect();
    assert_eq!(creators.len(), 1, "{creators:#?}");
    assert_eq!(
        creators[0]["other_package_ids"].as_array().unwrap().len(),
        1
    );
    for id in &ids {
        assert_ne!(package(&sbom, id)["question_count"], 0, "{id}");
    }

    let creator = |texts: [&str; 2]| {
        let answers = ids.iter().zip(texts);
        answers
            .map(|(id, text)| answer(id, "creator", text.into()))
            .collect::<Vec<_>>()
    };
    let different = app
        .try_save(creator(["a@example.com", "b@example.com"]))
        .await;
    let message = refused(different, StatusCode::BAD_REQUEST);
    assert!(message.contains("crate-00"), "{message}");
    assert!(app.app.db.rows::<EPackageFieldOverride>().await.is_empty());

    let mut long = creator(["a@example.com"; 2]);
    long[0]["reason"] = "a".repeat(5_000).into();
    long[1]["reason"] = "b".repeat(5_000).into();
    let message = refused(app.try_save(long.clone()).await, StatusCode::BAD_REQUEST);
    assert!(message.contains("10000"), "{message}");
    assert!(app.app.db.rows::<EPackageFieldOverride>().await.is_empty());
    long[1]["reason"] = "b".repeat(4_999).into();
    success(app.undo(&app.save(long).await).await);

    let mut same = creator(["a@example.com"; 2]);
    same[0]["reason"] = "README".into();
    same[1]["reason"] = "Website".into();
    let saved = app.save(same).await;
    for id in &ids {
        let shown = package(&saved["sbom"], id)["creator"].to_string();
        assert!(shown.contains("a@example.com"), "{shown}");
    }
    let mut stored = app.app.db.rows::<EPackageFieldOverride>().await;
    stored.retain(|row| row.undone_at.is_none());
    let reasons: Vec<_> = stored.iter().map(|row| row.reason.as_deref()).collect();
    assert_eq!(reasons, [Some("README\nWebsite")]);
    app.finish().await;
}

#[tokio::test]
async fn saving_and_undoing_an_answer_count_the_questions_again() {
    let app = SbomApp::new().await;
    let db = &app.app.db;
    let kind = i16::from(PendingDeliveryKind::FinishReleaseSbom);
    let queued = async || {
        let keys = db
            .texts(&format!(
                "SELECT key FROM pending_delivery WHERE kind = {kind}"
            ))
            .await;
        db.execute(&format!("DELETE FROM pending_delivery WHERE kind = {kind}"))
            .await;
        keys
    };
    queued().await;
    let read = db
        .texts("SELECT sbom_evaluation::text FROM product_release")
        .await;
    let saved = app
        .save(vec![answer(&crate_id(0), "license", "MIT".into())])
        .await;
    assert_eq!(queued().await, read);
    success(app.undo(&saved).await);
    assert_eq!(queued().await, read);
    app.finish().await;
}

#[tokio::test]
async fn a_package_answered_as_without_version_shows_no_version() {
    let app = SbomApp::new().await;
    app.save(vec![answer(&crate_id(0), "version", Value::Null)])
        .await;
    let sbom = app.sbom().await;
    let mut packages = sbom["packages"].as_array().unwrap().iter();
    let package = packages.find(|package| package["name"] == crate_name(0));
    assert_eq!(package.expect("the crate")["version"], Value::Null);
    app.finish().await;
}
