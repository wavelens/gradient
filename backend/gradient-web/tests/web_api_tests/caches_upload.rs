/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use axum_test::TestServer;
use axum_test::multipart::{MultipartForm, Part};
use gradient_entity::{cache, cache_user, project_cache};
use gradient_fixtures::rows::{cache, cache_admin_role, cache_member, cache_view_role};
use gradient_test_support::cache_fixture::{FIXTURE_CACHE_NAME, public_cache_empty_nars};
use gradient_test_support::state::TestState;
use gradient_test_support::web::signed_in;
use gradient_types::consts::{BASE_CACHE_ROLE_ADMIN_ID, BASE_CACHE_ROLE_VIEW_ID};
use gradient_web::create_router;
use sea_orm::MockDatabase;
use std::collections::BTreeMap;
use std::sync::Arc;

fn mock_database_and_auth_header_for_signed_in_cache_admin() -> (MockDatabase, String) {
    let (db, auth) = signed_in();
    let db = db
        .append_query_results([vec![cache()]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]]);
    (db, auth)
}

fn count_staged_upload_files(base_dir: &std::path::Path) -> usize {
    ["nar-upload-partial", "upload-chunks"]
        .iter()
        .flat_map(|dir| list_regular_files(&base_dir.join(dir)))
        .count()
}

fn list_regular_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .flat_map(|entry| match entry.path() {
            path if path.is_dir() => list_regular_files(&path),
            path => vec![path],
        })
        .collect()
}

fn mock_single_cell_result(
    column: &str,
    value: sea_orm::Value,
) -> [BTreeMap<String, sea_orm::Value>; 1] {
    [BTreeMap::from([(column.to_owned(), value)])]
}

#[tokio::test]
async fn chunk_upload_rejects_too_long_or_forbidden_store_path_name_with_bad_request_and_no_staging_file()
 {
    let hash = "a".repeat(32);
    for segment in [
        format!("{hash}-{}", "n".repeat(212)),
        format!("{hash}-hello~world"),
    ] {
        let upload_server_base_temp_dir = tempfile::TempDir::new().unwrap();
        let base_dir = upload_server_base_temp_dir.path().to_path_buf();
        let (db, auth) = mock_database_and_auth_header_for_signed_in_cache_admin();
        let server = TestState::new()
            .web_db(db.into_connection())
            .config(move |config| config.server.base_dir = base_dir)
            .server();

        let response = server
            .put(&format!(
                "/api/v1/caches/{}/nars/{segment}/chunk?offset=0",
                cache().name
            ))
            .add_header("authorization", auth)
            .bytes(vec![1u8, 2, 3].into())
            .await;

        response.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(
            count_staged_upload_files(upload_server_base_temp_dir.path()),
            0,
            "{segment}"
        );
    }
}

#[tokio::test]
async fn chunk_upload_uses_store_path_hash_as_staging_name() {
    let hash = "a".repeat(32);
    let longest_valid_chunk_url_path_segment = format!("{hash}-{}", "n".repeat(211));
    for segment in [hash.clone(), longest_valid_chunk_url_path_segment] {
        let upload_server_base_temp_dir = tempfile::TempDir::new().unwrap();
        let base_dir = upload_server_base_temp_dir.path().to_path_buf();
        let (db, auth) = mock_database_and_auth_header_for_signed_in_cache_admin();
        let db = db
            .append_query_results([mock_single_cell_result(
                "replaced_try_id",
                sea_orm::Value::Uuid(None),
            )])
            .into_connection();
        let log = db.clone();
        let server = TestState::new()
            .web_db(db)
            .config(move |config| config.server.base_dir = base_dir)
            .server();

        let response = server
            .put(&format!(
                "/api/v1/caches/{}/nars/{segment}/chunk?offset=0",
                cache().name
            ))
            .add_header("authorization", auth)
            .bytes(vec![1u8, 2, 3].into())
            .await;
        drop(server);

        response.assert_status_ok();
        assert_eq!(
            count_staged_upload_files(upload_server_base_temp_dir.path()),
            1
        );
        let staged_names: Vec<_> =
            gradient_fixtures::mock::all_statements(log.into_transaction_log())
                .into_iter()
                .filter(|statement| statement.sql.contains("INSERT INTO chunked_uploads"))
                .map(|statement| statement.values.unwrap().0[2].clone())
                .collect();
        assert_eq!(staged_names, vec![sea_orm::Value::from(hash.clone())]);
    }
}

const DIRECT_UPLOAD_ROUTES: [&str; 3] = ["nars", "chunk", "finalize"];

fn inactive_cache_row() -> cache::Model {
    cache::Model {
        active: false,
        ..cache()
    }
}

async fn send_direct_nar_upload_request(
    db: MockDatabase,
    auth: String,
    route: &str,
) -> (StatusCode, serde_json::Value) {
    let server = TestState::new().web_db(db.into_connection()).server();
    let cache_path = format!("/api/v1/caches/{}/nars", cache().name);
    let hash = "a".repeat(32);
    let request = match route {
        "nars" => server.post(&cache_path).multipart(
            MultipartForm::new()
                .add_part("narinfo", Part::text("{}"))
                .add_part("nar", Part::bytes(vec![1u8, 2, 3])),
        ),
        "chunk" => server
            .put(&format!("{cache_path}/{hash}/chunk?offset=0"))
            .bytes(vec![1u8, 2, 3].into()),
        _ => server
            .post(&format!("{cache_path}/{hash}/finalize"))
            .json(&serde_json::json!({
                "store_path": format!("/nix/store/{hash}-hello"),
                "file_hash": format!("sha256:{}", "b".repeat(52)),
                "file_size": 3,
                "nar_size": 3,
                "nar_hash": format!("sha256:{}", "c".repeat(52)),
            })),
    };
    let response = request.add_header("authorization", auth).await;
    let body = serde_json::from_slice(response.as_bytes()).unwrap_or_default();
    (response.status_code(), body)
}

#[tokio::test]
async fn write_store_member_gets_cache_disabled_on_direct_upload_routes_when_cache_off() {
    let mut answers = Vec::new();
    for route in DIRECT_UPLOAD_ROUTES {
        let (db, auth) = signed_in();
        let db = db
            .append_query_results([vec![inactive_cache_row()]])
            .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
            .append_query_results([vec![cache_admin_role()]]);

        let (status, body) = send_direct_nar_upload_request(db, auth, route).await;
        answers.push((route, status, body["message"].clone()));
    }

    let expected = DIRECT_UPLOAD_ROUTES
        .map(|route| {
            (
                route,
                StatusCode::BAD_REQUEST,
                serde_json::Value::from("Cache is disabled"),
            )
        })
        .to_vec();
    assert_eq!(answers, expected);
}

#[tokio::test]
async fn disabled_cache_direct_upload_routes_keep_404_for_non_members_and_403_for_members_without_write_store_permission()
 {
    for route in DIRECT_UPLOAD_ROUTES {
        let (db, auth) = signed_in();
        let db = db
            .append_query_results([vec![inactive_cache_row()]])
            .append_query_results([Vec::<cache_user::Model>::new()])
            .append_query_results([Vec::<project_cache::Model>::new()]);
        let (status, body) = send_direct_nar_upload_request(db, auth, route).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{route}: {body}");

        let (db, auth) = signed_in();
        let db = db
            .append_query_results([vec![inactive_cache_row()]])
            .append_query_results([vec![cache_member(BASE_CACHE_ROLE_VIEW_ID)]])
            .append_query_results([vec![cache_view_role()]]);
        let (status, body) = send_direct_nar_upload_request(db, auth, route).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{route}: {body}");
    }
}

#[tokio::test]
async fn cache_admin_can_reactivate_disabled_cache() {
    let (db, auth) = signed_in();
    let db = db
        .append_query_results([vec![inactive_cache_row()]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![cache()]]);
    let server = TestState::new().web_db(db.into_connection()).server();

    let response = server
        .post(&format!("/api/v1/caches/{}/active", cache().name))
        .add_header("authorization", auth)
        .await;

    response.assert_status_ok();
}

#[tokio::test]
async fn cache_upload_free_storage_checks_single_shot_and_finalize_with_10_mib_reserve_and_first_chunk_only_below_10_mib()
 {
    const HEADROOM: i64 = 10 * 1024 * 1024;
    let hash = "a".repeat(32);
    let cache_path = format!("/api/v1/caches/{}/nars", cache().name);
    let narinfo = serde_json::json!({
        "store_path": format!("/nix/store/{hash}-hello"),
        "file_hash": format!("sha256:{}", "b".repeat(52)),
        "file_size": 3,
        "nar_size": 3,
        "nar_hash": format!("sha256:{}", "c".repeat(52)),
    });
    for (route, free, refused) in [
        ("nars", HEADROOM + 2, true),
        ("finalize", HEADROOM + 2, true),
        ("chunk?offset=0", HEADROOM - 1, true),
        ("chunk?offset=0", HEADROOM + 2, false),
        ("chunk?offset=3", HEADROOM - 1, false),
    ] {
        let base = tempfile::TempDir::new().unwrap();
        let base_dir = base.path().to_path_buf();
        let (db, auth) = signed_in();
        let db = db
            .append_query_results([vec![cache::Model {
                max_storage_gb: 1,
                ..cache()
            }]])
            .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
            .append_query_results([vec![cache_admin_role()]]);
        let db = match route {
            "chunk?offset=3" => {
                db.append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()])
            }
            _ => db
                .append_query_results([mock_single_cell_result(
                    "total",
                    sea_orm::Value::BigInt(Some(1024 * 1024 * 1024 - free)),
                )])
                .append_query_results([mock_single_cell_result(
                    "replaced_try_id",
                    sea_orm::Value::Uuid(None),
                )]),
        };
        let server = TestState::new()
            .web_db(db.into_connection())
            .config(move |config| config.server.base_dir = base_dir)
            .server();
        let request = match route {
            "nars" => server.post(&cache_path).multipart(
                MultipartForm::new()
                    .add_part("narinfo", Part::text(narinfo.to_string()))
                    .add_part("nar", Part::bytes(vec![1u8, 2, 3])),
            ),
            "finalize" => server
                .post(&format!("{cache_path}/{hash}/finalize"))
                .json(&narinfo),
            chunk => server
                .put(&format!("{cache_path}/{hash}/{chunk}"))
                .bytes(vec![1u8, 2, 3].into()),
        };

        let response = request.add_header("authorization", auth).await;

        if refused {
            response.assert_status(StatusCode::CONFLICT);
            let body: serde_json::Value = serde_json::from_slice(response.as_bytes()).unwrap();
            assert_eq!(body["code"], "conflict", "{route}: {body}");
            let message = body["message"].as_str().unwrap_or_default();
            assert!(message.contains(&cache().name), "{route}: {message}");
            assert_eq!(count_staged_upload_files(base.path()), 0, "{route}");
        } else {
            response.assert_status_ok();
        }
    }
}

#[tokio::test]
async fn upload_unauthenticated_returns_403() {
    let state = public_cache_empty_nars().await;
    let server = TestServer::new(create_router(Arc::clone(&state)).expect("router"));
    let form = MultipartForm::new()
        .add_part("narinfo", Part::text("{}"))
        .add_part("nar", Part::bytes(vec![1u8, 2, 3]));
    let resp = server
        .post(&format!("/api/v1/caches/{FIXTURE_CACHE_NAME}/nars"))
        .multipart(form)
        .await;
    resp.assert_status(StatusCode::FORBIDDEN);
}
