/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use gradient_db::metrics::cache_traffic::minute_bucket;
use gradient_db::store_path_content_variant_reader_choice::{
    StorePathContentVariantReader,
    get_content_variants_served_by_binary_cache_for_store_path_hashes,
};
use gradient_types::ids::CacheId;
use gradient_types::{StorePath, StorePathMapper};
use sea_orm::DbErr;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use gradient_wire::Rejection;
use gradient_wire::messages::{
    CACHE_QUERY_BUDGET, CACHE_QUERY_MAX_PATHS, ClientMessage, GradientCapabilities, ServerMessage,
};
use gradient_wire::session::frame::ProtoReader;
use gradient_wire::session::handshake as handshake_fsm;
use gradient_wire::types::QueryMode;

use super::SessionHandles;
use super::cache::query_for_cache;
use super::inbound::CACHE_REPLY_SEND_RESERVE;
use super::nar_serve::{ServeSlot, serve_nar_request};
use super::socket::{
    HANDSHAKE_TIMEOUT, ProtoSocket, ProtoWriter, recv_client_msg, send_server_msg,
};
use super::store_paths::{inbound_or_refuse, outbound_message};

const CACHE_SESSION_IDLE_TIMEOUT_SECS: u64 = 120;
const NO_NEW_MESSAGE_DURATION: Duration = Duration::from_secs(60 * 60);
const MAX_STORE_PATH_BYTES: usize = 512;
const MAX_ID_BYTES: usize = 256;

#[derive(Debug, PartialEq, Eq)]
enum MessageOutcome {
    Accepted,
    Refused,
    SessionEnded,
}

fn query_within_limits(msg: &ClientMessage) -> bool {
    let ids_and_paths_fit = |ids: &[&String], paths: &[String]| {
        ids.iter().all(|id| id.len() <= MAX_ID_BYTES)
            && paths.len() <= CACHE_QUERY_MAX_PATHS
            && paths.iter().all(|path| path.len() <= MAX_STORE_PATH_BYTES)
    };
    match msg {
        ClientMessage::CacheQuery {
            job_id,
            query_id,
            paths,
            nar_sizes,
            ..
        } => {
            ids_and_paths_fit(&[job_id, query_id], paths)
                && nar_sizes.len() <= CACHE_QUERY_MAX_PATHS
        }
        ClientMessage::NarRequest { job_id, paths } => ids_and_paths_fit(&[job_id], paths),
        _ => true,
    }
}

fn rejection_for(msg: &ClientMessage) -> Option<Rejection> {
    match msg {
        _ if !query_within_limits(msg) => Some(Rejection::PayloadTooLarge),
        ClientMessage::CacheQuery { mode, .. } => match mode {
            QueryMode::Push => Some(Rejection::PushOnCacheSession),
            QueryMode::Normal | QueryMode::Pull => None,
        },
        ClientMessage::NarRequest { .. } => None,
        _ => Some(Rejection::NotAllowedOnCacheSession),
    }
}

fn readonly_capabilities() -> GradientCapabilities {
    GradientCapabilities {
        core: false,
        build: false,
        eval: false,
        network: false,
        secrets: false,
        exec: false,
        cache: true,
        federate: false,
    }
}

struct CacheSession {
    handles: SessionHandles,
    writer: ProtoWriter,
    cache_id: CacheId,
    mapper: StorePathMapper,
    nar_serve_semaphore: Arc<Semaphore>,
    max_serves: usize,
}

impl CacheSession {
    fn new(handles: SessionHandles, writer: ProtoWriter, cache_id: CacheId) -> Self {
        let nar = &handles.db.config.nar;
        let max_serves = nar
            .max_concurrent_serves
            .get()
            .min(nar.max_concurrent_downloads.get().div_ceil(8));
        let mapper = handles.db.cache_mapper(cache_id);
        Self {
            handles,
            writer,
            cache_id,
            mapper,
            nar_serve_semaphore: Arc::new(Semaphore::new(max_serves)),
            max_serves,
        }
    }

    fn serving_nothing(&self) -> bool {
        self.nar_serve_semaphore.available_permits() == self.max_serves
    }

    async fn send(&self, msg: ServerMessage) -> bool {
        send_server_msg(&self.writer, &outbound_message(msg, &self.mapper))
            .await
            .is_ok()
    }

    async fn within_query_limits<T>(
        &self,
        deadline: tokio::time::Instant,
        work: impl Future<Output = Result<T, DbErr>>,
    ) -> Result<T, &'static str> {
        let limited = async {
            let share = &self.handles.cache_client_query_permits;
            let _share = share.acquire().await.ok()?;
            let _server = self.handles.cache_query_tasks.acquire().await.ok()?;
            Some(work.await)
        };
        match tokio::time::timeout_at(deadline, limited).await {
            Ok(Some(Ok(answer))) => Ok(answer),
            Ok(Some(Err(error))) => {
                warn!(cache_id = %self.cache_id, %error, "query of a cache client failed");
                Err("cache query failed")
            }
            Ok(None) | Err(_) => {
                warn!(
                    cache_id = %self.cache_id,
                    budget_secs = CACHE_QUERY_BUDGET.as_secs(),
                    "query of a cache client exceeded the server budget"
                );
                Err("cache query exceeded server budget")
            }
        }
    }

    async fn serve(&self, msg: ClientMessage) -> MessageOutcome {
        let cache_id = self.cache_id;
        if let Some(rejection) = rejection_for(&msg) {
            warn!(%cache_id, variant = msg.variant_name(), %rejection, "rejecting message on cache session");
            let sent = send_server_msg(&self.writer, &ServerMessage::from(rejection)).await;
            return match (sent, rejection) {
                (Err(_), _) | (_, Rejection::PayloadTooLarge) => MessageOutcome::SessionEnded,
                (Ok(()), _) => MessageOutcome::Refused,
            };
        }
        let Some(msg) = inbound_or_refuse(&self.writer, &self.mapper, msg).await else {
            return MessageOutcome::Refused;
        };

        let connected = match msg {
            ClientMessage::CacheQuery {
                query_id,
                paths,
                mode,
                ..
            } => self.answer_query(query_id, &paths, mode).await,
            ClientMessage::NarRequest { job_id, paths } => self.serve_nars(job_id, paths).await,
            _ => return MessageOutcome::Refused,
        };
        if connected {
            MessageOutcome::Accepted
        } else {
            MessageOutcome::SessionEnded
        }
    }

    async fn answer_query(&self, query_id: String, paths: &[String], mode: QueryMode) -> bool {
        let total_deadline = tokio::time::Instant::now() + CACHE_QUERY_BUDGET;
        let work_deadline = total_deadline
            .checked_sub(CACHE_REPLY_SEND_RESERVE)
            .unwrap_or(total_deadline);
        let query = query_for_cache(&self.handles, self.cache_id, paths, mode);
        let reply = match self.within_query_limits(work_deadline, query).await {
            Ok(cached) => ServerMessage::CacheStatus { query_id, cached },
            Err(message) => ServerMessage::CacheError {
                query_id,
                message: message.to_owned(),
            },
        };
        tokio::time::timeout_at(total_deadline, self.send(reply))
            .await
            .unwrap_or(false)
    }

    async fn served_store_paths(&self, paths: &[String]) -> Result<HashSet<String>, &'static str> {
        let hashes: Vec<(String, &String)> = paths
            .iter()
            .filter_map(|path| Some((StorePath::parse_stored(path).ok()?.hash().to_owned(), path)))
            .collect();
        let asked: Vec<String> = hashes.iter().map(|(hash, _)| hash.clone()).collect();
        let served = self
            .within_query_limits(
                tokio::time::Instant::now() + CACHE_QUERY_BUDGET,
                get_content_variants_served_by_binary_cache_for_store_path_hashes(
                    &self.handles.cache_db,
                    self.cache_id,
                    &asked,
                ),
            )
            .await?;

        Ok(hashes
            .into_iter()
            .filter(|(hash, _)| served.contains_key(hash))
            .map(|(_, path)| path.clone())
            .collect())
    }

    async fn serve_nars(&self, job_id: String, paths: Vec<String>) -> bool {
        let cache_id = self.cache_id;
        let served = self.served_store_paths(&paths).await;
        for store_path in paths {
            let refusal = match &served {
                Ok(served) if served.contains(&store_path) => None,
                Ok(_) => Some("not in this cache"),
                Err(reason) => Some(*reason),
            };
            if let Some(reason) = refusal {
                let unavailable = ServerMessage::NarUnavailable {
                    job_id: job_id.clone(),
                    store_path,
                    reason: reason.to_owned(),
                };
                if !self.send(unavailable).await {
                    return false;
                }
                continue;
            }
            let Some(slot) = ServeSlot::acquire([
                Arc::clone(&self.nar_serve_semaphore),
                Arc::clone(&self.handles.cache_nar_downloads),
                Arc::clone(&self.handles.nar_downloads),
            ])
            .await
            else {
                warn!("nar serve semaphore closed");
                return false;
            };

            let handles = self.handles.clone();
            let writer = self.writer.clone();
            let mapper = self.mapper.clone();
            let job_id = job_id.clone();
            let shutdown = handles.db.shutdown.clone();
            shutdown.spawn(async move {
                let _slot = slot;
                match serve_nar_request(
                    &handles,
                    &writer,
                    &mapper,
                    StorePathContentVariantReader::Cache(cache_id),
                    &job_id,
                    &store_path,
                    None,
                )
                .await
                {
                    Ok(served) => handles.cache_traffic.record(
                        cache_id,
                        minute_bucket(gradient_types::now()),
                        i64::try_from(served.bytes).unwrap_or(i64::MAX),
                    ),
                    Err(e) => debug!(%store_path, error = %e, "cache NAR serve task failed"),
                }
            });
        }
        true
    }
}

pub async fn handle_cache_socket(
    mut socket: ProtoSocket,
    handles: SessionHandles,
    cache_id: CacheId,
) {
    info!(%cache_id, "cache websocket session opened");

    match tokio::time::timeout(HANDSHAKE_TIMEOUT, socket.recv_msg()).await {
        Ok(Some(msg)) => match handshake_fsm::on_init_connection(handshake_fsm::Opening, msg) {
            Ok(_) => {}
            Err(handshake_fsm::Intent::Reject(rejection)) => {
                socket.send_reject(rejection).await;
                return;
            }
            Err(_) => return,
        },
        Ok(None) => return,
        Err(_) => {
            warn!(%cache_id, "cache websocket handshake timed out");
            return;
        }
    }

    if socket
        .send_msg(&ServerMessage::InitAck {
            capabilities: readonly_capabilities(),
            authorized_peers: vec![],
            failed_peers: vec![],
            user_url_destination_allowlist: vec![],
        })
        .await
        .is_err()
    {
        return;
    }

    let send_chunk_timeout =
        Duration::from_secs(handles.db.config.nar.send_chunk_timeout_secs.get());
    let (reader, writer) = socket.split(
        send_chunk_timeout,
        Some(send_chunk_timeout),
        &handles.db.shutdown,
    );
    let session = CacheSession::new(handles, writer, cache_id);
    let idle = Duration::from_secs(CACHE_SESSION_IDLE_TIMEOUT_SECS);
    run_cache_session_client_message_loop(&session, reader, idle, NO_NEW_MESSAGE_DURATION).await;

    info!(%cache_id, "cache websocket session closed");
}

async fn run_cache_session_client_message_loop(
    session: &CacheSession,
    mut reader: ProtoReader,
    idle: Duration,
    accept_messages_for: Duration,
) {
    let cache_id = session.cache_id;
    let cancel = session.handles.db.shutdown.token();
    let last_message_instant = tokio::time::Instant::now() + accept_messages_for;

    // Silent clients disconnect at the idle bound after the last message, but only when no NAR
    // download is in progress. Active downloads extend the deadline, so clients that receive a
    // large download stay connected.
    let mut cache_session_silence_end_instant = tokio::time::Instant::now() + idle;
    loop {
        let msg = tokio::select! {
            _ = cancel.cancelled() => return,
            _ = session.writer.wait_for_writer_task_end() => return,
            _ = tokio::time::sleep_until(last_message_instant) => break,
            _ = tokio::time::sleep_until(cache_session_silence_end_instant) => {
                if session.serving_nothing() {
                    debug!(%cache_id, "cache websocket idle timeout; closing");
                    return;
                }
                cache_session_silence_end_instant = tokio::time::Instant::now() + idle;
                continue;
            }
            m = recv_client_msg(&mut reader) => match m {
                Some(m) => m,
                None => return,
            },
        };

        let outcome = tokio::select! {
            _ = cancel.cancelled() => return,
            _ = session.writer.wait_for_writer_task_end() => return,
            outcome = session.serve(msg) => outcome,
        };
        match outcome {
            MessageOutcome::Accepted => {
                cache_session_silence_end_instant = tokio::time::Instant::now() + idle;
            }
            MessageOutcome::Refused => {}
            MessageOutcome::SessionEnded => return,
        }
    }

    debug!(%cache_id, "cache websocket session reached its longest duration; closing after the running downloads");
    let running = u32::try_from(session.max_serves).unwrap_or(u32::MAX);
    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = session.writer.wait_for_writer_task_end() => {}
        _ = session.nar_serve_semaphore.acquire_many(running) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache_query(mode: QueryMode) -> ClientMessage {
        ClientMessage::CacheQuery {
            job_id: "job".into(),
            query_id: "query".into(),
            paths: vec![],
            mode,
            nar_sizes: vec![],
            external: false,
        }
    }

    #[test]
    fn allows_reads_rejects_writes() {
        assert!(rejection_for(&cache_query(QueryMode::Normal)).is_none());
        assert!(rejection_for(&cache_query(QueryMode::Pull)).is_none());
        assert!(
            rejection_for(&ClientMessage::NarRequest {
                job_id: "job".into(),
                paths: vec![],
            })
            .is_none()
        );

        assert!(rejection_for(&cache_query(QueryMode::Push)).is_some());
        assert!(
            rejection_for(&ClientMessage::UploadRequest {
                job_id: "job".into(),
                request_id: 1,
                object: gradient_wire::types::UploadObject::Nar {
                    store_path: "/nix/store/x".into(),
                },
                size: 1,
            })
            .is_some()
        );
        assert!(rejection_for(&ClientMessage::Draining).is_some());
        assert!(
            rejection_for(&ClientMessage::JobFailed {
                job_id: "job".into(),
                assignment_id: "d".into(),
                error: "x".into(),
                kind: gradient_wire::messages::BuildFailureKind::Permanent,
                missing_paths: vec![],
                spans: vec![],
                elapsed_ms: 0,
                metrics: None,
            })
            .is_some()
        );
    }

    #[tokio::test]
    async fn a_cache_socket_query_answers_with_the_paths_asked_for() {
        use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};
        use gradient_test_support::state::TestState;

        let cache_id = CacheId::nil();
        let stored = gradient_entity::cached_path::Model {
            hash: EXAMPLE_STORED_HASH.into(),
            nar_object_storage_key: EXAMPLE_STORED_HASH.into(),
            file_hash: Some("sha256:f".into()),
            ..Default::default()
        };
        let cache_db = gradient_fixtures::mock::mock_db()
            .append_query_results([vec![stored]])
            .into_connection();
        let state = TestState::new()
            .cache_db(cache_db)
            .store_path_mapping(Arc::new(RotatedHashMapping))
            .build();
        let (writer, mut sent) = ProtoWriter::spy(Duration::from_secs(5));
        let session = CacheSession::new(SessionHandles::from_state(&state), writer, cache_id);
        let query = |query_id: &str, path: String| ClientMessage::CacheQuery {
            job_id: "job".into(),
            query_id: query_id.into(),
            paths: vec![path],
            mode: QueryMode::Normal,
            nar_sizes: vec![],
            external: false,
        };
        let decode = |bytes| {
            gradient_wire::codec::from_bytes::<ServerMessage>(
                bytes,
                *gradient_wire::PROTO_VERSIONS.end(),
            )
            .expect("a server message")
        };
        let asked = format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-hello");

        assert_eq!(
            session.serve(query("q1", asked.clone())).await,
            MessageOutcome::Accepted
        );
        let ServerMessage::CacheStatus { cached, .. } = decode(sent.try_recv().unwrap()) else {
            panic!("a CacheStatus")
        };
        assert_eq!(cached[0].path, asked);

        assert_eq!(
            session.serve(query("q2", "abc-hello".into())).await,
            MessageOutcome::Accepted
        );
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::CacheStatus { query_id, cached } if query_id == "q2" && cached.is_empty()
        ));
    }

    const TEST_SESSION_IDLE_TIMEOUT_MILLIS: u64 = 200;

    async fn open_loopback_cache_session() -> (
        CacheSession,
        ProtoReader,
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) {
        let (socket, client) = crate::handler::session_actor::tests::connected_pair().await;
        let state = gradient_test_support::state::TestState::new().build();
        let handles = SessionHandles::from_state(&state);
        let (reader, writer) = socket.split(
            Duration::from_secs(5),
            Some(Duration::from_secs(5)),
            &handles.db.shutdown,
        );

        (
            CacheSession::new(handles, writer, CacheId::nil()),
            reader,
            client,
        )
    }

    #[tokio::test]
    async fn client_that_finishes_nar_download_is_disconnected_after_idle_bound() {
        let (session, reader, _client) = open_loopback_cache_session().await;
        let download = Arc::clone(&session.nar_serve_semaphore)
            .acquire_owned()
            .await
            .unwrap();
        let idle = Duration::from_millis(TEST_SESSION_IDLE_TIMEOUT_MILLIS);
        let session_loop =
            run_cache_session_client_message_loop(&session, reader, idle, NO_NEW_MESSAGE_DURATION);
        tokio::pin!(session_loop);

        assert!(
            tokio::time::timeout(idle / 2, &mut session_loop)
                .await
                .is_err(),
            "Keep the session open while a download is in progress."
        );
        drop(download);
        assert!(
            tokio::time::timeout(idle * 10, session_loop).await.is_ok(),
            "Disconnect clients that send nothing after the download at the idle bound."
        );
    }

    #[tokio::test]
    async fn message_loop_ends_when_writer_task_ends() {
        let (socket, _client) = crate::handler::session_actor::tests::connected_pair().await;
        let state = gradient_test_support::state::TestState::new().build();
        let handles = SessionHandles::from_state(&state);
        let (reader, _socket_writer) =
            socket.split(Duration::from_secs(5), None, &handles.db.shutdown);
        let (writer, writer_task_queue) = ProtoWriter::spy(Duration::from_secs(5));
        let session = CacheSession::new(handles, writer, CacheId::nil());
        drop(writer_task_queue);
        let session_loop = run_cache_session_client_message_loop(
            &session,
            reader,
            Duration::from_secs(60),
            NO_NEW_MESSAGE_DURATION,
        );

        assert!(
            tokio::time::timeout(Duration::from_secs(5), session_loop)
                .await
                .is_ok(),
            "Cache sessions close at writer task exit, not at idle timeout."
        );
    }

    #[tokio::test]
    async fn nar_download_longer_than_idle_bound_keeps_session_connected() {
        let (session, reader, _client) = open_loopback_cache_session().await;
        let _download = Arc::clone(&session.nar_serve_semaphore)
            .acquire_owned()
            .await
            .unwrap();
        let idle = Duration::from_millis(TEST_SESSION_IDLE_TIMEOUT_MILLIS);
        let session_loop =
            run_cache_session_client_message_loop(&session, reader, idle, NO_NEW_MESSAGE_DURATION);

        assert!(
            tokio::time::timeout(idle * 5, session_loop).await.is_err(),
            "Downloads that run longer than the idle bound don't end the session."
        );
    }

    fn decode(bytes: bytes::Bytes) -> ServerMessage {
        gradient_wire::codec::from_bytes(bytes, *gradient_wire::PROTO_VERSIONS.end())
            .expect("a server message")
    }

    fn nar_request(job_id: &str, paths: Vec<String>) -> ClientMessage {
        ClientMessage::NarRequest {
            job_id: job_id.into(),
            paths,
        }
    }

    #[tokio::test]
    async fn messages_over_the_limits_end_the_session() {
        let state = gradient_test_support::state::TestState::new().build();
        let (writer, mut sent) = ProtoWriter::spy(Duration::from_secs(5));
        let session = CacheSession::new(SessionHandles::from_state(&state), writer, CacheId::nil());

        for msg in [
            nar_request("job", vec!["a".into(); CACHE_QUERY_MAX_PATHS + 1]),
            nar_request("job", vec!["a".repeat(MAX_STORE_PATH_BYTES + 1)]),
            nar_request(&"j".repeat(MAX_ID_BYTES + 1), vec![]),
        ] {
            assert_eq!(session.serve(msg).await, MessageOutcome::SessionEnded);
            assert!(matches!(
                decode(sent.try_recv().unwrap()),
                ServerMessage::Reject { code: 413, .. }
            ));
        }
        assert!(query_within_limits(&nar_request(
            &"j".repeat(MAX_ID_BYTES),
            vec!["a".repeat(MAX_STORE_PATH_BYTES); CACHE_QUERY_MAX_PATHS],
        )));
    }

    #[tokio::test]
    async fn database_errors_are_not_reported_as_missing_paths() {
        let path = format!("/nix/store/{}-hello", "a".repeat(32));
        let failing = gradient_fixtures::mock::mock_db()
            .append_query_errors([
                DbErr::Custom("broken".into()),
                DbErr::Custom("broken".into()),
            ])
            .into_connection();
        let state = gradient_test_support::state::TestState::new()
            .cache_db(failing)
            .build();
        let (writer, mut sent) = ProtoWriter::spy(Duration::from_secs(5));
        let session = CacheSession::new(SessionHandles::from_state(&state), writer, CacheId::nil());

        let mut query = cache_query(QueryMode::Normal);
        let ClientMessage::CacheQuery { paths, .. } = &mut query else {
            unreachable!()
        };
        paths.push(path.clone());
        assert_eq!(session.serve(query).await, MessageOutcome::Accepted);
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::CacheError { .. }
        ));

        let request = nar_request("job", vec![path.clone()]);
        assert_eq!(session.serve(request).await, MessageOutcome::Accepted);
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::NarUnavailable { store_path, .. } if store_path == path
        ));
    }

    #[tokio::test]
    async fn paths_missing_from_the_cache_are_answered_with_one_query() {
        let empty = Vec::<gradient_entity::cached_path::Model>::new();
        let state = gradient_test_support::state::TestState::new()
            .cache_db(
                gradient_fixtures::mock::mock_db()
                    .append_query_results([empty])
                    .into_connection(),
            )
            .build();
        let (writer, mut sent) = ProtoWriter::spy(Duration::from_secs(5));
        let session = CacheSession::new(SessionHandles::from_state(&state), writer, CacheId::nil());
        let paths: Vec<String> = ["a", "b", "c"]
            .map(|c| format!("/nix/store/{}-hello", c.repeat(32)))
            .into();

        let outcome = session.serve(nar_request("job", paths.clone())).await;

        assert_eq!(outcome, MessageOutcome::Accepted);
        for path in paths {
            assert!(matches!(
                decode(sent.try_recv().unwrap()),
                ServerMessage::NarUnavailable { store_path, .. } if store_path == path
            ));
        }
    }

    #[tokio::test]
    async fn cache_clients_leave_half_of_the_query_permits_to_workers() {
        let state = gradient_test_support::state::TestState::new().build();
        let handles = SessionHandles::from_state(&state);
        let share = handles.cache_client_query_permits.available_permits();
        let all = handles.cache_query_tasks.available_permits();
        let _taken = handles
            .cache_client_query_permits
            .acquire_many(u32::try_from(share).unwrap())
            .await
            .unwrap();
        let (writer, _sent) = ProtoWriter::spy(Duration::from_secs(5));
        let session = CacheSession::new(handles.clone(), writer, CacheId::nil());

        let answer = session
            .within_query_limits(
                tokio::time::Instant::now() + Duration::from_millis(50),
                async { Ok(()) },
            )
            .await;

        assert_eq!(answer, Err("cache query exceeded server budget"));
        assert_eq!(handles.cache_query_tasks.available_permits(), all);
        assert_eq!(share, all / 2);
    }

    #[tokio::test]
    async fn refused_messages_do_not_keep_the_session_open() {
        use futures::SinkExt;
        let (session, reader, mut client) = open_loopback_cache_session().await;
        let idle = Duration::from_millis(TEST_SESSION_IDLE_TIMEOUT_MILLIS);
        let refused = gradient_wire::codec::to_bytes(
            &ClientMessage::Draining,
            *gradient_wire::PROTO_VERSIONS.end(),
        )
        .unwrap();
        let send_refused_messages = async {
            loop {
                let frame = tokio_tungstenite::tungstenite::Message::Binary(refused.clone().into());
                if client.send(frame).await.is_err() {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(idle / 10).await;
            }
        };
        let session_loop =
            run_cache_session_client_message_loop(&session, reader, idle, Duration::from_secs(60));

        tokio::select! {
            () = send_refused_messages => unreachable!(),
            ended = tokio::time::timeout(idle * 10, session_loop) => assert!(ended.is_ok()),
        }
    }

    #[tokio::test]
    async fn session_ends_after_its_longest_duration_and_the_running_downloads() {
        let (session, reader, _client) = open_loopback_cache_session().await;
        let download = Arc::clone(&session.nar_serve_semaphore)
            .acquire_owned()
            .await
            .unwrap();
        let session_loop = run_cache_session_client_message_loop(
            &session,
            reader,
            Duration::from_secs(60),
            Duration::from_millis(50),
        );
        tokio::pin!(session_loop);

        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut session_loop)
                .await
                .is_err()
        );
        drop(download);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), session_loop)
                .await
                .is_ok()
        );
    }
}
