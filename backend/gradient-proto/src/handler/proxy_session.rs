/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use anyhow::{Context as _, Result};
use gradient_db::WorkerDb;
use gradient_db::proxy_added_workers::{
    StoredHandshakeProof, replace_proxy_workers, update_stored_proof,
};
use gradient_db::worker_connection::is_connection_closed;
use gradient_scheduler::Scheduler;
use gradient_types::ids::WorkerConnectionId;
use gradient_wire::messages::{ClientMessage, GradientCapabilities, ServerMessage};
use gradient_wire::types::{VmKind, WorkerAnswer, WorkerListEntry};
use sea_orm::DbErr;
use tracing::{debug, warn};

use super::auth::{EnabledCapsAggregate, aggregate_enabled_caps, negotiate_capabilities};
use super::session_authorization::{HandshakeProof, connection_direction, token_project_ids};
use super::socket::{ProtoWriter, send_error, send_server_msg};

const MAX_ENTRIES_PER_MESSAGE: usize = 1_000;

pub(super) struct ProxySessionLists {
    db: WorkerDb,
    scheduler: Arc<Scheduler>,
    writer: ProtoWriter,
    proxy_worker_id: String,
    connection: Option<WorkerConnectionId>,
    vm_kinds: Vec<VmKind>,
    applied_vm_kinds: Vec<VmKind>,
    workers: Option<Vec<WorkerListEntry>>,
    applied_maximum: u32,
}

impl ProxySessionLists {
    pub(super) fn new(
        db: WorkerDb,
        scheduler: Arc<Scheduler>,
        writer: ProtoWriter,
        proxy_worker_id: String,
        connection: Option<WorkerConnectionId>,
    ) -> Self {
        Self {
            db,
            scheduler,
            writer,
            proxy_worker_id,
            connection,
            vm_kinds: Vec::new(),
            applied_vm_kinds: Vec::new(),
            workers: None,
            applied_maximum: 0,
        }
    }

    pub(super) async fn handle_proxy_message(
        &mut self,
        proof: &HandshakeProof,
        msg: ClientMessage,
    ) -> bool {
        if self.reject_too_many_entries(&msg).await {
            return true;
        }
        if matches!(&msg, ClientMessage::SupportedVmKinds { kinds } if *kinds == self.vm_kinds) {
            return true;
        }
        let proof = StoredHandshakeProof::from(proof);
        let applied = async {
            if !self.is_current_session().await? {
                return Ok(());
            }
            let permissions = self.registration_permissions(&proof).await?;
            match msg {
                ClientMessage::SupportedVmKinds { kinds } => {
                    self.vm_kinds = kinds;
                    self.limit_vm_kind_capabilities(permissions).await
                }
                ClientMessage::AddedWorkers { workers } => {
                    self.workers = Some(workers);
                    self.apply_worker_decisions(&proof, permissions).await
                }
                _ => Ok(()),
            }
        }
        .await;
        match applied {
            Ok(()) => true,
            Err(error) => {
                self.send_list_store_error(&error).await;
                false
            }
        }
    }

    pub(super) async fn apply_verified_authorization(&mut self, proof: &HandshakeProof) {
        let proof = StoredHandshakeProof::from(proof);
        let applied = async {
            if !self.is_current_session().await? {
                return Ok(());
            }
            update_stored_proof(&self.db, &self.proxy_worker_id, &proof).await?;
            let permissions = self.registration_permissions(&proof).await?;
            self.limit_vm_kind_capabilities(permissions).await?;
            if self.workers.is_some() && permissions.max_added_workers != self.applied_maximum {
                self.apply_worker_decisions(&proof, permissions).await?;
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if let Err(error) = applied {
            warn!(peer_id = %self.proxy_worker_id, error = format!("{error:#}"), "The server could not update the access of the added workers. The server retries at the next access check.");
        }
    }

    async fn reject_too_many_entries(&self, msg: &ClientMessage) -> bool {
        let entries = match msg {
            ClientMessage::SupportedVmKinds { kinds } => kinds.len(),
            ClientMessage::AddedWorkers { workers } => workers.len(),
            _ => 0,
        };
        if entries <= MAX_ENTRIES_PER_MESSAGE {
            return false;
        }
        let variant = msg.variant_name();
        send_error(
            &self.writer,
            400,
            format!("{variant} has more than {MAX_ENTRIES_PER_MESSAGE} entries. The server ignored the message."),
        )
        .await;
        true
    }

    async fn send_list_store_error(&self, error: &anyhow::Error) {
        warn!(peer_id = %self.proxy_worker_id, error = format!("{error:#}"), "Failed to save the list from the proxy. The server closed the session.");
        send_error(
            &self.writer,
            503,
            "The server failed to save the list of workers or VM kinds. Reconnect and send the list again.".into(),
        )
        .await;
    }

    async fn is_current_session(&self) -> Result<bool, DbErr> {
        match self.connection {
            Some(connection) => Ok(!is_connection_closed(&self.db, connection).await?),
            None => Ok(false),
        }
    }

    async fn registration_permissions(
        &self,
        proof: &StoredHandshakeProof,
    ) -> Result<EnabledCapsAggregate, DbErr> {
        aggregate_enabled_caps(
            &self.db,
            &self.proxy_worker_id,
            connection_direction(proof),
            &token_project_ids(proof),
        )
        .await
    }

    async fn limit_vm_kind_capabilities(
        &mut self,
        permissions: EnabledCapsAggregate,
    ) -> Result<()> {
        let limited: Vec<VmKind> = self
            .vm_kinds
            .iter()
            .map(|kind| VmKind {
                capabilities: negotiate_capabilities(
                    GradientCapabilities {
                        federate: false,
                        ..kind.capabilities.clone()
                    },
                    permissions,
                ),
                ..kind.clone()
            })
            .collect();
        if limited == self.applied_vm_kinds {
            return Ok(());
        }
        self.scheduler
            .set_vm_kinds(&self.proxy_worker_id, limited.clone())
            .await?;
        self.applied_vm_kinds = limited;
        Ok(())
    }

    async fn apply_worker_decisions(
        &mut self,
        proof: &StoredHandshakeProof,
        permissions: EnabledCapsAggregate,
    ) -> Result<()> {
        let (Some(connection), Some(workers)) = (self.connection, &mut self.workers) else {
            return Ok(());
        };
        let maximum = permissions.max_added_workers;
        let Some(result) = replace_proxy_workers(
            &self.db,
            &self.proxy_worker_id,
            connection,
            proof,
            maximum,
            workers,
        )
        .await?
        else {
            debug!(peer_id = %self.proxy_worker_id, "list of a replaced session ignored");
            return Ok(());
        };

        end_sessions_of_unlisted_workers(&self.scheduler, &self.proxy_worker_id, &result.removed)
            .await;
        let requested = &self.scheduler.requested_worker_dials;
        let mut to_dial = Vec::new();
        for (entry, (_, answer)) in workers.iter().zip(&result.answers) {
            match answer {
                WorkerAnswer::Accepted { .. } if entry.wants_signin => {
                    to_dial.push(entry.worker_id.clone());
                }
                WorkerAnswer::Accepted { .. } => requested.remove_worker_id(&entry.worker_id),
                WorkerAnswer::Refused { .. } => {}
            }
        }
        keep_refused_sign_in_wishes(workers, &result.answers);
        self.applied_maximum = maximum;

        let decision = ServerMessage::WorkerDecision {
            answers: result.answers,
        };
        send_server_msg(&self.writer, &decision)
            .await
            .context("send WorkerDecision")?;
        if proof.dialed.is_some() {
            requested.add_workers(to_dial);
        }
        Ok(())
    }
}

pub(super) async fn remove_all_workers_of_proxy(
    db: &WorkerDb,
    scheduler: &Scheduler,
    proxy_worker_id: &str,
    connection: WorkerConnectionId,
    proof: &HandshakeProof,
) -> Result<(), DbErr> {
    let replaced =
        replace_proxy_workers(db, proxy_worker_id, connection, &proof.into(), 0, &[]).await?;
    if let Some(replaced) = replaced {
        end_sessions_of_unlisted_workers(scheduler, proxy_worker_id, &replaced.removed).await;
    }
    Ok(())
}

async fn end_sessions_of_unlisted_workers(
    scheduler: &Scheduler,
    proxy_worker_id: &str,
    unlisted: &[String],
) {
    for worker_id in unlisted {
        match scheduler.remove_worker_if_not_proxy_added(worker_id).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                warn!(%worker_id, peer_id = %proxy_worker_id, error = format!("{error:#}"), "Failed to end the session of a worker that the proxy no longer lists. The server retries within seconds.");
            }
        }
        scheduler.connection_failures.clear(worker_id);
        scheduler.requested_worker_dials.remove_worker_id(worker_id);
    }
}

fn keep_refused_sign_in_wishes(
    workers: &mut [WorkerListEntry],
    answers: &[(String, WorkerAnswer)],
) {
    for (entry, (_, answer)) in workers.iter_mut().zip(answers) {
        entry.wants_signin &= matches!(answer, WorkerAnswer::Refused { .. });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handler::dialed::DialedSession;
    use crate::handler::inbound::fixture::pending_build;
    use crate::handler::session::{SessionOrigin, handle_socket};
    use crate::handler::socket::ProtoSocket;
    use crate::handler::{SessionHandles, SessionsHandle};
    use crate::outbound::DialTarget;
    use gradient_entity::project_cache::CacheSubscriptionMode;
    use gradient_entity::{dispatched_job, proxy_added_workers, worker_connection};
    use gradient_entity::{worker_registration, worker_registration::Column};
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;
    use gradient_pool::ProjectAccess;
    use gradient_scheduler::ConnectionFacts;
    use gradient_scheduler::jobs::{PendingJob, Reattached};
    use gradient_types::ids::{DerivationBuildId, DispatchedJobId, ProjectCacheId, ProjectId};
    use gradient_types::{ECache, EProject, EProjectCache, EUser, SecretString};
    use gradient_wire::session::frame::{recv_server_msg, send_client_msg};
    use gradient_wire::session::handshake::DialerCredentials;
    use gradient_wire::testing::loopback;
    use gradient_wire::types::{JobKind, RunningAssignment};
    use gradient_wire::{PROTO_VERSIONS, Rejection};
    use sea_orm::sea_query::Expr;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use std::collections::HashSet;
    use std::time::Duration;

    const PROXY: &str = "00000000-0000-4000-8000-000000000000";
    const WORKER_ONE: &str = "00000000-0000-4000-8000-000000000001";
    const WORKER_TWO: &str = "00000000-0000-4000-8000-000000000002";
    const UNLISTED_WORKER: &str = "00000000-0000-4000-8000-000000000003";
    const PROXY_TOKEN: &str = "t1";
    const PROXY_TOKEN_HASH: &str =
        "628b49d96dcde97a430dd4f597705899e09a968f793491e4b704cae33a40dc02";
    const PROXY_URL: &str = "wss://proxy.example/proto";
    const TIMEOUT: Duration = Duration::from_secs(10);

    struct ProxyWorkerSetup {
        db: TestDatabase,
        handles: SessionHandles,
        scheduler: Arc<Scheduler>,
        sessions: Arc<SessionsHandle>,
        proxy: worker_registration::Model,
    }

    impl ProxyWorkerSetup {
        async fn setup_test_proxy_worker(
            change: impl FnOnce(&mut worker_registration::Model),
        ) -> Self {
            let db = TestDatabase::create().await;
            let conn = db.connection();
            let mut proxy = worker_registration::Model {
                peer_id: rows::project().id,
                worker_id: PROXY.into(),
                token_hash: PROXY_TOKEN_HASH.into(),
                created_by: None,
                can_manage_workers: true,
                max_added_workers: 50,
                ..rows::worker_registration(true, true)
            };
            change(&mut proxy);
            gradient_db::rows::insert::<EUser, _>(&conn, rows::user())
                .await
                .unwrap();
            gradient_db::rows::insert::<EProject, _>(&conn, rows::project())
                .await
                .unwrap();
            gradient_db::rows::insert::<ECache, _>(&conn, rows::cache())
                .await
                .unwrap();
            let link = rows::project_cache_link(
                ProjectCacheId::now_v7(),
                rows::project().id,
                rows::cache().id,
                CacheSubscriptionMode::ReadWrite,
            );
            gradient_db::rows::insert::<EProjectCache, _>(&conn, link)
                .await
                .unwrap();
            gradient_db::rows::insert::<worker_registration::Entity, _>(&conn, proxy.clone())
                .await
                .unwrap();

            let state = gradient_test_support::state::TestState::new()
                .worker_db(conn.clone())
                .visitor_db(conn)
                .config(|config| config.proto.discoverable = true)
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
                handles: SessionHandles::from_state(&state),
                scheduler,
                sessions,
                proxy,
            }
        }

        fn spawn_server_session(&self, socket: ProtoSocket, origin: SessionOrigin) {
            let session = handle_socket(
                socket,
                self.handles.clone(),
                Arc::clone(&self.scheduler),
                Arc::clone(&self.sessions),
                origin,
                None,
            );
            self.handles.db.shutdown.spawn(async move {
                session.await;
            });
        }

        async fn connect_client_to_server(&self) -> ProtoSocket {
            let (server, client) = loopback().await;
            self.spawn_server_session(server, SessionOrigin::WorkerDialed);
            client
        }

        async fn open_worker_socket(&self, worker_id: &str) -> ProtoSocket {
            let (server, worker) = loopback().await;
            let dialed = DialedSession {
                url: PROXY_URL.into(),
                token_projects: vec![rows::project().id.to_string()],
                team_worker: false,
            };
            let added_worker = (worker_id != PROXY).then(|| HandshakeProof::ProxyAddedWorker {
                proxy_worker_id: PROXY.into(),
                proxy_proof: (&HandshakeProof::ServerDialed(dialed.clone())).into(),
            });
            let target = DialTarget {
                url: dialed.url,
                credentials: DialerCredentials {
                    worker_id: worker_id.into(),
                    tokens: vec![(rows::project().id.to_string(), PROXY_TOKEN.into())],
                },
                token_projects: dialed.token_projects,
                team_worker: false,
                can_manage_workers: added_worker.is_none(),
                proxy_requested: added_worker.is_some(),
                handshake_proof: added_worker,
            };
            self.spawn_server_session(server, SessionOrigin::ServerDialed(Box::new(target)));
            worker
        }

        async fn connect_sign_in_and_return_socket(&self) -> ProtoSocket {
            let (socket, answer) = match self.proxy.url {
                Some(_) => {
                    let mut socket = self.open_worker_socket(PROXY).await;
                    let answer = answer_server_authentication(&mut socket, PROXY).await;
                    (socket, answer)
                }
                None => {
                    let mut socket = self.connect_client_to_server().await;
                    let answer = send_worker_sign_in(&mut socket, PROXY, PROXY_TOKEN).await;
                    (socket, answer)
                }
            };
            let (capabilities, _) = expect_accepted_sign_in(answer);
            assert!(capabilities.federate);
            assert!(!capabilities.build && !capabilities.eval && !capabilities.exec);
            socket
        }

        async fn worker_sign_in_returns_init_ack(
            &self,
            worker_id: &str,
            answers: &[(String, WorkerAnswer)],
        ) -> (ProtoSocket, ServerMessage) {
            let (socket, answer) = if self.proxy.url.is_some() {
                let mut socket = self.open_worker_socket(worker_id).await;
                let answer = answer_server_authentication(&mut socket, worker_id).await;
                (socket, answer)
            } else {
                let mut socket = self.connect_client_to_server().await;
                let token = expect_sign_in_token(answers, worker_id);
                let answer = send_worker_sign_in(&mut socket, worker_id, token.expose()).await;
                (socket, answer)
            };
            self.wait_for_worker_connection(worker_id, true).await;
            (socket, answer)
        }

        async fn sign_in_proxy_and_listed_worker(&self) -> (ProtoSocket, ProtoSocket) {
            let mut proxy = self.connect_sign_in_and_return_socket().await;
            let answers = proxy_added_workers_get_answers(&mut proxy, &[WORKER_ONE]).await;
            let (worker, _) = self
                .worker_sign_in_returns_init_ack(WORKER_ONE, &answers)
                .await;
            (proxy, worker)
        }

        async fn wait_for_worker_connection(&self, worker_id: &str, expected: bool) {
            tokio::time::timeout(TIMEOUT, async {
                while self.scheduler.is_worker_connected(worker_id).await != expected
                    || self
                        .scheduler
                        .current_worker_connection_id(worker_id)
                        .is_some()
                        != expected
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("the connection of {worker_id} must become {expected}"));
        }

        async fn rename_worker_connection_table_to_missing(&self) {
            self.db
                .execute("ALTER TABLE worker_connection RENAME TO missing_worker_connection")
                .await;
        }

        async fn restore_worker_connection_table(&self) {
            self.db
                .execute("ALTER TABLE missing_worker_connection RENAME TO worker_connection")
                .await;
        }

        async fn wait_for_proxy_message_after(&self, sent_at_ms: i64) {
            tokio::time::timeout(TIMEOUT, async {
                while self
                    .scheduler
                    .stale_workers(sent_at_ms, 0)
                    .await
                    .contains(&PROXY.to_owned())
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the message of the proxy counts as a sign of life");
        }

        async fn set_registration_enabled_and_recheck_access(&self, column: Column, enabled: bool) {
            worker_registration::Entity::update_many()
                .col_expr(column, Expr::value(enabled))
                .filter(Column::WorkerId.eq(PROXY))
                .exec(&self.db.connection())
                .await
                .unwrap();
            self.scheduler.request_reauth(PROXY).await;
        }

        async fn reads_proxy_vm_kinds_from_scheduler(&self) -> Vec<VmKind> {
            self.scheduler
                .all_connected_workers()
                .await
                .unwrap()
                .into_iter()
                .find(|session| session.id == PROXY)
                .expect("the proxy is connected")
                .vm_kinds
        }

        async fn test_give_worker_running_job(&self, worker_id: &str) -> DispatchedJobId {
            let assignment_id = DispatchedJobId::now_v7();
            let shared_build = DerivationBuildId::now_v7();
            let key = format!("build:{shared_build}");
            let project = rows::project().id;
            let PendingJob::Compute(mut build) = pending_build(shared_build) else {
                unreachable!("a pending build is a compute job")
            };
            build.project_id = project;
            gradient_db::rows::insert::<dispatched_job::Entity, _>(
                &self.db.connection(),
                dispatched_job::Model {
                    id: assignment_id,
                    project,
                    worker_id: worker_id.into(),
                    job_id: Some(key.clone()),
                    score_breakdown: serde_json::json!({}),
                    worker_context: serde_json::json!({}),
                    job_context: serde_json::json!({}),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

            let (port, _signals) = tokio::sync::mpsc::unbounded_channel();
            self.scheduler
                .reattach_worker(
                    worker_id,
                    all_client_capabilities(),
                    ProjectAccess::OnlyListedProjects(HashSet::from([project])),
                    Arc::new(port),
                    vec![Reattached::single(
                        key,
                        assignment_id,
                        PendingJob::Compute(build),
                    )],
                    ConnectionFacts {
                        reclaims_jobs: true,
                        protocol_version: *PROTO_VERSIONS.end(),
                        ..Default::default()
                    },
                    tokio::sync::mpsc::unbounded_channel().0,
                )
                .await
                .unwrap();
            self.scheduler.unregister_worker(worker_id).await;
            assignment_id
        }
    }

    fn set_url_and_token(registration: &mut worker_registration::Model) {
        registration.url = Some(PROXY_URL.into());
        registration.token_encrypted = Some("stored-token".into());
    }

    fn all_client_capabilities() -> GradientCapabilities {
        GradientCapabilities {
            core: true,
            cache: true,
            federate: true,
            eval: true,
            build: true,
            network: true,
            secrets: true,
            exec: true,
        }
    }

    fn vm_kind_with_all_capabilities() -> VmKind {
        VmKind {
            architectures: vec!["x86_64-linux".into()],
            system_features: Vec::new(),
            capabilities: all_client_capabilities(),
            cores: 4,
            ram_mb: 8_192,
            slots: 1,
            exec: None,
        }
    }

    fn worker_list_entry_requests_sign_in(worker_id: &str) -> WorkerListEntry {
        WorkerListEntry {
            worker_id: worker_id.into(),
            display_name: "VM 1".into(),
            wants_signin: true,
        }
    }

    async fn send_worker_sign_in(
        socket: &mut ProtoSocket,
        worker_id: &str,
        token: &str,
    ) -> ServerMessage {
        let hello = ClientMessage::InitConnection {
            capabilities: all_client_capabilities(),
            id: worker_id.into(),
        };
        send_client_msg(socket, &hello).await.unwrap();
        let challenge = recv_server_msg(socket).await.unwrap();
        assert!(matches!(challenge, ServerMessage::AuthChallenge { .. }));
        let response = ClientMessage::AuthResponse {
            tokens: vec![("*".into(), SecretString::from(token))],
        };
        send_client_msg(socket, &response).await.unwrap();
        recv_server_msg(socket).await.unwrap()
    }

    async fn answer_server_authentication(
        socket: &mut ProtoSocket,
        worker_id: &str,
    ) -> ServerMessage {
        let ServerMessage::Authenticate {
            worker_id: asked, ..
        } = recv_server_msg(socket).await.unwrap()
        else {
            panic!("the server signs in first on a connection that it opened");
        };
        assert_eq!(asked, worker_id);
        let hello = ClientMessage::InitConnection {
            capabilities: all_client_capabilities(),
            id: worker_id.into(),
        };
        send_client_msg(socket, &hello).await.unwrap();
        recv_server_msg(socket).await.unwrap()
    }

    fn expect_accepted_sign_in(answer: ServerMessage) -> (GradientCapabilities, Vec<String>) {
        match answer {
            ServerMessage::InitAck {
                capabilities,
                authorized_peers,
                ..
            } => (capabilities, authorized_peers),
            other => panic!("expected an accepted sign-in, got {other:?}"),
        }
    }

    async fn read_server_until_value<T>(
        socket: &mut ProtoSocket,
        mut pick: impl FnMut(ServerMessage) -> Option<T>,
    ) -> T {
        tokio::time::timeout(TIMEOUT, async {
            loop {
                if let Some(value) = pick(recv_server_msg(socket).await.unwrap()) {
                    return value;
                }
            }
        })
        .await
        .expect("the message arrives within the time limit")
    }

    async fn drain_server_until_close(socket: &mut ProtoSocket) {
        tokio::time::timeout(TIMEOUT, async {
            while socket.recv_server_msg().await.is_some() {}
        })
        .await
        .expect("the server closes the socket within the time limit");
    }

    async fn proxy_added_workers_get_answers(
        proxy: &mut ProtoSocket,
        worker_ids: &[&str],
    ) -> Vec<(String, WorkerAnswer)> {
        let workers = worker_ids
            .iter()
            .map(|worker_id| worker_list_entry_requests_sign_in(worker_id))
            .collect();
        send_client_msg(proxy, &ClientMessage::AddedWorkers { workers })
            .await
            .unwrap();
        read_server_until_value(proxy, |msg| match msg {
            ServerMessage::WorkerDecision { answers } => Some(answers),
            _ => None,
        })
        .await
    }

    fn expect_sign_in_token(answers: &[(String, WorkerAnswer)], worker_id: &str) -> SecretString {
        match answers.iter().find(|(id, _)| id == worker_id) {
            Some((
                _,
                WorkerAnswer::Accepted {
                    sign_in_token: Some(token),
                },
            )) => token.clone(),
            other => panic!("expected a token for {worker_id}, got {other:?}"),
        }
    }

    async fn reauth_returns_allowed_projects(socket: &mut ProtoSocket) -> Vec<String> {
        send_client_msg(socket, &ClientMessage::ReauthRequest)
            .await
            .unwrap();
        read_server_until_value(socket, |msg| match msg {
            ServerMessage::AuthUpdate {
                authorized_peers, ..
            } => Some(authorized_peers),
            _ => None,
        })
        .await
    }

    async fn read_server_error_code(socket: &mut ProtoSocket) -> u16 {
        read_server_until_value(socket, |msg| match msg {
            ServerMessage::Error { code, .. } => Some(code),
            _ => None,
        })
        .await
    }

    fn project_ids_for_proxy() -> Vec<String> {
        vec![rows::project().id.to_string()]
    }

    #[tokio::test]
    async fn a_proxy_lists_a_worker_and_the_worker_signs_in_with_its_token() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|_| {}).await;
        let mut proxy = setup.connect_sign_in_and_return_socket().await;

        let answers = proxy_added_workers_get_answers(&mut proxy, &[WORKER_ONE]).await;
        let (_worker, answer) = setup
            .worker_sign_in_returns_init_ack(WORKER_ONE, &answers)
            .await;
        let (_, projects) = expect_accepted_sign_in(answer);
        let open = setup.db.ensure_open_worker_connection_id(WORKER_ONE).await;
        let connection = setup.db.find::<worker_connection::Entity>(open).await;
        setup.db.finish().await;

        assert_eq!(projects, project_ids_for_proxy());
        let connection = connection.expect("the connection is recorded");
        assert_eq!(connection.proxy_worker_id.as_deref(), Some(PROXY));
        assert_eq!(connection.display_name.as_deref(), Some("VM 1"));
    }

    #[tokio::test]
    async fn a_token_signs_in_only_the_worker_it_was_made_for() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|_| {}).await;
        let mut proxy = setup.connect_sign_in_and_return_socket().await;
        let answers = proxy_added_workers_get_answers(&mut proxy, &[WORKER_ONE, WORKER_TWO]).await;
        let token = expect_sign_in_token(&answers, WORKER_ONE);

        let refused = ServerMessage::from(Rejection::UnknownWorkerOrWrongToken);
        for (worker_id, sent) in [
            (WORKER_TWO, token.expose()),
            (WORKER_ONE, "wrong"),
            (UNLISTED_WORKER, token.expose()),
            (PROXY, token.expose()),
        ] {
            let mut socket = setup.connect_client_to_server().await;
            assert_eq!(
                send_worker_sign_in(&mut socket, worker_id, sent).await,
                refused
            );
        }
        let (mut worker, _) = setup
            .worker_sign_in_returns_init_ack(WORKER_ONE, &answers)
            .await;
        let mut second = setup.connect_client_to_server().await;
        assert_eq!(
            send_worker_sign_in(&mut second, WORKER_ONE, token.expose()).await,
            refused
        );
        assert_eq!(
            reauth_returns_allowed_projects(&mut worker).await,
            project_ids_for_proxy()
        );
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn an_added_worker_gets_the_projects_and_permissions_of_the_proxy() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|registration| {
            registration.enable_secrets = false;
        })
        .await;
        let mut proxy = setup.connect_sign_in_and_return_socket().await;
        let answers = proxy_added_workers_get_answers(&mut proxy, &[WORKER_ONE]).await;

        let (_worker, answer) = setup
            .worker_sign_in_returns_init_ack(WORKER_ONE, &answers)
            .await;
        setup.db.finish().await;

        let (capabilities, projects) = expect_accepted_sign_in(answer);
        assert_eq!(projects, project_ids_for_proxy());
        assert!(!capabilities.secrets);
        assert!(capabilities.build && capabilities.eval && capabilities.exec);
    }

    #[tokio::test]
    async fn vm_kinds_keep_only_the_capabilities_that_the_registration_allows() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|registration| {
            registration.enable_secrets = false;
        })
        .await;
        let mut proxy = setup.connect_sign_in_and_return_socket().await;

        let kinds = ClientMessage::SupportedVmKinds {
            kinds: vec![vm_kind_with_all_capabilities()],
        };
        send_client_msg(&mut proxy, &kinds).await.unwrap();
        proxy_added_workers_get_answers(&mut proxy, &[]).await;
        let announced = setup.reads_proxy_vm_kinds_from_scheduler().await;
        setup
            .set_registration_enabled_and_recheck_access(Column::EnableExec, false)
            .await;
        reauth_returns_allowed_projects(&mut proxy).await;
        let rechecked = setup.reads_proxy_vm_kinds_from_scheduler().await;
        setup.db.finish().await;

        let granted = &announced[0].capabilities;
        assert!(granted.build && granted.exec && !granted.secrets && !granted.federate);
        let granted = &rechecked[0].capabilities;
        assert!(granted.build && !granted.exec);
    }

    #[tokio::test]
    async fn repeated_vm_kinds_keep_the_session_alive_without_database_access() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|_| {}).await;
        let mut proxy = setup.connect_sign_in_and_return_socket().await;
        let kinds = ClientMessage::SupportedVmKinds {
            kinds: vec![vm_kind_with_all_capabilities()],
        };
        send_client_msg(&mut proxy, &kinds).await.unwrap();
        proxy_added_workers_get_answers(&mut proxy, &[]).await;
        let announced = setup.reads_proxy_vm_kinds_from_scheduler().await;
        setup.rename_worker_connection_table_to_missing().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let sent_at_ms = gradient_types::now().and_utc().timestamp_millis();
        let silent = setup.scheduler.stale_workers(sent_at_ms, 0).await;
        assert!(silent.contains(&PROXY.to_owned()));

        send_client_msg(&mut proxy, &kinds).await.unwrap();
        setup.wait_for_proxy_message_after(sent_at_ms).await;
        let changed = ClientMessage::SupportedVmKinds { kinds: Vec::new() };
        let oversized = ClientMessage::AddedWorkers {
            workers: vec![
                worker_list_entry_requests_sign_in(WORKER_ONE);
                MAX_ENTRIES_PER_MESSAGE + 1
            ],
        };
        send_client_msg(&mut proxy, &oversized).await.unwrap();
        let after_repeat = read_server_error_code(&mut proxy).await;
        setup.restore_worker_connection_table().await;
        let kept = setup.reads_proxy_vm_kinds_from_scheduler().await;
        setup.rename_worker_connection_table_to_missing().await;
        send_client_msg(&mut proxy, &changed).await.unwrap();
        let after_change = read_server_error_code(&mut proxy).await;
        setup.restore_worker_connection_table().await;
        setup.db.finish().await;

        assert_eq!(after_repeat, 400, "the repeat caused no database error");
        assert_eq!(kept, announced);
        assert_eq!(after_change, 503, "a changed list does need the database");
    }

    #[tokio::test]
    async fn an_added_worker_never_gets_federate() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|_| {}).await;
        let mut proxy = setup.connect_sign_in_and_return_socket().await;
        let answers = proxy_added_workers_get_answers(&mut proxy, &[WORKER_ONE]).await;

        let (mut worker, answer) = setup
            .worker_sign_in_returns_init_ack(WORKER_ONE, &answers)
            .await;
        let (capabilities, _) = expect_accepted_sign_in(answer);
        let list = ClientMessage::AddedWorkers {
            workers: vec![worker_list_entry_requests_sign_in(WORKER_TWO)],
        };
        send_client_msg(&mut worker, &list).await.unwrap();
        let code = read_server_error_code(&mut worker).await;
        let stored = setup.db.rows::<proxy_added_workers::Entity>().await;
        setup.db.finish().await;

        assert!(!capabilities.federate);
        assert!(capabilities.build);
        assert_eq!(code, 400);
        assert_eq!(stored.len(), 1);
    }

    #[tokio::test]
    async fn an_added_worker_ends_when_the_registration_is_deactivated() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|_| {}).await;
        let (_proxy, mut worker) = setup.sign_in_proxy_and_listed_worker().await;

        setup
            .set_registration_enabled_and_recheck_access(Column::Active, false)
            .await;

        read_server_until_value(&mut worker, |msg| {
            (msg == ServerMessage::from(Rejection::WorkerDeactivated)).then_some(())
        })
        .await;
        drain_server_until_close(&mut worker).await;
        setup.wait_for_worker_connection(WORKER_ONE, false).await;
        setup.wait_for_worker_connection(PROXY, false).await;
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn the_proxy_and_its_workers_end_when_the_switch_is_turned_off() {
        for change in [|_: &mut worker_registration::Model| {}, set_url_and_token] {
            let setup = ProxyWorkerSetup::setup_test_proxy_worker(change).await;
            let (mut proxy, mut worker) = setup.sign_in_proxy_and_listed_worker().await;

            setup
                .set_registration_enabled_and_recheck_access(Column::CanManageWorkers, false)
                .await;

            drain_server_until_close(&mut proxy).await;
            drain_server_until_close(&mut worker).await;
            setup.wait_for_worker_connection(PROXY, false).await;
            setup.wait_for_worker_connection(WORKER_ONE, false).await;
            setup.db.finish().await;
        }
    }

    #[tokio::test]
    async fn an_added_worker_ends_when_it_leaves_the_list() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|_| {}).await;
        let (mut proxy, mut worker) = setup.sign_in_proxy_and_listed_worker().await;

        let answers = proxy_added_workers_get_answers(&mut proxy, &[]).await;

        assert!(answers.is_empty());
        drain_server_until_close(&mut worker).await;
        setup.wait_for_worker_connection(WORKER_ONE, false).await;
        assert!(setup.scheduler.is_worker_connected(PROXY).await);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn a_deleted_worker_session_closes_its_job_as_removed() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|_| {}).await;
        let mut proxy = setup.connect_sign_in_and_return_socket().await;
        let assignment_id = setup.test_give_worker_running_job(WORKER_ONE).await;
        let answers = proxy_added_workers_get_answers(&mut proxy, &[WORKER_ONE]).await;
        let (mut worker, _) = setup
            .worker_sign_in_returns_init_ack(WORKER_ONE, &answers)
            .await;
        let running = ClientMessage::RunningJobs {
            assignments: vec![RunningAssignment {
                assignment_id: assignment_id.to_string(),
                kind: JobKind::Build,
            }],
        };
        send_client_msg(&mut worker, &running).await.unwrap();
        reauth_returns_allowed_projects(&mut worker).await;
        let connection = setup.db.ensure_open_worker_connection_id(WORKER_ONE).await;

        setup.db.execute("DELETE FROM proxy_added_workers").await;
        setup.scheduler.request_reauth(WORKER_ONE).await;
        drain_server_until_close(&mut worker).await;

        let job = setup.db.find::<dispatched_job::Entity>(assignment_id).await;
        let job = job.expect("the job row stays");
        let closed = setup.db.find::<worker_connection::Entity>(connection).await;
        let closed = closed.expect("the connection row stays");
        assert!(job.finished_at.is_some());
        assert_eq!(job.worker_connection, Some(connection));
        assert_eq!(
            closed.reason,
            Some(worker_connection::ConnectionCloseReason::ProxyRemovedWorker)
        );
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn an_added_worker_stays_when_the_proxy_session_drops() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|_| {}).await;
        let (proxy, mut worker) = setup.sign_in_proxy_and_listed_worker().await;

        drop(proxy);
        setup.wait_for_worker_connection(PROXY, false).await;

        assert_eq!(
            reauth_returns_allowed_projects(&mut worker).await,
            project_ids_for_proxy()
        );
        assert!(setup.scheduler.is_worker_connected(WORKER_ONE).await);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn a_worker_list_without_federate_is_refused() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|registration| {
            registration.can_manage_workers = false;
        })
        .await;

        for refused in [
            ClientMessage::AddedWorkers {
                workers: vec![worker_list_entry_requests_sign_in(WORKER_ONE)],
            },
            ClientMessage::SupportedVmKinds {
                kinds: vec![vm_kind_with_all_capabilities()],
            },
        ] {
            let mut socket = setup.connect_client_to_server().await;
            let answer = send_worker_sign_in(&mut socket, PROXY, PROXY_TOKEN).await;
            expect_accepted_sign_in(answer);
            send_client_msg(&mut socket, &refused).await.unwrap();
            assert_eq!(read_server_error_code(&mut socket).await, 400);
            drain_server_until_close(&mut socket).await;
        }

        assert!(
            setup
                .db
                .rows::<proxy_added_workers::Entity>()
                .await
                .is_empty()
        );
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn a_list_with_more_than_1000_entries_is_refused_and_the_session_stays() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|_| {}).await;
        let mut proxy = setup.connect_sign_in_and_return_socket().await;

        let list = ClientMessage::AddedWorkers {
            workers: vec![
                worker_list_entry_requests_sign_in(WORKER_ONE);
                MAX_ENTRIES_PER_MESSAGE + 1
            ],
        };
        send_client_msg(&mut proxy, &list).await.unwrap();
        assert_eq!(read_server_error_code(&mut proxy).await, 400);

        let answers = proxy_added_workers_get_answers(&mut proxy, &[WORKER_ONE]).await;
        expect_sign_in_token(&answers, WORKER_ONE);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn a_proxy_on_version_78_stays_a_plain_worker() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|_| {}).await;
        let mut socket = setup
            .connect_client_to_server()
            .await
            .with_max_protocol_version(78)
            .unwrap();

        let answer = send_worker_sign_in(&mut socket, PROXY, PROXY_TOKEN).await;
        setup.db.finish().await;

        let (capabilities, _) = expect_accepted_sign_in(answer);
        assert!(!capabilities.federate);
        assert!(capabilities.build && capabilities.eval && capabilities.exec);
    }

    #[tokio::test]
    async fn a_proxy_that_returns_on_version_78_loses_its_added_workers() {
        for change in [|_: &mut worker_registration::Model| {}, set_url_and_token] {
            let setup = ProxyWorkerSetup::setup_test_proxy_worker(change).await;
            let (proxy, mut worker) = setup.sign_in_proxy_and_listed_worker().await;
            drop(proxy);
            setup.wait_for_worker_connection(PROXY, false).await;

            let dialed = setup.proxy.url.is_some();
            let socket = if dialed {
                setup.open_worker_socket(PROXY).await
            } else {
                setup.connect_client_to_server().await
            };
            let mut returned = socket.with_max_protocol_version(78).unwrap();
            let answer = if dialed {
                answer_server_authentication(&mut returned, PROXY).await
            } else {
                send_worker_sign_in(&mut returned, PROXY, PROXY_TOKEN).await
            };
            let (capabilities, _) = expect_accepted_sign_in(answer);

            drain_server_until_close(&mut worker).await;
            setup.wait_for_worker_connection(WORKER_ONE, false).await;
            let stored = setup.db.rows::<proxy_added_workers::Entity>().await;
            assert!(!capabilities.federate);
            assert!(stored.is_empty());
            assert!(setup.scheduler.is_worker_connected(PROXY).await);
            setup.db.finish().await;
        }
    }

    #[tokio::test]
    async fn a_failed_removal_does_not_stop_other_removals_or_the_answer() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|_| {}).await;
        let mut proxy = setup.connect_sign_in_and_return_socket().await;
        let mut workers = Vec::new();
        for worker_id in [WORKER_ONE, WORKER_TWO] {
            let assignment_id = setup.test_give_worker_running_job(worker_id).await;
            workers.push((worker_id, assignment_id));
        }
        let answers = proxy_added_workers_get_answers(&mut proxy, &[WORKER_ONE, WORKER_TWO]).await;
        let mut sockets = Vec::new();
        for (worker_id, assignment_id) in workers {
            let (mut socket, _) = setup
                .worker_sign_in_returns_init_ack(worker_id, &answers)
                .await;
            let running = ClientMessage::RunningJobs {
                assignments: vec![RunningAssignment {
                    assignment_id: assignment_id.to_string(),
                    kind: JobKind::Build,
                }],
            };
            send_client_msg(&mut socket, &running).await.unwrap();
            reauth_returns_allowed_projects(&mut socket).await;
            sockets.push(socket);
        }
        setup
            .db
            .execute(
                "CREATE FUNCTION refuse_job_end() RETURNS trigger LANGUAGE plpgsql AS $$ \
                 BEGIN RAISE EXCEPTION 'job end refused'; END $$; \
                 CREATE TRIGGER refuse_job_end BEFORE UPDATE OF finished_at ON dispatched_job \
                 FOR EACH ROW EXECUTE FUNCTION refuse_job_end();",
            )
            .await;

        let answers = proxy_added_workers_get_answers(&mut proxy, &[]).await;

        assert!(answers.is_empty());
        for mut socket in sockets {
            drain_server_until_close(&mut socket).await;
        }
        for worker_id in [WORKER_ONE, WORKER_TWO] {
            setup.wait_for_worker_connection(worker_id, false).await;
        }
        assert!(setup.scheduler.is_worker_connected(PROXY).await);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn a_registration_without_the_switch_gets_no_federate() {
        let setup = ProxyWorkerSetup::setup_test_proxy_worker(|registration| {
            registration.can_manage_workers = false;
        })
        .await;
        let mut socket = setup.connect_client_to_server().await;

        let answer = send_worker_sign_in(&mut socket, PROXY, PROXY_TOKEN).await;
        setup.db.finish().await;

        let (capabilities, _) = expect_accepted_sign_in(answer);
        assert!(!capabilities.federate);
        assert!(capabilities.build && capabilities.eval && capabilities.exec);
    }

    #[tokio::test]
    async fn a_returning_worker_replaces_its_old_session_and_keeps_its_jobs() {
        for change in [|_: &mut worker_registration::Model| {}, set_url_and_token] {
            let setup = ProxyWorkerSetup::setup_test_proxy_worker(change).await;
            let mut proxy = setup.connect_sign_in_and_return_socket().await;
            let assignment_id = setup.test_give_worker_running_job(WORKER_ONE).await;
            let running = ClientMessage::RunningJobs {
                assignments: vec![RunningAssignment {
                    assignment_id: assignment_id.to_string(),
                    kind: JobKind::Build,
                }],
            };
            let mut previous: Option<ProtoSocket> = None;
            let mut connections = HashSet::new();

            for _ in 0..2 {
                let answers = proxy_added_workers_get_answers(&mut proxy, &[WORKER_ONE]).await;
                let (mut worker, _) = setup
                    .worker_sign_in_returns_init_ack(WORKER_ONE, &answers)
                    .await;
                if let Some(mut previous) = previous.take() {
                    drain_server_until_close(&mut previous).await;
                }
                send_client_msg(&mut worker, &running).await.unwrap();
                assert_eq!(
                    reauth_returns_allowed_projects(&mut worker).await,
                    project_ids_for_proxy()
                );

                let job = setup.db.find::<dispatched_job::Entity>(assignment_id).await;
                let job = job.expect("the job row stays");
                let open = setup.db.ensure_open_worker_connection_id(WORKER_ONE).await;
                assert_eq!(job.finished_at, None);
                assert_eq!(job.worker_connection, Some(open));
                connections.insert(open);
                previous = Some(worker);
            }

            assert_eq!(connections.len(), 2);
            setup.db.finish().await;
        }
    }

    #[tokio::test]
    async fn an_auth_response_does_not_end_an_added_worker() {
        for change in [|_: &mut worker_registration::Model| {}, set_url_and_token] {
            let setup = ProxyWorkerSetup::setup_test_proxy_worker(change).await;
            let (_proxy, mut worker) = setup.sign_in_proxy_and_listed_worker().await;

            let response = ClientMessage::AuthResponse {
                tokens: vec![(ProjectId::now_v7().to_string(), "unrelated".into())],
            };
            send_client_msg(&mut worker, &response).await.unwrap();

            assert_eq!(
                reauth_returns_allowed_projects(&mut worker).await,
                project_ids_for_proxy()
            );
            setup.db.finish().await;
        }
    }
}
