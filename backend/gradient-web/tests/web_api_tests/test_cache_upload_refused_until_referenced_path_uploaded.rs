/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use axum::http::StatusCode;
use axum_test::TestServer;
use axum_test::multipart::{MultipartForm, Part};
use gradient_entity::ids::*;
use gradient_entity::{cache_user, session};
use gradient_fixtures::rows::{cache_member_in, live_session};
use gradient_fixtures::shape::shape;
use gradient_graph::Graph;
use gradient_storage::NarStore;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::consts::BASE_CACHE_ROLE_ADMIN_ID;
use sha2::Digest as _;
use tempfile::TempDir;

const LIBRARY: &str = "1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f-library";
const PROGRAM: &str = "1g1g1g1g1g1g1g1g1g1g1g1g1g1g1g1g-program";

async fn upload_statuses(isolate_projects: bool) -> [StatusCode; 3] {
    let cache = CacheId::now_v7();
    let db = shape()
        .evaluation(EvaluationId::now_v7())
        .into_cache(cache)
        .into_database()
        .await;
    let conn = db.connection();
    gradient_db::rows::insert::<cache_user::Entity, _>(
        &conn,
        cache_member_in(cache, BASE_CACHE_ROLE_ADMIN_ID),
    )
    .await
    .expect("the cache admin is written");
    let session_id = SessionId::now_v7();
    gradient_db::rows::insert::<session::Entity, _>(&conn, live_session(session_id))
        .await
        .expect("the session is written");

    let nar_dir = TempDir::new().expect("a NAR directory");
    let base_dir = TempDir::new().expect("a staging directory");
    let base_dir_path = base_dir.path().to_path_buf();
    let graph = Graph::new();
    let state = TestState::new()
        .web_db(conn.clone())
        .worker_db(conn.clone())
        .cache_db(conn)
        .nar_storage(NarStore::local(nar_dir.path()).expect("a local NAR store"))
        .graph(Arc::clone(&graph))
        .config(move |config| {
            config.server.base_dir = base_dir_path;
            config.trust.isolate_projects = isolate_projects;
        })
        .build();
    graph
        .spawn(state.db(), None, None)
        .await
        .expect("the graph writer starts");
    let server = TestServer::new(gradient_web::create_router(state).expect("the router builds"));

    let upload = async |path: &str, nar: &[u8], references: &[&str]| {
        let compressed = zstd::encode_all(nar, 3).expect("the NAR compresses");
        let narinfo = serde_json::json!({
            "store_path": format!("/nix/store/{path}"),
            "file_hash": gradient_storage::file_hash_sri(&compressed),
            "file_size": compressed.len(),
            "nar_size": nar.len(),
            "nar_hash": format!("sha256:{}", hex::encode(sha2::Sha256::digest(nar))),
            "references": references,
        });
        let response = server
            .post(&format!(
                "/api/v1/caches/cache-{}/nars",
                cache.into_inner().simple()
            ))
            .add_header("authorization", bearer(session_id))
            .multipart(
                MultipartForm::new()
                    .add_part("narinfo", Part::text(narinfo.to_string()))
                    .add_part("nar", Part::bytes(compressed)),
            )
            .await;
        if response.status_code() == StatusCode::CONFLICT {
            assert!(response.text().contains(LIBRARY), "{}", response.text());
        }
        response.status_code()
    };
    let program = format!("program that loads /nix/store/{LIBRARY} from /nix/store/{PROGRAM}");
    let statuses = [
        upload(PROGRAM, program.as_bytes(), &[LIBRARY, PROGRAM]).await,
        upload(LIBRARY, b"library", &[]).await,
        upload(PROGRAM, program.as_bytes(), &[LIBRARY, PROGRAM]).await,
    ];
    drop(server);
    db.finish().await;
    statuses
}

#[tokio::test]
async fn test_cache_upload_refused_until_referenced_path_uploaded() {
    assert_eq!(
        (upload_statuses(true).await, upload_statuses(false).await),
        (
            [
                StatusCode::CONFLICT,
                StatusCode::CREATED,
                StatusCode::CREATED
            ],
            [StatusCode::CREATED; 3],
        )
    );
}
