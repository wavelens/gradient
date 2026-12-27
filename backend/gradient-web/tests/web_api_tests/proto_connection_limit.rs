/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_fixtures::mock::empty_db;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::Extension;
use axum_test::TestServer;
use gradient_core::ServerState;
use gradient_db::proxy_added_workers::{StoredHandshakeProof, replace_proxy_workers};
use gradient_db::rows::insert;
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_entity::worker_registration;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_proto::proto_router;
use gradient_scheduler::Scheduler;
use gradient_test_support::state::{TestState, test_state};
use gradient_types::ids::ProjectCacheId;
use gradient_types::{ECache, EProject, EProjectCache, EUser, EWorkerRegistration, SecretString};
use gradient_wire::ProtoLimiter;
use gradient_wire::messages::{ClientMessage, GradientCapabilities, ServerMessage};
use gradient_wire::session::frame::{ProtoSocket, recv_server_msg, send_client_msg};
use gradient_wire::types::{WorkerAnswer, WorkerListEntry};
use http::header;

fn upgrade_request(server: &TestServer) -> axum_test::TestRequest {
    server
        .get("/proto")
        .add_header(header::CONNECTION, "upgrade")
        .add_header(header::UPGRADE, "websocket")
        .add_header(header::SEC_WEBSOCKET_VERSION, "13")
        .add_header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
}

fn make_server(limiter: Arc<ProtoLimiter>) -> TestServer {
    let state = test_state(empty_db());
    let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
    let app = proto_router()
        .split_for_parts()
        .0
        .with_state(Arc::clone(&state))
        .layer(Extension(scheduler))
        .layer(Extension(limiter))
        .layer(Extension(gradient_proto::SessionsHandle::new()));
    // The in-memory transport is rejecting WS-shaped requests with 426 before the handler body
    // is running. That would mask the limiter behaviour under test.
    TestServer::builder().http_transport().build(app)
}

#[tokio::test(flavor = "multi_thread")]
async fn upgrade_rejected_with_503_and_retry_after_when_limit_exhausted() {
    let limiter = Arc::new(ProtoLimiter::new(1));
    let _hold = limiter.try_acquire().expect("first slot must be free");
    assert_eq!(limiter.in_use(), 1);

    let server = make_server(Arc::clone(&limiter));
    let res = upgrade_request(&server).await;

    res.assert_status(http::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        res.header(header::RETRY_AFTER),
        "10",
        "503 must advertise a retry-after",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn upgrade_proceeds_past_limiter_when_slot_is_free() {
    let limiter = Arc::new(ProtoLimiter::new(1));
    let server = make_server(Arc::clone(&limiter));
    let res = upgrade_request(&server).await;

    assert_ne!(
        res.status_code(),
        http::StatusCode::SERVICE_UNAVAILABLE,
        "fresh limiter must not reject the upgrade",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn slot_is_released_for_subsequent_upgrades_after_drop() {
    let limiter = Arc::new(ProtoLimiter::new(1));
    let hold = limiter.try_acquire().expect("first slot must be free");
    let server = make_server(Arc::clone(&limiter));

    upgrade_request(&server)
        .await
        .assert_status(http::StatusCode::SERVICE_UNAVAILABLE);

    drop(hold);
    let res = upgrade_request(&server).await;
    assert_ne!(
        res.status_code(),
        http::StatusCode::SERVICE_UNAVAILABLE,
        "dropping the prior permit must let the next upgrade through",
    );
}

const PROXY: &str = "00000000-0000-4000-8000-000000000000";
const WORKER_ONE: &str = "00000000-0000-4000-8000-000000000001";
const WORKER_TWO: &str = "00000000-0000-4000-8000-000000000002";

async fn start_server_with_one_connection_per_client(
    db: &TestDatabase,
) -> (Arc<ServerState>, String) {
    let state = TestState::new()
        .worker_db(db.connection())
        .visitor_db(db.connection())
        .config(|config| {
            config.proto.discoverable = true;
            config.proto.max_connections_per_ip = NonZeroUsize::MIN;
        })
        .build();
    let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
    scheduler
        .spawn_core(None)
        .await
        .expect("the scheduler starts");
    let sessions = gradient_proto::SessionsHandle::new();
    state
        .shutdown
        .supervise_now(sessions.child_spec(Arc::clone(&scheduler)))
        .await
        .expect("the sessions start");
    let limiter = Arc::new(ProtoLimiter::new(256));
    let router = gradient_web::create_router_with_scheduler(
        Arc::clone(&state),
        scheduler,
        sessions,
        limiter,
    )
    .expect("the router builds");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let url = format!(
        "ws://{}/proto",
        listener.local_addr().expect("the listener has an address")
    );
    state.shutdown.spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    (state, url)
}

async fn register_proxy_with_two_workers(db: &TestDatabase) -> Vec<(String, WorkerAnswer)> {
    let conn = db.connection();
    let project = rows::project().id;
    let proxy = worker_registration::Model {
        peer_id: project,
        worker_id: PROXY.into(),
        created_by: None,
        can_manage_workers: true,
        max_added_workers: 50,
        ..rows::worker_registration(true, true)
    };
    let proof = StoredHandshakeProof {
        proven_peer_token_hashes: vec![(project.to_string(), proxy.token_hash.clone())],
        dialed: None,
    };
    let link = rows::project_cache_link(
        ProjectCacheId::now_v7(),
        project,
        rows::cache().id,
        CacheSubscriptionMode::ReadWrite,
    );
    insert::<EUser, _>(&conn, rows::user())
        .await
        .expect("the row is written");
    insert::<EProject, _>(&conn, rows::project())
        .await
        .expect("the row is written");
    insert::<ECache, _>(&conn, rows::cache())
        .await
        .expect("the row is written");
    insert::<EProjectCache, _>(&conn, link)
        .await
        .expect("the row is written");
    insert::<EWorkerRegistration, _>(&conn, proxy)
        .await
        .expect("the row is written");
    let workers = [WORKER_ONE, WORKER_TWO].map(|worker_id| WorkerListEntry {
        worker_id: worker_id.into(),
        display_name: "VM".into(),
        wants_signin: true,
    });
    let connection = db.ensure_open_worker_connection_id(PROXY).await;
    replace_proxy_workers(&conn, PROXY, connection, &proof, 50, &workers)
        .await
        .expect("the list is stored")
        .expect("the session of the proxy is open")
        .answers
}

async fn open_worker_socket(url: &str) -> ProtoSocket {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match gradient_wire::client::dial(url).await {
                Ok(socket) => return socket,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .expect("the server accepts the connection within the time limit")
}

async fn worker_sign_in_reply(
    socket: &mut ProtoSocket,
    worker_id: &str,
    token: SecretString,
) -> ServerMessage {
    let hello = ClientMessage::InitConnection {
        capabilities: GradientCapabilities {
            build: true,
            ..Default::default()
        },
        id: worker_id.into(),
    };
    send_client_msg(socket, &hello)
        .await
        .expect("the message is sent");
    let challenge = recv_server_msg(socket).await.expect("the server answers");
    assert!(matches!(challenge, ServerMessage::AuthChallenge { .. }));
    let response = ClientMessage::AuthResponse {
        tokens: vec![("*".into(), token)],
    };
    send_client_msg(socket, &response)
        .await
        .expect("the message is sent");
    recv_server_msg(socket).await.expect("the server answers")
}

#[tokio::test(flavor = "multi_thread")]
async fn added_workers_do_not_use_up_the_limit_per_address() {
    let db = TestDatabase::create().await;
    let answers = register_proxy_with_two_workers(&db).await;
    let (_state, url) = start_server_with_one_connection_per_client(&db).await;

    let mut workers = Vec::new();
    for (worker_id, answer) in answers {
        let WorkerAnswer::Accepted {
            sign_in_token: Some(token),
        } = answer
        else {
            panic!("expected a token for {worker_id}, got {answer:?}");
        };
        let mut socket = open_worker_socket(&url).await;
        let reply = worker_sign_in_reply(&mut socket, &worker_id, token).await;
        assert!(matches!(reply, ServerMessage::InitAck { .. }), "{reply:?}");
        workers.push(socket);
    }
    let _not_signed_in = open_worker_socket(&url).await;
    let over_the_limit = gradient_wire::client::dial(&url).await;

    for worker in &mut workers {
        send_client_msg(worker, &ClientMessage::ReauthRequest)
            .await
            .unwrap();
        let reply = recv_server_msg(worker).await.unwrap();
        assert!(
            matches!(reply, ServerMessage::AuthUpdate { .. }),
            "{reply:?}"
        );
    }
    assert!(over_the_limit.is_err());
    db.finish().await;
}
