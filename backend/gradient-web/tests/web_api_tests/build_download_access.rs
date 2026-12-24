/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use chrono::{Duration, Utc};
use gradient_entity::ids::*;
use gradient_fixtures::ids::{project_id, task_id, user_id};
use gradient_fixtures::mock::mock_db;
use gradient_fixtures::rows::{eval_at, live_session, project, user, view_role};
use gradient_test_support::state::TEST_JWT_SECRET;
use gradient_test_support::web::{make_test_server, make_token};
use jsonwebtoken::{EncodingKey, Header, encode};
use sea_orm::MockDatabase;
use serde_json::Value;
use uuid::Uuid;

fn build_job_id() -> BuildJobId {
    BuildJobId::new(Uuid::from_u128(0xb1))
}
fn derivation_id() -> DerivationId {
    DerivationId::new(Uuid::from_u128(0xd1))
}
fn shared_build_id() -> DerivationBuildId {
    DerivationBuildId::new(Uuid::from_u128(0xa1))
}
fn eval_id() -> EvaluationId {
    EvaluationId::new(Uuid::from_u128(0xe1))
}
fn other_eval_id() -> EvaluationId {
    EvaluationId::new(Uuid::from_u128(0xe2))
}
fn other_project_id() -> ProjectId {
    ProjectId::new(Uuid::from_u128(0x92))
}

fn download_url(token: Option<&str>) -> String {
    let base = format!("/api/v1/builds/{}/download/image.iso", build_job_id());
    match token {
        Some(t) => format!("{base}?token={t}"),
        None => base,
    }
}

fn build_job(id: BuildJobId, evaluation: EvaluationId) -> gradient_entity::build_job::Model {
    gradient_entity::build_job::Model {
        id,
        evaluation,
        derivation: derivation_id(),
        derivation_build: shared_build_id(),
        ..Default::default()
    }
}

fn shared_build() -> gradient_entity::derivation_build::Model {
    gradient_entity::derivation_build::Model {
        id: shared_build_id(),
        derivation: derivation_id(),
        ..Default::default()
    }
}

fn task(id: TaskId, project: ProjectId) -> gradient_entity::task::Model {
    gradient_entity::task::Model {
        id,
        project,
        sign_outputs: true,
        ..Default::default()
    }
}

fn with_private_build(db: MockDatabase) -> MockDatabase {
    db.append_query_results([vec![build_job(build_job_id(), eval_id())]])
        .append_query_results([vec![shared_build()]])
        .append_query_results([vec![eval_at(eval_id(), 0)]])
        .append_query_results([vec![task(task_id(), project_id())]])
        .append_query_results([vec![project()]])
}

fn with_session(db: MockDatabase, session: SessionId) -> MockDatabase {
    db.append_query_results([vec![live_session(session)]])
        .append_query_results([vec![live_session(session)]])
        .append_query_results([vec![user()]])
}

fn with_token_creator_in_project(db: MockDatabase) -> MockDatabase {
    with_private_build(db.append_query_results([vec![user()]]))
        .append_query_results([vec![gradient_entity::project_user::Model {
            id: ProjectUserId::new(Uuid::from_u128(0x51)),
            project: project_id(),
            user: user_id(),
            role: gradient_types::consts::BASE_ROLE_VIEW_ID,
        }]])
        .append_query_results([vec![view_role()]])
}

fn no_outputs(db: MockDatabase) -> MockDatabase {
    db.append_query_results([Vec::<gradient_entity::derivation_output::Model>::new()])
}

fn download_token(derivation: DerivationId, evaluation: EvaluationId) -> String {
    download_token_with_superuser_rights(derivation, evaluation, false)
}

fn download_token_with_superuser_rights(
    derivation: DerivationId,
    evaluation: EvaluationId,
    can_use_superuser: bool,
) -> String {
    let now = Utc::now();
    let claims = serde_json::json!({
        "iat": now.timestamp(),
        "exp": (now + Duration::hours(1)).timestamp(),
        "derivation": derivation,
        "evaluation": evaluation,
        "user_id": user_id(),
        "can_use_superuser": can_use_superuser,
    });
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(TEST_JWT_SECRET.as_bytes()).unwrap(),
    )
    .unwrap()
}

fn message(res: &axum_test::TestResponse) -> String {
    let body: Value = res.json();
    body["message"].as_str().unwrap_or_default().to_owned()
}

#[tokio::test]
async fn a_member_of_a_project_that_built_the_derivation_downloads_without_a_token() {
    let session = SessionId::now_v7();
    let db = with_private_build(with_session(mock_db(), session))
        .append_query_results([Vec::<gradient_entity::project_user::Model>::new()])
        .append_query_results([vec![std::collections::BTreeMap::from([(
            "project",
            sea_orm::Value::from(other_project_id()),
        )])]])
        .append_query_results([vec![gradient_entity::project_user::Model {
            id: ProjectUserId::new(Uuid::from_u128(0x51)),
            project: other_project_id(),
            user: user_id(),
            role: gradient_types::consts::BASE_ROLE_VIEW_ID,
        }]])
        .append_query_results([vec![view_role()]]);
    let server = make_test_server(no_outputs(db).into_connection());

    let res = server
        .get(&download_url(None))
        .add_header("authorization", format!("Bearer {}", make_token(session)))
        .await;

    res.assert_status_not_found();
    assert_eq!(message(&res), "File not found");
}

#[tokio::test]
async fn an_anonymous_caller_without_a_token_is_refused_on_a_private_project() {
    let db = with_private_build(mock_db());
    let server = make_test_server(db.into_connection());

    let res = server.get(&download_url(None)).await;

    res.assert_status_not_found();
    assert_eq!(message(&res), "Build not found");
}

#[tokio::test]
async fn a_token_for_the_derivation_admits_an_anonymous_caller() {
    let db = no_outputs(with_token_creator_in_project(mock_db()));
    let server = make_test_server(db.into_connection());

    let res = server
        .get(&download_url(Some(&download_token(
            derivation_id(),
            eval_id(),
        ))))
        .await;

    res.assert_status_not_found();
    assert_eq!(message(&res), "File not found");
}

#[tokio::test]
async fn a_token_stops_working_when_its_creator_leaves_the_project_or_is_deactivated() {
    let left = with_private_build(mock_db().append_query_results([vec![user()]]))
        .append_query_results([Vec::<gradient_entity::project_user::Model>::new()])
        .append_query_results([Vec::<
            std::collections::BTreeMap<&'static str, sea_orm::Value>,
        >::new()]);
    let deactivated = mock_db().append_query_results([vec![gradient_entity::user::Model {
        active: false,
        ..user()
    }]]);
    for db in [left, deactivated] {
        let server = make_test_server(db.into_connection());

        let res = server
            .get(&download_url(Some(&download_token(
                derivation_id(),
                eval_id(),
            ))))
            .await;

        res.assert_status_not_found();
        assert_eq!(message(&res), "Build not found");
    }
}

#[tokio::test]
async fn a_token_uses_superuser_rights_only_when_its_creator_could_use_them() {
    let superuser = || gradient_entity::user::Model {
        superuser: true,
        ..user()
    };
    let without_rights = with_private_build(mock_db().append_query_results([vec![superuser()]]))
        .append_query_results([Vec::<gradient_entity::project_user::Model>::new()])
        .append_query_results([Vec::<
            std::collections::BTreeMap<&'static str, sea_orm::Value>,
        >::new()]);
    let with_rights = no_outputs(with_private_build(
        mock_db().append_query_results([vec![superuser()]]),
    ));
    for (db, can_use_superuser, expected) in [
        (without_rights, false, "Build not found"),
        (with_rights, true, "File not found"),
    ] {
        let server = make_test_server(db.into_connection());

        let res = server
            .get(&download_url(Some(&download_token_with_superuser_rights(
                derivation_id(),
                eval_id(),
                can_use_superuser,
            ))))
            .await;

        res.assert_status_not_found();
        assert_eq!(message(&res), expected);
    }
}

#[tokio::test]
async fn an_unreadable_token_is_refused_before_any_database_read() {
    let server = make_test_server(mock_db().into_connection());

    let res = server.get(&download_url(Some("no-token"))).await;

    res.assert_status_not_found();
    assert_eq!(message(&res), "Build not found");
}

#[tokio::test]
async fn files_of_a_task_with_signing_off_are_hidden_from_callers_without_a_role() {
    use gradient_fixtures::shape::shape;
    use gradient_test_support::state::TestState;

    let evaluation = EvaluationId::now_v7();
    let drv = format!("{}-image.drv", "a".repeat(32));
    let db = shape()
        .evaluation(evaluation)
        .derivation(&drv)
        .output(&"1".repeat(32))
        .job()
        .into_database()
        .await;
    db.execute(
        "UPDATE project SET public = true; \
         INSERT INTO build_product (id, derivation_output, file_type, subtype, name, path, created_at) \
         SELECT uuidv7(), id, 'file', 'iso', 'image.iso', '/nix/store/x/image.iso', now() \
         FROM derivation_output",
    )
    .await;
    let build = db.job(evaluation, &drv).await.unwrap().id;

    for (sign_outputs, listed) in [(true, 1), (false, 0)] {
        db.execute(&format!("UPDATE task SET sign_outputs = {sign_outputs}"))
            .await;
        let state = TestState::new()
            .web_db(db.connection())
            .worker_db(db.connection())
            .cache_db(db.connection())
            .build();
        let server = axum_test::TestServer::new(gradient_web::create_router(state).unwrap());
        let res = server
            .get(&format!("/api/v1/builds/{build}/downloads"))
            .await;
        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(body["message"].as_array().unwrap().len(), listed);
    }
    db.finish().await;
}

#[tokio::test]
async fn build_download_serves_content_variant_trusted_by_build_project() {
    use gradient_fixtures::store_path_content_variants::{
        FIRST_KEY, SECOND_KEY, SHARED, two_variants_of_one_hash_and_one_untrusted_hash,
    };
    use gradient_test_support::cache_fixture::create_temp_directory_with_one_file_and_get_zstd_compressed_nar;
    use gradient_test_support::state::TestState;

    let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
    readers
        .db
        .execute(&format!(
            "UPDATE project SET public = true WHERE id = '{project_b}'; \
             INSERT INTO derivation_output (id, derivation, name, hash, package, path_known_after_build, created_at) \
             SELECT uuidv7(), derivation, 'download', '{SHARED}', 'shared', false, now() \
             FROM derivation_build WHERE id = '{build_b}'; \
             INSERT INTO build_product (id, derivation_output, file_type, subtype, name, path, created_at) \
             SELECT uuidv7(), id, 'file', 'iso', 'image.iso', '/nix/store/{SHARED}-shared/image.iso', now() \
             FROM derivation_output WHERE name = 'download'",
            project_b = readers.project_b,
            build_b = readers.build_b,
        ))
        .await;
    let build_id_in_project_b = readers
        .db
        .texts(&format!(
            "SELECT id::text FROM build_job WHERE derivation_build = '{}'",
            readers.build_b
        ))
        .await
        .remove(0);
    let state = TestState::new()
        .web_db(readers.db.connection())
        .worker_db(readers.db.connection())
        .cache_db(readers.db.connection())
        .build();
    for (key, contents) in [(FIRST_KEY, b"variant of A"), (SECOND_KEY, b"variant of B")] {
        state
            .nar_storage
            .put(
                key,
                create_temp_directory_with_one_file_and_get_zstd_compressed_nar(
                    "image.iso",
                    contents,
                )
                .await,
            )
            .await
            .unwrap();
    }
    let server = axum_test::TestServer::new(gradient_web::create_router(state).unwrap());

    let res = server
        .get(&format!(
            "/api/v1/builds/{build_id_in_project_b}/download/image.iso"
        ))
        .await;

    res.assert_status_ok();
    assert_eq!(
        res.as_bytes().as_ref(),
        b"variant of B",
        "The build of project B downloads the bytes of the variant that project B trusts"
    );
    drop(server);
    readers.db.finish().await;
}

#[tokio::test]
async fn a_token_for_another_derivation_is_refused() {
    let db = with_token_creator_in_project(mock_db());
    let server = make_test_server(db.into_connection());
    let other = DerivationId::new(Uuid::from_u128(0xd9));

    let res = server
        .get(&download_url(Some(&download_token(other, eval_id()))))
        .await;

    res.assert_status_not_found();
    assert_eq!(message(&res), "Build not found");
}

#[tokio::test]
async fn download_token_from_other_evaluation_for_same_derivation_is_refused() {
    let db = no_outputs(with_token_creator_in_project(mock_db()));
    let server = make_test_server(db.into_connection());

    let res = server
        .get(&download_url(Some(&download_token(
            derivation_id(),
            other_eval_id(),
        ))))
        .await;

    res.assert_status_not_found();
    assert_eq!(message(&res), "Build not found");
}
