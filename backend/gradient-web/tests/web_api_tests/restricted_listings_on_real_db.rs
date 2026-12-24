/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use axum_test::TestServer;
use gradient_db::rows::insert;
use gradient_entity::team_project;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer_for_user;
use gradient_types::consts::{BASE_ROLE_ADMIN_ID, BASE_ROLE_VIEW_ID};
use gradient_types::*;
use serde_json::{Value, json};

struct Instance {
    db: TestDatabase,
    server: TestServer,
    viewer: String,
    admin: String,
    superuser: String,
}

impl Instance {
    async fn names(&self, bearer: &str, path: &str, list: &str, field: &str) -> Vec<String> {
        let (status, body) = self.get(bearer, path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        let rows = if list.is_empty() { &body } else { &body[list] };
        rows.as_array()
            .expect("a list")
            .iter()
            .map(|row| row[field].as_str().unwrap_or("-").to_owned())
            .collect()
    }

    async fn get(&self, bearer: &str, path: &str) -> (StatusCode, Value) {
        let response = self
            .server
            .get(&format!("/api/v1{path}"))
            .add_header("authorization", bearer)
            .await;
        let body = serde_json::from_str::<Value>(&response.text()).unwrap_or_default();
        (response.status_code(), body["message"].clone())
    }
}

async fn add_user(db: &TestDatabase, user: MUser) -> String {
    let conn = db.connection();
    insert::<EUser, _>(&conn, user.clone())
        .await
        .expect("the user is written");
    let session = SessionId::now_v7();
    let row = MSession {
        user_id: user.id,
        ..rows::live_session(session)
    };
    insert::<ESession, _>(&conn, row)
        .await
        .expect("the session is written");
    bearer_for_user(user.id, session)
}

fn named(name: &str) -> MUser {
    MUser {
        id: UserId::now_v7(),
        username: name.into(),
        name: name.into(),
        email: format!("{name}@example.com"),
        ..rows::user()
    }
}

async fn instance(restrict_listings: bool) -> Instance {
    let db = TestDatabase::create().await;
    let conn = db.connection();
    let (viewer, admin) = (named("viewer"), named("admin"));
    let root = MUser {
        superuser: true,
        ..named("root")
    };
    let former_root = MUser {
        active: false,
        ..MUser {
            superuser: true,
            ..named("former-root")
        }
    };
    let viewer_bearer = add_user(&db, viewer.clone()).await;
    let admin_bearer = add_user(&db, admin.clone()).await;
    let superuser_bearer = add_user(&db, root).await;
    add_user(&db, former_root).await;
    add_user(&db, rows::user()).await;

    for role in [rows::admin_role(), rows::view_role()] {
        insert::<ERole, _>(&conn, role).await.expect("a role");
    }
    insert::<EProject, _>(&conn, rows::project())
        .await
        .expect("a project");
    let secret = rows::project_with_id(ProjectId::now_v7(), "secret-project");
    insert::<EProject, _>(&conn, secret.clone())
        .await
        .expect("a second project");
    for (user, role) in [
        (viewer.id, BASE_ROLE_VIEW_ID),
        (admin.id, BASE_ROLE_ADMIN_ID),
    ] {
        let member = MProjectUser {
            user,
            ..rows::project_member(role)
        };
        insert::<EProjectUser, _>(&conn, member)
            .await
            .expect("a project member");
    }

    insert::<ETeam, _>(&conn, rows::team())
        .await
        .expect("a team");
    let foreign = MTeam {
        id: TeamId::now_v7(),
        name: "foreign".into(),
        display_name: "Foreign".into(),
        ..rows::team()
    };
    insert::<ETeam, _>(&conn, foreign).await.expect("a team");
    for (user, role) in [(viewer.id, TeamRole::Member), (admin.id, TeamRole::Admin)] {
        let member = MTeamUser {
            id: TeamUserId::now_v7(),
            user,
            ..rows::team_member(role)
        };
        insert::<ETeamUser, _>(&conn, member)
            .await
            .expect("a team member");
    }
    for project in [rows::project().id, secret.id] {
        let grant = team_project::Model {
            id: TeamProjectId::now_v7(),
            team: rows::team().id,
            project,
            role: None,
            includes_users: false,
            includes_workers: true,
            grant_source: Default::default(),
            created_at: rows::project().created_at,
        };
        insert::<team_project::Entity, _>(&conn, grant)
            .await
            .expect("a grant");
    }
    let mut worker = rows::worker_registration(true, true);
    worker.peer_id = rows::project().id;
    worker.worker_id = "rack-7".into();
    worker.display_name = "Rack 7".into();
    worker.url = Some("wss://rack-7.internal.example".into());
    worker.created_by = None;
    insert::<EWorkerRegistration, _>(&conn, worker)
        .await
        .expect("a worker");

    let server = TestState::new()
        .web_db(conn.clone())
        .worker_db(conn)
        .config(move |config| config.trust.restrict_listings = restrict_listings)
        .server();
    Instance {
        db,
        server,
        viewer: viewer_bearer,
        admin: admin_bearer,
        superuser: superuser_bearer,
    }
}

#[tokio::test]
async fn user_search_finds_inactive_accounts_only_for_superusers() {
    let instance = instance(false).await;
    let search = |bearer: String| {
        let instance = &instance;
        async move {
            instance
                .names(&bearer, "/user/search?q=root", "", "username")
                .await
        }
    };

    assert_eq!(search(instance.viewer.clone()).await, ["root"]);
    assert_eq!(
        search(instance.superuser.clone()).await,
        ["former-root", "root"]
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn restricted_user_search_needs_the_exact_username_or_email() {
    let instance = instance(true).await;
    let viewer = &instance.viewer;
    for (query, expected) in [
        ("adm", vec![]),
        ("admin", vec!["admin"]),
        ("Admin@Example.com", vec!["admin"]),
        ("example.com", vec![]),
        ("%25", vec![]),
        ("former-root", vec![]),
    ] {
        let path = format!("/user/search?q={query}");
        assert_eq!(
            instance.names(viewer, &path, "", "username").await,
            expected,
            "{query}"
        );
    }
    let superuser = &instance.superuser;
    let found = instance
        .names(superuser, "/user/search?q=adm", "", "username")
        .await;
    assert_eq!(found, ["admin"]);
    instance.db.finish().await;
}

#[tokio::test]
async fn restricted_team_list_shows_only_own_teams() {
    let own = rows::team().name;
    let open = instance(false).await;
    let everyone = open.names(&open.viewer, "/teams/all", "", "name").await;
    assert_eq!(everyone.len(), 2);
    open.db.finish().await;

    let restricted = instance(true).await;
    let listed = restricted
        .names(&restricted.viewer, "/teams/all", "", "name")
        .await;
    assert_eq!(listed, [own]);
    let listed = restricted
        .names(&restricted.superuser, "/teams/all", "", "name")
        .await;
    assert_eq!(listed.len(), 2);
    restricted.db.finish().await;
}

#[tokio::test]
async fn restricted_team_grants_hide_private_names_from_members_who_cannot_open_them() {
    let path = format!("/teams/{}/grants", rows::team().name);
    let own = rows::project().name;
    for (restricted, projects) in [
        (false, vec!["secret-project", &own]),
        (true, vec![own.as_str()]),
    ] {
        let instance = instance(restricted).await;
        let viewer = &instance.viewer;
        assert_eq!(
            instance.names(viewer, &path, "projects", "project").await,
            projects
        );
        let admin = &instance.admin;
        let granted = instance.names(admin, &path, "projects", "project").await;
        assert_eq!(granted, ["secret-project", &own]);
        instance.db.finish().await;
    }
}

#[tokio::test]
async fn restricted_access_list_shows_superusers_only_to_managers_of_members() {
    let path = format!("/projects/{}/access", rows::project().name);
    for (restricted, seen_by_viewer) in [
        (false, vec!["admin", "root", "viewer"]),
        (true, vec!["admin", "viewer"]),
    ] {
        let instance = instance(restricted).await;
        let listed = instance.names(&instance.viewer, &path, "", "user").await;
        assert_eq!(listed, seen_by_viewer);
        let listed = instance.names(&instance.admin, &path, "", "user").await;
        assert_eq!(listed, ["admin", "root", "viewer"]);
        instance.db.finish().await;
    }
}

#[tokio::test]
async fn restricted_worker_list_shows_urls_only_to_managers_of_workers() {
    let path = format!("/projects/{}/workers", rows::project().name);
    let url = "wss://rack-7.internal.example";
    for (restricted, seen_by_viewer) in [(false, url), (true, "-")] {
        let instance = instance(restricted).await;
        let listed = instance.names(&instance.viewer, &path, "", "url").await;
        assert_eq!(listed, [seen_by_viewer]);
        let listed = instance.names(&instance.admin, &path, "", "url").await;
        assert_eq!(listed, [url]);
        instance.db.finish().await;
    }
}

#[tokio::test]
async fn worker_test_answers_not_found_for_workers_of_other_projects() {
    let instance = instance(false).await;
    for (worker, status) in [
        ("rack-7", StatusCode::OK),
        ("rack-8", StatusCode::NOT_FOUND),
    ] {
        let response = instance
            .server
            .post(&format!(
                "/api/v1/projects/{}/workers/{worker}/test",
                rows::project().name
            ))
            .add_header("authorization", instance.admin.clone())
            .await;
        assert_eq!(response.status_code(), status, "{worker}");
        if status == StatusCode::OK {
            let body: Value = response.json();
            assert_eq!(body["message"]["connected"], json!(false));
        }
    }
    instance.db.finish().await;
}
