/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use axum_test::TestServer;
use gradient_db::exec_jobs::attempts;
use gradient_db::rows::insert;
use gradient_entity::build_attempt::AttemptOutcome;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer_for_user;
use gradient_types::consts::{BASE_CACHE_ROLE_VIEW_ID, BASE_ROLE_VIEW_ID};
use gradient_types::exec::ExecSpec;
use gradient_types::*;
use serde_json::{Value, json};

const WORKER: &str = "worker-in-rack-7";

struct Instance {
    db: TestDatabase,
    server: TestServer,
    project: MProject,
    task: MTask,
    evaluation: EvaluationId,
    member: String,
    outsider: String,
}

impl Instance {
    async fn get(&self, bearer: Option<&str>, path: &str) -> (StatusCode, Value) {
        let mut request = self.server.get(&format!("/api/v1{path}"));
        if let Some(bearer) = bearer {
            request = request.add_header("authorization", bearer);
        }
        let response = request.await;
        let body = serde_json::from_str::<Value>(&response.text()).unwrap_or_default();
        (response.status_code(), body["message"].clone())
    }

    async fn answers_for_visitor_outsider_and_member(&self, path: &str) -> [Value; 3] {
        let mut answers = Vec::new();
        for bearer in [
            None,
            Some(self.outsider.as_str()),
            Some(self.member.as_str()),
        ] {
            let (status, body) = self.get(bearer, path).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            answers.push(body);
        }
        answers.try_into().expect("three callers")
    }
}

async fn add_user_with_session(db: &TestDatabase, name: &str) -> (MUser, String) {
    let conn = db.connection();
    let user = MUser {
        id: UserId::now_v7(),
        username: name.into(),
        name: name.into(),
        email: format!("{name}@example.com"),
        ..rows::user()
    };
    insert::<EUser, _>(&conn, user.clone())
        .await
        .expect("the user is written");
    let session = SessionId::now_v7();
    insert::<ESession, _>(
        &conn,
        MSession {
            user_id: user.id,
            ..rows::live_session(session)
        },
    )
    .await
    .expect("the session is written");
    let bearer = bearer_for_user(user.id, session);
    (user, bearer)
}

async fn public_project_with_builds_and_exec_job() -> Instance {
    let evaluation = EvaluationId::now_v7();
    let db = gradient_fixtures::shape::shape()
        .evaluation(evaluation)
        .evaluation_option(|evaluation| evaluation.started_by = Some(rows::user().id))
        .worker_registration(WORKER)
        .derivation(&format!("{}-program.drv", "a".repeat(32)))
        .job()
        .entry_point("program")
        .open_assignment()
        .by_worker(WORKER)
        .attempt(AttemptOutcome::Running, None)
        .into_database()
        .await;
    db.execute("UPDATE project SET public = true").await;
    let spec = serde_json::to_string(&ExecSpec {
        secrets: vec!["deploy-password".into()],
        ..ExecSpec::default()
    })
    .expect("a spec");
    db.execute(&format!(
        "INSERT INTO exec_job (id, evaluation, entry_point, program_derivation, requirement, \
         spec, retries_left, status, created_at) \
         SELECT gen_random_uuid(), e.evaluation, e.id, e.derivation, '{{}}'::jsonb, \
         '{spec}'::jsonb, 3, 0, now() AT TIME ZONE 'UTC' \
         FROM entry_point e",
    ))
    .await;
    let conn = db.connection();
    let job = db.rows::<EExecJob>().await.remove(0).id;
    let (attempt, assignment) = (ExecJobAttemptId::now_v7(), DispatchedJobId::now_v7());
    attempts::open(&conn, job, attempt, 1, assignment, WORKER, 2, Some(29500))
        .await
        .expect("the attempt opens");
    db.execute("UPDATE exec_job SET status = 2").await;

    let (member, member_bearer) = add_user_with_session(&db, "member").await;
    let (_, outsider) = add_user_with_session(&db, "outsider").await;
    let project = db.rows::<EProject>().await.remove(0);
    insert::<ERole, _>(&conn, rows::view_role())
        .await
        .expect("the role is written");
    insert::<EProjectUser, _>(
        &conn,
        MProjectUser {
            project: project.id,
            user: member.id,
            ..rows::project_member(BASE_ROLE_VIEW_ID)
        },
    )
    .await
    .expect("the membership is written");
    let task = db.rows::<ETask>().await.remove(0);
    let state = TestState::new()
        .web_db(conn.clone())
        .worker_db(conn)
        .cli(|cli| cli.ssh.enable = true);
    Instance {
        server: state.server(),
        db,
        project,
        task,
        evaluation,
        member: member_bearer,
        outsider,
    }
}

#[tokio::test]
async fn only_members_of_a_public_project_see_who_started_an_evaluation() {
    let instance = public_project_with_builds_and_exec_job().await;
    let task = format!("/tasks/{}/{}", instance.project.name, instance.task.name);
    let starter = json!(rows::user().name);

    let detail = format!("/evals/{}", instance.evaluation);
    let [visitor, outsider, member] = instance
        .answers_for_visitor_outsider_and_member(&detail)
        .await;
    assert_eq!(visitor["triggered_by"], Value::Null);
    assert_eq!(outsider["triggered_by"], Value::Null);
    assert_eq!(member["triggered_by"], starter);

    let list = format!("{task}/evaluations");
    let [visitor, outsider, member] = instance
        .answers_for_visitor_outsider_and_member(&list)
        .await;
    assert_eq!(visitor[0]["triggered_by"], Value::Null);
    assert_eq!(outsider[0]["triggered_by"], Value::Null);
    assert_eq!(member[0]["triggered_by"], starter);

    let details = format!("{task}/details");
    let [visitor, outsider, member] = instance
        .answers_for_visitor_outsider_and_member(&details)
        .await;
    assert_eq!(visitor["last_evaluations"][0]["triggered_by"], Value::Null);
    assert_eq!(outsider["last_evaluations"][0]["triggered_by"], Value::Null);
    assert_eq!(member["last_evaluations"][0]["triggered_by"], starter);
    instance.db.finish().await;
}

#[tokio::test]
async fn only_members_of_a_public_project_see_the_worker_secrets_and_login_of_an_exec_job() {
    let instance = public_project_with_builds_and_exec_job().await;
    let job = instance.db.rows::<EExecJob>().await.remove(0).id;

    let path = format!("/exec/{job}");
    let [visitor, outsider, member] = instance
        .answers_for_visitor_outsider_and_member(&path)
        .await;
    for body in [&visitor, &outsider] {
        assert!(!body.to_string().contains(WORKER), "{body}");
        assert_eq!(body["secrets"], json!([]));
        assert_eq!(body["ssh_command"], Value::Null);
        assert_eq!(body["attempts"][0]["number"], 1);
        assert_eq!(body["status"], member["status"]);
    }
    assert_eq!(member["worker"], WORKER);
    assert_eq!(member["attempts"][0]["worker"], WORKER);
    assert_eq!(member["secrets"], json!(["deploy-password"]));
    assert!(member["ssh_command"].is_string(), "{member}");
    instance.db.finish().await;
}

#[tokio::test]
async fn only_members_of_a_public_project_see_secret_names_an_exec_job_waits_for() {
    let instance = public_project_with_builds_and_exec_job().await;
    let job = instance.db.rows::<EExecJob>().await.remove(0).id;
    let reason = json!(WaitingReason::ExecWorkers {
        unmet: ExecUnmet {
            nodes: 2,
            secrets: vec!["deploy-password".into()],
            ..ExecUnmet::default()
        },
        connected_workers: 1,
        matching_workers: 0,
    });
    instance
        .db
        .execute(&format!("UPDATE exec_job SET waiting_reason = '{reason}'"))
        .await;

    for path in [
        format!("/exec/{job}"),
        format!("/evals/{}/exec", instance.evaluation),
    ] {
        let [visitor, outsider, member] = instance
            .answers_for_visitor_outsider_and_member(&path)
            .await;
        for body in [&visitor, &outsider] {
            assert!(!body.to_string().contains("deploy-password"), "{body}");
            assert!(body.to_string().contains("\"nodes\":2"), "{body}");
        }
        assert!(member.to_string().contains("deploy-password"), "{member}");
    }
    instance.db.finish().await;
}

#[tokio::test]
async fn only_cache_members_see_pinner_username() {
    let cache = CacheId::now_v7();
    let hash = "b".repeat(32);
    let library = format!("{}-library.drv", "a".repeat(32));
    let db = gradient_fixtures::shape::shape()
        .evaluation(EvaluationId::now_v7())
        .derivation(&library)
        .output(&hash)
        .cached_output(&library)
        .into_cache(cache)
        .with_legacy_cached_path_before_producer_tracking()
        .into_database()
        .await;
    let conn = db.connection();
    let (member, member_bearer) = add_user_with_session(&db, "member").await;
    let (_, outsider) = add_user_with_session(&db, "outsider").await;
    insert::<ECacheUser, _>(
        &conn,
        MCacheUser {
            user: member.id,
            ..rows::cache_member_in(cache, BASE_CACHE_ROLE_VIEW_ID)
        },
    )
    .await
    .expect("the membership is written");
    db.execute(&format!(
        "UPDATE cache SET public = true, active = true; \
         UPDATE cached_path_signature SET pinned_at = now(), pinned_by_user_id = '{}'",
        member.id
    ))
    .await;
    let instance = Instance {
        server: TestState::new()
            .web_db(conn.clone())
            .worker_db(conn.clone())
            .cache_db(conn)
            .server(),
        project: db.rows::<EProject>().await.remove(0),
        task: db.rows::<ETask>().await.remove(0),
        evaluation: EvaluationId::nil(),
        member: member_bearer,
        outsider,
        db,
    };

    let nars = format!("/caches/cache-{}/nars", cache.into_inner().simple());
    for (path, name) in [
        (nars.clone(), "/items/0/pinned_by_username"),
        (format!("{nars}/{hash}"), "/pinned_by_username"),
    ] {
        let answers = instance
            .answers_for_visitor_outsider_and_member(&path)
            .await;
        assert_eq!(
            answers.map(|body| body.pointer(name).cloned()),
            [Some(Value::Null), Some(Value::Null), Some(json!("member"))],
            "{path}"
        );
    }
    instance.db.finish().await;
}

#[tokio::test]
async fn only_members_of_a_public_project_see_the_worker_of_a_build_attempt() {
    let instance = public_project_with_builds_and_exec_job().await;
    let build = instance.db.rows::<EBuildJob>().await.remove(0).id;

    let path = format!("/builds/{build}/attempts");
    let [visitor, outsider, member] = instance
        .answers_for_visitor_outsider_and_member(&path)
        .await;
    assert_eq!(visitor[0]["worker"], Value::Null);
    assert_eq!(outsider[0]["worker"], Value::Null);
    assert_eq!(member[0]["worker"], WORKER);
    instance.db.finish().await;
}

#[tokio::test]
async fn only_members_of_a_public_project_list_members_and_see_creators() {
    let instance = public_project_with_builds_and_exec_job().await;
    let project = format!("/projects/{}", instance.project.name);
    let task = format!("/tasks/{}/{}", instance.project.name, instance.task.name);

    let members = format!("{project}/users");
    let (status, _) = instance.get(None, &members).await;
    assert!(status.is_client_error(), "{status}");
    let (status, _) = instance.get(Some(&instance.outsider), &members).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = instance.get(Some(&instance.member), &members).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for path in [&project, &task] {
        let [visitor, outsider, member] =
            instance.answers_for_visitor_outsider_and_member(path).await;
        assert_eq!(visitor["created_by"], Value::Null, "{path}");
        assert_eq!(outsider["created_by"], Value::Null, "{path}");
        assert!(member["created_by"].is_string(), "{path}: {member}");
    }
    instance.db.finish().await;
}

#[tokio::test]
async fn a_shown_notice_does_not_name_its_author() {
    let instance = public_project_with_builds_and_exec_job().await;
    insert::<ENotice, _>(
        &instance.db.connection(),
        MNotice {
            id: NoticeId::now_v7(),
            project: Some(instance.project.id),
            title: "Maintenance".into(),
            message: "Tonight".into(),
            show_from: now() - chrono::Duration::hours(1),
            created_by: Some(rows::user().id),
            created_at: now(),
            updated_at: now(),
            ..Default::default()
        },
    )
    .await
    .expect("the notice is written");

    let path = format!("/projects/{}/notices/active", instance.project.name);
    for body in instance
        .answers_for_visitor_outsider_and_member(&path)
        .await
    {
        assert_eq!(body[0]["title"], "Maintenance");
        assert_eq!(body[0]["created_by"], Value::Null);
    }
    instance.db.finish().await;
}
