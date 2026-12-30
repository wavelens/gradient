/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use axum_test::{TestResponse, TestServer};
use gradient_db::rows::insert;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer_for_user;
use gradient_types::consts::BASE_CACHE_ROLE_ADMIN_ID;
use gradient_types::*;
use serde_json::{Value, json};

async fn signed_in_user(db: &TestDatabase, user: MUser) -> String {
    let conn = db.connection();
    let session = MSession {
        user_id: user.id,
        ..rows::live_session(SessionId::now_v7())
    };
    let bearer = bearer_for_user(user.id, session.id);
    insert::<EUser, _>(&conn, user).await.expect("a user");
    insert::<ESession, _>(&conn, session)
        .await
        .expect("a session");
    bearer
}

fn other_user(username: &str, superuser: bool) -> MUser {
    MUser {
        id: UserId::now_v7(),
        username: username.into(),
        email: format!("{username}@example.com"),
        superuser,
        ..rows::user()
    }
}

struct Instance {
    db: TestDatabase,
    server: TestServer,
    owner: String,
    stranger: String,
    superuser: String,
}

async fn instance_with_project_and_cache() -> Instance {
    let db = TestDatabase::create().await;
    let conn = db.connection();
    let owner = signed_in_user(&db, rows::user()).await;
    let stranger = signed_in_user(&db, other_user("stranger", false)).await;
    let superuser = signed_in_user(&db, other_user("root", true)).await;
    for role in [rows::admin_role(), rows::write_role(), rows::view_role()] {
        insert::<ERole, _>(&conn, role).await.expect("a role");
    }
    insert::<EProject, _>(&conn, rows::project())
        .await
        .expect("a project");
    insert::<EProjectUser, _>(&conn, rows::project_member(rows::admin_role().id))
        .await
        .expect("a member");
    insert::<ECache, _>(&conn, rows::cache())
        .await
        .expect("a cache");
    insert::<ECacheUser, _>(&conn, rows::cache_member(BASE_CACHE_ROLE_ADMIN_ID))
        .await
        .expect("a member");
    let crypt_file = std::env::temp_dir().join(format!("gradient-test-crypt-{}", ApiId::now_v7()));
    std::fs::write(&crypt_file, "this-is-a-32-byte-crypt-key!!!!").expect("a secret file");
    let server = TestState::new()
        .cli(|cli| cli.secrets.crypt_file = crypt_file.to_string_lossy().into_owned())
        .web_db(db.connection())
        .worker_db(db.connection())
        .config(|config| {
            config.permissions.create_project = CreatePermission::Everyone;
            config.permissions.create_cache = CreatePermission::Everyone;
        })
        .server();
    Instance {
        db,
        server,
        owner,
        stranger,
        superuser,
    }
}

impl Instance {
    async fn create(&self, kind: &str, name: &str, auth: &str) -> TestResponse {
        let mut body = json!({ "name": name, "display_name": "New" });
        if kind != "teams" {
            body["description"] = json!("");
        }
        if kind == "caches" {
            body["priority"] = json!(40);
        }
        self.server
            .put(&format!("/api/v1/{kind}"))
            .add_header("authorization", auth)
            .json(&body)
            .await
    }

    async fn rename(&self, kind: &str, from: &str, to: &str, auth: &str) -> TestResponse {
        self.server
            .patch(&format!("/api/v1/{kind}/{from}"))
            .add_header("authorization", auth)
            .json(&json!({ "name": to }))
            .await
    }

    async fn is_available(&self, kind: &str, name: &str, auth: &str) -> bool {
        self.server
            .get(&format!(
                "/api/v1/{}-name-available?name={name}",
                kind.trim_end_matches('s')
            ))
            .add_header("authorization", auth)
            .await
            .json::<Value>()["message"]
            .as_bool()
            .expect("availability answer")
    }
}

#[tokio::test]
async fn old_name_is_free_for_former_members_and_superusers_only() {
    for (kind, name) in [
        ("projects", rows::project().name),
        ("caches", rows::cache().name),
    ] {
        let instance = instance_with_project_and_cache().await;
        instance
            .rename(kind, &name, "renamed", &instance.owner)
            .await
            .assert_status_ok();

        let refused = instance.create(kind, &name, &instance.stranger).await;
        refused.assert_status(StatusCode::CONFLICT);
        assert!(
            refused.text().contains("belonged to another"),
            "{}",
            refused.text()
        );
        assert!(!instance.is_available(kind, &name, &instance.stranger).await);
        assert!(instance.is_available(kind, &name, &instance.owner).await);
        instance
            .create(kind, "strange", &instance.stranger)
            .await
            .assert_status_ok();
        instance
            .rename(kind, "strange", &name, &instance.stranger)
            .await
            .assert_status(StatusCode::CONFLICT);

        instance
            .rename(kind, "renamed", &name, &instance.owner)
            .await
            .assert_status_ok();
        instance
            .server
            .delete(&format!("/api/v1/{kind}/{name}"))
            .add_header("authorization", instance.owner.as_str())
            .await
            .assert_status_ok();
        instance
            .create(kind, &name, &instance.stranger)
            .await
            .assert_status(StatusCode::CONFLICT);
        instance
            .create(kind, &name, &instance.superuser)
            .await
            .assert_status_ok();
        instance.db.finish().await;
    }
}

#[tokio::test]
async fn former_api_path_names_are_free_for_caches_projects_and_teams() {
    let instance = instance_with_project_and_cache().await;
    for kind in ["projects", "caches", "teams"] {
        for name in ["public", "available", "all"] {
            let path = format!("/api/v1/{kind}/{name}");
            instance
                .create(kind, name, &instance.superuser)
                .await
                .assert_status_ok();
            let opened = instance
                .server
                .get(&path)
                .add_header("authorization", instance.superuser.as_str())
                .await;
            opened.assert_status_ok();
            assert_eq!(opened.json::<Value>()["message"]["name"], name, "{path}");
            instance
                .server
                .patch(&path)
                .add_header("authorization", instance.superuser.as_str())
                .json(&json!({ "display_name": "Edited" }))
                .await
                .assert_status_ok();
            instance
                .server
                .delete(&path)
                .add_header("authorization", instance.superuser.as_str())
                .await
                .assert_status_ok();
        }
    }
    instance.db.finish().await;
}

#[tokio::test]
async fn name_availability_endpoints_validate_length_and_chars() {
    let instance = instance_with_project_and_cache().await;
    let project = rows::project().name;
    for path in [
        "/api/v1/cache-name-available".to_string(),
        "/api/v1/project-name-available".to_string(),
        "/api/v1/team-name-available".to_string(),
        format!("/api/v1/projects/{project}/task-name-available"),
    ] {
        let request = || {
            instance
                .server
                .get(&path)
                .add_header("authorization", instance.owner.as_str())
        };
        request().await.assert_status(StatusCode::BAD_REQUEST);
        request()
            .add_query_param("name", "a".repeat(65))
            .await
            .assert_status(StatusCode::BAD_REQUEST);

        for (name, available) in [("a".repeat(64), true), ("A".repeat(64), false)] {
            let answer = request().add_query_param("name", &name).await;
            answer.assert_status_ok();
            assert_eq!(
                answer.json::<Value>()["message"],
                available,
                "{path} {name}"
            );
        }
    }
    instance.db.finish().await;
}
