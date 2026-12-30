/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use axum_test::TestResponse;

use super::answers::upload;
use super::task_move::TaskMove;
use super::*;

const CHANGES: [&str; 13] = [
    "save answers",
    "undo answers",
    "upload an SBOM",
    "publish",
    "create a release",
    "create a release of a new product",
    "edit a release",
    "delete a release",
    "hide a release",
    "read a release again",
    "edit a product",
    "delete a product",
    "read a product again",
];

const STORED_ROWS: &str = "SELECT concat( \
     (SELECT json_agg(p ORDER BY p.id) FROM product p), \
     (SELECT json_agg(r ORDER BY r.id) FROM product_release r), \
     (SELECT json_agg(a ORDER BY a.id) FROM package_field_override a), \
     (SELECT count(*) FROM released_sbom), \
     (SELECT count(*) FROM evaluation))";

async fn send_change(app: &SbomApp, change: &str, saved: &Value) -> TestResponse {
    let http = &app.app;
    let product = http.db.rows::<EProduct>().await.remove(0).id;
    let task = format!("/tasks/{}/{}", http.project.name, http.task.name);
    let release = format!("/releases/{}", app.release);
    let create = async |product: Value| {
        let body = json!({
            "product": product,
            "version": "7.0",
            "evaluation": app.build,
            "packages": [GATEWAY_ATTR],
        });
        http.post(&format!("{task}/releases"), body).await
    };
    match change {
        "save answers" => {
            let license = answer(&crate_id(1), "license", "MIT".into());
            app.try_save(vec![license]).await
        }
        "undo answers" => app.undo(saved).await,
        "upload an SBOM" => {
            let supplier =
                include_bytes!("../../../../gradient-sbom/fixtures/uploaded/cyclonedx-1.5.json");
            upload(app, "uploaded-contents", supplier.to_vec(), "a.json").await
        }
        "publish" => {
            let body = json!({ "reason": "The supplier does not answer." });
            http.post(&app.path("published"), body).await
        }
        "create a release" => create(json!({ "existing": product })).await,
        "create a release of a new product" => create(json!({ "new": { "name": "cli" } })).await,
        "edit a release" => http.patch(&release, json!({ "version": "7.1" })).await,
        "delete a release" => http.delete(&release).await,
        "hide a release" => {
            let body = json!({ "reason": "Withdrawn" });
            http.put(&format!("{release}/unlisted-reason"), body).await
        }
        "read a release again" => http.post(&format!("{release}/collect"), json!({})).await,
        "edit a product" => {
            let path = format!("{task}/products/{product}");
            http.patch(&path, json!({ "name": "other name" })).await
        }
        "delete a product" => http.delete(&format!("{task}/products/{product}")).await,
        "read a product again" => {
            let path = format!("/products/{product}/collect");
            http.post(&path, json!({})).await
        }
        _ => unreachable!("{change}"),
    }
}

async fn app_with_saved_answer() -> (TaskMove, Value) {
    let task = TaskMove::new().await;
    let app = &task.app;
    app.wait_for_packages_and_set_manufacturer().await;
    let manufacturer = json!({ "name": "Other AG", "contact": "info@example.net" });
    let path = "/projects/other/manufacturer";
    success(app.app.put(path, manufacturer).await);
    let saved = app
        .save(vec![answer(&crate_id(0), "license", "MIT".into())])
        .await;
    (task, saved)
}

fn assert_conflict_code(response: TestResponse, code: &str, change: &str) {
    let body = response.json::<Value>();
    assert_eq!(body["code"], code, "{change}: {body}");
    assert_eq!(response.status_code(), StatusCode::CONFLICT, "{change}");
}

#[tokio::test]
async fn a_change_that_waits_for_a_move_to_another_project_is_refused() {
    let (task, saved) = app_with_saved_answer().await;
    let app = &task.app;
    let db = &app.app.db;
    let before = db.texts(STORED_ROWS).await;
    let set_project = |project: ProjectId| format!("UPDATE task SET project = '{project}'");
    for change in CHANGES {
        let response = app
            .run_request_while_project_row_is_locked(
                send_change(app, change, &saved),
                &set_project(task.other),
            )
            .await;
        assert_conflict_code(response, "release_changed_meanwhile", change);
        assert_eq!(db.texts(STORED_ROWS).await, before, "{change}");
        db.execute(&set_project(app.app.project.id)).await;
    }
    task.app.finish().await;
}

#[tokio::test]
async fn while_the_task_or_its_project_is_deleted_changes_and_moves_are_refused() {
    let (task, saved) = app_with_saved_answer().await;
    let app = &task.app;
    let db = &app.app.db;
    let own = app.app.project.id;
    let before = db.texts(STORED_ROWS).await;
    for (table, id) in [
        ("task", app.app.task.id.to_string()),
        ("project", own.to_string()),
    ] {
        let mark = async |server: &str| {
            db.execute(&format!(
                "UPDATE {table} SET deleting_server_instance = {server} WHERE id = '{id}'"
            ))
            .await;
        };
        mark("gen_random_uuid()").await;
        for change in CHANGES {
            let response = send_change(app, change, &saved).await;
            assert_conflict_code(response, "delete_in_progress", change);
        }
        assert_conflict_code(task.transfer().await, "delete_in_progress", "move");
        assert_eq!(db.texts(STORED_ROWS).await, before);
        assert_eq!(db.rows::<ETask>().await[0].project, own);
        mark("NULL").await;
    }
    db.execute(&format!(
        "UPDATE project SET deleting_server_instance = gen_random_uuid() WHERE id = '{}'",
        task.other
    ))
    .await;
    assert_conflict_code(task.transfer().await, "delete_in_progress", "move");
    db.execute("UPDATE project SET deleting_server_instance = NULL")
        .await;
    success(send_change(app, "save answers", &saved).await);
    success(task.transfer().await);
    task.app.finish().await;
}
