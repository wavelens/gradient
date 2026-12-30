/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;

use super::super::releases::refused;
use super::answers::upload;
use super::page::package_values;
use super::*;

const GATEWAY_ID: &str = "nix:gateway@1.2.0";
const GLIBC_ID: &str = "nix:glibc@2.40";
const NESTED: &str = "src/frontend/package-lock.json";
const NESTED_QUESTION: &str = "use-lock-file:src/frontend/package-lock.json";

fn npm_lock(package: &str) -> String {
    json!({
        "name": "frontend",
        "lockfileVersion": 3,
        "packages": {
            "": { "name": "frontend" },
            format!("node_modules/{package}"): {
                "version": "1.0.0",
                "resolved": format!("https://registry.npmjs.org/{package}/-/{package}-1.0.0.tgz"),
                "license": "MIT",
            },
        },
    })
    .to_string()
}

fn find_open_question<'v>(sbom: &'v Value, text: &str) -> Option<&'v Value> {
    let questions = sbom["questions"].as_array().expect("questions");
    questions
        .iter()
        .find(|question| question["question"] == text)
}

fn has_package(sbom: &Value, id: &str) -> bool {
    let packages = sbom["packages"].as_array().expect("packages");
    packages.iter().any(|package| package["id"] == id)
}

impl SbomApp {
    async fn add_gateway_source_to_glibc(&self) {
        let db = &self.app.db;
        db.execute(&format!(
            "INSERT INTO package_read_paths (project, derivation, hash, package, role, source_attribute) \
             SELECT project, '{}', hash, package, role, source_attribute \
             FROM package_read_paths WHERE hash = '{SOURCE}'",
            db.id_of(GLIBC).await,
        ))
        .await;
    }
}

#[tokio::test]
async fn a_lock_file_in_a_subfolder_is_used_or_lists_nothing_after_one_answer() {
    let files = vec![file("frontend/package-lock.json", &npm_lock("left-pad"))];
    let app = SbomApp::with_source_files(files).await;
    let sbom = app.sbom().await;
    let question = find_open_question(&sbom, NESTED_QUESTION).expect("the question is open");
    assert_eq!(question["package"], GATEWAY_ID);
    assert_eq!(question["field"], "contents");
    assert_eq!(question["file"], NESTED);
    assert_eq!(question["has_lock_file"], true);
    assert_eq!(question["other_package_ids"], json!([]));
    assert_eq!(
        question["kind"]["type"],
        "subfolder_lock_file_lists_program"
    );
    assert!(!has_package(&sbom, "npm:left-pad@1.0.0"));
    assert_eq!(sbom["state"]["all_packages_known"], false);
    let gateway_questions = questions_of(&sbom, GATEWAY_ID).len();

    let preview = json!({ "package": GATEWAY_ID, "file": NESTED });
    let read = success(app.app.post(&app.path("lock-file-preview"), preview).await);
    assert!(read["lines"][0].as_str().unwrap().contains("left-pad"));

    let answer = |value: &str| contents(GATEWAY_ID, NESTED_QUESTION, value.into());
    let used = app.save(vec![answer("use_lock_file")]).await;
    assert_eq!(find_open_question(&used["sbom"], NESTED_QUESTION), None);
    assert!(has_package(&used["sbom"], "npm:left-pad@1.0.0"));
    assert_eq!(
        questions_of(&used["sbom"], GATEWAY_ID).len(),
        gateway_questions - 1
    );
    assert_eq!(
        app.history().await[0]["answers"][0]["value"]["type"],
        "use_lock_file"
    );

    let refusal = app.try_save(vec![answer("lists_no_packages")]).await;
    let message = refused(refusal, StatusCode::BAD_REQUEST);
    assert!(message.contains("reason"), "{message}");
    let mut unused = answer("lists_no_packages");
    unused["reason"] = "only for the tests".into();
    let unused = app.save(vec![unused]).await;
    assert_eq!(find_open_question(&unused["sbom"], NESTED_QUESTION), None);
    assert_eq!(
        unused["sbom"]["removed_packages"],
        json!(["npm:left-pad@1.0.0"])
    );

    let undone = success(app.undo(&unused).await);
    assert!(has_package(&undone["sbom"], "npm:left-pad@1.0.0"));
    let undone = success(app.undo(&used).await);
    assert!(find_open_question(&undone["sbom"], NESTED_QUESTION).is_some());
    app.finish().await;
}

#[tokio::test]
async fn lock_files_above_the_limit_are_counted_in_one_question_with_an_answer() {
    let files = (0..23).map(|number| {
        let folder = format!("app-{number:02}");
        file(
            &format!("{folder}/package-lock.json"),
            &npm_lock(&format!("library-{number}")),
        )
    });
    let app = SbomApp::with_source_files(files.collect()).await;
    let sbom = app.sbom().await;
    let asked = questions_of(&sbom, GATEWAY_ID)
        .into_iter()
        .filter(|question| question["kind"]["type"] == "subfolder_lock_file_lists_program");
    assert_eq!(asked.count(), 20);
    let remaining = find_open_question(&sbom, "remaining-source-files").expect("a question");
    assert_eq!(
        remaining["kind"],
        json!({
            "type": "remaining_source_folder_files",
            "lock_files": 3,
            "programs": 0,
            "lock_file_paths": [
                "src/app-20/package-lock.json",
                "src/app-21/package-lock.json",
                "src/app-22/package-lock.json",
            ],
            "program_paths": [],
        })
    );
    assert_eq!(remaining["file"], Value::Null);

    let none = contents(
        GATEWAY_ID,
        "remaining-source-files",
        "no_other_packages".into(),
    );
    let saved = app.save(vec![none]).await;
    let sbom = &saved["sbom"];
    assert_eq!(find_open_question(sbom, "remaining-source-files"), None);
    app.finish().await;
}

#[tokio::test]
async fn one_answer_closes_the_question_of_all_packages_with_the_file() {
    let app = SbomApp::new().await;
    app.add_gateway_source_to_glibc().await;
    let sbom = app.sbom().await;
    let (main, question) = package_id_of_file(&sbom, "acme.lock");
    let open = find_open_question(&sbom, &question).expect("a question");
    let other = open["other_package_ids"][0].as_str().expect("one id");
    assert_eq!(open["other_package_ids"].as_array().unwrap().len(), 1);
    let mut both = [&*main, other];
    both.sort_unstable();
    assert_eq!(both, [GATEWAY_ID, GLIBC_ID]);
    let asked_about_file = |sbom: &Value| {
        let questions = sbom["questions"].as_array().unwrap().iter();
        questions
            .filter(|open| open["question"] == *question)
            .count()
    };
    assert_eq!(asked_about_file(&sbom), 1);
    let count = |sbom: &Value, id: &str| package(sbom, id)["question_count"].as_u64().unwrap();
    let counts = both.map(|id| count(&sbom, id));
    let open_contents = |sbom: &Value| {
        let contents = &sbom["totals"]["contents"];
        contents["total"].as_u64().unwrap() - contents["done"].as_u64().unwrap()
    };
    assert_eq!(open_contents(&sbom), 2, "both packages are incomplete");

    for id in both {
        let body = json!({ "package": id, "file": open["file"] });
        let read = success(app.app.post(&app.path("lock-file-preview"), body).await);
        assert_eq!(read["lines"][0], "libacme 2.1 MIT", "{id}");
    }

    let packages = json!({ "packages": [{ "name": "libacme", "version": "2.1" }] });
    for id in both {
        let saved = app
            .save(vec![contents(id, &question, packages.clone())])
            .await;
        assert_eq!(asked_about_file(&saved["sbom"]), 0, "{id}");
        assert_eq!(
            both.map(|id| count(&saved["sbom"], id)),
            counts.map(|count| count - 1)
        );
        for shown in both {
            let answers = package_values(&app, shown).await["answers"].clone();
            assert_eq!(answers.as_array().unwrap().len(), 1, "{shown}");
            assert_eq!(answers[0]["question"], *question);
            let displayed = &answers[0]["displayed_question"];
            for name in ["kind", "field", "question", "file", "has_lock_file"] {
                assert_eq!(displayed[name], open[name], "{name}");
            }
            assert_eq!(displayed["package"], shown);
            let others = both.iter().filter(|id| **id != shown);
            assert_eq!(
                displayed["other_package_ids"],
                json!(others.collect::<Vec<_>>())
            );
            let typed = &answers[0]["full_typed_value"]["packages"];
            assert_eq!(typed[0]["name"], "libacme");
            assert_eq!(typed[0]["version"], "2.1");
        }
        let history = &app.history().await[0]["answers"][0];
        assert_eq!(history["displayed_question"], Value::Null);
        assert_eq!(history["full_typed_value"], Value::Null);
        success(app.undo(&saved).await);
        assert_eq!(asked_about_file(&app.sbom().await), 1);
    }

    let of_main = app
        .save(vec![contents(&main, &question, packages.clone())])
        .await;
    let mut empty = contents(other, &question, "lists_no_packages".into());
    empty["reason"] = "only settings".into();
    let of_other = app.save(vec![empty]).await;
    let answers = package_values(&app, &main).await["answers"].clone();
    assert_eq!(answers.as_array().unwrap().len(), 1);
    assert_eq!(answers[0]["value"]["type"], "lists_no_packages");
    success(app.undo(&of_other).await);
    let answers = package_values(&app, other).await["answers"].clone();
    assert_eq!(answers[0]["value"]["type"], "packages");
    success(app.undo(&of_main).await);
    assert_eq!(asked_about_file(&app.sbom().await), 1);
    app.finish().await;
}

#[tokio::test]
async fn a_declared_license_of_the_supplier_is_a_question_with_its_own_answer() {
    let app = SbomApp::new().await;
    let document = json!({
        "spdxVersion": "SPDX-2.3",
        "packages": [{
            "SPDXID": "a",
            "name": "a",
            "versionInfo": "1.0",
            "licenseConcluded": "MIT",
            "licenseDeclared": "LicenseRef-1",
            "homepage": "https://a.example",
        }],
        "hasExtractedLicensingInfos": [
            { "licenseId": "LicenseRef-1", "name": "Acme EULA", "extractedText": "Ask Acme." },
        ],
    });
    let bytes = document.to_string().into_bytes();
    let sent = upload(&app, "uploaded-contents", bytes, "supplier.spdx.json").await;
    let sbom = success(sent)["sbom"].clone();
    let open = |sbom: &Value, count: usize| {
        let questions = questions_of(sbom, "generic:a@1.0");
        assert_eq!(questions.len(), count, "{questions:#?}");
        questions.first().map(|question| (*question).clone())
    };
    let question = open(&sbom, 1).expect("a question");
    assert_eq!(question["field"], "declared_license");
    assert_eq!(question["kind"]["type"], "missing_license");
    assert_eq!(question["question"], Value::Null);
    assert_eq!(question["suggestions"][0]["invalid_spdx_expression"], true);
    let suggested = question["suggestions"][0]["value"].as_str().unwrap();
    assert!(suggested.contains("Ask Acme."), "{suggested}");
    assert_eq!(package(&sbom, "generic:a@1.0")["license"], "MIT");
    let totals = &sbom["totals"]["licenses"];
    let open_before = totals["total"].as_u64().unwrap() - totals["done"].as_u64().unwrap();

    let declared = answer(
        "generic:a@1.0",
        "declared_license",
        "LicenseRef-acme-eula".into(),
    );
    refused(
        app.try_save(vec![declared.clone()]).await,
        StatusCode::BAD_REQUEST,
    );
    let license = json!({
        "license_ref": "LicenseRef-acme-eula",
        "name": "Acme EULA",
        "text": "All rights reserved.",
    });
    let path = app.project_path("custom-licenses");
    success(app.app.post(&path, license).await);
    let saved = app.save(vec![declared]).await;
    open(&saved["sbom"], 0);
    let totals = &saved["sbom"]["totals"]["licenses"];
    let open_after = totals["total"].as_u64().unwrap() - totals["done"].as_u64().unwrap();
    assert_eq!(open_after, open_before - 1);
    let details = package_values(&app, "generic:a@1.0").await;
    assert_eq!(details["declared_license"], "LicenseRef-acme-eula");
    assert_eq!(details["license"]["value"], "MIT");
    assert_eq!(details["answers"][0]["field"], "declared_license");

    let undone = success(app.undo(&saved).await);
    assert_eq!(open(&undone["sbom"], 1), Some(question));
    app.finish().await;
}
