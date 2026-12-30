/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use axum::http::StatusCode;
use axum_test::{TestResponse, TestServer};
use gradient_ci::CiContext;
use gradient_db::build_request_task::BUILD_REQUEST_TASK_NAME;
use gradient_db::sbom::release_values::hash_release_dependencies;
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_entity::pending_delivery::PendingDeliveryKind;
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_fixtures::shape::{Shape, shape};
use gradient_pool::ProjectAccess;
use gradient_pool::session_port::SessionSignal;
use gradient_scheduler::{ConnectionFacts, Scheduler};
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::consts::{BASE_ROLE_ADMIN_ID, BASE_ROLE_VIEW_ID};
use gradient_types::permissions::{Permission, mask_from};
use gradient_types::triggers::TriggerConfig;
use gradient_types::*;
use gradient_web::authorization::hash_api_key;
use gradient_wire::SBOM_COLLECTION_SINCE;
use gradient_wire::types::GradientCapabilities;
use sea_orm::{ActiveModelBehavior, EntityTrait, IntoActiveModel};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const GATEWAY: &str = "packages.x86_64-linux.gateway";
const CLI: &str = "packages.x86_64-linux.gateway-cli";
const MAIN: &str = "refs/heads/main";

pub(super) struct TestApp {
    pub(super) db: TestDatabase,
    pub(super) server: TestServer,
    pub(super) ci: CiContext,
    pub(super) dependency_closure_permits: Arc<Semaphore>,
    scheduler: Arc<Scheduler>,
    pub(super) auth: String,
    pub(super) project: MProject,
    pub(super) task: MTask,
    next_hash: AtomicU8,
}

pub(super) async fn insert<E>(db: &TestDatabase, row: E::Model)
where
    E: EntityTrait,
    E::Model: IntoActiveModel<E::ActiveModel>,
    E::ActiveModel: ActiveModelBehavior + Send,
{
    gradient_db::rows::insert::<E, _>(&db.connection(), row)
        .await
        .expect("the row is inserted");
}

pub(super) fn success(response: TestResponse) -> Value {
    response.assert_status_ok();
    response.json::<Value>()["message"].clone()
}

pub(super) fn refused(response: TestResponse, status: StatusCode) -> String {
    response.assert_status(status);
    let message = response.json::<Value>()["message"].clone();
    message.as_str().expect("a message").to_owned()
}

fn id_of(value: &Value) -> String {
    value["id"].as_str().expect("an id").to_owned()
}

impl TestApp {
    async fn new() -> Self {
        Self::with_build(|shape| shape, |state| state).await
    }

    pub(super) async fn with_build(
        extend: impl FnOnce(Shape) -> Shape,
        change: impl FnOnce(TestState) -> TestState,
    ) -> Self {
        let first = EvaluationId::now_v7();
        let build = shape()
            .evaluation(first)
            .evaluation_status(EvaluationStatus::Completed)
            .branch("none");
        let db = extend(build).into_database().await;
        let task = db.task_of(first).await;
        let project = db.project_of(first).await;
        for role in [rows::admin_role(), rows::view_role()] {
            insert::<ERole>(&db, role).await;
        }
        let member = MProjectUser {
            project,
            ..rows::project_member(BASE_ROLE_ADMIN_ID)
        };
        insert::<EProjectUser>(&db, member).await;
        let session = SessionId::now_v7();
        insert::<ESession>(&db, rows::live_session(session)).await;

        let state = TestState::new()
            .web_db(db.connection())
            .worker_db(db.connection())
            .cache_db(db.connection());
        let state = change(state).build();
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler
            .spawn_core(None)
            .await
            .expect("the scheduler starts");
        let router = gradient_web::create_router_with_scheduler(
            Arc::clone(&state),
            Arc::clone(&scheduler),
            gradient_proto::SessionsHandle::new(),
            Arc::new(gradient_wire::ProtoLimiter::new(
                state.config.proto.max_connections.get(),
            )),
        );
        Self {
            server: TestServer::new(router.expect("the router builds")),
            ci: state.ci(),
            dependency_closure_permits: Arc::clone(&state.memory.dependency_closure_permits),
            scheduler,
            auth: bearer(session),
            project: db.find::<EProject>(project).await.expect("the project"),
            task: db.find::<ETask>(task).await.expect("the task"),
            db,
            next_hash: AtomicU8::new(1),
        }
    }

    async fn insert_test_evaluation(
        &self,
        branch: &str,
        commit: u8,
        kind: EvaluationKind,
        status: EvaluationStatus,
        built: &[&str],
    ) -> EvaluationId {
        let id = EvaluationId::now_v7();
        let mut declared = shape()
            .evaluation(id)
            .evaluation_status(status)
            .evaluation_kind(kind)
            .wildcard("packages.*.*")
            .branch(branch)
            .commit_hash(&[commit; 20]);
        for attr in built {
            let hash = format!("{:032}", self.next_hash.fetch_add(1, Ordering::Relaxed));
            let name = attr.rsplit('.').next().unwrap_or(attr);
            declared = declared
                .derivation(&format!("{hash}-{name}-1.0.drv"))
                .pname(name)
                .output(&hash.replace('0', "a"))
                .job()
                .entry_point(attr)
                .build_status(BuildStatus::Completed);
        }
        declared.insert_into(&self.db.connection()).await;
        self.db.move_evaluation_to_task(id, self.task.id).await;
        id
    }

    async fn insert_completed_test_evaluation(&self, branch: &str, commit: u8) -> EvaluationId {
        let completed = EvaluationStatus::Completed;
        self.insert_test_evaluation(
            branch,
            commit,
            EvaluationKind::Normal,
            completed,
            &[GATEWAY],
        )
        .await
    }

    async fn insert_push_trigger(&self, branches: &[&str], tags: &[&str], releases_only: bool) {
        let texts = |texts: &[&str]| texts.iter().map(|text| (*text).to_owned()).collect();
        let trigger = TriggerConfig::ReporterPush {
            branches: texts(branches),
            tags: texts(tags),
            releases_only,
            include_flake_inputs: false,
            path_filter: Default::default(),
        };
        self.insert_trigger(trigger).await;
    }

    async fn insert_trigger(&self, trigger: TriggerConfig) -> TaskTriggerId {
        let id = TaskTriggerId::now_v7();
        let row = MTaskTrigger {
            id,
            task: self.task.id,
            trigger_type: trigger.trigger_type(),
            config: trigger.to_db_json(),
            active: true,
            ..Default::default()
        };
        insert::<ETaskTrigger>(&self.db, row).await;
        id
    }

    fn path(&self, rest: &str) -> String {
        format!("/tasks/{}/{}{rest}", self.project.name, self.task.name)
    }

    pub(super) async fn get(&self, path: &str) -> TestResponse {
        let request = self.server.get(&format!("/api/v1{path}"));
        request.add_header("authorization", self.auth.clone()).await
    }

    pub(super) async fn post(&self, path: &str, body: Value) -> TestResponse {
        let request = self.server.post(&format!("/api/v1{path}")).json(&body);
        request.add_header("authorization", self.auth.clone()).await
    }

    pub(super) async fn patch(&self, path: &str, body: Value) -> TestResponse {
        let request = self.server.patch(&format!("/api/v1{path}")).json(&body);
        request.add_header("authorization", self.auth.clone()).await
    }

    pub(super) async fn put(&self, path: &str, body: Value) -> TestResponse {
        let request = self.server.put(&format!("/api/v1{path}")).json(&body);
        request.add_header("authorization", self.auth.clone()).await
    }

    pub(super) async fn delete(&self, path: &str) -> TestResponse {
        let request = self.server.delete(&format!("/api/v1{path}"));
        request.add_header("authorization", self.auth.clone()).await
    }

    async fn create(
        &self,
        product: Value,
        version: &str,
        evaluation: EvaluationId,
    ) -> TestResponse {
        let body = json!({
            "product": product,
            "version": version,
            "evaluation": evaluation,
            "packages": [GATEWAY],
        });
        self.post(&self.path("/releases"), body).await
    }

    async fn create_gateway(&self, evaluation: EvaluationId) -> Value {
        let product = json!({ "new": { "name": "gateway", "tag_patterns": ["v*"] } });
        success(self.create(product, "2.4.0", evaluation).await)
    }

    async fn products(&self) -> Value {
        success(self.get(&self.path("/products")).await)
    }

    async fn set_release(&self, release: &str, change: &str) {
        self.db
            .execute(&format!(
                "UPDATE product_release SET {change} WHERE id = '{release}'"
            ))
            .await;
    }

    async fn publish(&self, release: &str) {
        let id = release.parse().expect("the id of a release");
        self.db.insert_released_sbom(id).await;
    }

    async fn insert_releases(
        &self,
        product: &str,
        evaluation: EvaluationId,
        numbers: std::ops::Range<u32>,
    ) {
        let (start, end) = (numbers.start, numbers.end - 1);
        self.db
            .execute(&format!(
                "INSERT INTO product_release (id, product, version, packages, evaluation, serial, created_at, open_question_keys) \
                 SELECT gen_random_uuid(), '{product}', '1.' || number, ARRAY['{GATEWAY}'], '{evaluation}', \
                    gen_random_uuid(), timestamp '2026-01-01' + number * interval '1 day', ARRAY['license'] \
                 FROM generate_series({start}, {end}) number"
            ))
            .await;
    }

    pub(super) async fn sign_in_with_role(&self, role: Option<RoleId>) {
        let change = match role {
            Some(role) => format!("UPDATE project_user SET role = '{role}'"),
            None => "DELETE FROM project_user".to_owned(),
        };
        self.db.execute(&change).await;
    }

    pub(super) async fn use_project_api_key(&mut self, permissions: &[Permission]) {
        let secret = "p".repeat(64);
        let key = MApi {
            id: ApiId::now_v7(),
            owned_by_project: Some(self.project.id),
            name: "release-ci".into(),
            key: hash_api_key(&secret),
            last_used_at: now(),
            created_at: now(),
            ..Default::default()
        };
        let limit = MApiKeyProjectCachePermission {
            id: ApiKeyProjectCachePermissionId::now_v7(),
            api: key.id,
            project: Some(self.project.id),
            cache: None,
            permission: mask_from(permissions),
        };
        insert::<EApi>(&self.db, key).await;
        insert::<EApiKeyProjectCachePermission>(&self.db, limit).await;
        self.auth = format!("Bearer GRAD{secret}");
    }

    async fn connect_worker(
        &self,
        worker: &str,
        protocol_version: u16,
    ) -> UnboundedReceiver<SessionSignal> {
        let (port, signals) = unbounded_channel();
        self.scheduler
            .register_worker(
                worker,
                GradientCapabilities::default(),
                ProjectAccess::OnlyListedProjects(HashSet::from([self.project.id])),
                Arc::new(port),
                ConnectionFacts {
                    protocol_version,
                    ..Default::default()
                },
                unbounded_channel().0,
            )
            .await
            .expect("the worker registers");
        signals
    }
}

#[tokio::test]
async fn a_build_becomes_a_release_with_a_new_or_existing_product() {
    let app = TestApp::new().await;
    let evaluation = app
        .insert_completed_test_evaluation("refs/tags/v2.4.0", 0xab)
        .await;
    let created = app.create_gateway(evaluation).await;
    assert_eq!(created["version"], "2.4.0");
    assert_eq!(created["commit"], "ab".repeat(20));
    assert_eq!(created["git_ref"], "v2.4.0");
    assert_eq!(created["git_tag_name"], "v2.4.0");
    assert_eq!(created["state"]["type"], "waiting");

    let product = created["product"].clone();
    let second = success(
        app.create(json!({ "existing": product }), "2.4.1", evaluation)
            .await,
    );
    assert_eq!(second["product"], product);
    assert_eq!(second["git_ref"], "v2.4.0");
    assert_eq!(second["git_tag_name"], Value::Null, "an own version");

    let release = success(app.get(&format!("/releases/{}", id_of(&created))).await);
    assert_eq!(release, created);
    let releases = success(app.get(&format!("/evals/{evaluation}/releases")).await);
    assert_eq!(releases.as_array().unwrap().len(), 2);
    let build = app.db.jobs(evaluation).await[0].id;
    assert_eq!(
        success(app.get(&format!("/builds/{build}/releases")).await),
        releases
    );

    let list = app.products().await;
    let gateway = &list["products"][0];
    assert_eq!(gateway["name"], "gateway");
    assert_eq!(gateway["packages"], json!([GATEWAY]));
    assert!(
        gateway["customer_url"]
            .as_str()
            .unwrap()
            .contains(product.as_str().unwrap())
    );
    let listed = gateway["releases"].as_array().unwrap().iter();
    let tags: Vec<_> = listed
        .map(|release| (&release["version"], &release["git_tag_name"]))
        .collect();
    assert_eq!(
        tags,
        [
            (&json!("2.4.1"), &Value::Null),
            (&json!("2.4.0"), &json!("v2.4.0")),
        ]
    );
    app.db.finish().await;
}

#[tokio::test]
async fn build_request_has_no_products() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    app.db
        .execute(&format!(
            "UPDATE task SET managed = true, name = '{BUILD_REQUEST_TASK_NAME}'"
        ))
        .await;
    let path = format!(
        "/tasks/{}/{BUILD_REQUEST_TASK_NAME}/releases",
        app.project.name
    );
    let body = json!({
        "product": { "new": { "name": "gateway" } },
        "version": "1.0",
        "evaluation": evaluation,
        "packages": [GATEWAY],
    });
    let message = refused(app.post(&path, body).await, StatusCode::BAD_REQUEST);
    assert!(
        message.contains("Build requests have no products"),
        "{message}"
    );
    app.db.finish().await;
}

#[tokio::test]
async fn a_copied_task_gets_no_products() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    app.create_gateway(evaluation).await;
    let body = json!({ "name": "copy", "display_name": "Copy", "branch": "main" });
    success(app.post(&app.path("/duplicate"), body).await);
    let copy = success(
        app.get(&format!("/tasks/{}/copy/products", app.project.name))
            .await,
    );
    assert_eq!(copy["products"], json!([]));
    assert_eq!(app.db.rows::<EProduct>().await.len(), 1);
    app.db.finish().await;
}

#[tokio::test]
async fn the_copy_of_a_task_that_is_being_deleted_can_be_changed() {
    let app = TestApp::new().await;
    app.db
        .execute("UPDATE task SET deleting_server_instance = gen_random_uuid()")
        .await;
    let body = json!({ "name": "copy", "display_name": "Copy", "branch": "main" });
    success(app.post(&app.path("/duplicate"), body).await);
    let tasks = app.db.rows::<ETask>().await;
    let copy = tasks.iter().find(|task| task.id != app.task.id).unwrap();
    assert_eq!(copy.deleting_server_instance, None);
    app.db.finish().await;
}

#[tokio::test]
async fn only_evaluations_of_permanent_commits_become_releases() {
    let app = TestApp::new().await;
    let (retry, completed) = (EvaluationKind::Retry, EvaluationStatus::Completed);
    let pull_request = branch_key::pull_request(7);
    for ((name, branch, kind, ready), commit) in [
        (
            "pull request",
            pull_request.as_str(),
            EvaluationKind::Normal,
            false,
        ),
        ("its retry", &pull_request, retry, false),
        ("input update", "none", EvaluationKind::InputUpdate, false),
        (
            "recovery",
            "refs/tags/v2.4.0",
            EvaluationKind::DrvRecovery,
            true,
        ),
        ("retry of a push", MAIN, retry, true),
    ]
    .into_iter()
    .zip(1..)
    {
        let evaluation = app
            .insert_test_evaluation(branch, commit, kind, completed, &[GATEWAY])
            .await;
        let shown = success(app.get(&format!("/evals/{evaluation}")).await);
        assert_eq!(shown["release_ready"], ready, "{name}");
        let product = json!({ "new": { "name": name } });
        let response = app.create(product, "1.0", evaluation).await;
        if ready {
            success(response);
        } else {
            let message = refused(response, StatusCode::CONFLICT);
            assert!(
                message.contains("doesn't qualify for a release"),
                "{name}: {message}"
            );
        }
    }
    let retried_update = app
        .insert_test_evaluation("none", 9, retry, completed, &[GATEWAY])
        .await;
    app.db
        .execute(&format!(
            "UPDATE commit SET hash = '' WHERE id = (SELECT commit FROM evaluation WHERE id = '{retried_update}')"
        ))
        .await;
    let product = json!({ "new": { "name": "retried update" } });
    refused(
        app.create(product, "1.0", retried_update).await,
        StatusCode::CONFLICT,
    );
    assert_eq!(app.db.rows::<EProduct>().await.len(), 2);
    app.db.finish().await;
}

#[tokio::test]
async fn a_refused_release_leaves_no_new_product_behind() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let new = |name: &str| json!({ "new": { "name": name } });
    let bad = StatusCode::BAD_REQUEST;

    let body = json!({
        "product": new("gateway"),
        "version": "2.4.0",
        "evaluation": evaluation,
        "packages": [GATEWAY, CLI],
    });
    let message = refused(app.post(&app.path("/releases"), body).await, bad);
    assert_eq!(message, format!("The evaluation has no package {CLI}"));
    refused(app.create(new("gateway"), "2.4 0", evaluation).await, bad);
    refused(app.create(new("gateway"), " ", evaluation).await, bad);
    refused(app.create(new(" "), "2.4.0", evaluation).await, bad);
    let branch = json!({ "new": { "name": "gateway", "next_release_branch": "gh-readonly-queue/main/pr-1" } });
    refused(app.create(branch, "2.4.0", evaluation).await, bad);
    let missing = StatusCode::NOT_FOUND;
    refused(
        app.create(new("gateway"), "2.4.0", EvaluationId::now_v7())
            .await,
        missing,
    );
    let unknown = json!({ "existing": ProductId::now_v7() });
    refused(app.create(unknown, "2.4.0", evaluation).await, missing);

    let running = app
        .insert_test_evaluation(
            MAIN,
            2,
            EvaluationKind::Normal,
            EvaluationStatus::Building,
            &[GATEWAY],
        )
        .await;
    refused(
        app.create(new("gateway"), "2.4.0", running).await,
        StatusCode::CONFLICT,
    );
    assert!(app.db.rows::<EProduct>().await.is_empty());
    assert!(app.db.rows::<EProductRelease>().await.is_empty());
    app.db.finish().await;
}

#[tokio::test]
async fn an_existing_version_is_409_with_its_release() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let first = app.create_gateway(evaluation).await;
    let existing = json!({ "existing": first["product"] });
    let second = success(app.create(existing.clone(), "2.5.0", evaluation).await);

    let version = json!({ "version": "2.4.0" });
    for response in [
        app.create(existing, "2.4.0", evaluation).await,
        app.patch(&format!("/releases/{}", id_of(&second)), version)
            .await,
    ] {
        response.assert_status(StatusCode::CONFLICT);
        let body = response.json::<Value>();
        assert_eq!(body["existing_release"], first["id"], "{body}");
        assert_eq!(
            body["message"],
            "This product already has the version 2.4.0"
        );
    }
    let same_name = json!({ "new": { "name": "gateway" } });
    let response = app.create(same_name, "3.0.0", evaluation).await;
    assert!(
        response
            .json::<Value>()
            .get("existing_release")
            .is_none_or(Value::is_null)
    );
    let message = refused(response, StatusCode::CONFLICT);
    assert!(
        message.contains("already has a product named gateway"),
        "{message}"
    );
    app.db.finish().await;
}

#[tokio::test]
async fn every_change_writes_an_audit_entry() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let release = app.create_gateway(evaluation).await;
    let product = app.path(&format!(
        "/products/{}",
        release["product"].as_str().unwrap()
    ));
    let release = format!("/releases/{}", id_of(&release));

    let settings = json!({ "public_page": true });
    success(app.patch(&product, settings.clone()).await);
    success(app.patch(&product, settings).await);
    success(app.patch(&release, json!({ "version": "2.4.1" })).await);
    success(app.patch(&release, json!({ "version": "2.4.1" })).await);
    success(app.post(&format!("{release}/collect"), json!({})).await);
    let reason = format!("{release}/unlisted-reason");
    let hide = json!({ "reason": "Withdrawn" });
    refused(app.put(&reason, hide.clone()).await, StatusCode::CONFLICT);
    app.publish(release.rsplit('/').next().unwrap()).await;
    let hidden = success(app.put(&reason, hide.clone()).await);
    assert_eq!(hidden["unlisted_reason"], "Withdrawn");
    success(app.put(&reason, hide).await);
    success(app.put(&reason, json!({ "reason": null })).await);
    app.db.execute("DELETE FROM released_sbom").await;
    success(app.delete(&release).await);
    success(app.delete(&product).await);

    let events = app
        .db
        .texts("SELECT event FROM audit_log WHERE event LIKE 'product.%' OR event LIKE 'release.%' ORDER BY created_at, id")
        .await;
    assert_eq!(
        events,
        [
            "product.create",
            "release.create",
            "product.update",
            "release.update",
            "release.collect",
            "release.hide",
            "release.show",
            "release.delete",
            "product.delete",
        ]
    );
    app.db.finish().await;
}

#[tokio::test]
async fn a_viewer_reads_and_others_learn_nothing() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let created = app.create_gateway(evaluation).await;
    let release = format!("/releases/{}", id_of(&created));
    let product = format!("/products/{}", created["product"].as_str().unwrap());
    let build = app.db.jobs(evaluation).await[0].id;
    let reads = [
        app.path("/products"),
        release.clone(),
        format!("{product}/releases"),
        format!("{product}/changed-releases"),
        format!("/evals/{evaluation}/releases"),
        format!("/builds/{build}/releases"),
        format!("/projects/{}/products", app.project.name),
    ];
    let missing = [
        format!("/releases/{}", ProductReleaseId::now_v7()),
        format!("/products/{}/releases", ProductId::now_v7()),
    ];

    for (role, read, change) in [
        (
            Some(BASE_ROLE_VIEW_ID),
            StatusCode::OK,
            StatusCode::FORBIDDEN,
        ),
        (None, StatusCode::NOT_FOUND, StatusCode::NOT_FOUND),
    ] {
        app.sign_in_with_role(role).await;
        for path in &reads {
            assert_eq!(app.get(path).await.status_code(), read, "{role:?} {path}");
        }
        let body = json!({
            "product": { "existing": created["product"] },
            "version": "3.0.0",
            "evaluation": evaluation,
            "packages": [GATEWAY],
        });
        for (name, response) in [
            ("create", app.post(&app.path("/releases"), body).await),
            (
                "tag builds",
                app.get(&app.path("/tag-builds?pattern=v*")).await,
            ),
            (
                "update product",
                app.patch(&app.path(&product), json!({ "name": "b" })).await,
            ),
            ("delete product", app.delete(&app.path(&product)).await),
            (
                "read product",
                app.post(&format!("{product}/collect"), json!({})).await,
            ),
            (
                "update release",
                app.patch(&release, json!({ "version": "3" })).await,
            ),
            ("delete release", app.delete(&release).await),
            (
                "read release",
                app.post(&format!("{release}/collect"), json!({})).await,
            ),
            (
                "hide release",
                app.put(
                    &format!("{release}/unlisted-reason"),
                    json!({ "reason": "x" }),
                )
                .await,
            ),
        ] {
            assert_eq!(response.status_code(), change, "{role:?} {name}");
        }
    }
    for (path, missing) in [(&reads[1], &missing[0]), (&reads[2], &missing[1])] {
        let [hidden, missing] = [app.get(path).await, app.get(missing).await];
        assert_eq!(hidden.json::<Value>(), missing.json::<Value>(), "{path}");
    }

    for (public, status) in [(false, StatusCode::NOT_FOUND), (true, StatusCode::OK)] {
        app.db
            .execute(&format!("UPDATE project SET public = {public}"))
            .await;
        for path in &reads {
            let response = app.server.get(&format!("/api/v1{path}")).await;
            assert_eq!(response.status_code(), status, "public {public} {path}");
        }
        let anonymous = app.server.delete(&format!("/api/v1{release}")).await;
        anonymous.assert_status(StatusCode::FORBIDDEN);
    }
    assert_eq!(app.db.rows::<EProductRelease>().await.len(), 1);
    app.db.finish().await;
}

#[tokio::test]
async fn products_of_another_task_and_of_the_server_configuration_stay_unchanged() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let created = app.create_gateway(evaluation).await;
    let product = created["product"].as_str().unwrap();
    let body = json!({ "name": "copy", "display_name": "Copy", "branch": "main" });
    success(app.post(&app.path("/duplicate"), body).await);
    let foreign = format!("/tasks/{}/copy/products/{product}", app.project.name);
    refused(
        app.patch(&foreign, json!({ "name": "b" })).await,
        StatusCode::NOT_FOUND,
    );
    refused(app.delete(&foreign).await, StatusCode::NOT_FOUND);

    app.db.execute("UPDATE product SET managed = true").await;
    let own = app.path(&format!("/products/{product}"));
    refused(
        app.patch(&own, json!({ "name": "b" })).await,
        StatusCode::FORBIDDEN,
    );
    refused(app.delete(&own).await, StatusCode::FORBIDDEN);
    let unknown_field = app.patch(&own, json!({ "tag_pattern": ["v*"] })).await;
    assert!(unknown_field.status_code().is_client_error());
    assert_eq!(app.db.rows::<EProduct>().await[0].name, "gateway");
    app.db.finish().await;
}

#[tokio::test]
async fn deleting_a_product_with_published_sboms_is_409() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let created = app.create_gateway(evaluation).await;
    app.publish(&id_of(&created)).await;
    let product = app.path(&format!(
        "/products/{}",
        created["product"].as_str().unwrap()
    ));
    for path in [product, format!("/releases/{}", id_of(&created))] {
        let message = refused(app.delete(&path).await, StatusCode::CONFLICT);
        assert!(
            message.contains("No one can delete a published SBOM"),
            "{message}"
        );
    }
    assert_eq!(app.db.rows::<EProductRelease>().await.len(), 1);
    app.db.finish().await;
}

#[tokio::test]
async fn a_removed_build_shows_build_removed_and_another_build_repairs_it() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let created = app.create_gateway(evaluation).await;
    let release = id_of(&created);
    let path = format!("/releases/{release}");
    app.set_release(&release, "evaluation = NULL, sbom_evaluation = NULL")
        .await;

    let removed = success(app.get(&path).await);
    assert_eq!(removed["state"]["type"], "build_removed");
    assert_eq!(removed["evaluation"], Value::Null);
    refused(
        app.post(&format!("{path}/collect"), json!({})).await,
        StatusCode::CONFLICT,
    );

    let other = app.insert_completed_test_evaluation(MAIN, 2).await;
    let repaired = success(app.patch(&path, json!({ "evaluation": other })).await);
    assert_eq!(repaired["evaluation"], json!(other));
    assert_eq!(repaired["state"]["type"], "waiting");
    app.db.finish().await;
}

#[tokio::test]
async fn another_build_for_a_published_release_needs_a_reason() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let created = app.create_gateway(evaluation).await;
    let release = id_of(&created);
    app.publish(&release).await;
    let other = app.insert_completed_test_evaluation(MAIN, 2).await;
    let path = format!("/releases/{release}");

    let change = json!({ "evaluation": other });
    let message = refused(app.patch(&path, change).await, StatusCode::BAD_REQUEST);
    assert!(message.contains("Give a reason"), "{message}");
    refused(
        app.patch(&path, json!({ "version": "9" })).await,
        StatusCode::CONFLICT,
    );
    let change = json!({ "evaluation": other, "reason": "Wrong compiler" });
    let changed = success(app.patch(&path, change).await);
    assert_eq!(changed["evaluation"], json!(other));
    assert_eq!(changed["published"]["document_version"], 1);
    let rows = app.db.rows::<EProductRelease>().await;
    assert_eq!(rows[0].exchange_reason.as_deref(), Some("Wrong compiler"));
    assert_eq!(app.db.rows::<EReleasedSbom>().await[0].spdx, b"spdx");
    app.db.finish().await;
}

#[tokio::test]
async fn the_settings_show_which_tags_and_branches_are_built() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let product = json!({ "new": {
        "name": "gateway",
        "tag_patterns": ["v*", "!*-rc*"],
        "next_release_branch": "main",
    } });
    success(app.create(product, "2.4.0", evaluation).await);
    let flags = |list: &Value| {
        let product = &list["products"][0];
        [
            &product["builds_tags"],
            &product["builds_next_release_branch"],
        ]
        .map(|flag| flag == true)
    };
    let typed = async |query: &str| {
        success(app.get(&app.path(&format!("/tag-builds?{query}"))).await)["builds_tags"].clone()
    };
    assert_eq!(flags(&app.products().await), [false, false]);
    assert_eq!(typed("pattern=v*").await, false);

    app.insert_push_trigger(&[], &["v*"], true).await;
    assert_eq!(flags(&app.products().await), [true, false]);
    assert_eq!(typed("pattern=v*").await, true);
    assert_eq!(typed("pattern=v*&pattern=cli-*").await, false);

    app.insert_push_trigger(&["main"], &["cli-*"], false).await;
    assert_eq!(flags(&app.products().await), [true, true]);
    assert_eq!(typed("pattern=v*&pattern=cli-*").await, true);
    app.db.finish().await;
}

#[tokio::test]
async fn the_products_of_a_project_have_their_newest_releases_and_status() {
    let app = TestApp::new().await;
    let project = format!("/projects/{}", app.project.name);
    let path = format!("{project}/products");
    let list = async || success(app.get(&path).await);
    assert_eq!(list().await, json!([]));
    assert_eq!(success(app.get(&project).await)["has_products"], false);

    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let new = json!({ "new": { "name": "gateway", "next_release_branch": "main" } });
    let first = success(app.create(new, "2.3.0", evaluation).await);
    let product = json!({ "existing": first["product"] });
    let second = success(app.create(product, "2.4.0", evaluation).await);
    let new = json!({ "new": { "name": "firmware" } });
    success(app.create(new, "1.0", evaluation).await);
    app.insert_push_trigger(&["main"], &[], false).await;
    app.set_release(&id_of(&first), "open_question_keys = ARRAY['license']")
        .await;

    let rows = list().await;
    let firmware = &rows[0];
    assert_eq!(firmware["name"], "firmware");
    assert_eq!(firmware["newest_release"]["version"], "1.0");
    assert_eq!(firmware["next_release"], Value::Null);
    assert_eq!(firmware["builds_next_release_branch"], false);
    let gateway = &rows[1];
    assert_eq!(gateway["task"], app.task.name);
    assert_eq!(gateway["task_display_name"], app.task.display_name);
    assert_eq!(gateway["newest_release"]["id"], second["id"]);
    assert_eq!(gateway["next_release"]["version"], Value::Null);
    assert_eq!(gateway["next_release_branch"], "main");
    assert_eq!(gateway["builds_next_release_branch"], true);
    assert_eq!(gateway["older_releases_to_fix"], 1);
    let products = app.products().await["products"].clone();
    assert_eq!(gateway["newest_release"], products[1]["releases"][1]);
    assert_eq!(gateway["next_release"], products[1]["releases"][0]);
    assert_eq!(success(app.get(&project).await)["has_products"], true);

    app.publish(&id_of(&first)).await;
    assert_eq!(list().await[1]["older_releases_to_fix"], 0);
    app.db.finish().await;
}

#[tokio::test]
async fn a_trigger_without_a_branch_builds_only_the_default_branch() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let product = json!({ "new": { "name": "gateway", "next_release_branch": "main" } });
    success(app.create(product, "2.4.0", evaluation).await);
    let builds_main =
        async || app.products().await["products"][0]["builds_next_release_branch"] == true;
    let run = async |trigger: TaskTriggerId, branch: &str| {
        let evaluation = app.insert_completed_test_evaluation(branch, 2).await;
        app.db
            .execute(&format!(
                "UPDATE evaluation SET trigger = '{trigger}' WHERE id = '{evaluation}'"
            ))
            .await;
    };
    let nightly = |branch: Option<&str>| TriggerConfig::Time {
        cron: "0 0 * * *".to_owned(),
        branch: branch.map(str::to_owned),
    };
    let of_default_branch = app.insert_trigger(nightly(None)).await;
    let of_develop = app.insert_trigger(nightly(Some("develop"))).await;
    run(of_develop, "refs/heads/develop").await;
    assert!(builds_main().await, "the default branch is not known yet");

    run(of_default_branch, "refs/heads/trunk").await;
    assert!(!builds_main().await);
    run(of_default_branch, branch_key::NO_BRANCH).await;
    assert!(!builds_main().await, "a pinned commit has no branch");
    run(of_default_branch, MAIN).await;
    assert!(builds_main().await);
    app.db.finish().await;
}

#[tokio::test]
async fn building_tags_lists_a_running_v2_5_0() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    app.create_gateway(evaluation).await;
    let mut running = Vec::new();
    for (commit, tag) in [(2, "v2.5.0"), (3, "nightly")] {
        let (kind, status) = (EvaluationKind::Normal, EvaluationStatus::Building);
        let branch = branch_key::tag(tag);
        running.push(
            app.insert_test_evaluation(&branch, commit, kind, status, &[])
                .await,
        );
    }
    let expected = json!([{ "tag": "v2.5.0", "evaluation": running[0] }]);
    assert_eq!(app.products().await["building_tags"], expected);
    app.db.finish().await;
}

#[tokio::test]
async fn release_ready_evaluations_are_found_behind_30_pull_requests() {
    let app = TestApp::new().await;
    let ready = app.insert_completed_test_evaluation(MAIN, 1).await;
    for number in 0..30 {
        let branch = branch_key::pull_request(number);
        app.insert_completed_test_evaluation(&branch, 2).await;
    }
    let list = async |query: &str| {
        success(
            app.get(&app.path(&format!("/evaluations?limit=5{query}")))
                .await,
        )
    };
    let evaluations = list("&release_ready=true").await;
    assert_eq!(evaluations.as_array().unwrap().len(), 1, "{evaluations}");
    assert_eq!(evaluations[0]["id"], json!(ready));
    assert_eq!(evaluations[0]["git_ref"], "main");
    assert_eq!(evaluations[0]["release_ready"], true);
    let newest = list("").await;
    assert_eq!(newest.as_array().unwrap().len(), 5);
    assert_eq!(newest[0]["release_ready"], false);

    let entry_points = success(app.get(&app.path("/entry-points")).await);
    assert_eq!(
        entry_points["entry_points"][0]["version"], "1.0",
        "{entry_points}"
    );
    app.db.finish().await;
}

#[tokio::test]
async fn a_published_release_whose_tag_was_built_again_says_so() {
    let app = TestApp::new().await;
    let tag = branch_key::tag("v2.4.0");
    let evaluation = app.insert_completed_test_evaluation(&tag, 1).await;
    let created = app.create_gateway(evaluation).await;
    app.publish(&id_of(&created)).await;
    let path = format!("/releases/{}", id_of(&created));
    assert_eq!(success(app.get(&path).await)["uses_older_tag_build"], false);
    app.insert_completed_test_evaluation(&tag, 2).await;
    assert_eq!(success(app.get(&path).await)["uses_older_tag_build"], true);
    app.db.finish().await;
}

#[tokio::test]
async fn the_next_release_shows_the_last_read_build_until_the_newer_one_is_read() {
    let app = TestApp::new().await;
    let read = app.insert_completed_test_evaluation(MAIN, 1).await;
    let newer = app.insert_completed_test_evaluation(MAIN, 2).await;
    let release = app
        .db
        .insert_release_for_evaluation(read, None)
        .await
        .to_string();
    let path = format!("/releases/{release}");
    app.set_release(
        &release,
        "open_question_keys = ARRAY['license'], all_packages_known = true, numbers_key = ''",
    )
    .await;
    app.set_release(&release, &format!("next_release_build = '{newer}'"))
        .await;

    let ready = json!({ "type": "ready", "open_questions": 1, "open_questions_can_change": false, "has_unread_lock_files": false, "all_packages_known": true });
    let shown = success(app.get(&path).await);
    assert_eq!(shown["evaluation"], json!(read));
    assert_eq!(shown["state"], ready);
    assert_eq!(shown["reading_newer_build"], true);
    assert_eq!(shown["failed_newest_commit"], Value::Null);

    for (failure, name) in [
        (ReleaseReadFailure::NotBuilt, "NotBuilt"),
        (ReleaseReadFailure::FilesNotReadable, "FilesNotReadable"),
        (ReleaseReadFailure::ReadingError, "ReadingError"),
    ] {
        let failure = i16::from(failure);
        app.set_release(
            &release,
            &format!("failure = {failure}, error = 'gateway failed'"),
        )
        .await;
        let shown = success(app.get(&path).await);
        assert_eq!(shown["state"], ready, "{name}");
        assert_eq!(shown["reading_newer_build"], false, "{name}");
        let expected =
            json!({ "commit": "02".repeat(20), "failure": name, "message": "gateway failed" });
        assert_eq!(shown["failed_newest_commit"], expected);
    }
    let list = app.products().await;
    assert_eq!(list["products"][0]["releases"][0]["state"], ready);

    for (method, message) in [
        (
            app.patch(&path, json!({ "version": "1" })).await,
            "always follows the branch",
        ),
        (app.delete(&path).await, "Clear the branch"),
    ] {
        let refusal = refused(method, StatusCode::CONFLICT);
        assert!(refusal.contains(message), "{refusal}");
    }
    app.db.finish().await;
}

#[tokio::test]
async fn waiting_names_a_missing_worker() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let path = format!("/releases/{}", id_of(&app.create_gateway(evaluation).await));
    let state = async || success(app.get(&path).await)["state"].clone();
    let waiting = |no_worker| json!({ "type": "waiting", "no_worker": no_worker });
    assert_eq!(state().await, waiting(true));
    let _old = app.connect_worker("old", SBOM_COLLECTION_SINCE - 1).await;
    assert_eq!(state().await, waiting(true));
    let _new = app.connect_worker("new", SBOM_COLLECTION_SINCE).await;
    assert_eq!(state().await, waiting(false));
    app.db.finish().await;
}

#[tokio::test]
async fn the_list_merges_nothing() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let created = app.create_gateway(evaluation).await;
    let product = created["product"].as_str().unwrap();
    app.delete(&format!("/releases/{}", id_of(&created))).await;
    app.insert_releases(product, evaluation, 0..30).await;
    app.db
        .execute(
            "INSERT INTO released_sbom (id, release, document_version, commit_hash, cyclonedx, spdx, complete, open_questions, unknown_dependency_package_count, published_at, server_version) \
             SELECT gen_random_uuid(), id, 1, '', '', '', true, 0, 0, now(), '' FROM product_release",
        )
        .await;
    for table in ["sbom_file", "sbom_file_text"] {
        app.db
            .execute(&format!("ALTER TABLE {table} RENAME TO unused_{table}"))
            .await;
    }

    let list = app.products().await;
    let gateway = &list["products"][0];
    assert_eq!(gateway["releases"].as_array().unwrap().len(), 10);
    assert_eq!(gateway["releases"][0]["version"], "1.29");
    assert_eq!(gateway["more_releases"], true);
    assert_eq!(gateway["has_published_sbom"], true);
    app.db
        .execute(
            "DELETE FROM released_sbom WHERE release <> \
             (SELECT id FROM product_release WHERE version = '1.0')",
        )
        .await;
    let only_unlisted = app.products().await["products"][0].clone();
    assert_eq!(only_unlisted["has_published_sbom"], true);
    let last = gateway["releases"][9]["id"].as_str().unwrap();
    let older = success(
        app.get(&format!("/products/{product}/releases?before={last}"))
            .await,
    );
    assert_eq!(older["releases"].as_array().unwrap().len(), 20);
    assert_eq!(older["releases"][0]["version"], "1.19");
    assert_eq!(older["more_releases"], false);
    let foreign = format!(
        "/products/{product}/releases?before={}",
        ProductReleaseId::now_v7()
    );
    refused(app.get(&foreign).await, StatusCode::NOT_FOUND);
    let other = json!({ "new": { "name": "cli" } });
    let other = id_of(&success(app.create(other, "1", evaluation).await));
    let foreign = format!("/products/{product}/releases?before={other}");
    refused(app.get(&foreign).await, StatusCode::NOT_FOUND);
    app.db.finish().await;
}

#[tokio::test]
async fn unpublished_releases_and_changed_ones_are_all_listed() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let created = app.create_gateway(evaluation).await;
    let product = created["product"].as_str().unwrap();
    app.insert_releases(product, evaluation, 0..30).await;
    app.db
        .execute(
            "UPDATE product_release SET changed_since_published = true WHERE version LIKE '1.%'",
        )
        .await;
    let failed = "failure = 2, error = 'worker stopped', open_question_keys = NULL";
    app.db
        .execute(&format!(
            "UPDATE product_release SET {failed} WHERE version = '1.0'"
        ))
        .await;

    let list = app.products().await;
    let releases = list["products"][0]["releases"].as_array().unwrap();
    assert_eq!(releases.len(), 31);
    assert_eq!(list["products"][0]["more_releases"], false);
    assert_eq!(list["products"][0]["has_published_sbom"], false);
    let oldest = &releases.last().unwrap()["state"];
    let expected =
        json!({ "type": "failed", "message": "worker stopped", "failure": "ReadingError" });
    assert_eq!(*oldest, expected);
    let changed = success(
        app.get(&format!("/products/{product}/changed-releases"))
            .await,
    );
    assert_eq!(changed.as_array().unwrap().len(), 30);
    app.db.finish().await;
}

#[tokio::test]
async fn a_failed_release_is_not_counted_again_by_every_request() {
    let app = TestApp::new().await;
    let evaluation = app.insert_completed_test_evaluation(MAIN, 1).await;
    let release = id_of(&app.create_gateway(evaluation).await);
    app.db
        .execute(&format!(
            "UPDATE evaluation SET status = {} WHERE kind = {}; DELETE FROM pending_delivery",
            i32::from(EvaluationStatus::Completed),
            i32::from(EvaluationKind::Sbom),
        ))
        .await;
    let counted = "open_question_keys = ARRAY['license'], numbers_key = 'old'";
    let failed = format!("{counted}, failure = 2, error = 'worker stopped'");
    app.set_release(&release, &failed).await;
    let queued = async || {
        let kind = i16::from(PendingDeliveryKind::FinishReleaseSbom);
        let sql = format!("SELECT key FROM pending_delivery WHERE kind = {kind}");
        app.db.texts(&sql).await.len()
    };
    app.products().await;
    assert_eq!(queued().await, 0);
    app.set_release(&release, "failure = NULL, error = NULL")
        .await;
    app.products().await;
    assert_eq!(queued().await, 1);

    app.db.execute("DELETE FROM pending_delivery").await;
    let id: uuid::Uuid = release.parse().expect("a release id");
    let stored = app
        .db
        .find::<EProductRelease>(ProductReleaseId::new(id))
        .await;
    let stored = stored.expect("the release");
    let hashes = hash_release_dependencies(&app.db.connection(), &[stored]).await;
    let hash = hashes
        .expect("the query runs")
        .into_values()
        .next()
        .expect("a hash");
    let of_other_server = format!("numbers_key = '{hash},rules-of-a-newer-server'");
    app.set_release(&release, &of_other_server).await;
    app.products().await;
    assert_eq!(queued().await, 0, "both server versions counted");
    app.db.finish().await;
}
