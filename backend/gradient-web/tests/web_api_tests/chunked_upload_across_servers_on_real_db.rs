/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use axum::http::StatusCode;
use axum_test::multipart::{MultipartForm, Part};
use axum_test::{TestResponse, TestServer};
use gradient_entity::{cache_user, session, user};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_fixtures::shape::shape;
use gradient_graph::Graph;
use gradient_storage::NarStore;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer_for_user;
use gradient_types::SessionId;
use gradient_types::consts::BASE_CACHE_ROLE_ADMIN_ID;
use gradient_types::ids::*;
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use sha2::Digest as _;
use tempfile::TempDir;

const UPLOADED_STORE_PATH_HASH: &str = "0123456789abcdfghijklmnpqrsvwxyz";

struct CacheTestSetup {
    db: TestDatabase,
    servers: [TestServer; 3],
    authorization: String,
    cache: CacheId,
    nar_dir: TempDir,
    _base_dirs: [TempDir; 3],
}

async fn start_three_servers_with_cache_admin() -> CacheTestSetup {
    let cache = CacheId::now_v7();
    let db = shape()
        .evaluation(EvaluationId::now_v7())
        .into_cache(cache)
        .into_database()
        .await;
    let admin = user::Model {
        id: UserId::now_v7(),
        username: "uploader".into(),
        name: "uploader".into(),
        email: "uploader@example.com".into(),
        ..rows::user()
    }
    .into_active_model()
    .insert(&db.connection())
    .await
    .expect("the user is written");
    let session_id = SessionId::now_v7();
    session::Model {
        user_id: admin.id,
        ..rows::live_session(session_id)
    }
    .into_active_model()
    .insert(&db.connection())
    .await
    .expect("the session is written");
    cache_user::Model {
        id: CacheUserId::now_v7(),
        cache,
        user: admin.id,
        role: BASE_CACHE_ROLE_ADMIN_ID,
    }
    .into_active_model()
    .insert(&db.connection())
    .await
    .expect("the cache membership is written");

    let nar_dir = TempDir::new().expect("a NAR directory");
    let base_dirs = [(); 3].map(|()| TempDir::new().expect("a staging directory"));
    let mut servers = Vec::new();
    for base_dir in &base_dirs {
        let base_dir_path = base_dir.path().to_path_buf();
        let graph = Graph::new();
        let state = TestState::new()
            .web_db(db.connection())
            .worker_db(db.connection())
            .cache_db(db.connection())
            .nar_storage(NarStore::local(nar_dir.path()).expect("a local NAR store"))
            .graph(Arc::clone(&graph))
            .config(move |config| config.server.base_dir = base_dir_path)
            .build();
        graph
            .spawn(state.db(), None, None)
            .await
            .expect("the graph writer starts");
        servers.push(TestServer::new(
            gradient_web::create_router(state).expect("the router builds"),
        ));
    }
    CacheTestSetup {
        db,
        servers: servers
            .try_into()
            .unwrap_or_else(|_| panic!("three servers")),
        authorization: bearer_for_user(admin.id, session_id),
        cache,
        nar_dir,
        _base_dirs: base_dirs,
    }
}

fn nar_upload_path(setup: &CacheTestSetup) -> String {
    format!(
        "/api/v1/caches/cache-{}/nars",
        setup.cache.into_inner().simple()
    )
}

async fn send_nar_chunk(setup: &CacheTestSetup, server: usize, offset: u64, chunk: &[u8]) -> u64 {
    let response = setup.servers[server]
        .put(&format!(
            "{}/{UPLOADED_STORE_PATH_HASH}/chunk?offset={offset}",
            nar_upload_path(setup)
        ))
        .add_header("authorization", setup.authorization.clone())
        .bytes(chunk.to_vec().into())
        .await;
    response.assert_status_ok();
    let body: serde_json::Value = response.json();
    body["message"]["received"]
        .as_u64()
        .unwrap_or_else(|| panic!("received count in {body}"))
}

fn example_nar_and_zstd_bytes() -> (Vec<u8>, Vec<u8>) {
    let nar = b"nar uploaded in chunks to separate server instances".to_vec();
    let compressed = zstd::encode_all(nar.as_slice(), 3).expect("the NAR compresses");
    (nar, compressed)
}

fn narinfo_of(nar: &[u8], compressed: &[u8]) -> serde_json::Value {
    serde_json::json!({
        "store_path": format!("/nix/store/{UPLOADED_STORE_PATH_HASH}-chunked"),
        "file_hash": gradient_storage::file_hash_sri(compressed),
        "file_size": compressed.len(),
        "nar_size": nar.len(),
        "nar_hash": format!("sha256:{}", hex::encode(sha2::Sha256::digest(nar))),
        "references": [],
    })
}

async fn send_finalize_request(
    setup: &CacheTestSetup,
    server: usize,
    nar: &[u8],
    compressed: &[u8],
) -> TestResponse {
    setup.servers[server]
        .post(&format!(
            "{}/{UPLOADED_STORE_PATH_HASH}/finalize",
            nar_upload_path(setup)
        ))
        .add_header("authorization", setup.authorization.clone())
        .json(&narinfo_of(nar, compressed))
        .await
}

async fn finalize_nar_upload_on_server(
    setup: &CacheTestSetup,
    server: usize,
    nar: &[u8],
    compressed: &[u8],
) {
    send_finalize_request(setup, server, nar, compressed)
        .await
        .assert_status(StatusCode::CREATED);
}

async fn count_chunked_uploads(setup: &CacheTestSetup) -> usize {
    gradient_db::chunked_upload_queries::get_chunked_upload_try_ids(&setup.db.connection())
        .await
        .expect("the staged uploads are listed")
        .len()
}

fn files_below(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|entry| match entry.path() {
            path if path.is_dir() => files_below(&path),
            path => vec![path],
        })
        .collect()
}

fn count_chunk_files(dir: &std::path::Path) -> usize {
    files_below(dir).len()
}

async fn stop_servers_drop_database(setup: CacheTestSetup) {
    let CacheTestSetup { db, servers, .. } = setup;
    drop(servers);
    db.finish().await;
}

#[tokio::test]
async fn chunks_to_separate_instances_store_nar() {
    let setup = start_three_servers_with_cache_admin().await;
    let (nar, compressed) = example_nar_and_zstd_bytes();
    let (first, second) = compressed.split_at(compressed.len() / 2);

    let received = [
        send_nar_chunk(&setup, 0, 0, first).await,
        send_nar_chunk(&setup, 1, first.len() as u64, second).await,
    ];
    finalize_nar_upload_on_server(&setup, 2, &nar, &compressed).await;

    assert_eq!(received, [first.len() as u64, compressed.len() as u64]);
    assert_eq!(
        (
            count_chunked_uploads(&setup).await,
            count_chunk_files(&setup.nar_dir.path().join("upload-chunks"))
        ),
        (0, 0),
        "staged rows, chunk objects after finalize"
    );
    stop_servers_drop_database(setup).await;
}

#[tokio::test]
async fn duplicate_offset_keeps_first_chunk() {
    let setup = start_three_servers_with_cache_admin().await;
    let (nar, compressed) = example_nar_and_zstd_bytes();
    let (first, second) = compressed.split_at(compressed.len() / 2);
    let offset = first.len() as u64;
    let garbage = vec![0u8; second.len()];

    send_nar_chunk(&setup, 0, 0, first).await;
    let concurrent = tokio::join!(
        send_nar_chunk(&setup, 0, offset, second),
        send_nar_chunk(&setup, 1, offset, second),
    );
    let stale = [
        send_nar_chunk(&setup, 2, offset, &garbage).await,
        send_nar_chunk(&setup, 1, 1, &garbage).await,
    ];
    finalize_nar_upload_on_server(&setup, 2, &nar, &compressed).await;

    let total = compressed.len() as u64;
    assert_eq!(
        (concurrent, stale),
        ((total, total), [total, total]),
        "received of the concurrent and the stale chunks"
    );
    stop_servers_drop_database(setup).await;
}

#[tokio::test]
async fn empty_chunk_after_the_first_one_stores_nothing() {
    let setup = start_three_servers_with_cache_admin().await;
    let (_, compressed) = example_nar_and_zstd_bytes();
    let total = compressed.len() as u64;

    let received = [
        send_nar_chunk(&setup, 0, 0, &compressed).await,
        send_nar_chunk(&setup, 0, total, &[]).await,
        send_nar_chunk(&setup, 1, total, &[]).await,
    ];

    assert_eq!(received, [total; 3]);
    assert_eq!(
        count_chunk_files(&setup.nar_dir.path().join("upload-chunks")),
        1
    );
    stop_servers_drop_database(setup).await;
}

#[tokio::test]
async fn upload_with_ten_thousand_chunks_accepts_no_further_chunk() {
    let setup = start_three_servers_with_cache_admin().await;
    let (_, compressed) = example_nar_and_zstd_bytes();
    let offset = send_nar_chunk(&setup, 0, 0, &compressed).await;
    setup
        .db
        .execute("UPDATE chunked_uploads SET chunk_ids = array_fill(chunk_ids[1], ARRAY[10000])")
        .await;

    setup.servers[0]
        .put(&format!(
            "{}/{UPLOADED_STORE_PATH_HASH}/chunk?offset={offset}",
            nar_upload_path(&setup)
        ))
        .add_header("authorization", setup.authorization.clone())
        .bytes(b"more".to_vec().into())
        .await
        .assert_status(StatusCode::PAYLOAD_TOO_LARGE);
    stop_servers_drop_database(setup).await;
}

#[tokio::test]
async fn upload_in_one_request_replaces_a_stored_object_that_was_cut_off() {
    let setup = start_three_servers_with_cache_admin().await;
    let (nar, compressed) = example_nar_and_zstd_bytes();
    let upload = async || {
        setup.servers[0]
            .post(&nar_upload_path(&setup))
            .add_header("authorization", setup.authorization.clone())
            .multipart(
                MultipartForm::new()
                    .add_part("nar", Part::bytes(compressed.clone()))
                    .add_part(
                        "narinfo",
                        Part::text(narinfo_of(&nar, &compressed).to_string()),
                    ),
            )
            .await
            .assert_status(StatusCode::CREATED);
    };

    upload().await;
    let stored = files_below(setup.nar_dir.path());
    let [object] = stored.as_slice() else {
        panic!("one stored object, found {stored:?}");
    };
    std::fs::write(object, &compressed[..3]).unwrap();
    upload().await;

    assert_eq!(files_below(setup.nar_dir.path()), stored);
    assert_eq!(std::fs::read(object).unwrap(), compressed);
    stop_servers_drop_database(setup).await;
}

#[tokio::test]
async fn a_finalize_request_that_fails_on_the_server_can_be_repeated() {
    let setup = start_three_servers_with_cache_admin().await;
    let (nar, compressed) = example_nar_and_zstd_bytes();
    send_nar_chunk(&setup, 0, 0, &compressed).await;
    let temporary_uploads = setup.nar_dir.path().join("nar-uploads");
    std::fs::write(&temporary_uploads, b"no directory").unwrap();

    let failed = send_finalize_request(&setup, 0, &nar, &compressed).await;
    std::fs::remove_file(&temporary_uploads).unwrap();

    assert_eq!(failed.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    finalize_nar_upload_on_server(&setup, 1, &nar, &compressed).await;
    assert_eq!(count_chunked_uploads(&setup).await, 0);
    assert_eq!(
        count_chunk_files(&setup.nar_dir.path().join("upload-chunks")),
        0
    );
    stop_servers_drop_database(setup).await;
}

#[tokio::test]
async fn a_finalize_request_with_refused_content_deletes_the_upload() {
    let setup = start_three_servers_with_cache_admin().await;
    let (_, compressed) = example_nar_and_zstd_bytes();
    send_nar_chunk(&setup, 0, 0, &compressed).await;

    send_finalize_request(&setup, 0, b"other content", &compressed)
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    assert_eq!(count_chunked_uploads(&setup).await, 0);
    stop_servers_drop_database(setup).await;
}

#[tokio::test]
async fn only_one_of_two_parallel_finalize_requests_reads_the_upload() {
    let setup = start_three_servers_with_cache_admin().await;
    let (nar, compressed) = example_nar_and_zstd_bytes();
    send_nar_chunk(&setup, 0, 0, &compressed).await;

    let (first, second) = tokio::join!(
        send_finalize_request(&setup, 0, &nar, &compressed),
        send_finalize_request(&setup, 1, &nar, &compressed),
    );
    let mut statuses = [first.status_code(), second.status_code()];
    statuses.sort();

    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::BAD_REQUEST]);
    stop_servers_drop_database(setup).await;
}
