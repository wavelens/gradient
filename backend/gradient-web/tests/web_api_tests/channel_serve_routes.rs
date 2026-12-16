/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use axum::extract::connect_info::MockConnectInfo;
use axum::http::StatusCode;
use axum_test::TestServer;
use base64::Engine;
use gradient_entity::build::BuildStatus;
use gradient_entity::ids::*;
use gradient_entity::{
    api, build_job, cache, channel_update, commit, derivation, derivation_build, evaluation,
    pending_delivery, project, project_user, role, session, task, user,
};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::{commit_id, task_id, user_id};
use gradient_fixtures::rows;
use gradient_fixtures::test_date;
use gradient_storage::NarStore;
use gradient_test_support::prelude::test_cli;
use gradient_test_support::state::TestState;
use gradient_test_support::web::{
    api_key_project_permission_rows, mock_api_key_cache_permission_rows,
};
use gradient_test_support::web::{bearer, bearer_for_user};
use gradient_types::TaskKind;
use gradient_types::branch_key;
use gradient_types::consts::BASE_ROLE_VIEW_ID;
use gradient_types::permissions::{CachePermission, Permission, cache_mask_from, mask_from};
use sea_orm::{DatabaseConnection, EntityTrait, IntoActiveModel};
use std::net::SocketAddr;

const TARBALL: &[u8] = b"channel tarball bytes";
const API_KEY: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const CHANNEL: &str = "/channel/test-project/test-task";

struct ChannelRouteSetup {
    db: TestDatabase,
    server: TestServer,
    session: SessionId,
    current: ChannelUpdateId,
    removed: ChannelUpdateId,
    evaluation: EvaluationId,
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

async fn create_channel_route_test_fixtures(
    project_row: project::Model,
    kind: TaskKind,
) -> ChannelRouteSetup {
    let db = TestDatabase::create().await;
    let conn = db.connection();
    let session = SessionId::now_v7();
    insert::<user::Entity>(&conn, rows::user()).await;
    insert::<session::Entity>(&conn, rows::live_session(session)).await;
    insert::<project::Entity>(&conn, project_row).await;
    insert::<role::Entity>(&conn, rows::view_role()).await;
    insert::<project_user::Entity>(&conn, rows::project_member(BASE_ROLE_VIEW_ID)).await;
    insert::<task::Entity>(
        &conn,
        task::Model {
            kind,
            channel_branch: Some("main".into()),
            ..rows::task()
        },
    )
    .await;
    insert_api_key_with_view_project_permission(&conn, API_KEY, user_id(), None, None).await;
    insert::<commit::Entity>(
        &conn,
        commit::Model {
            id: commit_id(),
            hash: vec![0xab; 20],
            ..rows::build_request_commit()
        },
    )
    .await;
    let older_evaluation_id = EvaluationId::now_v7();
    let evaluation = EvaluationId::now_v7();
    for (id, offset) in [(older_evaluation_id, 30), (evaluation, 60)] {
        insert::<evaluation::Entity>(
            &conn,
            evaluation::Model {
                branch: branch_key::branch("main"),
                ..rows::eval_at(id, offset)
            },
        )
        .await;
    }

    let cli = test_cli();
    let nar_storage = NarStore::local(&cli.server.base_dir).unwrap();
    let staged = cli.server.base_dir.join("tarball.partial");
    std::fs::write(&staged, TARBALL).unwrap();
    let key = "channel-tarballs/test-task/current.tar.zst";
    nar_storage.upload_tarball(key, &staged).await.unwrap();

    let current = ChannelUpdateId::now_v7();
    let removed = ChannelUpdateId::now_v7();
    for (id, evaluation_id, tarball, offset) in [
        (removed, older_evaluation_id, None, 1),
        (current, evaluation, Some(key.to_owned()), 2),
    ] {
        insert::<channel_update::Entity>(
            &conn,
            channel_update::Model {
                id,
                task: task_id(),
                evaluation: Some(evaluation_id),
                commit_hash: vec![0xab; 20],
                advanced_at: test_date() + chrono::Duration::hours(offset),
                evaluation_created_at: test_date(),
                tarball,
                has_default_nix: true,
            },
        )
        .await;
    }

    let state = TestState::new()
        .web_db(conn.clone())
        .worker_db(conn)
        .nar_storage(nar_storage)
        .build();
    let peer: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let router = gradient_web::create_router(state)
        .unwrap()
        .layer(MockConnectInfo(peer));
    ChannelRouteSetup {
        db,
        server: TestServer::new(router),
        session,
        current,
        removed,
        evaluation,
    }
}

async fn insert_api_key_with_view_project_permission(
    conn: &DatabaseConnection,
    raw: &str,
    owner: UserId,
    project: Option<ProjectId>,
    cache: Option<CacheId>,
) {
    let now = chrono::Utc::now().naive_utc();
    let id = ApiId::now_v7();
    insert::<api::Entity>(
        conn,
        api::Model {
            id,
            owned_by: Some(owner),
            name: raw[..8].into(),
            key: gradient_web::authorization::hash_api_key(raw),
            last_used_at: now,
            created_at: now,
            permission: if project.is_none() && cache.is_none() {
                mask_from(&[Permission::ViewProject])
            } else {
                0
            },
            ..Default::default()
        },
    )
    .await;
    let rows = match (project, cache) {
        (Some(project), _) => api_key_project_permission_rows(
            id,
            Some(project),
            mask_from(&[Permission::ViewProject]),
        ),
        (None, Some(cache)) => mock_api_key_cache_permission_rows(
            id,
            cache,
            cache_mask_from(&[CachePermission::ViewCache]),
        ),
        (None, None) => Vec::new(),
    };
    for row in rows {
        insert::<gradient_entity::api_key_project_cache_permission::Entity>(conn, row).await;
    }
}

fn basic_auth_header(raw: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("nix:GRAD{raw}"));
    format!("Basic {encoded}")
}

fn update_tarball_url(update: ChannelUpdateId) -> String {
    format!("http://127.0.0.1:3000{CHANNEL}/updates/{update}/nixexprs.tar.zst")
}

#[tokio::test]
async fn test_public_channel_tarball_redirect_and_update_routes() {
    let setup = create_channel_route_test_fixtures(
        rows::public_project(),
        TaskKind::BuildAndPublishChannel,
    )
    .await;
    let immutable = update_tarball_url(setup.current);

    let redirect = setup
        .server
        .get(&format!("{CHANNEL}/nixexprs.tar.xz"))
        .await;
    redirect.assert_status(StatusCode::FOUND);
    assert_eq!(redirect.header("location"), immutable.as_str());
    assert_eq!(
        redirect.header("link"),
        format!("<{immutable}>; rel=\"immutable\"").as_str()
    );

    let state = setup.server.get(CHANNEL).await;
    state.assert_status_ok();
    let state: serde_json::Value = state.json();
    assert_eq!(state["commit"], "ab".repeat(20));
    assert_eq!(state["update"], setup.current.to_string());

    let revision = setup.server.get(&format!("{CHANNEL}/git-revision")).await;
    revision.assert_status_ok();
    assert_eq!(revision.text(), "ab".repeat(20));

    let path = immutable.trim_start_matches("http://127.0.0.1:3000");
    let tarball = setup.server.get(path).await;
    tarball.assert_status_ok();
    let etag = format!("\"{}\"", setup.current);
    assert_eq!(tarball.header("etag"), etag.as_str());
    assert_eq!(
        tarball.header("content-length"),
        TARBALL.len().to_string().as_str()
    );
    assert_eq!(tarball.as_bytes().as_ref(), TARBALL);

    let unchanged = setup
        .server
        .get(path)
        .add_header("if-none-match", etag)
        .await;
    unchanged.assert_status(StatusCode::NOT_MODIFIED);
    setup.db.finish().await;
}

#[tokio::test]
async fn private_project_channel_basic_auth() {
    let setup =
        create_channel_route_test_fixtures(rows::project(), TaskKind::BuildAndPublishChannel).await;

    for path in [
        CHANNEL.to_owned(),
        format!("{CHANNEL}/nixexprs.tar.xz"),
        format!("{CHANNEL}/updates/{}/nixexprs.tar.zst", setup.current),
        "/channel/missing-project/test-task".to_owned(),
    ] {
        let refused = setup.server.get(&path).await;
        refused.assert_status(StatusCode::UNAUTHORIZED);
        assert_eq!(
            refused.header("www-authenticate"),
            "Basic realm=\"Gradient\""
        );
    }

    let redirect = setup
        .server
        .get(&format!("{CHANNEL}/nixexprs.tar.xz"))
        .add_header("authorization", basic_auth_header(API_KEY))
        .await;
    redirect.assert_status(StatusCode::FOUND);
    assert_eq!(
        redirect.header("location"),
        update_tarball_url(setup.current).as_str()
    );

    let tarball = setup
        .server
        .get(&format!(
            "{CHANNEL}/updates/{}/nixexprs.tar.zst",
            setup.current
        ))
        .add_header("authorization", basic_auth_header(API_KEY))
        .await;
    tarball.assert_status_ok();
    assert_eq!(tarball.as_bytes().as_ref(), TARBALL);
    setup.db.finish().await;
}

#[tokio::test]
async fn removed_tarball_url_returns_gone() {
    let setup = create_channel_route_test_fixtures(
        rows::public_project(),
        TaskKind::BuildAndPublishChannel,
    )
    .await;
    setup
        .server
        .get(&format!(
            "{CHANNEL}/updates/{}/nixexprs.tar.zst",
            setup.removed
        ))
        .await
        .assert_status(StatusCode::GONE);
    setup
        .server
        .get(&format!(
            "{CHANNEL}/updates/{}/nixexprs.tar.zst",
            ChannelUpdateId::now_v7()
        ))
        .await
        .assert_status_not_found();
    setup.db.finish().await;
}

#[tokio::test]
async fn test_channel_route_404() {
    let build_only =
        create_channel_route_test_fixtures(rows::public_project(), TaskKind::BuildOnly).await;
    for path in [
        CHANNEL.to_owned(),
        format!("{CHANNEL}/nixexprs.tar.xz"),
        format!("{CHANNEL}/git-revision"),
    ] {
        build_only.server.get(&path).await.assert_status_not_found();
    }
    build_only
        .server
        .get("/api/v1/tasks/test-project/test-task/channel")
        .add_header("authorization", bearer(build_only.session))
        .await
        .assert_status_not_found();

    let without_update = create_channel_route_test_fixtures(
        rows::public_project(),
        TaskKind::BuildAndPublishChannel,
    )
    .await;
    channel_update::Entity::delete_many()
        .exec(&without_update.db.connection())
        .await
        .unwrap();
    for path in [CHANNEL.to_owned(), format!("{CHANNEL}/nixexprs.tar.xz")] {
        without_update
            .server
            .get(&path)
            .await
            .assert_status_not_found();
    }
    build_only.db.finish().await;
    without_update.db.finish().await;
}

#[tokio::test]
async fn test_get_channel_returns_url_update_evaluation_history() {
    let setup =
        create_channel_route_test_fixtures(rows::project(), TaskKind::BuildAndPublishChannel).await;
    let response = setup
        .server
        .get("/api/v1/tasks/test-project/test-task/channel")
        .add_header("authorization", bearer(setup.session))
        .await;
    response.assert_status_ok();
    let channel: serde_json::Value = response.json();
    let channel = &channel["message"];
    assert_eq!(channel["url"], format!("http://127.0.0.1:3000{CHANNEL}"));
    assert_eq!(channel["channel_branch"], "main");
    assert_eq!(channel["current_update"]["id"], setup.current.to_string());
    assert_eq!(
        channel["current_update"]["tarball_url"],
        update_tarball_url(setup.current)
    );
    assert_eq!(
        channel["latest_evaluation"]["id"],
        setup.evaluation.to_string()
    );
    assert_eq!(channel["latest_evaluation"]["status"], "Completed");
    assert_eq!(channel["latest_evaluation"]["commit"], "ab".repeat(20));
    let history: Vec<_> = channel["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|update| update["id"].clone())
        .collect();
    assert_eq!(
        history,
        [
            serde_json::json!(setup.current.to_string()),
            serde_json::json!(setup.removed.to_string())
        ]
    );
    assert!(channel["history"][1]["tarball_url"].is_null());
    assert!(channel["last_failure"].is_null());
    setup.db.finish().await;
}

#[tokio::test]
async fn test_get_channel_shows_the_publish_failure_text_to_members_only() {
    let setup = create_channel_route_test_fixtures(
        rows::public_project(),
        TaskKind::BuildAndPublishChannel,
    )
    .await;
    let internal_error = "upload to s3://internal-bucket/channel-tarballs failed";
    setup
        .db
        .execute(&format!(
            "UPDATE pending_delivery SET last_error = '{internal_error}', delivered_at = NULL \
             WHERE kind = {}",
            i16::from(pending_delivery::PendingDeliveryKind::ChannelAdvance)
        ))
        .await;
    let failure_text = |authorization: Option<String>| {
        let mut request = setup
            .server
            .get("/api/v1/tasks/test-project/test-task/channel");
        if let Some(authorization) = authorization {
            request = request.add_header("authorization", authorization);
        }
        async move {
            let response = request.await;
            response.assert_status_ok();
            let channel: serde_json::Value = response.json();
            channel["message"]["last_failure"]["error"]
                .as_str()
                .unwrap()
                .to_owned()
        }
    };

    assert_eq!(
        failure_text(Some(bearer(setup.session))).await,
        internal_error
    );
    let public_text = failure_text(None).await;
    assert!(!public_text.is_empty());
    assert!(!public_text.contains("s3://"), "{public_text}");
    setup.db.finish().await;
}

async fn insert_builds_of_evaluation(
    conn: &DatabaseConnection,
    evaluation: EvaluationId,
    statuses: &[BuildStatus],
) {
    for (index, status) in statuses.iter().enumerate() {
        let derivation_id = DerivationId::now_v7();
        insert::<derivation::Entity>(
            conn,
            rows::derivation_named(derivation_id, &format!("package-{index}")),
        )
        .await;
        let shared_build = DerivationBuildId::now_v7();
        insert::<derivation_build::Entity>(
            conn,
            derivation_build::Model {
                id: shared_build,
                derivation: derivation_id,
                status: *status,
                created_at: test_date(),
                updated_at: test_date(),
                ..Default::default()
            },
        )
        .await;
        insert::<build_job::Entity>(
            conn,
            build_job::Model {
                id: BuildJobId::now_v7(),
                evaluation,
                derivation: derivation_id,
                derivation_build: shared_build,
                score_breakdown: serde_json::json!({}),
                created_at: test_date(),
                ..Default::default()
            },
        )
        .await;
    }
}

#[tokio::test]
async fn test_get_channel_counts_total_and_failed_builds_of_the_newest_evaluation() {
    let setup =
        create_channel_route_test_fixtures(rows::project(), TaskKind::BuildAndPublishChannel).await;
    insert_builds_of_evaluation(
        &setup.db.connection(),
        setup.evaluation,
        &[
            BuildStatus::FailedPermanent,
            BuildStatus::DependencyFailed,
            BuildStatus::Completed,
            BuildStatus::Skipped,
        ],
    )
    .await;
    let response = setup
        .server
        .get("/api/v1/tasks/test-project/test-task/channel")
        .add_header("authorization", bearer(setup.session))
        .await;
    response.assert_status_ok();
    let channel: serde_json::Value = response.json();
    assert_eq!(channel["message"]["latest_evaluation"]["total_builds"], 3);
    assert_eq!(channel["message"]["latest_evaluation"]["failed_builds"], 2);
    setup.db.finish().await;
}

#[tokio::test]
async fn test_project_channels_lists_every_channel_task_for_members_only() {
    let setup =
        create_channel_route_test_fixtures(rows::project(), TaskKind::BuildAndPublishChannel).await;
    let conn = setup.db.connection();
    insert_builds_of_evaluation(
        &conn,
        setup.evaluation,
        &[BuildStatus::FailedTimeout, BuildStatus::Completed],
    )
    .await;
    let never_advanced = TaskId::now_v7();
    insert::<task::Entity>(
        &conn,
        task::Model {
            id: never_advanced,
            name: "a-never-advanced".into(),
            kind: TaskKind::BuildAndPublishChannel,
            channel_branch: Some("release".into()),
            ..rows::task()
        },
    )
    .await;
    insert::<task::Entity>(
        &conn,
        task::Model {
            id: TaskId::now_v7(),
            name: "build-only".into(),
            ..rows::task()
        },
    )
    .await;

    let response = setup
        .server
        .get("/api/v1/projects/test-project/published-channels")
        .add_header("authorization", bearer(setup.session))
        .await;
    response.assert_status_ok();
    let body: serde_json::Value = response.json();
    let channels = body["message"].as_array().unwrap();
    let names: Vec<_> = channels.iter().map(|c| c["name"].clone()).collect();
    assert_eq!(names, ["a-never-advanced", "test-task"]);

    assert_eq!(channels[0]["channel_branch"], "release");
    assert!(channels[0]["current_update"].is_null());
    assert!(channels[0]["latest_evaluation"].is_null());

    let published = &channels[1];
    assert_eq!(published["url"], format!("http://127.0.0.1:3000{CHANNEL}"));
    assert_eq!(published["channel_branch"], "main");
    assert_eq!(published["current_update"]["id"], setup.current.to_string());
    assert_eq!(
        published["current_update"]["tarball_url"],
        update_tarball_url(setup.current)
    );
    assert_eq!(published["current_update"]["commit"], "ab".repeat(20));
    let latest = &published["latest_evaluation"];
    assert_eq!(latest["id"], setup.evaluation.to_string());
    assert_eq!(latest["status"], "Completed");
    assert_eq!(latest["commit"], "ab".repeat(20));
    assert_eq!(latest["total_builds"], 2);
    assert_eq!(latest["failed_builds"], 1);

    let non_member = UserId::now_v7();
    insert::<user::Entity>(
        &conn,
        user::Model {
            id: non_member,
            username: "non-member".into(),
            email: "non-member@example.com".into(),
            ..rows::user()
        },
    )
    .await;
    let non_member_session = SessionId::now_v7();
    insert::<session::Entity>(
        &conn,
        session::Model {
            user_id: non_member,
            ..rows::live_session(non_member_session)
        },
    )
    .await;
    setup
        .server
        .get("/api/v1/projects/test-project/published-channels")
        .add_header(
            "authorization",
            bearer_for_user(non_member, non_member_session),
        )
        .await
        .assert_status_not_found();
    setup
        .server
        .get("/api/v1/projects/test-project/published-channels")
        .await
        .assert_status_not_found();
    setup.db.finish().await;
}

#[tokio::test]
async fn basic_auth_key_for_other_scope_redirects_to_public_tarball() {
    let setup = create_channel_route_test_fixtures(
        rows::public_project(),
        TaskKind::BuildAndPublishChannel,
    )
    .await;
    let conn = setup.db.connection();
    let other_project_id = ProjectId::now_v7();
    insert::<project::Entity>(
        &conn,
        rows::project_with_id(other_project_id, "other-project"),
    )
    .await;
    insert::<cache::Entity>(&conn, rows::cache()).await;
    let binary_cache_api_key = "d".repeat(64);
    let other_project_api_key = "e".repeat(64);
    insert_api_key_with_view_project_permission(
        &conn,
        &binary_cache_api_key,
        user_id(),
        None,
        Some(gradient_fixtures::ids::cache_id()),
    )
    .await;
    insert_api_key_with_view_project_permission(
        &conn,
        &other_project_api_key,
        user_id(),
        Some(other_project_id),
        None,
    )
    .await;

    for raw in [&binary_cache_api_key, &other_project_api_key] {
        let redirect = setup
            .server
            .get(&format!("{CHANNEL}/nixexprs.tar.xz"))
            .add_header("authorization", basic_auth_header(raw))
            .await;
        redirect.assert_status(StatusCode::FOUND);
        assert_eq!(
            redirect.header("location"),
            update_tarball_url(setup.current).as_str()
        );
        let tarball = setup
            .server
            .get(&format!(
                "{CHANNEL}/updates/{}/nixexprs.tar.zst",
                setup.current
            ))
            .add_header("authorization", basic_auth_header(raw))
            .await;
        tarball.assert_status_ok();
        assert_eq!(tarball.as_bytes().as_ref(), TARBALL);
    }
    setup.db.finish().await;
}

#[tokio::test]
async fn private_project_non_member_api_key_404_unknown_api_key_401_basic() {
    let setup =
        create_channel_route_test_fixtures(rows::project(), TaskKind::BuildAndPublishChannel).await;
    let conn = setup.db.connection();
    let non_member_user_id = UserId::now_v7();
    insert::<user::Entity>(
        &conn,
        user::Model {
            id: non_member_user_id,
            username: "non-member".into(),
            email: "non-member@example.com".into(),
            ..rows::user()
        },
    )
    .await;
    let non_member_api_key = "f".repeat(64);
    insert_api_key_with_view_project_permission(
        &conn,
        &non_member_api_key,
        non_member_user_id,
        None,
        None,
    )
    .await;

    let tarball = format!("{CHANNEL}/updates/{}/nixexprs.tar.zst", setup.current);
    for path in [
        CHANNEL.to_owned(),
        format!("{CHANNEL}/nixexprs.tar.xz"),
        tarball.clone(),
    ] {
        setup
            .server
            .get(&path)
            .add_header("authorization", basic_auth_header(&non_member_api_key))
            .await
            .assert_status_not_found();
    }
    setup
        .server
        .get("/channel/missing-project/test-task")
        .add_header("authorization", basic_auth_header(&non_member_api_key))
        .await
        .assert_status_not_found();

    let refused = setup
        .server
        .get(&tarball)
        .add_header("authorization", basic_auth_header(&"0".repeat(64)))
        .await;
    refused.assert_status(StatusCode::UNAUTHORIZED);
    assert_eq!(
        refused.header("www-authenticate"),
        "Basic realm=\"Gradient\""
    );
    setup.db.finish().await;
}
