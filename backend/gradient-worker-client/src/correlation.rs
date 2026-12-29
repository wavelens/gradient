/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures::{StreamExt as _, TryStreamExt as _};
use gradient_util::sync::Mutex;
use gradient_wire::messages::{
    CACHE_QUERY_MAX_PATHS, CACHE_QUERY_TIMEOUT, CACHE_QUERY_WINDOW, CachedPath, ClientMessage,
    QueryMode,
};
use gradient_wire::traits::InputProgressSink;
use gradient_wire::types::{ImportOutcome, InputOutcome};
use gradient_wire::{EVAL_RESULT_ACKNOWLEDGED_SINCE, EVAL_RESULT_WINDOW};
use tokio::sync::oneshot::error::RecvError;
use tokio::sync::{oneshot, watch};

use crate::connection::Unresponsive;
use crate::connection::reconnecting::ReconnectingWriter;

const IMPORT_REQUEST_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheQueryError {
    pub message: String,
    pub answer_too_large: bool,
}

pub type CacheQueryReply = Result<Vec<CachedPath>, CacheQueryError>;

pub struct CacheWaiter {
    job_id: String,
    reply: oneshot::Sender<CacheQueryReply>,
}

pub type CacheWaiters = Arc<Mutex<HashMap<String, CacheWaiter>>>;

pub fn register_cache_waiter(
    waiters: &CacheWaiters,
    query_id: String,
    job_id: String,
) -> oneshot::Receiver<CacheQueryReply> {
    let (reply, rx) = oneshot::channel();
    waiters
        .lock()
        .insert(query_id, CacheWaiter { job_id, reply });
    rx
}

pub fn deliver_cache_reply(
    waiters: &CacheWaiters,
    query_id: &str,
    result: CacheQueryReply,
) -> bool {
    match waiters.lock().remove(query_id) {
        Some(w) => {
            let _ = w.reply.send(result);
            true
        }
        None => false,
    }
}

pub fn forget_cache_waiter(waiters: &CacheWaiters, query_id: &str) {
    waiters.lock().remove(query_id);
}

pub fn forget_cache_waiters_for_job(waiters: &CacheWaiters, job_id: &str) {
    waiters.lock().retain(|_, w| w.job_id != job_id);
}

pub struct KnownDerivationWaiter {
    job_id: String,
    reply: oneshot::Sender<Vec<String>>,
}

pub type KnownDerivationWaiters = Arc<Mutex<HashMap<String, KnownDerivationWaiter>>>;

pub fn register_known_derivation_waiter(
    waiters: &KnownDerivationWaiters,
    query_id: String,
    job_id: String,
) -> oneshot::Receiver<Vec<String>> {
    let (reply, rx) = oneshot::channel();
    waiters
        .lock()
        .insert(query_id, KnownDerivationWaiter { job_id, reply });
    rx
}

pub fn deliver_known_derivations(
    waiters: &KnownDerivationWaiters,
    query_id: &str,
    known: Vec<String>,
) -> bool {
    match waiters.lock().remove(query_id) {
        Some(w) => {
            let _ = w.reply.send(known);
            true
        }
        None => false,
    }
}

pub fn forget_known_derivation_waiters_for_job(waiters: &KnownDerivationWaiters, job_id: &str) {
    waiters.lock().retain(|_, w| w.job_id != job_id);
}

pub struct ImportWaiter {
    job_id: String,
    reply: oneshot::Sender<ImportOutcome>,
}

pub type ImportWaiters = Arc<Mutex<HashMap<String, ImportWaiter>>>;

pub fn register_import_waiter(
    waiters: &ImportWaiters,
    request_id: String,
    job_id: String,
) -> oneshot::Receiver<ImportOutcome> {
    let (reply, rx) = oneshot::channel();
    waiters
        .lock()
        .insert(request_id, ImportWaiter { job_id, reply });
    rx
}

pub fn deliver_import_result(
    waiters: &ImportWaiters,
    request_id: &str,
    outcome: ImportOutcome,
) -> bool {
    match waiters.lock().remove(request_id) {
        Some(w) => {
            let _ = w.reply.send(outcome);
            true
        }
        None => false,
    }
}

pub fn forget_import_waiters_for_job(waiters: &ImportWaiters, job_id: &str) {
    waiters.lock().retain(|_, w| w.job_id != job_id);
}

pub async fn request_across_sessions<T>(
    writer: &ReconnectingWriter,
    request: ClientMessage,
    answer: &mut oneshot::Receiver<T>,
    timeout: Option<Duration>,
) -> Result<Result<T, RecvError>> {
    loop {
        let session = writer.attached().await;
        if writer.send_now(request.clone()).await.is_err() {
            continue;
        }
        let timeout_future = async {
            match timeout {
                Some(limit) => tokio::time::sleep(limit).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            answered = &mut *answer => return Ok(answered),
            () = writer.lost(session) => {}
            () = timeout_future => return Err(Unresponsive.into()),
        }
    }
}

pub async fn request_import(
    job_id: &str,
    writer: &ReconnectingWriter,
    waiters: &ImportWaiters,
    drv_paths: Vec<String>,
) -> Result<ImportOutcome> {
    let request_id = uuid::Uuid::now_v7().to_string();
    let mut rx = register_import_waiter(waiters, request_id.clone(), job_id.to_owned());
    let request = ClientMessage::ImportRequest {
        job_id: job_id.to_owned(),
        request_id,
        drv_paths,
    };
    loop {
        let delay = Some(IMPORT_REQUEST_RETRY_DELAY);
        if let Ok(answered) = request_across_sessions(writer, request.clone(), &mut rx, delay).await
        {
            return answered.map_err(|_| anyhow::anyhow!("import waiter dropped - the job ended"));
        }
    }
}

pub struct InputWaiter {
    job_id: String,
    reply: oneshot::Sender<InputOutcome>,
    progress: Arc<dyn InputProgressSink>,
}

pub type InputWaiters = Arc<Mutex<HashMap<String, InputWaiter>>>;

pub fn register_input_waiter(
    waiters: &InputWaiters,
    request_id: String,
    job_id: String,
    progress: Arc<dyn InputProgressSink>,
) -> oneshot::Receiver<InputOutcome> {
    let (reply, rx) = oneshot::channel();
    waiters.lock().insert(
        request_id,
        InputWaiter {
            job_id,
            reply,
            progress,
        },
    );
    rx
}

pub fn deliver_input_result(
    waiters: &InputWaiters,
    request_id: &str,
    outcome: InputOutcome,
) -> bool {
    match waiters.lock().remove(request_id) {
        Some(w) => {
            let _ = w.reply.send(outcome);
            true
        }
        None => false,
    }
}

pub fn deliver_input_progress(
    waiters: &InputWaiters,
    request_id: &str,
    bytes_done: u64,
    bytes_total: Option<u64>,
) -> bool {
    let Some(progress) = waiters
        .lock()
        .get(request_id)
        .map(|w| Arc::clone(&w.progress))
    else {
        return false;
    };
    progress.transfer(bytes_done, bytes_total);
    true
}

pub fn forget_input_waiters_for_job(waiters: &InputWaiters, job_id: &str) {
    waiters.lock().retain(|_, w| w.job_id != job_id);
}

pub async fn request_input(
    job_id: &str,
    writer: &ReconnectingWriter,
    waiters: &InputWaiters,
    request: String,
    progress: Arc<dyn InputProgressSink>,
) -> Result<InputOutcome> {
    let request_id = uuid::Uuid::now_v7().to_string();
    let mut rx = register_input_waiter(waiters, request_id.clone(), job_id.to_owned(), progress);
    let request = ClientMessage::InputRequest {
        job_id: job_id.to_owned(),
        request_id,
        request,
    };
    request_across_sessions(writer, request, &mut rx, None)
        .await?
        .map_err(|_| anyhow::anyhow!("input waiter dropped - the job ended"))
}

const EVAL_RESULT_ACK_WARNING_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct AssignmentHandle(Arc<watch::Sender<AssignmentProgress>>);

#[derive(Debug, Default)]
struct AssignmentProgress {
    assignment_id: String,
    sent_eval_results: u32,
    session: u64,
    unacknowledged_eval_results: u32,
}

impl AssignmentHandle {
    pub fn new(assignment_id: String) -> Self {
        Self(Arc::new(watch::Sender::new(AssignmentProgress {
            assignment_id,
            ..Default::default()
        })))
    }

    pub fn get(&self) -> String {
        self.0.borrow().assignment_id.clone()
    }

    pub fn set(&self, assignment_id: String) {
        self.0.send_modify(|progress| {
            progress.assignment_id = assignment_id;
            progress.sent_eval_results = 0;
        });
    }

    pub async fn wait_for_eval_result_slot(&self, writer: &ReconnectingWriter) {
        let mut acknowledged = self.0.subscribe();
        loop {
            let (session, version) = writer.attached_with_protocol().await;
            let has_slot = self.0.send_if_modified(|progress| {
                if progress.session != session {
                    progress.session = session;
                    progress.unacknowledged_eval_results = 0;
                }
                let has_slot = version < EVAL_RESULT_ACKNOWLEDGED_SINCE
                    || progress.unacknowledged_eval_results < EVAL_RESULT_WINDOW;
                if has_slot {
                    progress.unacknowledged_eval_results += 1;
                    progress.sent_eval_results += 1;
                }
                has_slot
            });
            if has_slot {
                return;
            }
            self.wait_for_result_acknowledgement(&mut acknowledged, writer, session)
                .await;
        }
    }

    pub async fn wait_for_all_results_acknowledged(&self, writer: &ReconnectingWriter) {
        let mut acknowledged = self.0.subscribe();
        while let Some(session) = writer.current_session() {
            let waits_for_answer = {
                let progress = acknowledged.borrow_and_update();
                progress.session == session && progress.unacknowledged_eval_results > 0
            };
            if !waits_for_answer {
                return;
            }
            self.wait_for_result_acknowledgement(&mut acknowledged, writer, session)
                .await;
        }
    }

    async fn wait_for_result_acknowledgement(
        &self,
        acknowledged: &mut watch::Receiver<AssignmentProgress>,
        writer: &ReconnectingWriter,
        session: u64,
    ) {
        let waiting_since = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = acknowledged.changed() => return,
                () = writer.lost(session) => return,
                () = tokio::time::sleep(EVAL_RESULT_ACK_WARNING_INTERVAL) => tracing::warn!(
                    unacknowledged_results = self.0.borrow().unacknowledged_eval_results,
                    waited_seconds = waiting_since.elapsed().as_secs(),
                    "The server hasn't acknowledged any evaluation results for a while, so evaluation results wait for an acknowledgement"
                ),
            }
        }
    }

    pub fn acknowledge_result(&self) {
        self.0.send_modify(|progress| {
            progress.unacknowledged_eval_results =
                progress.unacknowledged_eval_results.saturating_sub(1);
        });
    }

    pub fn sent_eval_result_count(&self) -> u32 {
        self.0.borrow().sent_eval_results
    }
}

pub async fn known_derivations_with_timeout(
    job_id: &str,
    writer: &ReconnectingWriter,
    waiters: &KnownDerivationWaiters,
    drv_paths: Vec<String>,
    entry_point_attributes: Vec<String>,
) -> Result<Vec<String>> {
    let chunks = drv_paths
        .chunks(CACHE_QUERY_MAX_PATHS)
        .enumerate()
        .map(|(i, paths)| {
            let attributes = entry_point_attributes
                .iter()
                .skip(i * CACHE_QUERY_MAX_PATHS)
                .take(paths.len())
                .cloned()
                .collect::<Vec<_>>();
            (paths.to_vec(), attributes)
        })
        .collect::<Vec<_>>();
    let unknown: Vec<Vec<String>> = futures::stream::iter(chunks)
        .map(|(paths, attributes)| async move {
            let known: HashSet<String> =
                known_derivations_chunk(job_id, writer, waiters, paths.clone(), attributes)
                    .await?
                    .into_iter()
                    .collect();
            let unknown = paths.into_iter().filter(|path| !known.contains(path));
            anyhow::Ok(unknown.collect())
        })
        .buffered(CACHE_QUERY_WINDOW)
        .try_collect()
        .await?;
    let unknown: HashSet<String> = unknown.into_iter().flatten().collect();

    Ok(drv_paths
        .into_iter()
        .filter(|path| !unknown.contains(path))
        .collect())
}

async fn known_derivations_chunk(
    job_id: &str,
    writer: &ReconnectingWriter,
    waiters: &KnownDerivationWaiters,
    drv_paths: Vec<String>,
    entry_point_attributes: Vec<String>,
) -> Result<Vec<String>> {
    let path_count = drv_paths.len();
    let query_id = uuid::Uuid::now_v7().to_string();
    let mut rx = register_known_derivation_waiter(waiters, query_id.clone(), job_id.to_owned());
    let request = ClientMessage::QueryKnownDerivations {
        job_id: job_id.to_owned(),
        query_id: query_id.clone(),
        drv_paths,
        entry_point_attributes,
    };
    match request_across_sessions(writer, request, &mut rx, Some(CACHE_QUERY_TIMEOUT)).await {
        Ok(Ok(known)) => Ok(known),
        Ok(Err(_)) => Err(anyhow::anyhow!(
            "known-derivation waiter dropped - the job ended or the query was superseded"
        )),
        Err(_) => {
            waiters.lock().remove(&query_id);
            Err(anyhow::anyhow!(
                "QueryKnownDerivations for {} paths timed out after {}s (job_id={job_id}, query_id={query_id})",
                path_count,
                CACHE_QUERY_TIMEOUT.as_secs(),
            ))
        }
    }
}

/// An eval's full path set would serialise into a multi-MB request with a larger reply. Both peers
/// would block mid-write with full socket buffers until the send timeout tore the connection down.
/// Each chunk is bounded, and replies are matched by `query_id`.
pub async fn cache_query_with_timeout(
    job_id: &str,
    writer: &ReconnectingWriter,
    cache_waiters: &CacheWaiters,
    paths: Vec<String>,
    nar_sizes: Vec<Option<u64>>,
    mode: QueryMode,
    external: bool,
) -> Result<Vec<CachedPath>> {
    let nar_sizes = match mode {
        QueryMode::Push if nar_sizes.len() != paths.len() => vec![None; paths.len()],
        _ => nar_sizes,
    };
    let chunks: Vec<(Vec<String>, Vec<Option<u64>>)> = paths
        .chunks(CACHE_QUERY_MAX_PATHS)
        .enumerate()
        .map(|(i, chunk)| {
            let sizes = nar_sizes
                .iter()
                .skip(i * CACHE_QUERY_MAX_PATHS)
                .take(chunk.len())
                .copied()
                .collect();
            (chunk.to_vec(), sizes)
        })
        .collect();
    let answers: Vec<Vec<CachedPath>> = futures::stream::iter(chunks)
        .map(|(chunk, sizes)| {
            query_cache_split_if_too_large(
                job_id,
                writer,
                cache_waiters,
                chunk,
                sizes,
                mode,
                external,
            )
        })
        .buffered(CACHE_QUERY_WINDOW)
        .try_collect()
        .await?;

    Ok(answers.into_iter().flatten().collect())
}

async fn query_cache_split_if_too_large(
    job_id: &str,
    writer: &ReconnectingWriter,
    cache_waiters: &CacheWaiters,
    paths: Vec<String>,
    nar_sizes: Vec<Option<u64>>,
    mode: QueryMode,
    external: bool,
) -> Result<Vec<CachedPath>> {
    let mut unanswered = vec![(paths, nar_sizes)];
    let mut cached = Vec::new();
    while let Some((paths, sizes)) = unanswered.pop() {
        let half = paths.len() / 2;
        let answer = cache_query_chunk(
            job_id,
            writer,
            cache_waiters,
            paths.clone(),
            sizes.clone(),
            mode,
            external,
        )
        .await?;
        match answer {
            Ok(entries) => cached.extend(entries),
            Err(error) if error.answer_too_large && half > 0 => {
                let (first_paths, second_paths) = paths.split_at(half);
                let (first_sizes, second_sizes) = sizes.split_at(half.min(sizes.len()));
                unanswered.push((second_paths.to_vec(), second_sizes.to_vec()));
                unanswered.push((first_paths.to_vec(), first_sizes.to_vec()));
            }
            Err(error) if error.answer_too_large => {
                anyhow::bail!("CacheQuery for {paths:?} failed: {}", error.message)
            }
            // A server-side `CacheError` is indeterminate, not "absent". Prefetch must retry it as
            // an outage instead of a terminal `InputsUnavailable`.
            Err(error) => {
                return Err(anyhow::Error::new(crate::connection::Unresponsive)
                    .context(format!("CacheQuery failed server-side: {}", error.message)));
            }
        }
    }

    Ok(cached)
}

fn keep_requested_cache_answers(
    requested: &HashSet<String>,
    mut answers: Vec<CachedPath>,
) -> Vec<CachedPath> {
    answers.retain(|answer| requested.contains(store_base_name(&answer.path)));
    answers
}

fn store_base_name(path: &str) -> &str {
    path.strip_prefix("/nix/store/").unwrap_or(path)
}

async fn cache_query_chunk(
    job_id: &str,
    writer: &ReconnectingWriter,
    cache_waiters: &CacheWaiters,
    paths: Vec<String>,
    nar_sizes: Vec<Option<u64>>,
    mode: QueryMode,
    external: bool,
) -> Result<CacheQueryReply> {
    let path_count = paths.len();
    let requested = paths
        .iter()
        .map(|path| store_base_name(path).to_owned())
        .collect::<HashSet<_>>();
    let query_id = uuid::Uuid::now_v7().to_string();
    let mut rx = register_cache_waiter(cache_waiters, query_id.clone(), job_id.to_owned());
    let request = ClientMessage::CacheQuery {
        job_id: job_id.to_owned(),
        query_id: query_id.clone(),
        paths,
        mode,
        nar_sizes,
        external,
    };
    match request_across_sessions(writer, request, &mut rx, Some(CACHE_QUERY_TIMEOUT)).await {
        Ok(Ok(answer)) => Ok(answer.map(|cached| keep_requested_cache_answers(&requested, cached))),
        Ok(Err(_)) => Err(anyhow::anyhow!(
            "cache waiter dropped - the job ended or the query was superseded"
        )),
        Err(_) => {
            forget_cache_waiter(cache_waiters, &query_id);
            Err(anyhow::Error::new(crate::connection::Unresponsive).context(format!(
                "CacheQuery for {} paths timed out after {}s waiting for reply (job_id={job_id}, query_id={query_id})",
                path_count,
                CACHE_QUERY_TIMEOUT.as_secs(),
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn cache_replies_correlate_by_query_id_not_job_id() {
        use tokio::sync::oneshot::error::TryRecvError;
        let waiters: CacheWaiters = Arc::new(Mutex::new(HashMap::new()));
        let mut rx1 = register_cache_waiter(&waiters, "q1".to_string(), "job-A".to_string());
        let mut rx2 = register_cache_waiter(&waiters, "q2".to_string(), "job-A".to_string());

        assert!(deliver_cache_reply(&waiters, "q2", Ok(vec![])));
        assert!(matches!(rx2.try_recv(), Ok(Ok(_))));
        assert_eq!(rx1.try_recv(), Err(TryRecvError::Empty));

        assert!(!deliver_cache_reply(&waiters, "gone", Ok(vec![])));

        forget_cache_waiters_for_job(&waiters, "job-A");
        assert_eq!(rx1.try_recv(), Err(TryRecvError::Closed));
    }

    async fn fill_unacknowledged_results(
        assignment: &AssignmentHandle,
        writer: &ReconnectingWriter,
    ) {
        for _ in 0..EVAL_RESULT_WINDOW {
            tokio::time::timeout(
                Duration::from_secs(5),
                assignment.wait_for_eval_result_slot(writer),
            )
            .await
            .expect("the window has room");
        }
    }

    #[tokio::test]
    async fn worker_waits_for_acknowledgement_after_128_results() {
        let session = crate::testing::mock_session().await;
        let writer = ReconnectingWriter::attached_to(session.writer.clone());
        let assignment = AssignmentHandle::new("a1".into());
        fill_unacknowledged_results(&assignment, &writer).await;

        let mut next = std::pin::pin!(assignment.wait_for_eval_result_slot(&writer));
        assert!(futures::poll!(next.as_mut()).is_pending());
        assert_eq!(assignment.sent_eval_result_count(), EVAL_RESULT_WINDOW);

        assignment.acknowledge_result();
        tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("the acknowledgement frees one place");
        let mut another = std::pin::pin!(assignment.wait_for_eval_result_slot(&writer));
        assert!(futures::poll!(another.as_mut()).is_pending());
    }

    #[tokio::test]
    async fn waiting_for_all_results_ends_with_the_last_acknowledgement_or_the_session() {
        let session = crate::testing::mock_session().await;
        let writer = ReconnectingWriter::attached_to(session.writer.clone());
        let assignment = AssignmentHandle::new("a1".into());
        assignment.wait_for_all_results_acknowledged(&writer).await;

        assignment.wait_for_eval_result_slot(&writer).await;
        assignment.wait_for_eval_result_slot(&writer).await;
        assignment.acknowledge_result();
        let mut all = std::pin::pin!(assignment.wait_for_all_results_acknowledged(&writer));
        assert!(futures::poll!(all.as_mut()).is_pending());
        assignment.acknowledge_result();
        tokio::time::timeout(Duration::from_secs(5), all)
            .await
            .expect("the last result is acknowledged");

        assignment.wait_for_eval_result_slot(&writer).await;
        let mut lost = std::pin::pin!(assignment.wait_for_all_results_acknowledged(&writer));
        assert!(futures::poll!(lost.as_mut()).is_pending());
        writer.detach();
        tokio::time::timeout(Duration::from_secs(5), lost)
            .await
            .expect("a lost session acknowledges nothing any more");
    }

    #[tokio::test]
    async fn worker_logs_warning_after_minute_without_acknowledgement() {
        let session = crate::testing::mock_session().await;
        let writer = ReconnectingWriter::attached_to(session.writer.clone());
        let assignment = AssignmentHandle::new("a1".into());
        fill_unacknowledged_results(&assignment, &writer).await;
        let warnings = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&warnings);
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_writer(move || {
                    counted.fetch_add(1, Ordering::Relaxed);
                    std::io::sink()
                })
                .finish(),
        );
        tokio::time::pause();

        let mut next = std::pin::pin!(assignment.wait_for_eval_result_slot(&writer));
        let waited = tokio::time::timeout(Duration::from_secs(61), next.as_mut()).await;
        assert!(waited.is_err());
        assert_eq!(warnings.load(Ordering::Relaxed), 1);

        assignment.acknowledge_result();
        next.await;
        let all = assignment.wait_for_all_results_acknowledged(&writer);
        let waited = tokio::time::timeout(Duration::from_secs(61), all).await;
        assert!(waited.is_err());
        assert_eq!(warnings.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn new_session_starts_without_unacknowledged_results_and_continues_waiting_report() {
        let session = crate::testing::mock_session().await;
        let writer = ReconnectingWriter::attached_to(session.writer.clone());
        let assignment = AssignmentHandle::new("a1".into());
        fill_unacknowledged_results(&assignment, &writer).await;
        let mut next = std::pin::pin!(assignment.wait_for_eval_result_slot(&writer));
        assert!(futures::poll!(next.as_mut()).is_pending());

        writer.detach();
        let new_session = crate::testing::mock_session().await;
        writer.attach(new_session.writer.clone()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("the lost session acknowledges nothing any more");

        for _ in 1..EVAL_RESULT_WINDOW {
            assignment.wait_for_eval_result_slot(&writer).await;
        }
        let mut full = std::pin::pin!(assignment.wait_for_eval_result_slot(&writer));
        assert!(futures::poll!(full.as_mut()).is_pending());
    }

    async fn mock_session_without_result_acks() -> (
        gradient_wire::testing::MockServerConn,
        crate::connection::ProtoWriter,
    ) {
        let server = gradient_wire::testing::MockProtoServer::bind().await;
        let (server_side, conn) = tokio::join!(
            server.accept_worker_websocket_with_max_protocol_version(
                EVAL_RESULT_ACKNOWLEDGED_SINCE - 1
            ),
            crate::connection::ProtoConnection::open(server.url()),
        );
        let (writer, _reader, _flush) = conn.unwrap().split();
        (server_side, writer)
    }

    #[tokio::test]
    async fn worker_continues_on_older_server_with_unacknowledged_results() {
        let session = crate::testing::mock_session().await;
        let writer = ReconnectingWriter::attached_to(session.writer.clone());
        let assignment = AssignmentHandle::new("a1".into());
        fill_unacknowledged_results(&assignment, &writer).await;
        let mut next = std::pin::pin!(assignment.wait_for_eval_result_slot(&writer));
        assert!(futures::poll!(next.as_mut()).is_pending());

        writer.detach();
        let (_server_side, older) = mock_session_without_result_acks().await;
        writer.attach(older).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("the older server never acknowledges");

        fill_unacknowledged_results(&assignment, &writer).await;
        fill_unacknowledged_results(&assignment, &writer).await;
    }

    #[tokio::test]
    async fn result_waits_for_reconnect_then_unacknowledged() {
        let writer = ReconnectingWriter::new();
        let assignment = AssignmentHandle::new("a1".into());
        let mut first = std::pin::pin!(assignment.wait_for_eval_result_slot(&writer));
        assert!(futures::poll!(first.as_mut()).is_pending());
        assert_eq!(assignment.sent_eval_result_count(), 0);

        let session = crate::testing::mock_session().await;
        writer.attach(session.writer.clone()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .expect("the worker is connected again");
        for _ in 1..EVAL_RESULT_WINDOW {
            assignment.wait_for_eval_result_slot(&writer).await;
        }

        let mut full = std::pin::pin!(assignment.wait_for_eval_result_slot(&writer));
        assert!(futures::poll!(full.as_mut()).is_pending());
    }

    #[tokio::test]
    async fn worker_does_not_wait_for_acknowledgement_on_older_server() {
        let (_server_side, writer) = mock_session_without_result_acks().await;
        let writer = ReconnectingWriter::attached_to(writer);
        let assignment = AssignmentHandle::new("a1".into());

        fill_unacknowledged_results(&assignment, &writer).await;
        fill_unacknowledged_results(&assignment, &writer).await;

        assert_eq!(assignment.sent_eval_result_count(), 2 * EVAL_RESULT_WINDOW);
    }

    #[test]
    fn cache_answers_for_paths_that_were_not_requested_are_dropped() {
        let answer = |path: &str| CachedPath {
            path: path.to_owned(),
            cached: true,
            file_size: None,
            nar_size: None,
            url: None,
            nar_hash: None,
            file_hash: None,
            references: None,
            signatures: None,
            deriver: None,
            ca: None,
        };
        let requested = HashSet::from(["a-requested".to_owned()]);
        let kept = keep_requested_cache_answers(
            &requested,
            vec![
                answer("/nix/store/b-other"),
                answer("/nix/store/a-requested"),
            ],
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].path, "/nix/store/a-requested");
    }

    #[test]
    fn job_cleanup_drops_only_that_jobs_known_derivation_waiters() {
        use tokio::sync::oneshot::error::TryRecvError;
        let waiters: KnownDerivationWaiters = Arc::new(Mutex::new(HashMap::new()));
        let mut rx_a1 =
            register_known_derivation_waiter(&waiters, "q1".to_string(), "job-A".to_string());
        let mut rx_a2 =
            register_known_derivation_waiter(&waiters, "q2".to_string(), "job-A".to_string());
        let mut rx_b =
            register_known_derivation_waiter(&waiters, "q3".to_string(), "job-B".to_string());

        forget_known_derivation_waiters_for_job(&waiters, "job-A");

        assert_eq!(rx_a1.try_recv(), Err(TryRecvError::Closed));
        assert_eq!(rx_a2.try_recv(), Err(TryRecvError::Closed));
        assert_eq!(waiters.lock().len(), 1);
        assert!(deliver_known_derivations(
            &waiters,
            "q3",
            vec!["/nix/store/d.drv".to_string()]
        ));
        assert_eq!(rx_b.try_recv(), Ok(vec!["/nix/store/d.drv".to_string()]));
    }

    #[test]
    fn an_import_result_reaches_its_request_and_job_cleanup_drops_the_rest() {
        use tokio::sync::oneshot::error::TryRecvError;
        let waiters: ImportWaiters = Arc::new(Mutex::new(HashMap::new()));
        let mut rx_a = register_import_waiter(&waiters, "r1".to_string(), "job-A".to_string());
        let mut rx_b = register_import_waiter(&waiters, "r2".to_string(), "job-B".to_string());

        assert!(deliver_import_result(
            &waiters,
            "r2",
            ImportOutcome::Completed {
                realisations: Vec::new()
            }
        ));
        assert_eq!(
            rx_b.try_recv(),
            Ok(ImportOutcome::Completed {
                realisations: Vec::new()
            })
        );
        assert!(!deliver_import_result(
            &waiters,
            "r2",
            ImportOutcome::Completed {
                realisations: Vec::new()
            }
        ));

        forget_import_waiters_for_job(&waiters, "job-A");
        assert_eq!(rx_a.try_recv(), Err(TryRecvError::Closed));
        assert!(waiters.lock().is_empty());
    }

    #[derive(Default)]
    struct RecordedProgress(Mutex<Vec<(u64, Option<u64>)>>);

    impl InputProgressSink for RecordedProgress {
        fn transfer(&self, bytes_done: u64, bytes_total: Option<u64>) {
            self.0.lock().push((bytes_done, bytes_total));
        }
    }

    #[test]
    fn an_input_result_reaches_its_waiter() {
        use tokio::sync::oneshot::error::TryRecvError;
        let waiters: InputWaiters = Arc::new(Mutex::new(HashMap::new()));
        let none = Arc::new(RecordedProgress::default());
        let mut rx_a = register_input_waiter(&waiters, "r1".into(), "job-A".into(), none.clone());
        let mut rx_b = register_input_waiter(&waiters, "r2".into(), "job-B".into(), none);
        let fetched = InputOutcome::Fetched {
            response: r#"{"storePath":"/nix/store/aaaa-source"}"#.into(),
        };

        assert!(deliver_input_result(&waiters, "r2", fetched.clone()));
        assert_eq!(rx_b.try_recv(), Ok(fetched.clone()));
        assert!(!deliver_input_result(&waiters, "r2", fetched));

        forget_input_waiters_for_job(&waiters, "job-A");
        assert_eq!(rx_a.try_recv(), Err(TryRecvError::Closed));
        assert!(waiters.lock().is_empty());
    }

    #[test]
    fn input_progress_reaches_the_sink_of_its_request() {
        let waiters: InputWaiters = Arc::new(Mutex::new(HashMap::new()));
        let first = Arc::new(RecordedProgress::default());
        let second = Arc::new(RecordedProgress::default());
        let _rx1 = register_input_waiter(&waiters, "r1".into(), "job".into(), first.clone());
        let _rx2 = register_input_waiter(&waiters, "r2".into(), "job".into(), second.clone());

        assert!(deliver_input_progress(&waiters, "r2", 512, Some(1024)));
        assert!(!deliver_input_progress(&waiters, "gone", 1, None));

        assert!(first.0.lock().is_empty());
        assert_eq!(*second.0.lock(), vec![(512, Some(1024))]);
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test stands in for the server by hand"
    )]
    async fn a_query_cut_by_a_session_loss_is_asked_again_on_the_next_session() {
        let waiters: CacheWaiters = Arc::new(Mutex::new(HashMap::new()));
        let writer = ReconnectingWriter::new();
        let mut first = crate::testing::mock_session().await;
        writer.attach(first.writer.clone()).await.unwrap();

        let query = tokio::spawn({
            let (writer, waiters) = (writer.clone(), Arc::clone(&waiters));
            async move {
                cache_query_chunk(
                    "build:1",
                    &writer,
                    &waiters,
                    vec!["/nix/store/a".into()],
                    vec![None],
                    QueryMode::Pull,
                    false,
                )
                .await
            }
        });
        let ClientMessage::CacheQuery { query_id, .. } = first.server.recv().await.unwrap() else {
            panic!("a cache query first");
        };

        writer.detach();
        let mut second = crate::testing::mock_session().await;
        writer.attach(second.writer.clone()).await.unwrap();
        let ClientMessage::CacheQuery {
            query_id: again, ..
        } = second.server.recv().await.unwrap()
        else {
            panic!("the query is asked again");
        };
        assert_eq!(again, query_id);

        assert!(deliver_cache_reply(&waiters, &query_id, Ok(vec![])));
        assert_eq!(query.await.unwrap().unwrap(), Ok(vec![]));
    }

    #[tokio::test]
    async fn query_asked_again_after_loss_and_pause_past_timeout() {
        for _ in 0..16 {
            let mut lost = crate::testing::mock_session().await;
            let mut next = crate::testing::mock_session().await;
            let writer = ReconnectingWriter::attached_to(lost.writer.clone());
            let request = ClientMessage::QueryKnownDerivations {
                job_id: "eval:1".into(),
                query_id: "q1".into(),
                drv_paths: vec![],
                entry_point_attributes: Vec::new(),
            };
            let (reply, mut answer) = oneshot::channel();
            let mut query = std::pin::pin!(request_across_sessions(
                &writer,
                request.clone(),
                &mut answer,
                Some(CACHE_QUERY_TIMEOUT),
            ));
            tokio::select! {
                biased;
                _ = &mut query => panic!("nobody answered"),
                asked = lost.server.recv() => assert_eq!(asked.unwrap(), request),
            }
            assert!(futures::poll!(query.as_mut()).is_pending());

            writer.detach();
            tokio::time::pause();
            tokio::time::advance(2 * CACHE_QUERY_TIMEOUT).await;
            tokio::time::resume();
            writer.attach(next.writer.clone()).await.unwrap();

            tokio::select! {
                biased;
                ended = &mut query => panic!("the query ended with {ended:?}"),
                asked = next.server.recv() => assert_eq!(asked.unwrap(), request),
            }
            reply.send("known").unwrap();
            assert_eq!(query.await.unwrap(), Ok("known"));
        }
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test stands in for the server by hand"
    )]
    async fn an_import_request_resent_after_a_delay_is_completed_by_the_later_answer() {
        let waiters: ImportWaiters = Arc::new(Mutex::new(HashMap::new()));
        let writer = ReconnectingWriter::new();
        let mut session = crate::testing::mock_session().await;
        writer.attach(session.writer.clone()).await.unwrap();

        let import = tokio::spawn({
            let (writer, waiters) = (writer.clone(), Arc::clone(&waiters));
            async move {
                request_import("eval:1", &writer, &waiters, vec!["/nix/store/a.drv".into()]).await
            }
        });
        let first = session.server.recv().await.unwrap();
        let ClientMessage::ImportRequest { request_id, .. } = &first else {
            panic!("an import request first");
        };

        tokio::time::pause();
        let second = session.server.recv().await.unwrap();
        assert_eq!(second, first);

        let outcome = ImportOutcome::Unknown {
            drv_path: "/nix/store/a.drv".into(),
        };
        assert!(deliver_import_result(&waiters, request_id, outcome.clone()));
        assert_eq!(import.await.unwrap().unwrap(), outcome);
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test stands in for the server by hand"
    )]
    async fn a_query_with_a_too_large_answer_is_asked_again_in_halves() {
        let waiters: CacheWaiters = Arc::new(Mutex::new(HashMap::new()));
        let writer = ReconnectingWriter::new();
        let mut session = crate::testing::mock_session().await;
        writer.attach(session.writer.clone()).await.unwrap();
        let all: Vec<String> = ["a", "b", "c"].map(str::to_owned).to_vec();

        let query = tokio::spawn({
            let (writer, waiters, all) = (writer.clone(), Arc::clone(&waiters), all.clone());
            async move {
                cache_query_with_timeout(
                    "build:1",
                    &writer,
                    &waiters,
                    all,
                    vec![Some(1), Some(2), Some(3)],
                    QueryMode::Push,
                    false,
                )
                .await
            }
        });
        let mut answered = Vec::new();
        while answered.len() < all.len() {
            let ClientMessage::CacheQuery {
                query_id,
                paths,
                nar_sizes,
                ..
            } = session.server.recv().await.unwrap()
            else {
                panic!("a cache query");
            };
            let too_large = paths.len() > 1;
            let answer = match too_large {
                true => Err(CacheQueryError {
                    message: "too large".into(),
                    answer_too_large: true,
                }),
                false => Ok(vec![]),
            };
            if !too_large {
                answered.extend(paths.into_iter().zip(nar_sizes));
            }
            assert!(deliver_cache_reply(&waiters, &query_id, answer));
        }

        assert_eq!(query.await.unwrap().unwrap(), vec![]);
        assert_eq!(
            answered,
            [
                ("a".to_owned(), Some(1)),
                ("b".to_owned(), Some(2)),
                ("c".to_owned(), Some(3))
            ]
        );
    }
}
