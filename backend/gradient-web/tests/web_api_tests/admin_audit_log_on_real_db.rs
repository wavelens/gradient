/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum_test::{TestRequest, TestServer};
use gradient_api_types::ManifestResult;
use gradient_entity::dispatched_job::DispatchedJobKind;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::team_user::TeamRole;
use gradient_entity::{dispatched_job, session};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::user_id;
use gradient_fixtures::shape::shape;
use gradient_fixtures::{rows, test_date};
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::consts::{BASE_CACHE_ROLE_ADMIN_ID, BASE_ROLE_ADMIN_ID};
use gradient_types::ids::{CacheId, DispatchedJobId, EvaluationId, SessionId};
use gradient_types::{
    EAuditLog, ECache, ECacheUpstream, ECacheUser, EEvaluation, EProject, EProjectUser, ERole,
    ETeam, ETeamUser, ETeamWorker, EUser, EWorkerRegistration,
};
use sea_orm::EntityTrait;
use serde_json::{Value, json};

struct SignedInAdminTestServer {
    db: TestDatabase,
    server: TestServer,
    auth: String,
}

async fn insert<E>(db: &TestDatabase, row: E::Model)
where
    E: EntityTrait,
    E::Model: sea_orm::IntoActiveModel<E::ActiveModel>,
    E::ActiveModel: sea_orm::ActiveModelBehavior + Send,
{
    gradient_db::rows::insert::<E, _>(&db.connection(), row)
        .await
        .expect("the row is written");
}

impl SignedInAdminTestServer {
    async fn with_empty_database() -> Self {
        let db = TestDatabase::create().await;
        insert::<EUser>(&db, rows::superuser()).await;
        Self::sign_in(db).await
    }

    async fn sign_in(db: TestDatabase) -> Self {
        let session_id = SessionId::now_v7();
        insert::<session::Entity>(&db, rows::live_session(session_id)).await;
        let state = TestState::new()
            .web_db(db.connection())
            .worker_db(db.connection())
            .build();
        state
            .memory
            .pending_credentials
            .store_credentials(
                user_id(),
                ManifestResult {
                    id: 4711,
                    slug: "gradient".into(),
                    html_url: "https://github.com/apps/gradient".into(),
                    pem: "private key".into(),
                    webhook_secret: "webhook secret".into(),
                    client_id: "client".into(),
                    client_secret: "client secret".into(),
                },
            )
            .await;
        Self {
            db,
            server: TestServer::new(gradient_web::create_router(state).expect("router")),
            auth: bearer(session_id),
        }
    }

    async fn send(&self, request: TestRequest) -> Value {
        let response = request.add_header("authorization", self.auth.clone()).await;
        response.assert_status_ok();
        response.json()
    }

    async fn assert_audit_events_with_metadata(self, expected: &[(&str, Value)]) {
        let mut entries = self.db.rows::<EAuditLog>().await;
        entries.sort_by_key(|entry| entry.id);
        let events: Vec<_> = entries.iter().map(|entry| entry.event.as_str()).collect();
        let expected_events: Vec<_> = expected.iter().map(|(event, _)| *event).collect();
        assert_eq!(events, expected_events);
        for (entry, (event, fields)) in entries.iter().zip(expected) {
            assert_eq!(entry.user_id, Some(user_id()), "{event}");
            let metadata = entry.metadata.as_ref().expect("the entry has details");
            for (key, value) in fields.as_object().expect("the fields are an object") {
                assert_eq!(&metadata[key], value, "{key} of {event}");
            }
            assert!(!metadata.to_string().contains("secret"), "{event}");
        }
        self.db.finish().await;
    }
}

#[tokio::test]
async fn draining_the_server_and_its_workers_is_audited() {
    let admin = SignedInAdminTestServer::with_empty_database().await;

    let draining = admin.server.post("/api/v1/admin/draining");
    admin.send(draining.json(&json!({ "enabled": true }))).await;
    let draining = admin.server.post("/api/v1/admin/draining");
    admin
        .send(draining.json(&json!({ "enabled": false })))
        .await;
    let workers = admin.server.patch("/api/v1/admin/workers");
    admin.send(workers.json(&json!({ "draining": true }))).await;

    admin
        .assert_audit_events_with_metadata(&[
            ("instance.draining.change", json!({ "draining": true })),
            ("instance.draining.change", json!({ "draining": false })),
            (
                "instance.worker.draining.change",
                json!({ "all_workers": true, "draining": true }),
            ),
        ])
        .await;
}

#[tokio::test]
async fn reading_the_github_app_credentials_is_audited_without_the_credentials() {
    let admin = SignedInAdminTestServer::with_empty_database().await;

    let credentials = admin.server.post("/api/v1/admin/github-app/credentials");
    admin.send(credentials).await;

    admin
        .assert_audit_events_with_metadata(&[(
            "instance.github_app.credentials.read",
            json!({ "app_id": 4711 }),
        )])
        .await;
}

#[tokio::test]
async fn adding_and_removing_a_project_worker_is_audited() {
    let admin = SignedInAdminTestServer::with_empty_database().await;
    insert::<EProject>(&admin.db, rows::project()).await;
    insert::<ERole>(&admin.db, rows::admin_role()).await;
    insert::<EProjectUser>(&admin.db, rows::project_member(BASE_ROLE_ADMIN_ID)).await;
    let workers = "/api/v1/projects/test-project/workers";

    let register = admin.server.post(workers);
    admin
        .send(register.json(&json!({ "display_name": "Builder" })))
        .await;
    let worker_id = admin.db.rows::<EWorkerRegistration>().await[0]
        .worker_id
        .clone();
    let unregister = admin.server.delete(&format!("{workers}/{worker_id}"));
    admin.send(unregister).await;

    let details = json!({ "worker_id": worker_id, "display_name": "Builder" });
    admin
        .assert_audit_events_with_metadata(&[
            ("project.worker.create", details.clone()),
            ("project.worker.delete", details),
        ])
        .await;
}

#[tokio::test]
async fn adding_and_removing_a_team_worker_is_audited() {
    let admin = SignedInAdminTestServer::with_empty_database().await;
    insert::<ETeam>(&admin.db, rows::team()).await;
    insert::<ETeamUser>(&admin.db, rows::team_member(TeamRole::Admin)).await;
    let workers = format!("/api/v1/teams/{}/workers", rows::team().name);

    let register = admin.server.post(&workers);
    admin
        .send(register.json(&json!({ "display_name": "Builder" })))
        .await;
    let worker_id = admin.db.rows::<ETeamWorker>().await[0].worker_id.clone();
    let unregister = admin.server.delete(&format!("{workers}/{worker_id}"));
    admin.send(unregister).await;

    let details = json!({ "worker_id": worker_id, "team_id": rows::team().id });
    admin
        .assert_audit_events_with_metadata(&[
            ("team.worker.create", details.clone()),
            ("team.worker.delete", details),
        ])
        .await;
}

#[tokio::test]
async fn aborting_a_job_is_audited() {
    let evaluation_id = EvaluationId::now_v7();
    let db = shape()
        .evaluation(evaluation_id)
        .evaluation_status(EvaluationStatus::EvaluatingDerivation)
        .into_database()
        .await;
    db.execute("UPDATE \"user\" SET superuser = true").await;
    let project = db.rows::<EProject>().await[0].id;
    let job_id = DispatchedJobId::now_v7();
    insert::<dispatched_job::Entity>(
        &db,
        dispatched_job::Model {
            id: job_id,
            kind: DispatchedJobKind::Eval,
            evaluation_id,
            project,
            worker_id: "worker".into(),
            job_id: Some(format!("eval:{evaluation_id}")),
            queued_at: test_date(),
            dispatched_at: test_date(),
            created_at: test_date(),
            score_breakdown: json!({}),
            worker_context: json!({}),
            job_context: json!({}),
            ..Default::default()
        },
    )
    .await;
    let admin = SignedInAdminTestServer::sign_in(db).await;

    let abort = format!("/api/v1/board/jobs/{job_id}/abort");
    admin.send(admin.server.post(&abort)).await;

    assert_eq!(
        admin.db.rows::<EEvaluation>().await[0].status,
        EvaluationStatus::Aborted
    );
    admin
        .assert_audit_events_with_metadata(&[(
            "instance.job.abort",
            json!({ "dispatched_job_id": job_id, "evaluation_id": evaluation_id }),
        )])
        .await;
}

#[tokio::test]
async fn adding_changing_and_removing_an_upstream_cache_is_audited() {
    let admin = SignedInAdminTestServer::with_empty_database().await;
    let [main, upstream] = [CacheId::now_v7(), CacheId::now_v7()];
    for (id, name) in [(main, "main"), (upstream, "upstream")] {
        insert::<ECache>(&admin.db, rows::cache_with_id(id, name, user_id())).await;
        insert::<ECacheUser>(
            &admin.db,
            rows::cache_member_in(id, BASE_CACHE_ROLE_ADMIN_ID),
        )
        .await;
    }
    let upstreams = "/api/v1/caches/main/upstream-caches";

    let add = admin.server.put(upstreams);
    admin
        .send(add.json(&json!({ "type": "internal", "cache_name": "upstream" })))
        .await;
    let id = admin.db.rows::<ECacheUpstream>().await[0].id;
    let change = admin.server.patch(&format!("{upstreams}/{id}"));
    admin.send(change.json(&json!({ "active": false }))).await;
    let remove = admin.server.delete(&format!("{upstreams}/{id}"));
    admin.send(remove).await;

    let details = |active: bool| json!({ "upstream_cache_id": id, "cache_id": upstream, "host": null, "active": active });
    admin
        .assert_audit_events_with_metadata(&[
            ("cache.upstream_cache.create", details(true)),
            ("cache.upstream_cache.update", details(false)),
            ("cache.upstream_cache.delete", details(false)),
        ])
        .await;
}
