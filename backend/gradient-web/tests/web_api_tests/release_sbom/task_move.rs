/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_fixtures::TEST_PGP_PUBLIC_KEY;
use gradient_fixtures::shape::shape;
use gradient_types::consts::{BASE_ROLE_ADMIN_ID, BASE_ROLE_WRITE_ID};
use gradient_types::permissions::{Permission, mask_from};

use super::super::releases::{insert, refused};
use super::*;

pub(super) const ALL_PATHS: &[&str] = &[GATEWAY_OUT, GLIBC_OUT, SOURCE, VENDOR];

pub(super) struct TaskMove {
    pub(super) app: SbomApp,
    pub(super) other: ProjectId,
}

impl TaskMove {
    pub(super) async fn new() -> Self {
        let app = SbomApp::new().await;
        let other = rows::project_with_id(ProjectId::now_v7(), "other");
        let id = other.id;
        insert::<EProject>(&app.app.db, other).await;
        let member = MProjectUser {
            id: ProjectUserId::now_v7(),
            project: id,
            ..rows::project_member(BASE_ROLE_ADMIN_ID)
        };
        insert::<EProjectUser>(&app.app.db, member).await;
        Self { app, other: id }
    }

    pub(super) async fn share_through_cache(&self, hashes: &[&str]) {
        let db = &self.app.app.db;
        db.execute(&format!(
            "INSERT INTO project_cache SELECT (jsonb_populate_record(link, \
               jsonb_build_object('id', uuidv7(), 'project', '{}'))).* FROM project_cache link",
            self.other
        ))
        .await;
        let hashes: Vec<String> = hashes.iter().map(|hash| format!("'{hash}'")).collect();
        db.execute(&format!(
            "INSERT INTO cached_path_signature (id, cached_path, cache, created_at, signing_allowed_at) \
             SELECT uuidv7(), path.id, cache.id, now() AT TIME ZONE 'UTC', now() AT TIME ZONE 'UTC' \
             FROM cached_path path, cache WHERE path.hash IN ({})",
            hashes.join(",")
        ))
        .await;
    }

    pub(super) async fn transfer(&self) -> axum_test::TestResponse {
        let app = &self.app.app;
        let path = format!("/tasks/{}/{}/transfer", app.project.name, app.task.name);
        app.post(&path, json!({ "project": "other" })).await
    }

    async fn end_evaluations(&self) {
        let ended = "UPDATE evaluation SET status = 5";
        self.app.app.db.execute(ended).await;
    }

    async fn read_again(&self) {
        let running = "SELECT id::text FROM evaluation WHERE status NOT IN (5, 6, 7)";
        let running = self.app.app.db.texts(running).await;
        assert_eq!(running.len(), 1);
        let evaluation = running[0].parse().expect("an evaluation id");
        self.app.read_files_of(evaluation, self.other).await;
        self.end_evaluations().await;
        self.app.mark_read().await;
    }

    async fn settings(&self, rest: &str) -> Value {
        success(self.app.app.get(&format!("/projects/other/{rest}")).await)
    }
}

async fn fill_settings(app: &SbomApp) -> Value {
    let post =
        async |rest: &str, body: Value| success(app.app.post(&app.project_path(rest), body).await);
    let license = json!({ "license_ref": "LicenseRef-acme", "name": "Acme", "text": "Terms" });
    post("custom-licenses", license).await;
    let settings = json!({ "separator": "whitespace", "columns": ["name", "version", "license"] });
    let reader = json!({ "name": "Acme", "file_pattern": "acme.lock", "settings": settings });
    post("lock-file-parsers", reader).await;
    let program = app
        .reader_body_from_wat("Other", "other.lock", PARSE_LIBACME_2_1_WASM)
        .await;
    post("lock-file-parsers", program).await;
    let cache = app.app.db.texts("SELECT name FROM cache").await.remove(0);
    let body = json!({
        "name": "Acme GmbH",
        "contact": "info@example.com",
        "report_encryption_key": TEST_PGP_PUBLIC_KEY,
        "signing_cache": cache,
    });
    success(app.app.put(&app.project_path("manufacturer"), body).await);
    app.save(vec![
        answer(&crate_id(0), "license", "LicenseRef-acme".into()),
        answer("product", "license", "MIT".into()),
    ])
    .await
}

#[tokio::test]
async fn moving_a_task_copies_answers_and_settings_and_with_a_shared_cache_no_question_comes_back()
{
    let task = TaskMove::new().await;
    let app = &task.app;
    let saved = fill_settings(app).await;
    let glibc = app.app.db.id_of(GLIBC).await;
    app.app
        .db
        .execute(&format!(
            "INSERT INTO project_derivation_meta (project, derivation, license, source_urls, purls) \
             VALUES ('{}', '{glibc}', '{{\"spdxId\": \"Zlib\"}}', '{{}}', '{{}}')",
            app.app.project.id
        ))
        .await;
    assert_eq!(app.license_of("nix:glibc@2.40").await, "Zlib");
    refused(task.transfer().await, StatusCode::CONFLICT);
    assert_eq!(task.settings("custom-licenses").await, json!([]));

    task.end_evaluations().await;
    let before = app.sbom().await;
    task.share_through_cache(ALL_PATHS).await;
    success(task.transfer().await);
    task.read_again().await;

    let after = app.sbom().await;
    assert_eq!(after["questions"], before["questions"]);
    assert_eq!(after["packages"], before["packages"]);
    assert_eq!(package(&after, &crate_id(0))["license"], "LicenseRef-acme");
    let licenses = task.settings("custom-licenses").await;
    assert_eq!(licenses[0]["license_ref"], "LicenseRef-acme");
    let readers = task.settings("lock-file-parsers").await;
    let readers = readers.as_array().unwrap().iter();
    let own: Vec<(&Value, &Value)> = readers
        .filter(|reader| reader["built_in"] == false)
        .map(|reader| (&reader["name"], &reader["is_wasm"]))
        .collect();
    assert_eq!(
        own,
        [
            (&json!("Acme"), &json!(false)),
            (&json!("Other"), &json!(true))
        ]
    );
    let count_programs = "SELECT count(*) || '/' || count(DISTINCT wasm) FROM lock_file_parser WHERE wasm IS NOT NULL";
    assert_eq!(app.app.db.texts(count_programs).await, ["2/1"]);
    let manufacturer = task.settings("manufacturer").await;
    assert_eq!(manufacturer["name"], "Acme GmbH");
    assert_eq!(manufacturer["signing_cache"], Value::Null);

    let answers = app.app.db.rows::<EPackageFieldOverride>().await;
    let of = |project: ProjectId| answers.iter().filter(move |row| row.project == project);
    assert_eq!(of(app.app.project.id).count(), 1);
    assert_eq!(of(task.other).count(), 2);
    assert_eq!(app.history().await.len(), 2);
    app.save(vec![answer(&crate_id(0), "license", "ISC".into())])
        .await;
    assert_eq!(app.license_of(&crate_id(0)).await, "ISC");

    success(app.undo(&saved).await);
    assert_eq!(app.sbom().await["product_license"], Value::Null);
    let answers = app.app.db.rows::<EPackageFieldOverride>().await;
    let undone: Vec<_> = answers
        .iter()
        .filter(|row| row.undone_at.is_some())
        .collect();
    assert_eq!(undone.len(), 1);
    assert_eq!(undone[0].project, task.other);
    task.app.finish().await;
}

#[tokio::test]
async fn an_answer_and_a_move_at_the_same_time_lose_no_saved_answer() {
    for save_first in [true, false] {
        let task = TaskMove::new().await;
        let app = &task.app;
        task.end_evaluations().await;
        task.share_through_cache(ALL_PATHS).await;
        let tx = app
            .app
            .db
            .connection()
            .begin()
            .await
            .expect("a transaction");
        EProject::find_by_id(app.app.project.id)
            .lock(LockType::NoKeyUpdate)
            .one(&tx)
            .await
            .expect("the project is locked");
        let license = vec![answer(&crate_id(0), "license", "MIT".into())];
        let save = async {
            let count = usize::from(!save_first);
            app.app.db.wait_for_row_lock_waiters(count).await;
            app.try_save(license).await
        };
        let transfer = async {
            let count = usize::from(save_first);
            app.app.db.wait_for_row_lock_waiters(count).await;
            task.transfer().await
        };
        let unlock = async {
            app.app.db.wait_for_row_lock_waiters(2).await;
            tx.commit().await.expect("the lock is released");
        };
        let (saved, moved, ()) = tokio::join!(save, transfer, unlock);
        success(moved);
        if save_first {
            success(saved);
        } else {
            refused(saved, StatusCode::CONFLICT);
        }
        task.read_again().await;
        let answers = app.app.db.rows::<EPackageFieldOverride>().await;
        let of_other = answers.iter().filter(|row| row.project == task.other);
        assert_eq!(of_other.count(), usize::from(save_first));
        let sbom = app.sbom().await;
        let license = &package(&sbom, &crate_id(0))["license"];
        let expected = if save_first {
            json!("MIT")
        } else {
            Value::Null
        };
        assert_eq!(*license, expected, "{save_first}");
        task.app.finish().await;
    }
}

#[tokio::test]
async fn moving_a_task_keeps_the_answers_and_the_manufacturer_of_the_other_project() {
    let task = TaskMove::new().await;
    let app = &task.app;
    fill_settings(app).await;
    task.end_evaluations().await;
    let path = "/projects/other/manufacturer";
    success(app.app.put(path, json!({ "name": "Other AG" })).await);
    app.app
        .db
        .execute(&format!(
            "INSERT INTO package_field_override SELECT (jsonb_populate_record(answer, \
               jsonb_build_object('id', uuidv7(), 'project', '{}', 'answer_group_id', uuidv7(), \
                                  'value', 'ISC', 'expected_text', NULL))).* \
             FROM package_field_override answer WHERE release IS NULL",
            task.other
        ))
        .await;
    task.share_through_cache(ALL_PATHS).await;
    success(task.transfer().await);
    task.read_again().await;
    let answers = app.app.db.rows::<EPackageFieldOverride>().await;
    let project_wide = answers
        .iter()
        .filter(|row| row.project == task.other && row.release.is_none());
    let values: Vec<_> = project_wide.map(|row| row.value.clone()).collect();
    assert_eq!(values, [json!("ISC")]);
    assert_eq!(app.license_of(&crate_id(0)).await, Value::Null);
    assert_eq!(task.settings("manufacturer").await["name"], "Other AG");
    task.app.finish().await;
}

#[tokio::test]
async fn moving_a_task_with_products_needs_edit_products_and_audits_every_copy() {
    let task = TaskMove::new().await;
    let app = &task.app;
    fill_settings(app).await;
    task.end_evaluations().await;
    let db = &app.app.db;
    insert::<ERole>(db, rows::write_role()).await;
    let only_tasks = mask_from(&[Permission::CreateTask, Permission::ViewProject]);
    for change in [
        format!("UPDATE role SET permission = {only_tasks} WHERE id = '{BASE_ROLE_WRITE_ID}'"),
        format!(
            "UPDATE project_user SET role = '{BASE_ROLE_WRITE_ID}' WHERE project = '{}'",
            task.other
        ),
    ] {
        db.execute(&change).await;
    }
    let message = refused(task.transfer().await, StatusCode::FORBIDDEN);
    assert!(message.contains("project \"other\""), "{message}");
    assert_eq!(task.settings("custom-licenses").await, json!([]));

    db.execute(&format!(
        "UPDATE project_user SET role = '{BASE_ROLE_ADMIN_ID}' WHERE project = '{}'",
        task.other
    ))
    .await;
    success(task.transfer().await);
    let from = app.app.project.id.to_string();
    for (event, count) in [
        ("project.manufacturer.update", 1),
        ("project.custom_license.create", 1),
        ("project.lock_file_parser.create", 2),
        ("sbom.answer.create", 1),
    ] {
        let rows = app.audit(event).await;
        let copies = rows
            .iter()
            .filter(|row| row["metadata"]["from_project_id"] == from.as_str());
        assert_eq!(copies.count(), count, "{event}: {rows:#?}");
        assert!(!format!("{rows:?}").contains("mDMEazRsVBYJ"), "{event}");
    }
    task.app.finish().await;
}

#[tokio::test]
async fn moving_a_task_with_published_sboms_needs_edit_products_also_in_its_old_project() {
    let task = TaskMove::new().await;
    task.end_evaluations().await;
    let db = &task.app.app.db;
    insert::<ERole>(db, rows::write_role()).await;
    let from = task.app.app.project.id;
    let only_tasks = mask_from(&[Permission::EditTask, Permission::ViewProject]);
    for change in [
        format!("UPDATE role SET permission = {only_tasks} WHERE id = '{BASE_ROLE_WRITE_ID}'"),
        format!("UPDATE project_user SET role = '{BASE_ROLE_WRITE_ID}' WHERE project = '{from}'"),
    ] {
        db.execute(&change).await;
    }
    db.insert_released_sbom(task.app.release).await;
    let message = refused(task.transfer().await, StatusCode::FORBIDDEN);
    let source = format!("project \"{}\"", task.app.app.project.name);
    assert!(message.contains(&source), "{message}");
    assert_eq!(db.rows::<ETask>().await[0].project, from);

    db.execute("DELETE FROM released_sbom").await;
    success(task.transfer().await);
    assert_eq!(db.rows::<ETask>().await[0].project, task.other);
    task.app.finish().await;
}

#[tokio::test]
async fn a_member_without_edit_products_can_move_a_task_without_products() {
    let task = TaskMove::new().await;
    task.end_evaluations().await;
    let db = &task.app.app.db;
    db.execute("DELETE FROM product").await;
    insert::<ERole>(db, rows::write_role()).await;
    let only_tasks = mask_from(&[Permission::CreateTask, Permission::ViewProject]);
    db.execute(&format!(
        "UPDATE role SET permission = {only_tasks} WHERE id = '{BASE_ROLE_WRITE_ID}'"
    ))
    .await;
    db.execute(&format!(
        "UPDATE project_user SET role = '{BASE_ROLE_WRITE_ID}' WHERE project = '{}'",
        task.other
    ))
    .await;
    success(task.transfer().await);
    task.app.finish().await;
}

#[tokio::test]
async fn moving_a_task_without_create_task_names_the_project_without_the_permission() {
    let task = TaskMove::new().await;
    task.end_evaluations().await;
    let db = &task.app.app.db;
    insert::<ERole>(db, rows::write_role()).await;
    let only_view = mask_from(&[Permission::ViewProject]);
    for change in [
        format!("UPDATE role SET permission = {only_view} WHERE id = '{BASE_ROLE_WRITE_ID}'"),
        format!(
            "UPDATE project_user SET role = '{BASE_ROLE_WRITE_ID}' WHERE project = '{}'",
            task.other
        ),
    ] {
        db.execute(&change).await;
    }
    let message = refused(task.transfer().await, StatusCode::FORBIDDEN);
    assert!(message.contains("project \"other\""), "{message}");
    task.app.finish().await;
}

#[tokio::test]
async fn a_move_above_the_maximum_changes_nothing_and_names_the_numbers() {
    let task = TaskMove::new().await;
    let app = &task.app;
    let db = &app.app.db;
    fill_settings(app).await;
    task.end_evaluations().await;
    let from = app.app.project.id;
    db.execute("DELETE FROM lock_file_parser WHERE file_pattern = 'other.lock'")
        .await;
    for (table, name, kind) in [
        ("custom_license", "license_ref", "custom licenses"),
        ("lock_file_parser", "file_pattern", "lock file readers"),
    ] {
        db.execute(&format!(
            "INSERT INTO {table} SELECT (jsonb_populate_record(source, \
               jsonb_build_object('id', uuidv7(), 'project', '{}', '{name}', 'name-' || number))).* \
             FROM {table} source, generate_series(1, 200) number WHERE source.project = '{from}'",
            task.other
        ))
        .await;
        let message = refused(task.transfer().await, StatusCode::CONFLICT);
        let numbers = format!("at most 200 {kind}. It has 200 and the move adds 1 more");
        assert!(message.contains(&numbers), "{message}");
        assert_eq!(db.rows::<ETask>().await[0].project, from);
        assert_eq!(task.settings("manufacturer").await["name"], Value::Null);
        let answers = db.rows::<EPackageFieldOverride>().await;
        assert!(answers.iter().all(|answer| answer.project == from));
        db.execute(&format!(
            "DELETE FROM {table} WHERE project = '{}' AND {name} = 'name-1'",
            task.other
        ))
        .await;
    }
    success(task.transfer().await);
    assert_eq!(db.rows::<ETask>().await[0].project, task.other);
    task.app.finish().await;
}

#[tokio::test]
async fn a_failed_audit_entry_moves_and_copies_nothing() {
    let task = TaskMove::new().await;
    let app = &task.app;
    let db = &app.app.db;
    fill_settings(app).await;
    task.end_evaluations().await;
    db.execute(
        "CREATE FUNCTION refuse_change() RETURNS trigger LANGUAGE plpgsql \
         AS $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$",
    )
    .await;
    for event in ["project.lock_file_parser.create", "task.move"] {
        db.execute(&format!(
            "CREATE OR REPLACE TRIGGER refuse_change BEFORE INSERT ON audit_log FOR EACH ROW \
             WHEN (NEW.event = '{event}') EXECUTE FUNCTION refuse_change()"
        ))
        .await;
        let audits = db.rows::<EAuditLog>().await.len();
        let sent = task.transfer().await;
        assert_eq!(sent.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(db.rows::<ETask>().await[0].project, app.app.project.id);
        assert_eq!(task.settings("custom-licenses").await, json!([]));
        assert_eq!(db.rows::<EAuditLog>().await.len(), audits);
    }
    db.execute("DROP TRIGGER refuse_change ON audit_log").await;
    success(task.transfer().await);
    task.app.finish().await;
}

#[tokio::test]
async fn a_license_added_to_the_other_project_at_the_same_time_does_not_stop_the_move() {
    for license_first in [true, false] {
        let task = TaskMove::new().await;
        let app = &task.app;
        let db = &app.app.db;
        fill_settings(app).await;
        task.end_evaluations().await;
        let tx = db.connection().begin().await.expect("a transaction");
        EProject::find_by_id(task.other)
            .lock(LockType::NoKeyUpdate)
            .one(&tx)
            .await
            .expect("the project is locked");
        let add_license = async {
            db.wait_for_row_lock_waiters(usize::from(!license_first))
                .await;
            let body =
                json!({ "license_ref": "LicenseRef-acme", "name": "Other", "text": "Other" });
            app.app.post("/projects/other/custom-licenses", body).await
        };
        let transfer = async {
            db.wait_for_row_lock_waiters(usize::from(license_first))
                .await;
            task.transfer().await
        };
        let unlock = async {
            db.wait_for_row_lock_waiters(2).await;
            tx.commit().await.expect("the lock is released");
        };
        let (added, moved, ()) = tokio::join!(add_license, transfer, unlock);
        let skipped = success(moved);
        let (conflicts, name) = if license_first {
            success(added);
            (json!(["LicenseRef-acme"]), "Other")
        } else {
            refused(added, StatusCode::CONFLICT);
            (json!([]), "Acme")
        };
        assert_eq!(skipped["conflicting_license_ids"], conflicts);
        let licenses = task.settings("custom-licenses").await;
        assert_eq!(licenses.as_array().unwrap().len(), 1);
        assert_eq!(licenses[0]["name"], name);
        task.app.finish().await;
    }
}

#[tokio::test]
async fn the_answer_of_a_move_names_what_the_other_project_already_has_with_other_contents() {
    let task = TaskMove::new().await;
    let app = &task.app;
    fill_settings(app).await;
    let post = async |path: String, body: Value| success(app.app.post(&path, body).await);
    let license = |id: &str, text: &str| json!({ "license_ref": id, "name": id, "text": text });
    let pattern = |pattern: &str, executable: bool| json!({ "file_pattern": pattern, "executable": executable, "archive": false });
    let reader = json!({ "name": "Other", "file_pattern": "acme.lock" });
    for (path, body) in [
        ("custom-licenses", license("LicenseRef-same", "Same")),
        ("file-patterns", pattern("*.same", true)),
        ("file-patterns", pattern("*.differs", true)),
        ("file-patterns", pattern("*.missing", true)),
    ] {
        post(app.project_path(path), body).await;
    }
    for (path, body) in [
        ("custom-licenses", license("LicenseRef-same", "Same")),
        ("custom-licenses", license("LicenseRef-acme", "Other terms")),
        ("lock-file-parsers", reader),
        ("file-patterns", pattern("*.same", true)),
        ("file-patterns", pattern("*.differs", false)),
    ] {
        post(format!("/projects/other/{path}"), body).await;
    }
    let mut other_reason = answer(&crate_id(1), "license", "ISC".into());
    other_reason["reason"] = "README".into();
    app.save(vec![other_reason]).await;
    app.app
        .db
        .execute(&format!(
            "INSERT INTO package_field_override SELECT (jsonb_populate_record(answer, \
               jsonb_build_object('id', uuidv7(), 'project', '{}', 'answer_group_id', uuidv7()) || \
               CASE WHEN answer.reason IS NULL THEN '{{}}' ELSE '{{\"reason\": \"Email\"}}'::jsonb END)).* \
             FROM package_field_override answer WHERE release IS NULL",
            task.other
        ))
        .await;
    task.end_evaluations().await;
    let skipped = success(task.transfer().await);
    let expected = json!({
        "conflicting_package_names": ["cargo:crate-01"],
        "conflicting_license_ids": ["LicenseRef-acme"],
        "reader_conflict_patterns": ["acme.lock"],
        "missing_file_patterns": ["*.differs", "*.missing"],
    });
    assert_eq!(skipped, expected);
    let licenses = task.settings("custom-licenses").await;
    assert_eq!(licenses.as_array().unwrap().len(), 2, "{licenses}");
    task.app.finish().await;
}

#[tokio::test]
async fn without_a_shared_cache_and_worker_the_open_release_says_it_cannot_read_the_files_and_published_files_stay()
 {
    let task = TaskMove::new().await;
    let app = &task.app;
    task.end_evaluations().await;
    app.app.db.insert_released_sbom(app.release).await;
    success(task.transfer().await);
    let state = app.sbom().await["state"].clone();
    assert_eq!(state["type"], "failed", "{state}");
    assert_eq!(state["failure"], "FilesNotReadable");
    let published = app.app.db.rows::<EReleasedSbom>().await;
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].cyclonedx, b"cyclonedx");
    let draft = app.app.get(&app.path("sbom/spdx")).await;
    refused(draft, StatusCode::CONFLICT);
    task.app.finish().await;
}

#[tokio::test]
async fn private_files_of_the_old_project_stay_unreadable() {
    let task = TaskMove::new().await;
    let app = &task.app;
    let (package_of_file, file) = package_id_of_file(&app.sbom().await, "acme.lock");
    task.end_evaluations().await;
    task.share_through_cache(&[GATEWAY_OUT, GLIBC_OUT]).await;
    success(task.transfer().await);
    task.read_again().await;

    let sbom = app.sbom().await;
    let packages = sbom["packages"].as_array().unwrap();
    assert!(packages.iter().any(|package| package["name"] == "gateway"));
    assert!(packages.iter().all(|package| package["name"] != "crate-00"));
    assert!(!sbom.to_string().contains("acme.lock"), "{sbom}");
    let body = json!({ "package": package_of_file, "file": file });
    let preview = app.app.post(&app.path("lock-file-preview"), body).await;
    refused(preview, StatusCode::NOT_FOUND);
    task.app.finish().await;
}

async fn release_before_and_after_move_with_unbuilt_newest_build(
    task: &TaskMove,
) -> [MProductRelease; 2] {
    let db = &task.app.app.db;
    let newest = EvaluationId::now_v7();
    shape()
        .evaluation(newest)
        .evaluation_status(EvaluationStatus::Completed)
        .insert_into(&db.connection())
        .await;
    db.execute(&format!(
        "UPDATE product_release SET version = NULL, next_release_build = '{newest}', \
             failure = {}, error = 'gateway was not built'",
        i16::from(ReleaseReadFailure::NotBuilt)
    ))
    .await;
    let before = db.rows::<EProductRelease>().await.remove(0);
    success(task.transfer().await);
    [before, db.rows::<EProductRelease>().await.remove(0)]
}

#[tokio::test]
async fn moving_a_task_reads_the_shown_build_again_and_keeps_the_error_of_the_newest_one() {
    let task = TaskMove::new().await;
    task.end_evaluations().await;
    task.share_through_cache(ALL_PATHS).await;
    let [before, after] = release_before_and_after_move_with_unbuilt_newest_build(&task).await;
    assert_ne!(after.sbom_evaluation, before.sbom_evaluation);
    let expected = MProductRelease {
        sbom_evaluation: after.sbom_evaluation,
        ..before
    };
    assert_eq!(after, expected);
    task.app.finish().await;
}

#[tokio::test]
async fn moving_a_task_removes_the_values_of_a_shown_build_that_is_unreadable_afterwards() {
    let task = TaskMove::new().await;
    task.end_evaluations().await;
    let [before, after] = release_before_and_after_move_with_unbuilt_newest_build(&task).await;
    assert_eq!((after.evaluation, after.open_question_keys), (None, None));
    assert_eq!(after.next_release_build, before.evaluation);
    assert_eq!(after.failure, Some(ReleaseReadFailure::FilesNotReadable));
    task.app.finish().await;
}
