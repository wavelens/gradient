/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! `MockDatabase` cannot model unique-violation rollbacks. The race between the pre-check SELECT
//! and the INSERT is not provable with mocks.

use gradient_entity::{cache, cache_upstream, ids::*};
use gradient_fixtures::ids::user_id;
use gradient_fixtures::rows::cache_member_in;
use gradient_fixtures::test_date;
use gradient_test_support::state::TestState;
use gradient_test_support::web::{make_test_server, signed_in};
use gradient_types::consts::BASE_CACHE_ROLE_ADMIN_ID;
use sea_orm::MockExecResult;
use serde_json::{Value, json};
use uuid::Uuid;

fn temp_crypt_secret_file() -> String {
    let path = std::env::temp_dir().join(format!("gradient-test-crypt-{}", Uuid::now_v7()));
    std::fs::write(&path, "this-is-a-32-byte-crypt-key!!!!").expect("write temp secret");
    path.to_string_lossy().into_owned()
}

fn cache_row(name: &str) -> cache::Model {
    cache::Model {
        id: CacheId::now_v7(),
        name: name.to_string(),
        active: true,
        display_name: format!("{} display", name),
        priority: 30,
        created_by: Some(user_id()),
        created_at: test_date(),
        ..Default::default()
    }
}

fn cache_upstream_row(cache_id: CacheId) -> cache_upstream::Model {
    cache_upstream::Model {
        id: CacheUpstreamId::now_v7(),
        cache: cache_id,
        display_name: "cache.nixos.org".to_string(),
        mode: gradient_entity::project_cache::CacheSubscriptionMode::ReadOnly,
        kind: cache_upstream::CacheUpstreamKind::Http,
        url: Some("https://cache.nixos.org".to_string()),
        public_key: Some(
            "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".to_string(),
        ),
        ..Default::default()
    }
}

#[tokio::test]
async fn put_cache_returns_already_exists_via_pre_check() {
    let (db, auth) = signed_in();

    let db = db.append_query_results([vec![cache_row("dup")]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .put("/api/v1/caches")
        .add_header("authorization", auth)
        .json(&json!({
            "name": "dup",
            "display_name": "dup",
            "description": "",
            "priority": 30,
            "public": false,
        }))
        .await;

    res.assert_status(axum::http::StatusCode::CONFLICT);
    let body: Value = res.json();
    assert_eq!(body["error"], true);
    assert_eq!(body["code"], "already_exists");
}

#[tokio::test]
async fn put_cache_creates_cache_and_default_upstream() {
    let (db, auth) = signed_in();
    let inserted = cache_row("fresh");
    let cache_id = inserted.id;
    let upstream = cache_upstream_row(inserted.id);
    let creator_admin = cache_member_in(inserted.id, BASE_CACHE_ROLE_ADMIN_ID);

    let db = db
        .append_query_results::<cache::Model, _, _>([Vec::<cache::Model>::new()])
        .append_query_results([Vec::<cache::Model>::new()])
        .append_query_results([vec![inserted]])
        .append_query_results([vec![upstream]])
        .append_query_results([vec![creator_admin]])
        .append_exec_results([
            MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            },
            MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            },
            MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            },
        ]);

    let server = TestState::new()
        .web_db(db.into_connection())
        .cli(|cli| cli.secrets.crypt_file = temp_crypt_secret_file())
        .server();
    let res = server
        .put("/api/v1/caches")
        .add_header("authorization", auth)
        .json(&json!({
            "name": "fresh",
            "display_name": "Fresh",
            "description": "",
            "priority": 30,
            "public": false,
        }))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    assert_eq!(body["message"]["id"], cache_id.to_string());
    assert_eq!(body["message"]["name"], "fresh");
    assert!(
        body["message"]["url"]
            .as_str()
            .unwrap_or_default()
            .ends_with("/caches/fresh")
    );
}
