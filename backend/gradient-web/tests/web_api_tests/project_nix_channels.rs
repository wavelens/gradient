/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use axum::http::StatusCode;
use axum_test::TestServer;
use gradient_entity::{project, role};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::project_id;
use gradient_fixtures::rows;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::SessionId;
use gradient_types::events::audit::Action;
use gradient_types::permissions::is_builtin_role;
use serde_json::{Value, json};

const URL: &str = "/api/v1/projects/test-project/nix-channels";
const PROJECT_URL: &str = "/api/v1/projects/test-project";

struct TestSetup {
    db: TestDatabase,
    server: TestServer,
    auth: String,
}

async fn create_test_database_with_project_nix_channels_and_start_web_test_server(
    member_role: role::Model,
    managed: bool,
    enable_nix_channels: bool,
) -> TestSetup {
    let db = TestDatabase::create().await;
    let conn = db.connection();
    let session = SessionId::now_v7();
    gradient_db::rows::insert::<gradient_entity::user::Entity, _>(&conn, rows::user())
        .await
        .unwrap();
    gradient_db::rows::insert::<gradient_entity::session::Entity, _>(
        &conn,
        rows::live_session(session),
    )
    .await
    .unwrap();
    gradient_db::rows::insert::<project::Entity, _>(
        &conn,
        project::Model {
            managed,
            enable_nix_channels,
            ..rows::project()
        },
    )
    .await
    .unwrap();
    let mut roles = vec![rows::admin_role(), rows::write_role(), rows::view_role()];
    if !is_builtin_role(member_role.id) {
        roles.push(member_role.clone());
    }
    for role in roles {
        gradient_db::rows::insert::<role::Entity, _>(&conn, role)
            .await
            .unwrap();
    }
    gradient_db::rows::insert::<gradient_entity::project_user::Entity, _>(
        &conn,
        rows::project_member(member_role.id),
    )
    .await
    .unwrap();

    let server = TestState::new()
        .web_db(conn.clone())
        .worker_db(conn)
        .server();
    TestSetup {
        db,
        server,
        auth: bearer(session),
    }
}

async fn audit_events(s: &TestSetup) -> Vec<String> {
    s.db.rows::<gradient_entity::audit_log::Entity>()
        .await
        .into_iter()
        .map(|row| row.event)
        .filter(|event| event.starts_with("project.nix_channel."))
        .collect()
}

#[tokio::test]
async fn hosts_for_git_credentials_need_bare_host_names_and_the_ssh_key_permission() {
    let s = create_test_database_with_project_nix_channels_and_start_web_test_server(
        rows::admin_role(),
        false,
        false,
    )
    .await;
    let patch = async |hosts: Value| {
        s.server
            .patch(PROJECT_URL)
            .add_header("authorization", s.auth.clone())
            .json(&json!({ "git_credential_hosts": hosts }))
            .await
    };

    patch(json!(["GitHub.com", "git.example:8443", "github.com"]))
        .await
        .assert_status_ok();
    patch(json!(["https://github.com/acme"]))
        .await
        .assert_status_bad_request();
    let listed_hosts = async || {
        let project: Value = s
            .server
            .get(PROJECT_URL)
            .add_header("authorization", s.auth.clone())
            .await
            .json();
        project["message"]["git_credential_hosts"].clone()
    };
    let replaced = listed_hosts().await;
    patch(json!([])).await.assert_status_ok();
    let emptied = listed_hosts().await;
    patch(Value::Null).await.assert_status_ok();
    let reset = listed_hosts().await;
    let mut settings_only = rows::view_role();
    settings_only.id = gradient_types::ids::RoleId::now_v7();
    settings_only.name = "settings".into();
    settings_only.permission = gradient_web::permissions::Permission::ManageProjectSettings.bit()
        | gradient_web::permissions::Permission::ViewProject.bit();
    let without_ssh_key = create_test_database_with_project_nix_channels_and_start_web_test_server(
        settings_only,
        false,
        false,
    )
    .await;
    let refused = without_ssh_key
        .server
        .patch(PROJECT_URL)
        .add_header("authorization", without_ssh_key.auth.clone())
        .json(&json!({ "git_credential_hosts": ["github.com"] }))
        .await;

    assert_eq!(replaced, json!(["git.example:8443", "github.com"]));
    assert_eq!(emptied, json!([]));
    assert_eq!(reset, Value::Null);
    refused.assert_status_forbidden();
    s.db.finish().await;
    without_ssh_key.db.finish().await;
}

#[tokio::test]
async fn channel_writes_are_refused_while_the_project_setting_is_off() {
    let s = create_test_database_with_project_nix_channels_and_start_web_test_server(
        rows::admin_role(),
        false,
        false,
    )
    .await;

    s.server
        .post(URL)
        .add_header("authorization", s.auth.clone())
        .json(&json!({ "name": "nixpkgs", "url": "https://channels.nixos.org/nixos-unstable" }))
        .await
        .assert_status(StatusCode::CONFLICT);
    gradient_db::project_nix_channels::insert(
        &s.db.connection(),
        project_id(),
        "kept",
        "https://example.com/kept",
        None,
    )
    .await
    .unwrap();
    s.server
        .patch(&format!("{URL}/kept"))
        .add_header("authorization", s.auth.clone())
        .json(&json!({ "url": "https://example.com/other" }))
        .await
        .assert_status(StatusCode::CONFLICT);
    s.server
        .delete(&format!("{URL}/kept"))
        .add_header("authorization", s.auth.clone())
        .await
        .assert_status(StatusCode::CONFLICT);

    let listed = s
        .server
        .get(URL)
        .add_header("authorization", s.auth.clone())
        .await;
    listed.assert_status_ok();
    let body: Value = listed.json();
    assert_eq!(body["message"][0]["url"], "https://example.com/kept");
    assert!(audit_events(&s).await.is_empty());
    s.db.finish().await;
}

#[tokio::test]
async fn turning_the_setting_on_allows_add_change_and_delete_with_audit_entries() {
    let s = create_test_database_with_project_nix_channels_and_start_web_test_server(
        rows::admin_role(),
        false,
        false,
    )
    .await;
    let patched = s
        .server
        .patch(PROJECT_URL)
        .add_header("authorization", s.auth.clone())
        .json(&json!({ "enable_nix_channels": true }))
        .await;
    patched.assert_status_ok();

    let added = s
        .server
        .post(URL)
        .add_header("authorization", s.auth.clone())
        .json(&json!({ "name": "nixpkgs", "url": " https://example.com " }))
        .await;
    added.assert_status_ok();
    let added: Value = added.json();
    s.server
        .post(URL)
        .add_header("authorization", s.auth.clone())
        .json(&json!({ "name": "nixpkgs", "url": "https://example.com/again" }))
        .await
        .assert_status_failure();
    let changed = s
        .server
        .patch(&format!("{URL}/nixpkgs"))
        .add_header("authorization", s.auth.clone())
        .json(&json!({ "url": "https://example.com/nixos.tar.gz" }))
        .await;
    changed.assert_status_ok();
    let changed: Value = changed.json();
    s.server
        .delete(&format!("{URL}/nixpkgs"))
        .add_header("authorization", s.auth.clone())
        .await
        .assert_status_ok();

    let project: Value = s
        .server
        .get(PROJECT_URL)
        .add_header("authorization", s.auth.clone())
        .await
        .json();
    assert_eq!(project["message"]["enable_nix_channels"], true);
    assert_eq!(added["message"]["url"], "https://example.com");
    assert_eq!(
        added["message"]["tarball_url"],
        "https://example.com/nixexprs.tar.xz"
    );
    assert_eq!(added["message"]["created_by"], rows::user().username);
    assert_eq!(
        changed["message"]["tarball_url"],
        "https://example.com/nixos.tar.gz"
    );
    assert!(
        gradient_db::project_nix_channels::list(&s.db.connection(), project_id())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        audit_events(&s).await,
        [
            Action::ProjectNixChannelCreated.name(),
            Action::ProjectNixChannelUpdate.name(),
            Action::ProjectNixChannelDelete.name()
        ]
    );
    s.db.finish().await;
}

#[tokio::test]
async fn bad_names_credentials_and_private_hosts_are_refused() {
    let s = create_test_database_with_project_nix_channels_and_start_web_test_server(
        rows::admin_role(),
        false,
        true,
    )
    .await;

    for (name, url) in [
        ("self", "https://example.com/c"),
        ("1x", "https://example.com/c"),
        ("ok", "https://user:pass@example.com/c"),
        ("ok", "ftp://example.com/c"),
        ("ok", "http://10.0.0.1/c"),
        ("ok", "http://169.254.169.254/c"),
        ("ok", "http://localhost/c"),
    ] {
        s.server
            .post(URL)
            .add_header("authorization", s.auth.clone())
            .json(&json!({ "name": name, "url": url }))
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }

    assert!(
        gradient_db::project_nix_channels::list(&s.db.connection(), project_id())
            .await
            .unwrap()
            .is_empty()
    );
    s.db.finish().await;
}

#[tokio::test]
async fn a_managed_project_refuses_channel_writes() {
    let s = create_test_database_with_project_nix_channels_and_start_web_test_server(
        rows::admin_role(),
        true,
        true,
    )
    .await;

    s.server
        .post(URL)
        .add_header("authorization", s.auth.clone())
        .json(&json!({ "name": "nixpkgs", "url": "https://channels.nixos.org/nixos-unstable" }))
        .await
        .assert_status(StatusCode::FORBIDDEN);
    s.db.finish().await;
}

#[tokio::test]
async fn a_view_member_can_list_but_not_add_channels() {
    let s = create_test_database_with_project_nix_channels_and_start_web_test_server(
        rows::view_role(),
        false,
        true,
    )
    .await;

    s.server
        .get(URL)
        .add_header("authorization", s.auth.clone())
        .await
        .assert_status_ok();
    s.server
        .post(URL)
        .add_header("authorization", s.auth.clone())
        .json(&json!({ "name": "nixpkgs", "url": "https://channels.nixos.org/nixos-unstable" }))
        .await
        .assert_status(StatusCode::FORBIDDEN);
    s.db.finish().await;
}
