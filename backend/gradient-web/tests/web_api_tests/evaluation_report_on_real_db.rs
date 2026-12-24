/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;

use axum::http::StatusCode;
use axum_test::TestServer;
use gradient_entity::{api, api_key_project_cache_permission, project, user, worker_registration};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::{project_id, task_id, user_id};
use gradient_fixtures::rows;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::SessionId;
use gradient_types::consts::BASE_ROLE_ADMIN_ID;
use gradient_types::ids::*;
use gradient_types::permissions::{Permission, mask_from};
use gradient_web::authorization::hash_api_key;
use sea_orm::{ActiveModelBehavior, ActiveModelTrait, EntityTrait, IntoActiveModel};

struct Instance {
    db: TestDatabase,
    server: TestServer,
    session: String,
    report_url: String,
}

async fn insert<M: IntoActiveModel<A>, A: ActiveModelTrait + ActiveModelBehavior + Send>(
    db: &TestDatabase,
    row: M,
) where
    <A::Entity as EntityTrait>::Model: IntoActiveModel<A>,
{
    row.into_active_model()
        .insert(&db.connection())
        .await
        .expect("the row is written");
}

async fn instance(superuser: bool, public: bool) -> Instance {
    let db = TestDatabase::create().await;
    let session = SessionId::now_v7();
    let other_project = ProjectId::now_v7();
    insert(
        &db,
        user::Model {
            superuser,
            ..rows::user()
        },
    )
    .await;
    insert(&db, rows::live_session(session)).await;
    insert(&db, rows::admin_role()).await;
    insert(
        &db,
        project::Model {
            public,
            ..rows::project()
        },
    )
    .await;
    insert(
        &db,
        project::Model {
            id: other_project,
            name: "other-project".into(),
            ..rows::project()
        },
    )
    .await;
    insert(&db, rows::project_member(BASE_ROLE_ADMIN_ID)).await;
    insert(&db, rows::task()).await;
    let commit = rows::build_request_commit();
    let evaluation = rows::queued_evaluation(task_id(), commit.id);
    let report_url = format!("/api/v1/evals/{}/report", evaluation.id);
    insert(&db, commit).await;
    insert(&db, evaluation).await;
    for (project, worker) in [(project_id(), "own"), (other_project, "foreign")] {
        insert(
            &db,
            worker_registration::Model {
                id: WorkerRegistrationId::now_v7(),
                peer_id: project,
                worker_id: worker.into(),
                display_name: worker.into(),
                ..Default::default()
            },
        )
        .await;
    }
    let conn = db.connection();
    Instance {
        server: TestState::new()
            .web_db(conn.clone())
            .worker_db(conn)
            .server(),
        db,
        session: bearer(session),
        report_url,
    }
}

async fn exported_workers(instance: &Instance) -> BTreeSet<String> {
    exported_values(instance, true, "SELECT worker_id FROM worker_registration").await
}

async fn exported_values(
    instance: &Instance,
    include_instance: bool,
    query: &str,
) -> BTreeSet<String> {
    let response = instance
        .server
        .get(&instance.report_url)
        .add_query_param("anonymize_identities", false)
        .add_query_param("include_instance", include_instance)
        .add_header("authorization", &instance.session)
        .await;
    response.assert_status(StatusCode::OK);
    let file = tempfile::NamedTempFile::new().expect("report file");
    std::fs::write(file.path(), response.as_bytes()).expect("write report");
    let report = rusqlite::Connection::open(file.path()).expect("open report");
    report
        .prepare(query)
        .expect("query")
        .query_map([], |row| row.get(0))
        .expect("rows")
        .collect::<Result<_, _>>()
        .expect("values")
}

#[tokio::test]
async fn project_member_report_has_only_own_workers_superuser_report_has_all_workers() {
    let member = instance(false, false).await;
    assert_eq!(exported_workers(&member).await, ["own".to_owned()].into());
    member.db.finish().await;

    let superuser = instance(true, false).await;
    assert_eq!(
        exported_workers(&superuser).await,
        ["foreign".to_owned(), "own".to_owned()].into()
    );
    superuser.db.finish().await;
}

#[tokio::test]
async fn report_of_a_public_project_hides_names_from_visitors_only() {
    let instance = instance(false, true).await;
    let query = "SELECT author_name FROM \"commit\"";
    assert_eq!(
        exported_values(&instance, false, query).await,
        ["Test User".to_owned()].into()
    );
    instance.db.execute("DELETE FROM project_user").await;
    let hidden = exported_values(&instance, false, query).await;
    assert!(
        hidden.len() == 1 && hidden.iter().all(|name| name.starts_with("user-")),
        "{hidden:?}"
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn api_key_without_view_permission_gets_404_for_report_on_public_project() {
    let instance = instance(false, true).await;
    for (name, permission, status) in [
        (
            "without",
            Permission::TriggerEvaluation,
            StatusCode::NOT_FOUND,
        ),
        ("with", Permission::ViewProject, StatusCode::OK),
    ] {
        let key = ApiId::now_v7();
        insert(
            &instance.db,
            api::Model {
                id: key,
                owned_by: Some(user_id()),
                name: name.into(),
                key: hash_api_key(name),
                ..Default::default()
            },
        )
        .await;
        insert(
            &instance.db,
            api_key_project_cache_permission::Model {
                id: ApiKeyProjectCachePermissionId::now_v7(),
                api: key,
                project: Some(project_id()),
                cache: None,
                permission: mask_from(&[permission]),
            },
        )
        .await;
        instance
            .server
            .get(&instance.report_url)
            .add_query_param("include_instance", false)
            .add_header("authorization", format!("Bearer GRAD{name}"))
            .await
            .assert_status(status);
    }
    instance.db.finish().await;
}
