/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use gradient_test_support::web::bearer_for_user;
use gradient_types::permissions::Permission;

use super::super::releases::insert;
use super::*;

const KEY_NAME: &str = "release-ci";

async fn get_text(app: &SbomApp, bearer: Option<&str>, path: &str) -> String {
    let mut request = app.app.server.get(&format!("/api/v1{path}"));
    if let Some(bearer) = bearer {
        request = request.add_header("authorization", bearer);
    }
    let response = request.await;
    assert_eq!(response.status_code(), StatusCode::OK, "{path}");
    response.text()
}

fn has_a_name(text: &str) -> bool {
    text.contains(&format!("\"{}\"", user_name())) || text.contains(KEY_NAME)
}

async fn outsider(app: &SbomApp) -> String {
    let user = MUser {
        id: UserId::now_v7(),
        username: "outsider".into(),
        email: "outsider@example.com".into(),
        ..rows::user()
    };
    let session = SessionId::now_v7();
    let bearer = bearer_for_user(user.id, session);
    let live = MSession {
        user_id: user.id,
        ..rows::live_session(session)
    };
    insert::<EUser>(&app.app.db, user).await;
    insert::<ESession>(&app.app.db, live).await;
    bearer
}

#[tokio::test]
async fn only_members_of_a_public_project_see_names_in_releases() {
    let mut app = SbomApp::new().await;
    let mut license = answer(&crate_id(0), "license", "MIT".into());
    license["reason"] = "read the file".into();
    app.save(vec![license]).await;
    let undone = app
        .save(vec![answer(&crate_id(1), "license", "MIT".into())])
        .await;
    success(app.undo(&undone).await);

    let by_key = app.add_release(Some("1.3")).await;
    let member = app.app.auth.clone();
    app.app
        .use_project_api_key(&[Permission::ViewProject])
        .await;
    let outsider = outsider(&app).await;
    let db = &app.app.db;
    db.insert_released_sbom(app.release).await;
    db.insert_released_sbom(by_key).await;
    let (user, release) = (rows::user().id, app.release);
    for change in [
        format!("UPDATE product_release SET created_by = '{user}' WHERE id = '{release}'"),
        format!("UPDATE released_sbom SET published_by = '{user}' WHERE release = '{release}'"),
        format!(
            "UPDATE product_release SET created_by_api_key_id = (SELECT id FROM api) WHERE id = '{by_key}'"
        ),
        format!(
            "UPDATE released_sbom SET published_by_api_key_id = (SELECT id FROM api) WHERE release = '{by_key}'"
        ),
        "UPDATE product_release SET changed_since_published = true".to_owned(),
        "UPDATE project SET public = true".to_owned(),
    ] {
        db.execute(&change).await;
    }
    let product = db.texts("SELECT id::text FROM product").await.remove(0);
    let build = db.texts("SELECT id::text FROM build_job").await.remove(0);

    let task = format!("/tasks/{}/{}", app.app.project.name, app.app.task.name);
    for path in [
        format!("{task}/products"),
        format!("/projects/{}/products", app.app.project.name),
        format!("/products/{product}/releases"),
        format!("/products/{product}/changed-releases"),
        format!("/evals/{}/releases", app.build),
        format!("/builds/{build}/releases"),
        format!("/releases/{release}"),
        format!("/releases/{by_key}"),
        format!("/releases/{release}/published"),
        format!("/releases/{by_key}/published"),
        format!("/releases/{release}/answers"),
        format!("/releases/{release}/packages?id={}", crate_id(0)),
    ] {
        for stranger in [None, Some(outsider.as_str())] {
            let text = get_text(&app, stranger, &path).await;
            assert!(!has_a_name(&text), "{path}: {text}");
        }
        let text = get_text(&app, Some(&member), &path).await;
        assert!(has_a_name(&text), "{path}: {text}");
    }
    for path in ["sbom", "sbom/cyclonedx", "sbom/spdx"] {
        let text = get_text(&app, None, &app.path(path)).await;
        assert!(!has_a_name(&text), "{path}");
    }
    app.finish().await;
}
