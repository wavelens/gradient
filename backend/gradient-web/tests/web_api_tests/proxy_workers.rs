/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::sync::Arc;

use axum::http::StatusCode;
use axum_test::{TestResponse, TestServer};
use chrono::Duration;
use gradient_entity::ids::*;
use gradient_entity::{
    audit_log, project, project_user, proxy_added_workers, role, session, team, team_project,
    team_user, team_worker, user, worker_connection, worker_registration, worker_sample,
};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::{project_id, team_id};
use gradient_fixtures::{rows, test_date};
use gradient_pool::ProjectAccess;
use gradient_scheduler::{ConnectionFacts, Scheduler};
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::TeamRole;
use gradient_types::consts::BASE_ROLE_ADMIN_ID;
use gradient_wire::types::{GradientCapabilities, VmKind};
use sea_orm::sea_query::Expr;
use sea_orm::{DatabaseConnection, EntityTrait, IntoActiveModel};
use serde_json::{Value, json};
use tokio::sync::mpsc::unbounded_channel;

const PROJECT_PROXY: &str = "project-proxy";
const PROJECT_VM: &str = "project-vm";
const SHARED_PROXY: &str = "shared-proxy";
const SHARED_VM: &str = "shared-vm";
const TEAM_PROXY: &str = "team-proxy";
const TEAM_VM: &str = "team-vm";
const OTHER_TEAM_PROXY: &str = "other-team-proxy";
const OTHER_TEAM_VM: &str = "other-team-vm";

struct ProxyWorkerTestSetup {
    db: TestDatabase,
    server: TestServer,
    scheduler: Arc<Scheduler>,
    auth: String,
    other_project: ProjectId,
}

async fn insert<E>(db: &DatabaseConnection, row: E::Model)
where
    E: EntityTrait,
    E::Model: IntoActiveModel<E::ActiveModel>,
    E::ActiveModel: sea_orm::ActiveModelBehavior + Send,
{
    gradient_db::rows::insert::<E, _>(db, row)
        .await
        .expect("the row is written");
}

fn display_name(worker_id: &str) -> String {
    format!("Name of {worker_id}")
}

async fn register_worker_in_project(
    db: &DatabaseConnection,
    project: ProjectId,
    worker_id: &str,
    enable_eval: bool,
) {
    insert::<worker_registration::Entity>(
        db,
        worker_registration::Model {
            peer_id: project,
            worker_id: worker_id.into(),
            display_name: display_name(worker_id),
            can_manage_workers: true,
            max_added_workers: 50,
            created_by: None,
            created_at: test_date(),
            ..rows::worker_registration(true, enable_eval)
        },
    )
    .await;
}

async fn add_team_worker(db: &DatabaseConnection, team: TeamId, worker_id: &str) {
    insert::<team_worker::Entity>(
        db,
        team_worker::Model {
            id: TeamWorkerId::now_v7(),
            team,
            worker_id: worker_id.into(),
            token_hash: "hash".into(),
            display_name: display_name(worker_id),
            active: true,
            enable_build: true,
            can_manage_workers: true,
            max_added_workers: 50,
            created_at: test_date(),
            ..Default::default()
        },
    )
    .await;
}

async fn store_proxy_added_workers(db: &DatabaseConnection, workers: &[(&str, &str)]) {
    for (worker_id, proxy_worker_id) in workers {
        insert::<proxy_added_workers::Entity>(
            db,
            proxy_added_workers::Model {
                worker_id: (*worker_id).into(),
                proxy_worker_id: (*proxy_worker_id).into(),
                display_name: display_name(worker_id),
                sign_in_token_hash: None,
                proxy_proof: json!({ "proven_peer_token_hashes": [], "dialed": null }),
                added_at: test_date(),
            },
        )
        .await;
    }
}

async fn store_closed_connection_with_sample(
    db: &DatabaseConnection,
    worker_id: &str,
    proxy_worker_id: &str,
    minute: i64,
) {
    let connected_at = test_date() + Duration::minutes(minute);
    insert::<worker_connection::Entity>(
        db,
        worker_connection::Model {
            id: WorkerConnectionId::now_v7(),
            worker_id: worker_id.into(),
            connected_at,
            disconnected_at: Some(connected_at + Duration::minutes(2)),
            capabilities: json!({}),
            proxy_worker_id: Some(proxy_worker_id.into()),
            display_name: Some(display_name(worker_id)),
            ..Default::default()
        },
    )
    .await;
    insert::<worker_sample::Entity>(
        db,
        worker_sample::Model {
            id: WorkerSampleId::now_v7(),
            worker_id: worker_id.into(),
            at: connected_at + Duration::minutes(1),
            cpu_usage_pct: Some(minute as f32),
            capabilities: json!({}),
            ..Default::default()
        },
    )
    .await;
}

fn find_worker_entry<'a>(workers: &'a Value, worker_id: &str) -> Option<&'a Value> {
    workers
        .as_array()
        .expect("the endpoint returns a list")
        .iter()
        .find(|worker| worker["worker_id"] == worker_id || worker["id"] == worker_id)
}

fn via(proxy_worker_id: &str) -> Value {
    json!({ "worker_id": proxy_worker_id, "display_name": display_name(proxy_worker_id) })
}

impl ProxyWorkerTestSetup {
    async fn create(superuser: bool) -> Self {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let session_id = SessionId::now_v7();
        let other_project = ProjectId::now_v7();
        let other_team = TeamId::now_v7();
        insert::<user::Entity>(
            &conn,
            user::Model {
                superuser,
                ..rows::user()
            },
        )
        .await;
        insert::<session::Entity>(&conn, rows::live_session(session_id)).await;
        insert::<role::Entity>(&conn, rows::admin_role()).await;
        insert::<project::Entity>(&conn, rows::project()).await;
        insert::<project_user::Entity>(&conn, rows::project_member(BASE_ROLE_ADMIN_ID)).await;
        insert::<project::Entity>(&conn, rows::project_with_id(other_project, "other-project"))
            .await;
        insert::<team::Entity>(&conn, rows::team()).await;
        insert::<team_user::Entity>(&conn, rows::team_member(TeamRole::Admin)).await;
        insert::<team::Entity>(
            &conn,
            team::Model {
                id: other_team,
                name: "other-team".into(),
                display_name: "Other Team".into(),
                ..rows::team()
            },
        )
        .await;
        insert::<team_project::Entity>(
            &conn,
            team_project::Model {
                id: TeamProjectId::now_v7(),
                team: team_id(),
                project: project_id(),
                role: None,
                includes_users: false,
                includes_workers: true,
                grant_source: gradient_types::TeamGrantSource::Manual,
                created_at: test_date(),
            },
        )
        .await;

        register_worker_in_project(&conn, project_id(), PROJECT_PROXY, true).await;
        register_worker_in_project(&conn, project_id(), SHARED_PROXY, false).await;
        register_worker_in_project(&conn, other_project, SHARED_PROXY, false).await;
        add_team_worker(&conn, team_id(), TEAM_PROXY).await;
        add_team_worker(&conn, other_team, OTHER_TEAM_PROXY).await;
        store_proxy_added_workers(
            &conn,
            &[
                (PROJECT_VM, PROJECT_PROXY),
                (SHARED_VM, SHARED_PROXY),
                (TEAM_VM, TEAM_PROXY),
                (OTHER_TEAM_VM, OTHER_TEAM_PROXY),
            ],
        )
        .await;

        let state = TestState::new()
            .web_db(conn.clone())
            .worker_db(conn.clone())
            .cache_db(conn)
            .build();
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler.spawn_core(None).await.expect("scheduler core");
        let router = gradient_web::create_router_with_scheduler(
            state,
            Arc::clone(&scheduler),
            gradient_proto::SessionsHandle::new(),
            Arc::new(gradient_wire::ProtoLimiter::new(256)),
        )
        .expect("router builds");
        Self {
            db,
            server: TestServer::new(router),
            scheduler,
            auth: bearer(session_id),
            other_project,
        }
    }

    async fn connect_worker(&self, worker_id: &str, proxy: Option<&str>, project: ProjectId) {
        self.scheduler
            .register_worker(
                worker_id,
                GradientCapabilities::default(),
                ProjectAccess::OnlyListedProjects(HashSet::from([project])),
                Arc::new(unbounded_channel().0),
                ConnectionFacts {
                    protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
                    proxy_worker_id: proxy.map(Into::into),
                    manages_workers: proxy.is_none(),
                    ..Default::default()
                },
                unbounded_channel().0,
            )
            .await
            .expect("the worker registers");
    }

    async fn set_eval_vm_kind(&self, worker_id: &str) {
        self.scheduler
            .set_vm_kinds(
                worker_id,
                vec![VmKind {
                    architectures: vec!["x86_64-linux".into()],
                    system_features: Vec::new(),
                    capabilities: GradientCapabilities {
                        eval: true,
                        ..Default::default()
                    },
                    cores: 2,
                    ram_mb: 4096,
                    slots: 1,
                    exec: None,
                }],
            )
            .await
            .expect("the VM kinds are stored");
    }

    async fn get(&self, path: &str) -> Value {
        let response = self
            .server
            .get(&format!("/api/v1/{path}"))
            .add_header("authorization", &self.auth)
            .await;
        response.assert_status_ok();
        response.json::<Value>()["message"].clone()
    }

    async fn patch(&self, path: &str, body: Value) -> TestResponse {
        self.server
            .patch(&format!("/api/v1/{path}"))
            .add_header("authorization", &self.auth)
            .json(&body)
            .await
    }

    async fn delete(&self, path: &str) -> TestResponse {
        self.server
            .delete(&format!("/api/v1/{path}"))
            .add_header("authorization", &self.auth)
            .await
    }

    async fn worker(&self, list: &str, worker_id: &str) -> Value {
        let workers = self.get(list).await;
        find_worker_entry(&workers, worker_id)
            .unwrap_or_else(|| panic!("{worker_id} is missing in {list}: {workers}"))
            .clone()
    }
}

fn assert_conflict_names_proxy(response: &TestResponse, proxy_worker_id: &str) {
    response.assert_status(StatusCode::CONFLICT);
    let reason = response.json::<Value>()["message"].to_string();
    assert!(reason.contains(&display_name(proxy_worker_id)), "{reason}");
}

#[tokio::test]
async fn each_list_shows_added_workers_with_via() {
    let setup = ProxyWorkerTestSetup::create(true).await;
    setup
        .connect_worker(PROJECT_VM, Some(PROJECT_PROXY), project_id())
        .await;

    let project_workers = setup.get("projects/test-project/workers").await;
    let position = |worker_id: &str| {
        project_workers
            .as_array()
            .expect("the endpoint returns a list")
            .iter()
            .position(|worker| worker["worker_id"] == worker_id)
            .unwrap_or_else(|| panic!("{worker_id} is missing"))
    };
    assert_eq!(position(PROJECT_VM), position(PROJECT_PROXY) + 1);
    assert_eq!(position(TEAM_VM), position(TEAM_PROXY) + 1);
    assert!(find_worker_entry(&project_workers, OTHER_TEAM_VM).is_none());
    let project_vm = &project_workers[position(PROJECT_VM)];
    assert_eq!(project_vm["via"], via(PROJECT_PROXY));
    assert_eq!(project_vm["display_name"], display_name(PROJECT_VM));
    assert_eq!(project_vm["connected"], true);
    assert_eq!(project_vm["enable_eval"], true);
    assert_eq!(project_vm["can_manage_workers"], false);
    let team_vm = &project_workers[position(TEAM_VM)];
    assert_eq!(team_vm["via"], via(TEAM_PROXY));
    assert_eq!(team_vm["team"], "platform");
    assert!(
        project_workers[position(PROJECT_PROXY)]
            .get("via")
            .is_none()
    );

    let team_workers = setup.get("teams/platform/workers").await;
    let team_vm = find_worker_entry(&team_workers, TEAM_VM).expect("the team lists its worker");
    assert_eq!(team_vm["via"], via(TEAM_PROXY));
    assert_eq!(team_workers.as_array().map(Vec::len), Some(2));

    let team_vm = setup.worker("admin/workers", TEAM_VM).await;
    assert_eq!(team_vm["via"], via(TEAM_PROXY));
    assert_eq!(team_vm["display_name"], display_name(TEAM_VM));
    assert_eq!(team_vm["team"]["name"], "platform");
    assert_eq!(team_vm["projects"][0]["name"], "test-project");
    let shared_vm = setup.worker("admin/workers", SHARED_VM).await;
    assert_eq!(shared_vm["via"], via(SHARED_PROXY));
    assert_eq!(shared_vm["projects"].as_array().map(Vec::len), Some(2));

    let board_vm = setup.worker("board/workers", PROJECT_VM).await;
    assert_eq!(board_vm["name"], display_name(PROJECT_VM));
    assert_eq!(board_vm["via"], via(PROJECT_PROXY));
    setup.db.finish().await;
}

#[tokio::test]
async fn an_added_worker_waiting_to_reconnect_is_listed() {
    let setup = ProxyWorkerTestSetup::create(true).await;
    setup
        .connect_worker(PROJECT_VM, Some(PROJECT_PROXY), project_id())
        .await;
    setup.scheduler.unregister_worker(PROJECT_VM).await;

    for list in ["projects/test-project/workers", "admin/workers"] {
        let worker = setup.worker(list, PROJECT_VM).await;
        assert_eq!(worker["connected"], false, "{list}");
        assert_eq!(worker["via"], via(PROJECT_PROXY), "{list}");
        assert!(worker.get("live").is_none(), "{list}");
    }
    setup.db.finish().await;
}

#[tokio::test]
async fn the_board_hides_via_like_the_worker_name() {
    let setup = ProxyWorkerTestSetup::create(false).await;
    setup
        .connect_worker(PROJECT_VM, Some(PROJECT_PROXY), project_id())
        .await;
    setup
        .connect_worker(OTHER_TEAM_VM, Some(OTHER_TEAM_PROXY), setup.other_project)
        .await;

    let workers = setup.get("board/workers").await;
    assert_eq!(workers.as_array().map(Vec::len), Some(2));
    let visible = find_worker_entry(&workers, PROJECT_VM).expect("a member sees the worker");
    assert_eq!(visible["via"], via(PROJECT_PROXY));
    let hidden = workers
        .as_array()
        .expect("the endpoint returns a list")
        .iter()
        .find(|worker| worker["id"].is_null())
        .expect("the worker of the other project counts without its ID");
    assert_eq!(hidden["name"], Value::Null);
    assert_eq!(hidden["via"], Value::Null);
    setup.db.finish().await;
}

#[tokio::test]
async fn a_project_admin_drains_a_worker_of_a_proxy_only_in_their_project() {
    let setup = ProxyWorkerTestSetup::create(false).await;
    setup
        .connect_worker(PROJECT_VM, Some(PROJECT_PROXY), project_id())
        .await;
    let list = "projects/test-project/workers";

    for draining in [true, false] {
        setup
            .patch(
                &format!("{list}/{PROJECT_VM}"),
                json!({ "draining": draining }),
            )
            .await
            .assert_status_ok();

        let worker = setup.worker(list, PROJECT_VM).await;
        assert_eq!(worker["requested_by_admin"], draining);
        assert_eq!(worker["live"]["draining"], draining);
        let proxy = setup.worker(list, PROJECT_PROXY).await;
        assert_eq!(proxy["requested_by_admin"], false);
    }
    setup.db.finish().await;
}

#[tokio::test]
async fn a_project_admin_cannot_drain_a_worker_of_a_shared_proxy() {
    let setup = ProxyWorkerTestSetup::create(false).await;
    let list = "projects/test-project/workers";

    for (worker_id, proxy) in [(SHARED_VM, SHARED_PROXY), (TEAM_VM, TEAM_PROXY)] {
        let response = setup
            .patch(&format!("{list}/{worker_id}"), json!({ "draining": true }))
            .await;

        assert_conflict_names_proxy(&response, proxy);
        let worker = setup.worker(list, worker_id).await;
        assert_eq!(worker["requested_by_admin"], false);
    }
    setup
        .patch(
            &format!("{list}/{OTHER_TEAM_VM}"),
            json!({ "draining": true }),
        )
        .await
        .assert_status(StatusCode::NOT_FOUND);
    setup.db.finish().await;
}

#[tokio::test]
async fn a_team_admin_drains_an_added_worker_and_cancels_it() {
    let setup = ProxyWorkerTestSetup::create(false).await;
    setup
        .connect_worker(TEAM_VM, Some(TEAM_PROXY), project_id())
        .await;
    let list = "teams/platform/workers";

    for draining in [true, false] {
        setup
            .patch(
                &format!("{list}/{TEAM_VM}"),
                json!({ "draining": draining }),
            )
            .await
            .assert_status_ok();

        let worker = setup.worker(list, TEAM_VM).await;
        assert_eq!(worker["requested_by_admin"], draining);
        assert_eq!(worker["live"]["draining"], draining);
    }

    setup
        .patch(&format!("{list}/{TEAM_PROXY}"), json!({ "draining": true }))
        .await
        .assert_status_ok();
    let worker = setup.worker(list, TEAM_VM).await;
    assert_eq!(worker["requested_by_admin"], false);
    assert_eq!(worker["live"]["draining"], true);
    setup.db.finish().await;
}

#[tokio::test]
async fn a_team_admin_cannot_drain_a_worker_of_another_team() {
    let setup = ProxyWorkerTestSetup::create(false).await;

    for worker_id in [OTHER_TEAM_VM, PROJECT_VM] {
        setup
            .patch(
                &format!("teams/platform/workers/{worker_id}"),
                json!({ "draining": true }),
            )
            .await
            .assert_status(StatusCode::NOT_FOUND);
        assert!(!setup.scheduler.drained_workers.contains(worker_id));
    }
    setup.db.finish().await;
}

#[tokio::test]
async fn an_added_worker_cannot_be_renamed_or_deleted() {
    let setup = ProxyWorkerTestSetup::create(false).await;

    for (list, worker_id, proxy) in [
        ("projects/test-project/workers", PROJECT_VM, PROJECT_PROXY),
        ("teams/platform/workers", TEAM_VM, TEAM_PROXY),
    ] {
        let path = format!("{list}/{worker_id}");
        for body in [
            json!({ "display_name": "New name" }),
            json!({ "draining": true, "active": false }),
        ] {
            assert_conflict_names_proxy(&setup.patch(&path, body).await, proxy);
        }
        assert_conflict_names_proxy(&setup.delete(&path).await, proxy);

        let worker = setup.worker(list, worker_id).await;
        assert_eq!(worker["display_name"], display_name(worker_id));
        assert_eq!(worker["requested_by_admin"], false);
    }
    setup.db.finish().await;
}

#[tokio::test]
async fn metrics_of_an_added_worker_are_readable() {
    let setup = ProxyWorkerTestSetup::create(false).await;
    setup
        .connect_worker(TEAM_VM, Some(TEAM_PROXY), project_id())
        .await;

    let metrics = setup
        .get(&format!("projects/test-project/workers/{TEAM_VM}/metrics"))
        .await;
    assert_eq!(metrics["display_name"], display_name(TEAM_VM));
    assert_eq!(metrics["connections"].as_array().map(Vec::len), Some(1));

    setup
        .server
        .get(&format!(
            "/api/v1/projects/test-project/workers/{OTHER_TEAM_VM}/metrics"
        ))
        .add_header("authorization", &setup.auth)
        .await
        .assert_status(StatusCode::NOT_FOUND);
    setup.db.finish().await;
}

#[tokio::test]
async fn metrics_of_a_removed_added_worker_stay_readable() {
    let setup = ProxyWorkerTestSetup::create(false).await;
    let conn = setup.db.connection();
    store_closed_connection_with_sample(&conn, "removed-vm", PROJECT_PROXY, 0).await;
    store_closed_connection_with_sample(&conn, "foreign-vm", OTHER_TEAM_PROXY, 0).await;

    let metrics = setup
        .get("projects/test-project/workers/removed-vm/metrics")
        .await;
    assert_eq!(metrics["display_name"], display_name("removed-vm"));
    assert_eq!(metrics["connections"].as_array().map(Vec::len), Some(1));
    assert_eq!(metrics["samples"].as_array().map(Vec::len), Some(1));

    setup
        .server
        .get("/api/v1/projects/test-project/workers/foreign-vm/metrics")
        .add_header("authorization", &setup.auth)
        .await
        .assert_status(StatusCode::NOT_FOUND);
    setup.db.finish().await;
}

#[tokio::test]
async fn metrics_of_a_reused_worker_id_hide_the_history_of_other_projects() {
    let setup = ProxyWorkerTestSetup::create(false).await;
    let conn = setup.db.connection();
    store_closed_connection_with_sample(&conn, PROJECT_VM, OTHER_TEAM_PROXY, 0).await;
    store_closed_connection_with_sample(&conn, PROJECT_VM, PROJECT_PROXY, 10).await;

    let metrics = setup
        .get(&format!(
            "projects/test-project/workers/{PROJECT_VM}/metrics"
        ))
        .await;

    assert_eq!(metrics["connections"].as_array().map(Vec::len), Some(1));
    assert_eq!(metrics["samples"].as_array().map(Vec::len), Some(1));
    assert_eq!(metrics["samples"][0]["cpu_usage_pct"], 10.0);
    setup.db.finish().await;
}

#[tokio::test]
async fn an_empty_change_of_an_added_worker_is_not_audited() {
    let setup = ProxyWorkerTestSetup::create(false).await;

    for path in [
        format!("projects/test-project/workers/{PROJECT_VM}"),
        format!("teams/platform/workers/{TEAM_VM}"),
    ] {
        setup.patch(&path, json!({})).await.assert_status_ok();
    }

    let audited = audit_log::Entity::find()
        .all(&setup.db.connection())
        .await
        .expect("the audit log is read");
    assert!(audited.is_empty(), "{audited:?}");
    setup.db.finish().await;
}

#[tokio::test]
async fn the_audit_log_names_the_changed_fields_of_team_workers() {
    let setup = ProxyWorkerTestSetup::create(false).await;
    setup
        .connect_worker(TEAM_VM, Some(TEAM_PROXY), project_id())
        .await;

    for (worker, change) in [
        (TEAM_VM, json!({ "draining": true })),
        (
            TEAM_PROXY,
            json!({ "display_name": "B", "can_manage_workers": false }),
        ),
    ] {
        setup
            .patch(&format!("teams/platform/workers/{worker}"), change)
            .await
            .assert_status_ok();
    }

    let mut audited: Vec<Value> = audit_log::Entity::find()
        .all(&setup.db.connection())
        .await
        .expect("the audit log is read")
        .into_iter()
        .map(|row| row.metadata.expect("the entry has metadata")["fields"].clone())
        .collect();
    audited.sort_by_key(Value::to_string);
    assert_eq!(
        audited,
        [
            json!(["display_name", "can_manage_workers"]),
            json!(["draining"])
        ]
    );
    setup.db.finish().await;
}

#[tokio::test]
async fn the_board_names_a_proxy_without_display_name_by_its_id() {
    let setup = ProxyWorkerTestSetup::create(false).await;
    worker_registration::Entity::update_many()
        .col_expr(worker_registration::Column::DisplayName, Expr::value(""))
        .exec(&setup.db.connection())
        .await
        .expect("the display names are cleared");
    setup
        .connect_worker(PROJECT_VM, Some(PROJECT_PROXY), project_id())
        .await;

    let worker = setup.worker("board/workers", PROJECT_VM).await;

    assert_eq!(
        worker["via"],
        json!({ "worker_id": PROJECT_PROXY, "display_name": PROJECT_PROXY })
    );
    setup.db.finish().await;
}

#[tokio::test]
async fn readiness_ignores_a_drained_proxy() {
    let setup = ProxyWorkerTestSetup::create(false).await;
    setup
        .connect_worker(PROJECT_PROXY, None, project_id())
        .await;
    setup.set_eval_vm_kind(PROJECT_PROXY).await;

    setup.scheduler.mark_worker_draining(PROJECT_PROXY).await;

    let readiness = setup.get("projects/test-project/readiness").await;
    assert_eq!(readiness["workers"]["ready"], false);
    setup.db.finish().await;
}

#[tokio::test]
async fn readiness_counts_vm_kinds() {
    let setup = ProxyWorkerTestSetup::create(false).await;
    setup
        .connect_worker(PROJECT_PROXY, None, project_id())
        .await;

    let readiness = setup.get("projects/test-project/readiness").await;
    assert_eq!(readiness["workers"]["ready"], false);

    setup.set_eval_vm_kind(PROJECT_PROXY).await;

    let readiness = setup.get("projects/test-project/readiness").await;
    assert_eq!(readiness["workers"]["ready"], true);
    setup.db.finish().await;
}
