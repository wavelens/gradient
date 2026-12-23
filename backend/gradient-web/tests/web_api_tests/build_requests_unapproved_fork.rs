/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::build_requests_dispatch::{JOB_TOKEN, job_token_auth};
use axum::http::StatusCode;
use gradient_entity::build_request_blob;
use gradient_entity::ids::*;
use gradient_fixtures::rows::{project, project_member, upload_session, write_role};
use gradient_test_support::web::make_test_server;
use gradient_types::consts::BASE_ROLE_WRITE_ID;
use sea_orm::MockDatabase;
use serde_json::{Value, json};

const REV: &str = "9c1a2b3c4d5e6f708192a3b4c5d6e7f809a1b2c3";
const REPO: &str = "https://example.com/org/repo.git";

fn job_db(allowed: bool) -> MockDatabase {
    job_token_auth(allowed)
        .append_query_results([vec![project()]])
        .append_query_results([vec![project_member(BASE_ROLE_WRITE_ID)]])
        .append_query_results([vec![write_role()]])
}

async fn post(db: MockDatabase, url: &str, body: Value) -> axum_test::TestResponse {
    make_test_server(db.into_connection())
        .post(url)
        .add_header("authorization", JOB_TOKEN)
        .json(&body)
        .await
}

#[tokio::test]
async fn a_url_build_without_a_commit_hash_is_refused() {
    let res = post(
        job_db(false),
        "/api/v1/build-requests/url",
        json!({"project": "test-project", "url": REPO, "ref": "main"}),
    )
    .await;

    res.assert_status(StatusCode::FORBIDDEN);
    let body: Value = res.json();
    assert!(
        body["message"].as_str().unwrap().contains("rev"),
        "unexpected message: {}",
        body["message"]
    );
}

#[tokio::test]
async fn a_store_path_as_flake_input_is_refused_only_without_approval() {
    let body = json!({
        "project": "test-project",
        "url": REPO,
        "rev": REV,
        "input_overrides": [{
            "input_name": "nixpkgs",
            "url": "path:/nix/store/1b9p07z77phvv2hf6gm9f28syp39f1ag-source",
        }],
    });

    let refused = post(job_db(false), "/api/v1/build-requests/url", body.clone()).await;
    refused.assert_status(StatusCode::FORBIDDEN);

    let approved = post(job_db(true), "/api/v1/build-requests/url", body).await;
    assert_ne!(approved.status_code(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_manifest_reports_stored_files_only_to_approved_jobs() {
    let hash = "aa".repeat(32);
    for (allowed, missing) in [(false, json!([hash])), (true, json!([]))] {
        let stored = build_request_blob::Model {
            project: project().id,
            hash: vec![0xaa; 32],
            ..Default::default()
        };
        let db = job_db(allowed)
            .append_query_results([vec![stored]])
            .append_query_results([vec![upload_session(
                UploadSessionId::now_v7(),
                vec![],
                false,
                false,
            )]]);

        let res = post(
            db,
            "/api/v1/build-requests/manifest",
            json!({
                "project": "test-project",
                "files": [{"path": "flake.nix", "hash": hash, "size": 1}],
            }),
        )
        .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(body["message"]["missing"], missing, "approved: {allowed}");
    }
}
