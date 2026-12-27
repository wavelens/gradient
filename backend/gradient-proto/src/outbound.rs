/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gradient_core::ServerState;
use gradient_db::WorkerDb;
use gradient_db::proxy_added_workers::StoredHandshakeProof;
use gradient_entity::{proxy_added_workers, team_worker, worker_registration};
use gradient_types::ids::ProjectId;
use gradient_types::{EProxyAddedWorkers, ETeamWorker, EWorkerRegistration, SecretString};
use gradient_util::error_cause_chain_formatting::error_chain;
use gradient_util::http_base_url::{
    remove_user_name_and_password_from_urls_in_error_text,
    upstream_cache_url_for_display_without_username_password_query_and_fragment,
};
use gradient_util::http_validation::check_worker_url_and_resolve_allowed_socket_addresses;
use gradient_util::supervision::{ChildSpec, Pass, PassError};
use gradient_wire::session::handshake::DialerCredentials;
use gradient_wire::{ProtoLimiter, Rejection};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use tokio::sync::{Mutex, Notify};
use tracing::{debug, error, warn};

use crate::handler::session_authorization::HandshakeProof;
use crate::handler::{SessionHandles, SessionOrigin, SessionsHandle, handle_socket};
use gradient_scheduler::Scheduler;
use gradient_scheduler::connection_failures::ConnectionDirection;

const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const UNDECRYPTABLE: &str =
    "stored connection token cannot be decrypted with the current crypt key";
const NO_FREE_CONNECTION: &str =
    "The server has no free connection for this worker. Raise `proto.maxConnections`.";

type DialNumbersByWorker = Arc<Mutex<HashMap<String, u64>>>;

pub(crate) struct DialTarget {
    pub url: String,
    pub credentials: DialerCredentials,
    pub token_projects: Vec<String>,
    pub team_worker: bool,
    pub can_manage_workers: bool,
    pub handshake_proof: Option<HandshakeProof>,
    pub proxy_requested: bool,
}

pub(crate) enum Dialable {
    Projects {
        projects: Vec<String>,
        team_worker: bool,
    },
    Refused(Rejection),
}

struct DialRow {
    worker_id: String,
    url: String,
    token_peers: Vec<String>,
    projects: Vec<String>,
    token_encrypted: Option<String>,
    idle_reason: Option<Rejection>,
    team_worker: bool,
    can_manage_workers: bool,
}

impl From<worker_registration::Model> for DialRow {
    fn from(reg: worker_registration::Model) -> Self {
        let peer = reg.peer_id.to_string();
        Self {
            token_peers: vec![peer.clone()],
            projects: vec![peer],
            worker_id: reg.worker_id,
            url: reg.url.unwrap_or_default(),
            token_encrypted: reg.token_encrypted,
            idle_reason: None,
            team_worker: false,
            can_manage_workers: reg.can_manage_workers,
        }
    }
}

enum PlannedDial {
    Dial(DialTarget),
    Skip { worker_id: String, reason: String },
}

struct WorkerDial {
    worker_id: String,
    url: String,
    rows: Vec<DialRow>,
}

impl DialRow {
    fn from_team_worker(worker: team_worker::Model, projects: Vec<ProjectId>) -> Self {
        let projects: Vec<String> = projects.iter().map(ToString::to_string).collect();

        Self {
            idle_reason: projects.is_empty().then_some(Rejection::NoProjectGrant),
            token_peers: vec![worker.team.to_string()],
            worker_id: worker.worker_id,
            url: worker.url.unwrap_or_default(),
            projects,
            token_encrypted: worker.token_encrypted,
            team_worker: true,
            can_manage_workers: worker.can_manage_workers,
        }
    }
}

impl WorkerDial {
    fn token_projects(&self) -> Dialable {
        if let Some(reason) = self.rows.iter().find_map(|r| r.idle_reason) {
            return Dialable::Refused(reason);
        }

        let mut projects: Vec<String> = Vec::new();
        for project in self.rows_with_token().flat_map(|r| &r.projects) {
            if !projects.contains(project) {
                projects.push(project.clone());
            }
        }

        if projects.is_empty() {
            Dialable::Refused(Rejection::NoStoredToken)
        } else {
            Dialable::Projects {
                projects,
                team_worker: self.rows.iter().any(|r| r.team_worker),
            }
        }
    }

    fn rows_with_token(&self) -> impl Iterator<Item = &DialRow> {
        self.rows.iter().filter(|r| r.token_encrypted.is_some())
    }
}

struct OutboundConnect {
    handles: SessionHandles,
    scheduler: Arc<Scheduler>,
    sessions: Arc<SessionsHandle>,
    limiter: Arc<ProtoLimiter>,
    connecting: DialNumbersByWorker,
    last_dial_number: AtomicU64,
}

impl Pass for OutboundConnect {
    const NAME: &'static str = "outbound-connect";
    const BUDGET: Duration = Duration::from_secs(60);

    fn period(&self) -> Duration {
        Duration::from_secs(15)
    }

    fn wake(&self) -> Option<Arc<Notify>> {
        Some(self.scheduler.requested_worker_dials.worker_dial_notify())
    }

    async fn run(&self) -> Result<(), PassError> {
        self.connect_to_registered_workers().await;
        Ok(())
    }
}

impl OutboundConnect {
    async fn connect_to_registered_workers(&self) {
        let db = &self.handles.db.worker_db;
        let requested = self.scheduler.requested_worker_dials.take_ids_to_dial();
        let rows = match dial_rows(db, None).await {
            Ok(rows) => rows,
            Err(e) => {
                warn!(error = %e, "failed to query workers for outbound connections");
                self.put_worker_ids_back(requested);
                return;
            }
        };

        let crypt_file = &self.handles.db.config.secrets.crypt_file;
        let decrypt =
            |encrypted: &str| gradient_sources::decrypt_secret(crypt_file, encrypted).ok();
        let mut targets = Vec::new();
        for planned in plan_dials(rows, decrypt) {
            match planned {
                PlannedDial::Dial(target) => targets.push(target),
                PlannedDial::Skip { worker_id, reason } => {
                    record_skip(&self.scheduler, &worker_id, reason).await;
                }
            }
        }
        match plan_worker_dials(db, &targets, &requested).await {
            Ok(added) => targets.extend(added),
            Err(e) => {
                warn!(error = %e, "failed to query added workers for outbound connections");
                self.put_worker_ids_back(requested);
            }
        }
        for target in targets {
            self.start_dial(target).await;
        }
    }

    fn put_worker_ids_back(&self, requested: HashSet<String>) {
        for worker_id in requested {
            self.scheduler
                .requested_worker_dials
                .put_worker_id_back(worker_id);
        }
    }

    async fn try_start_worker_dial(&self, target: &DialTarget) -> Option<u64> {
        let worker_id = &target.credentials.worker_id;
        let connected = self
            .scheduler
            .is_worker_connected_anywhere(worker_id)
            .await
            .unwrap_or(true);
        let mut dial_numbers = self.connecting.lock().await;
        if connected && !target.proxy_requested {
            return None;
        }
        if !connected && dial_numbers.contains_key(worker_id) {
            if target.proxy_requested {
                self.scheduler
                    .requested_worker_dials
                    .put_worker_id_back(worker_id.clone());
            }
            return None;
        }
        let number = self.last_dial_number.fetch_add(1, Ordering::Relaxed);
        dial_numbers.insert(worker_id.clone(), number);
        Some(number)
    }

    async fn start_dial(&self, target: DialTarget) {
        let Some(number) = self.try_start_worker_dial(&target).await else {
            return;
        };
        let handles = self.handles.clone();
        let scheduler = Arc::clone(&self.scheduler);
        let sessions = Arc::clone(&self.sessions);
        let limiter = Arc::clone(&self.limiter);
        let connecting = Arc::clone(&self.connecting);
        let shutdown = handles.db.shutdown.clone();
        shutdown.spawn(async move {
            let worker_id = target.credentials.worker_id.clone();
            let requested = target.proxy_requested;
            let permit = target
                .handshake_proof
                .is_some()
                .then(|| limiter.try_acquire());
            let attached = if matches!(permit, Some(None)) {
                scheduler.connection_failures.record(
                    &worker_id,
                    ConnectionDirection::Outbound,
                    false,
                    NO_FREE_CONNECTION,
                );
                false
            } else {
                dial(&handles, &scheduler, &sessions, target).await
            };
            remove_dial_and_requeue_worker(
                &connecting,
                &scheduler,
                worker_id,
                number,
                requested && !attached,
            )
            .await;
        });
    }
}

async fn remove_dial_and_requeue_worker(
    connecting: &DialNumbersByWorker,
    scheduler: &Scheduler,
    worker_id: String,
    number: u64,
    requeue: bool,
) {
    let mut dial_numbers = connecting.lock().await;
    if dial_numbers.get(&worker_id) == Some(&number) {
        dial_numbers.remove(&worker_id);
    }
    if requeue {
        scheduler
            .requested_worker_dials
            .put_worker_id_back(worker_id);
    }
}

async fn plan_worker_dials(
    db: &WorkerDb,
    proxies: &[DialTarget],
    requested: &HashSet<String>,
) -> Result<Vec<DialTarget>, sea_orm::DbErr> {
    let proxies: HashMap<&str, &DialTarget> = proxies
        .iter()
        .filter(|proxy| proxy.can_manage_workers)
        .map(|proxy| (proxy.credentials.worker_id.as_str(), proxy))
        .collect();
    if proxies.is_empty() {
        return Ok(Vec::new());
    }
    let added = EProxyAddedWorkers::find()
        .filter(proxy_added_workers::Column::ProxyWorkerId.is_in(proxies.keys().copied()))
        .order_by_asc(proxy_added_workers::Column::WorkerId)
        .all(db)
        .await?;

    let mut targets = Vec::new();
    for worker in added {
        let Some(proxy) = proxies.get(worker.proxy_worker_id.as_str()) else {
            continue;
        };
        let proxy_proof: StoredHandshakeProof = match serde_json::from_value(worker.proxy_proof) {
            Ok(proof) => proof,
            Err(error) => {
                warn!(worker_id = %worker.worker_id, proxy_worker_id = %worker.proxy_worker_id, %error, "Failed to read the stored sign-in proof of the proxy for this worker. The server does not connect to the worker.");
                continue;
            }
        };
        if proxy_proof
            .dialed
            .as_ref()
            .is_none_or(|dialed| dialed.url != proxy.url)
        {
            continue;
        }
        targets.push(DialTarget {
            url: proxy.url.clone(),
            proxy_requested: requested.contains(&worker.worker_id),
            credentials: DialerCredentials {
                worker_id: worker.worker_id,
                tokens: proxy.credentials.tokens.clone(),
            },
            token_projects: proxy.token_projects.clone(),
            team_worker: proxy.team_worker,
            can_manage_workers: false,
            handshake_proof: Some(HandshakeProof::ProxyAddedWorker {
                proxy_worker_id: worker.proxy_worker_id,
                proxy_proof,
            }),
        });
    }
    Ok(targets)
}

pub fn outbound_websocket_worker_loop_child_spec(
    state: &ServerState,
    scheduler: Arc<Scheduler>,
    sessions: Arc<SessionsHandle>,
    limiter: Arc<ProtoLimiter>,
) -> ChildSpec {
    ChildSpec::pass(OutboundConnect {
        handles: SessionHandles::from_state(state),
        scheduler,
        sessions,
        limiter,
        connecting: Arc::default(),
        last_dial_number: AtomicU64::default(),
    })
}

pub(crate) async fn dialable(
    db: &WorkerDb,
    worker_id: &str,
    url: &str,
) -> Result<Dialable, sea_orm::DbErr> {
    let rows = dial_rows(db, Some(worker_id)).await?;
    Ok(match group_by_worker(rows).first() {
        Some(group) if group.url == url => group.token_projects(),
        _ => Dialable::Refused(Rejection::WorkerDeactivated),
    })
}

async fn record_skip(scheduler: &Scheduler, worker_id: &str, reason: String) {
    debug!(%worker_id, %reason, "not dialing worker");
    if scheduler
        .is_worker_connected_anywhere(worker_id)
        .await
        .unwrap_or(false)
    {
        return;
    }

    scheduler
        .connection_failures
        .record(worker_id, ConnectionDirection::Outbound, false, reason);
}

async fn dial_rows(db: &WorkerDb, only: Option<&str>) -> Result<Vec<DialRow>, sea_orm::DbErr> {
    let mut registrations = EWorkerRegistration::find()
        .filter(worker_registration::Column::Url.is_not_null())
        .filter(worker_registration::Column::Active.eq(true));
    let mut team_workers = ETeamWorker::find()
        .filter(team_worker::Column::Url.is_not_null())
        .filter(team_worker::Column::Active.eq(true));
    if let Some(worker_id) = only {
        registrations = registrations.filter(worker_registration::Column::WorkerId.eq(worker_id));
        team_workers = team_workers.filter(team_worker::Column::WorkerId.eq(worker_id));
    }

    let registrations = registrations
        .order_by_asc(worker_registration::Column::CreatedAt)
        .all(db)
        .await?;
    let team_workers = team_workers
        .order_by_asc(team_worker::Column::CreatedAt)
        .all(db)
        .await?;

    let mut team_rows = Vec::with_capacity(team_workers.len());
    for worker in team_workers {
        let projects =
            gradient_db::teams::workers::projects_granted_with_workers(db, worker.team).await?;
        team_rows.push(DialRow::from_team_worker(worker, projects));
    }

    Ok(merge_rows(team_rows, registrations))
}

fn merge_rows(
    mut team_rows: Vec<DialRow>,
    registrations: Vec<worker_registration::Model>,
) -> Vec<DialRow> {
    let team_ids: HashSet<String> = team_rows.iter().map(|r| r.worker_id.clone()).collect();
    for reg in registrations {
        if team_ids.contains(&reg.worker_id) {
            warn!(worker_id = %reg.worker_id, "ignoring a registration that reuses a team worker id");
            continue;
        }

        team_rows.push(DialRow::from(reg));
    }

    team_rows
}

fn plan_dials(
    rows: Vec<DialRow>,
    decrypt: impl Fn(&str) -> Option<SecretString>,
) -> Vec<PlannedDial> {
    group_by_worker(rows)
        .into_iter()
        .map(|group| plan_worker(group, &decrypt))
        .collect()
}

fn group_by_worker(rows: Vec<DialRow>) -> Vec<WorkerDial> {
    let mut groups: Vec<WorkerDial> = Vec::new();
    for row in rows.into_iter().filter(|r| !r.url.is_empty()) {
        match groups.iter_mut().find(|g| g.worker_id == row.worker_id) {
            Some(group) if group.url == row.url => group.rows.push(row),
            Some(_) => {}
            None => groups.push(WorkerDial {
                worker_id: row.worker_id.clone(),
                url: row.url.clone(),
                rows: vec![row],
            }),
        }
    }

    groups
}

fn plan_worker(group: WorkerDial, decrypt: &impl Fn(&str) -> Option<SecretString>) -> PlannedDial {
    let (token_projects, team_worker) = match group.token_projects() {
        Dialable::Projects {
            projects,
            team_worker,
        } => (projects, team_worker),
        Dialable::Refused(rejection) => {
            return PlannedDial::Skip {
                worker_id: group.worker_id,
                reason: rejection.to_string(),
            };
        }
    };

    let mut tokens = Vec::new();
    for row in group.rows_with_token() {
        let Some(token) = row.token_encrypted.as_deref().and_then(decrypt) else {
            return PlannedDial::Skip {
                worker_id: group.worker_id.clone(),
                reason: UNDECRYPTABLE.into(),
            };
        };
        tokens.extend(
            row.token_peers
                .iter()
                .map(|peer| (peer.clone(), token.clone())),
        );
    }

    let can_manage_workers = group.rows_with_token().all(|r| r.can_manage_workers);
    PlannedDial::Dial(DialTarget {
        credentials: DialerCredentials {
            worker_id: group.worker_id,
            tokens,
        },
        url: group.url,
        token_projects,
        team_worker,
        can_manage_workers,
        handshake_proof: None,
        proxy_requested: false,
    })
}

async fn dial(
    handles: &SessionHandles,
    scheduler: &Arc<Scheduler>,
    sessions: &Arc<SessionsHandle>,
    target: DialTarget,
) -> bool {
    let worker_id = target.credentials.worker_id.clone();
    let url = target.url.clone();
    let worker_connection_url_without_user_name_password_and_query =
        upstream_cache_url_for_display_without_username_password_query_and_fragment(&url)
            .map(|shown| shown.url);
    debug!(
        %worker_id,
        url = worker_connection_url_without_user_name_password_and_query.as_deref(),
        "connecting outbound to worker"
    );

    let private_networks_allowed = handles
        .db
        .config
        .proto
        .allow_worker_urls_on_private_networks;
    let connect = async {
        let addrs =
            check_worker_url_and_resolve_allowed_socket_addresses(&url, private_networks_allowed)
                .await?;
        gradient_wire::client::dial_with_prechecked_socket_addrs(&url, &addrs, None).await
    };
    match tokio::time::timeout(DIAL_TIMEOUT, connect).await {
        Ok(Ok(socket)) => {
            debug!(
                %worker_id,
                url = worker_connection_url_without_user_name_password_and_query.as_deref(),
                "outbound connection established"
            );
            let attached = handle_socket(
                socket,
                handles.clone(),
                Arc::clone(scheduler),
                Arc::clone(sessions),
                SessionOrigin::ServerDialed(Box::new(target)),
                None,
            )
            .await;
            debug!(%worker_id, "outbound connection closed");
            attached
        }
        Ok(Err(e)) => {
            log_error_that_outbound_worker_connection_failed_with_redacted_url_and_error(
                &worker_id,
                worker_connection_url_without_user_name_password_and_query.as_deref(),
                &e,
            );
            scheduler.connection_failures.record(
                &worker_id,
                ConnectionDirection::Outbound,
                false,
                format!("dial failed: {}", error_chain(e.as_ref())),
            );
            false
        }
        Err(_) => {
            error!(
                %worker_id,
                url = worker_connection_url_without_user_name_password_and_query.as_deref(),
                "outbound connection timed out (10s)"
            );
            scheduler.connection_failures.record(
                &worker_id,
                ConnectionDirection::Outbound,
                false,
                "dial timed out after 10 s",
            );
            false
        }
    }
}

fn log_error_that_outbound_worker_connection_failed_with_redacted_url_and_error(
    worker_id: &str,
    worker_connection_url_without_user_name_password_and_query: Option<&str>,
    error: &anyhow::Error,
) {
    error!(
        %worker_id,
        url = worker_connection_url_without_user_name_password_and_query,
        error = remove_user_name_and_password_from_urls_in_error_text(&error.to_string()),
        "outbound connection failed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_db::proxy_added_workers::StoredDialedProxy;
    use gradient_db::rows::insert;
    use gradient_entity::project_cache::CacheSubscriptionMode;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;
    use gradient_types::ids::{ProjectCacheId, TeamId};
    use gradient_types::{ECache, EProject, EProjectCache, EUser};
    use gradient_wire::messages::{ClientMessage, GradientCapabilities, ServerMessage};
    use gradient_wire::session::frame::{ProtoSocket, recv_server_msg, send_client_msg};
    use tokio::net::TcpListener;
    use tokio_tungstenite::MaybeTlsStream;

    const PROXY: &str = "00000000-0000-4000-8000-000000000000";
    const WORKER_ONE: &str = "00000000-0000-4000-8000-000000000001";
    const WORKER_TWO: &str = "00000000-0000-4000-8000-000000000002";

    struct ConnectTestSetup {
        db: TestDatabase,
        connect: OutboundConnect,
        listener: TcpListener,
        _secret: tempfile::NamedTempFile,
    }

    impl ConnectTestSetup {
        async fn create_connect_setup() -> Self {
            let db = TestDatabase::create().await;
            let conn = db.connection();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}/proto", listener.local_addr().unwrap());
            let (secret, crypt_file) = gradient_graph::testing::secret_file();
            let project = rows::project().id;
            let proxy = worker_registration::Model {
                peer_id: project,
                worker_id: PROXY.into(),
                url: Some(url.clone()),
                token_encrypted: Some(gradient_sources::encrypt_secret(&crypt_file, "t1").unwrap()),
                created_by: None,
                can_manage_workers: true,
                max_added_workers: 50,
                ..rows::worker_registration(true, true)
            };
            let link = rows::project_cache_link(
                ProjectCacheId::now_v7(),
                project,
                rows::cache().id,
                CacheSubscriptionMode::ReadWrite,
            );
            insert::<EUser, _>(&conn, rows::user()).await.unwrap();
            insert::<EProject, _>(&conn, rows::project()).await.unwrap();
            insert::<ECache, _>(&conn, rows::cache()).await.unwrap();
            insert::<EProjectCache, _>(&conn, link).await.unwrap();
            insert::<EWorkerRegistration, _>(&conn, proxy)
                .await
                .unwrap();
            let proof = StoredHandshakeProof {
                proven_peer_token_hashes: Vec::new(),
                dialed: Some(StoredDialedProxy {
                    url,
                    token_projects: vec![project.to_string()],
                    team_worker: false,
                }),
            };
            for worker_id in [WORKER_ONE, WORKER_TWO] {
                let added = proxy_added_workers::Model {
                    worker_id: worker_id.into(),
                    proxy_worker_id: PROXY.into(),
                    display_name: "VM".into(),
                    sign_in_token_hash: None,
                    proxy_proof: serde_json::to_value(&proof).unwrap(),
                    added_at: gradient_types::now(),
                };
                insert::<EProxyAddedWorkers, _>(&conn, added).await.unwrap();
            }

            let state = gradient_test_support::state::TestState::new()
                .worker_db(conn.clone())
                .visitor_db(conn)
                .cli(move |cli| cli.secrets.crypt_file = crypt_file)
                .config(|config| config.proto.allow_worker_urls_on_private_networks = true)
                .build();
            let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
            scheduler.spawn_core(None).await.unwrap();
            let sessions = SessionsHandle::new();
            state
                .shutdown
                .supervise_now(sessions.child_spec(Arc::clone(&scheduler)))
                .await
                .unwrap();
            Self {
                db,
                connect: OutboundConnect {
                    handles: SessionHandles::from_state(&state),
                    scheduler,
                    sessions,
                    limiter: Arc::new(ProtoLimiter::new(8)),
                    connecting: Arc::default(),
                    last_dial_number: AtomicU64::default(),
                },
                listener,
                _secret: secret,
            }
        }

        async fn connect_workers_and_accept(&self, count: usize) -> HashMap<String, ProtoSocket> {
            self.connect.connect_to_registered_workers().await;
            let mut sockets = HashMap::new();
            for _ in 0..count {
                let (worker_id, token, socket) =
                    tokio::time::timeout(DIAL_TIMEOUT, answer_server_sign_in(&self.listener))
                        .await
                        .expect("the server connects within the time limit");
                assert_eq!(token.expose(), "t1");
                assert!(sockets.insert(worker_id, socket).is_none());
            }
            tokio::time::timeout(DIAL_TIMEOUT, async {
                for worker_id in sockets.keys() {
                    while !self.connect.scheduler.is_worker_connected(worker_id).await {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            })
            .await
            .expect("the sessions start within the time limit");
            sockets
        }
    }

    async fn answer_server_sign_in(listener: &TcpListener) -> (String, SecretString, ProtoSocket) {
        let (tcp, _) = listener.accept().await.unwrap();
        let websocket = tokio_tungstenite::accept_async(MaybeTlsStream::Plain(tcp))
            .await
            .unwrap();
        let mut socket = ProtoSocket::tungstenite(websocket);
        let Ok(ServerMessage::Authenticate {
            worker_id,
            mut tokens,
        }) = recv_server_msg(&mut socket).await
        else {
            panic!("the server signs in first on a connection that it opened");
        };
        let hello = ClientMessage::InitConnection {
            capabilities: GradientCapabilities {
                federate: worker_id == PROXY,
                build: true,
                ..Default::default()
            },
            id: worker_id.clone(),
        };
        send_client_msg(&mut socket, &hello).await.unwrap();
        let answer = recv_server_msg(&mut socket).await.unwrap();
        assert!(
            matches!(answer, ServerMessage::InitAck { .. }),
            "{worker_id}: {answer:?}"
        );
        let (_, token) = tokens.remove(0);
        (worker_id, token, socket)
    }

    #[tokio::test]
    async fn the_server_dials_each_listed_worker_of_a_dialed_proxy() {
        let setup = ConnectTestSetup::create_connect_setup().await;
        let connect = &setup.connect;

        let mut sockets = setup.connect_workers_and_accept(3).await;
        assert_eq!(
            sockets.keys().map(String::as_str).collect::<HashSet<_>>(),
            HashSet::from([PROXY, WORKER_ONE, WORKER_TWO])
        );
        assert_eq!(connect.limiter.in_use(), 2);

        setup.connect_workers_and_accept(0).await;
        assert_eq!(connect.last_dial_number.load(Ordering::Relaxed), 3);

        connect
            .scheduler
            .requested_worker_dials
            .add_workers([WORKER_ONE.to_owned()]);
        let returned = setup.connect_workers_and_accept(1).await;
        assert_eq!(connect.last_dial_number.load(Ordering::Relaxed), 4);
        assert!(returned.contains_key(WORKER_ONE));
        let mut replaced = sockets.remove(WORKER_ONE).unwrap();
        tokio::time::timeout(DIAL_TIMEOUT, async {
            while replaced.recv_server_msg().await.is_some() {}
        })
        .await
        .expect("the new session replaces the old one");
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn the_server_dials_only_the_proxy_when_the_switch_is_off() {
        let setup = ConnectTestSetup::create_connect_setup().await;
        setup
            .db
            .execute("UPDATE worker_registration SET can_manage_workers = false")
            .await;

        let sockets = setup.connect_workers_and_accept(1).await;
        let dials = setup.connect.last_dial_number.load(Ordering::Relaxed);
        setup.db.finish().await;

        assert!(sockets.contains_key(PROXY));
        assert_eq!(dials, 1);
    }

    #[tokio::test]
    async fn an_unreadable_proof_stops_only_the_dial_of_its_own_worker() {
        let setup = ConnectTestSetup::create_connect_setup().await;
        setup
            .db
            .execute(&format!(
                "UPDATE proxy_added_workers SET proxy_proof = '{{}}'::jsonb \
                 WHERE worker_id = '{WORKER_ONE}'"
            ))
            .await;

        let sockets = setup.connect_workers_and_accept(2).await;
        let dials = setup.connect.last_dial_number.load(Ordering::Relaxed);
        setup.db.finish().await;

        assert!(sockets.contains_key(PROXY) && sockets.contains_key(WORKER_TWO));
        assert_eq!(dials, 2);
    }

    fn registration(worker_id: &str, peer: &str, url: &str, token: Option<&str>) -> DialRow {
        DialRow {
            worker_id: worker_id.into(),
            url: url.into(),
            token_peers: vec![peer.into()],
            projects: vec![peer.into()],
            token_encrypted: token.map(|t| format!("enc:{t}")),
            idle_reason: None,
            team_worker: false,
            can_manage_workers: false,
        }
    }

    fn plain(encrypted: &str) -> Option<SecretString> {
        encrypted
            .strip_prefix("enc:")
            .map(|token| SecretString::new(token.to_owned()))
    }

    fn only_dial(planned: Vec<PlannedDial>) -> DialTarget {
        let Some([PlannedDial::Dial(target)]) = <[PlannedDial; 1]>::try_from(planned).ok() else {
            panic!("expected exactly one dial");
        };
        target
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, SecretString)> {
        list.iter()
            .map(|(p, t)| (p.to_string(), SecretString::from(*t)))
            .collect()
    }

    #[test]
    fn two_projects_sharing_a_worker_are_dialed_once_with_both_tokens() {
        let target = only_dial(plan_dials(
            vec![
                registration("w1", "p1", "wss://w1.example/proto", Some("t1")),
                registration("w1", "p2", "wss://w1.example/proto", Some("t2")),
            ],
            plain,
        ));

        assert_eq!(target.url, "wss://w1.example/proto");
        assert_eq!(
            target.credentials.tokens,
            pairs(&[("p1", "t1"), ("p2", "t2")])
        );
    }

    #[test]
    fn a_second_url_for_the_same_worker_gets_no_token() {
        let target = only_dial(plan_dials(
            vec![
                registration("w1", "p1", "wss://w1.example/proto", Some("t1")),
                registration("w1", "p2", "wss://elsewhere.example/proto", Some("t2")),
            ],
            plain,
        ));

        assert_eq!(target.url, "wss://w1.example/proto");
        assert_eq!(target.credentials.tokens, pairs(&[("p1", "t1")]));
    }

    #[test]
    fn an_undecryptable_token_skips_the_dial_with_a_reason() {
        let planned = plan_dials(
            vec![registration(
                "w1",
                "p1",
                "wss://w1.example/proto",
                Some("t1"),
            )],
            |_| None,
        );

        assert!(matches!(
            planned.as_slice(),
            [PlannedDial::Skip { reason, .. }] if reason.as_str() == UNDECRYPTABLE
        ));
    }

    #[test]
    fn a_plain_websocket_still_carries_the_tokens() {
        let target = only_dial(plan_dials(
            vec![registration("w1", "p1", "ws://w1.local/proto", Some("t1"))],
            plain,
        ));

        assert_eq!(target.credentials.tokens, pairs(&[("p1", "t1")]));
    }

    #[test]
    fn a_registration_without_a_stored_token_is_not_dialed() {
        let planned = plan_dials(
            vec![registration("w1", "p1", "wss://w1.example/proto", None)],
            plain,
        );

        assert!(matches!(
            planned.as_slice(),
            [PlannedDial::Skip { reason, .. }] if *reason == Rejection::NoStoredToken.to_string()
        ));
    }

    #[test]
    fn the_dial_names_only_the_projects_whose_tokens_it_carries() {
        let target = only_dial(plan_dials(
            vec![
                registration("w1", "p1", "wss://w1.example/proto", Some("t1")),
                registration("w1", "p2", "wss://w1.example/proto", None),
            ],
            plain,
        ));

        assert_eq!(target.token_projects, vec!["p1".to_string()]);
        assert_eq!(target.credentials.tokens, pairs(&[("p1", "t1")]));
    }

    #[test]
    fn a_registration_reusing_a_team_worker_id_does_not_replace_the_team_worker() {
        let granting = ProjectId::now_v7();
        let team = TeamId::now_v7();
        let worker = team_worker::Model {
            team,
            worker_id: "b1".into(),
            url: Some("wss://b1.example/proto".into()),
            token_encrypted: Some("enc:team".into()),
            ..Default::default()
        };
        let squatter = worker_registration::Model {
            peer_id: ProjectId::now_v7(),
            worker_id: "b1".into(),
            url: Some("wss://b1.example/proto".into()),
            token_encrypted: Some("enc:mine".into()),
            active: true,
            ..Default::default()
        };

        let rows = merge_rows(
            vec![DialRow::from_team_worker(worker, vec![granting])],
            vec![squatter],
        );
        let target = only_dial(plan_dials(rows, plain));

        assert_eq!(target.token_projects, vec![granting.to_string()]);
        assert_eq!(
            target.credentials.tokens,
            vec![(team.to_string(), SecretString::from("team"))]
        );
    }

    #[test]
    fn a_team_worker_without_granted_projects_is_not_dialed() {
        let worker = team_worker::Model {
            worker_id: "b1".into(),
            url: Some("wss://b1.example/proto".into()),
            ..Default::default()
        };
        let planned = plan_dials(vec![DialRow::from_team_worker(worker, vec![])], plain);

        assert!(matches!(
            planned.as_slice(),
            [PlannedDial::Skip { reason, .. }] if *reason == Rejection::NoProjectGrant.to_string()
        ));
    }

    #[test]
    fn the_dial_carries_the_decrypted_token() {
        let crypt = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(crypt.path(), "a-32-byte-crypt-key-for-the-test").unwrap();
        let path = crypt.path().to_string_lossy().into_owned();
        let row = DialRow {
            token_encrypted: Some(gradient_sources::encrypt_secret(&path, "s3cret").unwrap()),
            ..registration("w1", "p1", "wss://w1.example/proto", None)
        };

        let target = only_dial(plan_dials(vec![row], |enc| {
            gradient_sources::decrypt_secret(&path, enc).ok()
        }));
        assert_eq!(target.credentials.tokens, pairs(&[("p1", "s3cret")]));
    }

    #[test]
    fn failed_outbound_worker_connection_error_log_hides_user_name_and_password() {
        let log_output_temp_file = tempfile::NamedTempFile::new().unwrap();
        let captured_log_format_subscriber = tracing_subscriber::fmt()
            .with_writer(Arc::new(log_output_temp_file.reopen().unwrap()))
            .with_ansi(false)
            .finish();
        let connection_error_with_worker_websocket_url_and_credentials =
            anyhow::anyhow!("failed to connect to 'wss://alice:s3cret@worker.example.com/proto'");

        tracing::subscriber::with_default(captured_log_format_subscriber, || {
            log_error_that_outbound_worker_connection_failed_with_redacted_url_and_error(
                "worker-1",
                Some("wss://worker.example.com/proto"),
                &connection_error_with_worker_websocket_url_and_credentials,
            )
        });

        let captured_log_output_text =
            std::fs::read_to_string(log_output_temp_file.path()).unwrap();
        assert!(
            captured_log_output_text.contains("outbound connection failed")
                && !captured_log_output_text.contains("alice")
                && !captured_log_output_text.contains("s3cret"),
            "Log lines for an outbound connection failure to a worker show the username or password.: {captured_log_output_text}"
        );
    }
}
