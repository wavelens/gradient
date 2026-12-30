/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use gradient_util::sync::Mutex;
use gradient_wire::messages::{ClientMessage, JobUpdateKind};
use gradient_wire::session::frame::SendError;
use gradient_wire::{
    EVAL_RESULT_WINDOW, MAX_UNSAVED_EVAL_RESULT_BYTES, NUMBERED_JOB_UPDATE_ACKNOWLEDGED_SINCE,
};
use tokio::sync::watch;
use tracing::warn;

use super::ProtoWriter;

const EVAL_RESULT_ACK_WARNING_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Default)]
pub struct ReconnectingWriter {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    state: Mutex<State>,
    session: watch::Sender<Session>,
    last_update_number: AtomicU64,
    room_freed: watch::Sender<()>,
}

#[derive(Default)]
struct State {
    connection: Option<(ProtoWriter, u64)>,
    outgoing_messages: VecDeque<OutgoingMessage>,
}

struct OutgoingMessage {
    message: Arc<ClientMessage>,
    result_byte_len: usize,
    sent: bool,
}

impl State {
    fn is_attached_to(&self, session: u64) -> bool {
        matches!(&self.connection, Some((_, current)) if *current == session)
    }

    fn remove_message(&mut self, message: &Arc<ClientMessage>) {
        self.outgoing_messages
            .retain(|outgoing| !Arc::ptr_eq(&outgoing.message, message));
    }

    fn mark_all_unsent(&mut self) {
        for outgoing in &mut self.outgoing_messages {
            outgoing.sent = false;
        }
    }

    fn unacknowledged_result_count(&self, job_id: &str) -> usize {
        self.outgoing_messages
            .iter()
            .filter(|outgoing| is_eval_result_for_job(&outgoing.message, job_id))
            .count()
    }

    fn has_room_for(&self, job_id: &str, byte_len: usize) -> bool {
        let kept_bytes: usize = self
            .outgoing_messages
            .iter()
            .map(|outgoing| outgoing.result_byte_len)
            .sum();
        self.unacknowledged_result_count(job_id) < EVAL_RESULT_WINDOW
            && (kept_bytes == 0 || kept_bytes + byte_len <= MAX_UNSAVED_EVAL_RESULT_BYTES)
    }
}

#[derive(Clone, Copy, Default)]
struct Session {
    number: u64,
    version: Option<u16>,
}

#[derive(Debug)]
pub struct SessionLost;

impl std::fmt::Display for SessionLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the session to the server is lost")
    }
}
impl std::error::Error for SessionLost {}

impl ReconnectingWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attached_to(writer: ProtoWriter) -> Self {
        let session = Session {
            number: 1,
            version: Some(writer.version()),
        };
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    connection: Some((writer, session.number)),
                    outgoing_messages: VecDeque::new(),
                }),
                session: watch::Sender::new(session),
                ..Inner::default()
            }),
        }
    }

    /// Messages stay in the list until the writer can send them. The final job report and numbered
    /// job updates stay after sending until the server no longer needs them and a new session can
    /// send them again. The writer can attach only after all messages in the list went to a new
    /// session. Concurrent sends then wait behind them in the list and never overtake them.
    pub async fn attach(&self, writer: ProtoWriter) -> Result<()> {
        self.inner.state.lock().mark_all_unsent();
        while let Some(message) = self.next_unsent_or_attach(&writer) {
            match writer.send(&*message).await {
                Ok(()) if kept_after_send(&message, writer.version()) => {}
                Ok(()) => self.remove_message(&message),
                Err(e) if e.is::<SendError>() => {
                    warn!(error = %e, "The message for the server was too large and is lost.");
                    self.remove_message(&message);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn next_unsent_or_attach(&self, writer: &ProtoWriter) -> Option<Arc<ClientMessage>> {
        let mut state = self.inner.state.lock();
        if let Some(outgoing) = state.outgoing_messages.iter_mut().find(|m| !m.sent) {
            outgoing.sent = true;
            return Some(Arc::clone(&outgoing.message));
        }
        let number = self.inner.session.borrow().number + 1;
        state.connection = Some((writer.clone(), number));
        self.inner.session.send_replace(Session {
            number,
            version: Some(writer.version()),
        });
        None
    }

    fn remove_message(&self, message: &Arc<ClientMessage>) {
        self.inner.state.lock().remove_message(message);
        self.inner.room_freed.send_replace(());
    }

    pub fn detach(&self) {
        let session = self.inner.session.borrow().number;
        self.lose(session);
    }

    pub fn remove_job_messages(&self, job_id: &str) {
        self.inner.state.lock().outgoing_messages.retain(|m| {
            final_report_job(&m.message) != Some(job_id)
                && kept_job_update(&m.message).is_none_or(|(update_job, _)| update_job != job_id)
        });
        self.inner.room_freed.send_replace(());
    }

    pub async fn send(&self, msg: ClientMessage) -> Result<()> {
        let message = Arc::new(msg);
        while let Some((writer, session)) = self.current_or_enqueue(&message) {
            match writer.send(&*message).await {
                Err(e) if e.is::<SendError>() => {
                    self.remove_message(&message);
                    return Err(e);
                }
                Err(_) => {
                    self.lose(session);
                    if kept_after_send(&message, writer.version()) {
                        return Ok(());
                    }
                }
                Ok(()) => return Ok(()),
            }
        }
        Ok(())
    }

    pub async fn send_job_update_until_acknowledged(
        &self,
        job_id: &str,
        assignment_id: String,
        update: JobUpdateKind,
    ) -> Result<()> {
        let update_number = self
            .inner
            .last_update_number
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        let message = ClientMessage::JobUpdate {
            job_id: job_id.to_owned(),
            assignment_id,
            update,
            update_number,
        };
        if is_eval_result_for_job(&message, job_id) {
            self.send_eval_result(job_id, message).await
        } else {
            self.send(message).await
        }
    }

    async fn send_eval_result(&self, job_id: &str, result: ClientMessage) -> Result<()> {
        let message = Arc::new(result);
        let mut room_freed = self.inner.room_freed.subscribe();
        loop {
            self.attached().await;
            let Some((writer, session)) = self.current() else {
                continue;
            };
            if writer.version() < NUMBERED_JOB_UPDATE_ACKNOWLEDGED_SINCE {
                return self.send(Arc::unwrap_or_clone(message)).await;
            }
            let frame = writer.encode(&message)?;
            while self.is_current(session) {
                room_freed.borrow_and_update();
                if self.try_add_result(job_id, &message, frame.byte_len(), session) {
                    if writer.send_encoded(frame).await.is_err() {
                        self.lose(session);
                    }
                    return Ok(());
                }
                self.wait_for_room(job_id, &mut room_freed, session).await;
            }
        }
    }

    fn try_add_result(
        &self,
        job_id: &str,
        message: &Arc<ClientMessage>,
        byte_len: usize,
        session: u64,
    ) -> bool {
        let mut state = self.inner.state.lock();
        let has_room = state.is_attached_to(session) && state.has_room_for(job_id, byte_len);
        if has_room {
            state.outgoing_messages.push_back(OutgoingMessage {
                message: Arc::clone(message),
                result_byte_len: byte_len,
                sent: true,
            });
        }
        has_room
    }

    pub async fn wait_for_all_results_acknowledged(&self, job_id: &str) {
        let mut room_freed = self.inner.room_freed.subscribe();
        while self.unacknowledged_result_count(job_id) > 0 {
            let session = self.attached().await;
            self.wait_for_room(job_id, &mut room_freed, session).await;
        }
    }

    async fn wait_for_room(
        &self,
        job_id: &str,
        room_freed: &mut watch::Receiver<()>,
        session: u64,
    ) {
        let waiting_since = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = room_freed.changed() => return,
                () = self.lost(session) => return,
                () = tokio::time::sleep(EVAL_RESULT_ACK_WARNING_INTERVAL) => warn!(
                    job_id,
                    unacknowledged_results = self.unacknowledged_result_count(job_id),
                    waited_seconds = waiting_since.elapsed().as_secs(),
                    "The server has not acknowledged evaluation results for a while. The job entered a wait state for that acknowledgement."
                ),
            }
        }
    }

    fn unacknowledged_result_count(&self, job_id: &str) -> usize {
        self.inner.state.lock().unacknowledged_result_count(job_id)
    }

    pub fn remove_acknowledged_job_update(&self, update_number: u64) -> bool {
        let mut state = self.inner.state.lock();
        let acknowledged = state.outgoing_messages.iter().position(|outgoing| {
            kept_job_update(&outgoing.message).is_some_and(|(_, number)| number == update_number)
        });
        let removed = acknowledged.and_then(|index| state.outgoing_messages.remove(index));
        drop(state);
        if removed.is_some() {
            self.inner.room_freed.send_replace(());
        }
        removed.is_some()
    }

    pub async fn send_now(&self, msg: ClientMessage) -> Result<()> {
        let (writer, session) = self.current().ok_or(SessionLost)?;
        match writer.send(msg).await {
            Err(e) if e.is::<SendError>() => Err(e),
            Err(_) => {
                self.lose(session);
                Err(SessionLost.into())
            }
            Ok(()) => Ok(()),
        }
    }

    pub fn queued_final_reports(&self) -> Vec<String> {
        let state = self.inner.state.lock();
        if state.connection.is_some() {
            return Vec::new();
        }
        state
            .outgoing_messages
            .iter()
            .filter_map(|outgoing| match &*outgoing.message {
                ClientMessage::JobCompleted { assignment_id, .. }
                | ClientMessage::JobFailed { assignment_id, .. } => Some(assignment_id.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn current_session(&self) -> Option<u64> {
        let current = *self.inner.session.borrow();
        current.version.map(|_| current.number)
    }

    pub fn current_protocol_version(&self) -> Option<u16> {
        self.inner.session.borrow().version
    }

    pub fn is_current(&self, session: u64) -> bool {
        let current = *self.inner.session.borrow();
        current.number == session && current.version.is_some()
    }

    pub async fn attached(&self) -> u64 {
        let mut rx = self.inner.session.subscribe();
        rx.wait_for(|session| session.version.is_some())
            .await
            .expect("the sender lives as long as the writer")
            .number
    }

    pub async fn lost(&self, session: u64) {
        let mut rx = self.inner.session.subscribe();
        let _ = rx
            .wait_for(|s| s.number != session || s.version.is_none())
            .await;
    }

    fn current(&self) -> Option<(ProtoWriter, u64)> {
        self.inner.state.lock().connection.clone()
    }

    fn lose(&self, lost: u64) {
        let mut state = self.inner.state.lock();
        if state.is_attached_to(lost) {
            state.connection = None;
            state.mark_all_unsent();
            self.inner.session.send_modify(|s| s.version = None);
        }
    }

    fn current_or_enqueue(&self, message: &Arc<ClientMessage>) -> Option<(ProtoWriter, u64)> {
        let mut state = self.inner.state.lock();
        let connection = state.connection.clone();
        if let Some((writer, _)) = &connection
            && !kept_after_send(message, writer.version())
        {
            return connection;
        }
        let superseded = state
            .outgoing_messages
            .iter_mut()
            .find(|queued| !queued.sent && supersedes(&queued.message, message));
        match superseded {
            Some(queued) => queued.message = Arc::clone(message),
            None => state.outgoing_messages.push_back(OutgoingMessage {
                message: Arc::clone(message),
                result_byte_len: 0,
                sent: connection.is_some(),
            }),
        }
        connection
    }
}

fn final_report_job(msg: &ClientMessage) -> Option<&str> {
    match msg {
        ClientMessage::JobCompleted { job_id, .. } | ClientMessage::JobFailed { job_id, .. } => {
            Some(job_id)
        }
        _ => None,
    }
}

fn kept_job_update(msg: &ClientMessage) -> Option<(&str, u64)> {
    match msg {
        ClientMessage::JobUpdate {
            job_id,
            update_number,
            ..
        } if *update_number != 0 => Some((job_id, *update_number)),
        _ => None,
    }
}

fn is_eval_result_for_job(msg: &ClientMessage, job_id: &str) -> bool {
    matches!(
        msg,
        ClientMessage::JobUpdate {
            job_id: result_job,
            update: JobUpdateKind::EvalResult { .. },
            ..
        } if result_job == job_id
    )
}

fn kept_after_send(msg: &ClientMessage, version: u16) -> bool {
    final_report_job(msg).is_some()
        || (version >= NUMBERED_JOB_UPDATE_ACKNOWLEDGED_SINCE && kept_job_update(msg).is_some())
}

fn supersedes(queued: &ClientMessage, msg: &ClientMessage) -> bool {
    matches!(
        (queued, msg),
        (
            ClientMessage::BuildProgress { job_id: a, .. },
            ClientMessage::BuildProgress { job_id: b, .. },
        ) | (
            ClientMessage::EvalProgress { job_id: a, .. },
            ClientMessage::EvalProgress { job_id: b, .. },
        ) if a == b
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::mock_session as session;
    use futures::StreamExt as _;
    use gradient_wire::messages::EvalProgress;
    use std::sync::atomic::AtomicUsize;

    fn update(job_id: &str) -> ClientMessage {
        ClientMessage::JobUpdate {
            job_id: job_id.into(),
            assignment_id: "a".into(),
            update: JobUpdateKind::Fetching,
            update_number: 0,
        }
    }

    fn progress(job_id: &str, thunks: u64) -> ClientMessage {
        ClientMessage::EvalProgress {
            job_id: job_id.into(),
            assignment_id: "a".into(),
            progress: EvalProgress::Evaluating { thunks },
        }
    }

    fn completed() -> ClientMessage {
        ClientMessage::JobCompleted {
            job_id: "j".into(),
            assignment_id: "a".into(),
            spans: vec![],
            elapsed_ms: 1,
        }
    }

    #[tokio::test]
    async fn a_message_sent_while_detached_arrives_after_attach_in_order() {
        let w = ReconnectingWriter::new();
        w.send(update("one")).await.unwrap();
        w.send(update("two")).await.unwrap();

        let mut peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();

        assert_eq!(peer.server.recv().await.unwrap(), update("one"));
        assert_eq!(peer.server.recv().await.unwrap(), update("two"));
    }

    #[tokio::test]
    async fn a_message_whose_send_fails_is_queued_not_lost() {
        let w = ReconnectingWriter::new();
        let mut closed = session().await;
        w.attach(closed.writer.clone()).await.unwrap();
        closed.flush.close();
        drop(closed.reader);
        let ended = tokio::time::timeout(Duration::from_secs(5), closed.server.recv())
            .await
            .expect("the server sees the closed session");
        assert!(ended.is_err());

        w.send(completed()).await.unwrap();

        let mut next = session().await;
        w.attach(next.writer.clone()).await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), next.server.recv())
            .await
            .expect("the failed report reaches the next session");
        assert_eq!(received.unwrap(), completed());
    }

    #[tokio::test]
    async fn a_message_above_the_size_limit_is_an_error_and_keeps_the_session() {
        let too_large = ClientMessage::LogChunk {
            job_id: "j".into(),
            data: vec![0; gradient_wire::session::frame::MAX_PROTO_MESSAGE_SIZE].into(),
        };
        let w = ReconnectingWriter::new();
        w.send(too_large.clone()).await.unwrap();
        w.send(update("one")).await.unwrap();
        let mut peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();

        assert!(w.send(too_large).await.unwrap_err().is::<SendError>());

        w.send(update("two")).await.unwrap();
        assert_eq!(w.current_session(), Some(1));
        assert_eq!(peer.server.recv().await.unwrap(), update("one"));
        assert_eq!(peer.server.recv().await.unwrap(), update("two"));
    }

    #[tokio::test]
    async fn queued_progress_of_a_job_keeps_only_the_newest() {
        let w = ReconnectingWriter::new();
        w.send(progress("j", 1)).await.unwrap();
        w.send(progress("j", 2)).await.unwrap();
        w.send(progress("k", 1)).await.unwrap();

        let mut peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();

        assert_eq!(peer.server.recv().await.unwrap(), progress("j", 2));
        assert_eq!(peer.server.recv().await.unwrap(), progress("k", 1));
        assert!(
            tokio::time::timeout(Duration::from_millis(200), peer.server.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn send_now_refuses_while_detached() {
        let w = ReconnectingWriter::new();
        let refused = w
            .send_now(ClientMessage::UploadChunk {
                request_id: 1,
                data: bytes::Bytes::from_static(b"x"),
                offset: 0,
                is_final: true,
            })
            .await
            .unwrap_err();
        assert!(refused.downcast_ref::<SessionLost>().is_some());

        let mut peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), peer.server.recv())
                .await
                .is_err(),
            "a refused chunk is not queued"
        );
    }

    #[tokio::test]
    async fn a_final_report_sent_into_an_ended_session_is_resent_after_attach() {
        let w = ReconnectingWriter::new();
        let first = session().await;
        w.attach(first.writer.clone()).await.unwrap();
        w.send(completed()).await.unwrap();

        w.detach();
        assert_eq!(w.queued_final_reports(), vec!["a".to_owned()]);

        let mut next = session().await;
        w.attach(next.writer.clone()).await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), next.server.recv())
            .await
            .expect("the dead session may have swallowed the report");
        assert_eq!(received.unwrap(), completed());
    }

    #[tokio::test]
    async fn a_forgotten_report_is_neither_listed_nor_resent() {
        let w = ReconnectingWriter::new();
        let first = session().await;
        w.attach(first.writer.clone()).await.unwrap();
        w.send(completed()).await.unwrap();

        w.remove_job_messages("j");
        w.detach();
        assert!(w.queued_final_reports().is_empty());

        let mut next = session().await;
        w.attach(next.writer.clone()).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), next.server.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn lost_resolves_when_the_session_detaches() {
        let w = ReconnectingWriter::new();
        let first = session().await;
        w.attach(first.writer.clone()).await.unwrap();
        let s = w.attached().await;

        w.detach();
        tokio::time::timeout(Duration::from_secs(1), w.lost(s))
            .await
            .expect("a detach ends the session");

        let second = session().await;
        w.attach(second.writer.clone()).await.unwrap();
        assert_eq!(w.attached().await, s + 1);
    }

    const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

    fn numbered(job_id: &str, update: JobUpdateKind, update_number: u64) -> ClientMessage {
        ClientMessage::JobUpdate {
            job_id: job_id.into(),
            assignment_id: "a".into(),
            update,
            update_number,
        }
    }

    fn eval_result() -> JobUpdateKind {
        JobUpdateKind::EvalResult {
            derivations: vec![],
            warnings: vec![],
            errors: vec![],
        }
    }

    fn result(job_id: &str, update_number: u64) -> ClientMessage {
        numbered(job_id, eval_result(), update_number)
    }

    async fn send_update(w: &ReconnectingWriter, job_id: &str, update: JobUpdateKind) -> u64 {
        let sent = w.send_job_update_until_acknowledged(job_id, "a".into(), update);
        tokio::time::timeout(ANSWER_TIMEOUT, sent)
            .await
            .expect("the update does not wait")
            .unwrap();
        w.inner.last_update_number.load(Ordering::Relaxed)
    }

    async fn send_result(w: &ReconnectingWriter, job_id: &str) -> u64 {
        send_update(w, job_id, eval_result()).await
    }

    fn sending_result(w: &ReconnectingWriter) -> impl Future<Output = Result<()>> {
        w.send_job_update_until_acknowledged("j", "a".into(), eval_result())
    }

    async fn send_results_up_to_limit(w: &ReconnectingWriter, job_id: &str) -> u64 {
        let first = send_result(w, job_id).await;
        for _ in 1..EVAL_RESULT_WINDOW {
            send_result(w, job_id).await;
        }
        first
    }

    async fn session_without_update_acknowledgements()
    -> (gradient_wire::testing::MockServerConn, ProtoWriter) {
        let server = gradient_wire::testing::MockProtoServer::bind().await;
        let (server_side, conn) = tokio::join!(
            server.accept_worker_websocket_with_max_protocol_version(
                NUMBERED_JOB_UPDATE_ACKNOWLEDGED_SINCE - 1
            ),
            crate::connection::ProtoConnection::open(server.url()),
        );
        let (writer, _reader, _flush) = conn.unwrap().split();
        (server_side, writer)
    }

    async fn assert_received(
        server: &mut gradient_wire::testing::MockServerConn,
        expected: impl IntoIterator<Item = ClientMessage>,
    ) {
        for message in expected {
            let received = tokio::time::timeout(ANSWER_TIMEOUT, server.recv())
                .await
                .expect("the worker sends the message");
            assert_eq!(received.unwrap(), message);
        }
    }

    async fn assert_nothing_received(server: &mut gradient_wire::testing::MockServerConn) {
        let received = tokio::time::timeout(Duration::from_millis(200), server.recv()).await;
        assert!(received.is_err(), "{received:?}");
    }

    #[tokio::test]
    async fn only_unacknowledged_results_are_resent_with_their_number_on_every_new_session() {
        let w = ReconnectingWriter::new();
        let mut peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();
        let first = send_result(&w, "j").await;
        let second = send_result(&w, "j").await;
        let other_job = send_result(&w, "k").await;
        w.send(completed()).await.unwrap();
        let mut unacknowledged = vec![
            result("j", first),
            result("j", second),
            result("k", other_job),
            completed(),
        ];

        assert_received(&mut peer.server, unacknowledged.clone()).await;
        for acknowledged in [None, Some(second), None] {
            if let Some(number) = acknowledged {
                assert!(w.remove_acknowledged_job_update(number));
                assert!(!w.remove_acknowledged_job_update(number));
                unacknowledged.retain(|message| *message != result("j", number));
            }
            w.detach();
            peer = session().await;
            w.attach(peer.writer.clone()).await.unwrap();
            assert_received(&mut peer.server, unacknowledged.clone()).await;
            assert_nothing_received(&mut peer.server).await;
        }
    }

    #[tokio::test]
    async fn a_session_that_ends_during_attach_leaves_all_results_for_the_next_one() {
        let w = ReconnectingWriter::new();
        let mut peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();
        let first = send_result(&w, "j").await;
        let second = send_result(&w, "j").await;
        w.detach();
        peer.flush.close();
        drop(peer.reader);
        while peer.server.recv().await.is_ok() {}
        assert!(w.attach(peer.writer).await.is_err());

        let mut next = session().await;
        w.attach(next.writer.clone()).await.unwrap();

        assert_received(&mut next.server, [result("j", first), result("j", second)]).await;
    }

    #[tokio::test]
    async fn removed_job_messages_leave_results_of_other_jobs() {
        let w = ReconnectingWriter::new();
        let peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();
        send_results_up_to_limit(&w, "j").await;
        let other_job = send_result(&w, "k").await;
        let mut waiting = std::pin::pin!(w.wait_for_all_results_acknowledged("j"));
        assert!(futures::poll!(waiting.as_mut()).is_pending());

        w.remove_job_messages("j");

        assert!(futures::poll!(waiting.as_mut()).is_ready());
        w.detach();
        let mut next = session().await;
        w.attach(next.writer.clone()).await.unwrap();
        assert_received(&mut next.server, [result("k", other_job)]).await;
        assert_nothing_received(&mut next.server).await;
    }

    #[tokio::test]
    async fn a_job_waits_for_an_acknowledgement_after_128_results_also_across_sessions() {
        let w = ReconnectingWriter::new();
        let mut first = std::pin::pin!(sending_result(&w));
        assert!(futures::poll!(first.as_mut()).is_pending());
        let number = w.inner.last_update_number.load(Ordering::Relaxed);
        let peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();
        first.await.unwrap();
        for _ in 1..EVAL_RESULT_WINDOW {
            send_result(&w, "j").await;
        }
        send_result(&w, "k").await;

        let mut next = std::pin::pin!(sending_result(&w));
        assert!(futures::poll!(next.as_mut()).is_pending());
        w.detach();
        let peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();
        assert!(futures::poll!(next.as_mut()).is_pending());

        assert!(w.remove_acknowledged_job_update(number));
        tokio::time::timeout(ANSWER_TIMEOUT, next)
            .await
            .expect("the acknowledgement frees one place")
            .unwrap();
    }

    #[test]
    fn unacknowledged_results_of_all_jobs_share_the_byte_limit() {
        let mut state = State::default();
        assert!(state.has_room_for("j", 2 * MAX_UNSAVED_EVAL_RESULT_BYTES));

        state.outgoing_messages.push_back(OutgoingMessage {
            message: Arc::new(result("k", 1)),
            result_byte_len: MAX_UNSAVED_EVAL_RESULT_BYTES - 10,
            sent: true,
        });

        assert!(state.has_room_for("j", 10));
        assert!(!state.has_room_for("j", 11));
    }

    #[tokio::test]
    async fn waiting_for_all_results_ends_with_the_last_acknowledgement_not_with_the_session() {
        let w = ReconnectingWriter::new();
        w.wait_for_all_results_acknowledged("j").await;
        let peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();
        let first = send_result(&w, "j").await;
        let second = send_result(&w, "j").await;
        send_result(&w, "k").await;

        let mut all = std::pin::pin!(w.wait_for_all_results_acknowledged("j"));
        assert!(futures::poll!(all.as_mut()).is_pending());
        assert!(w.remove_acknowledged_job_update(first));
        assert!(futures::poll!(all.as_mut()).is_pending());
        w.detach();
        assert!(futures::poll!(all.as_mut()).is_pending());
        let peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();
        assert!(futures::poll!(all.as_mut()).is_pending());

        assert!(w.remove_acknowledged_job_update(second));
        tokio::time::timeout(ANSWER_TIMEOUT, all)
            .await
            .expect("the last result is acknowledged");
    }

    #[tokio::test]
    async fn worker_logs_warning_after_minute_without_acknowledgement() {
        let peer = session().await;
        let w = ReconnectingWriter::attached_to(peer.writer.clone());
        let first = send_results_up_to_limit(&w, "j").await;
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

        let mut next = std::pin::pin!(sending_result(&w));
        let waited = tokio::time::timeout(Duration::from_secs(61), next.as_mut()).await;
        assert!(waited.is_err());
        assert_eq!(warnings.load(Ordering::Relaxed), 1);

        assert!(w.remove_acknowledged_job_update(first));
        next.await.unwrap();
        let all = w.wait_for_all_results_acknowledged("j");
        let waited = tokio::time::timeout(Duration::from_secs(61), all).await;
        assert!(waited.is_err());
        assert_eq!(warnings.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn an_older_server_receives_unacknowledged_results_once_and_never_stops_the_worker() {
        let w = ReconnectingWriter::new();
        let peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();
        send_results_up_to_limit(&w, "j").await;
        let mut next = std::pin::pin!(sending_result(&w));
        assert!(futures::poll!(next.as_mut()).is_pending());

        w.detach();
        let (mut server, older) = session_without_update_acknowledgements().await;
        w.attach(older).await.unwrap();
        tokio::time::timeout(ANSWER_TIMEOUT, next)
            .await
            .expect("the older server never acknowledges")
            .unwrap();
        send_results_up_to_limit(&w, "j").await;
        assert_eq!(w.unacknowledged_result_count("j"), 0);

        assert_received(
            &mut server,
            std::iter::repeat_n(result("j", 0), 2 * EVAL_RESULT_WINDOW + 1),
        )
        .await;
        w.detach();
        let mut newer = session().await;
        w.attach(newer.writer.clone()).await.unwrap();
        assert_nothing_received(&mut newer.server).await;
    }

    #[tokio::test]
    async fn job_updates_kept_and_resent_outside_result_limit() {
        let w = ReconnectingWriter::new();
        let peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();
        let fetching = send_update(&w, "j", JobUpdateKind::Fetching).await;
        let evaluating = send_update(&w, "j", JobUpdateKind::EvaluatingFlake).await;
        let results: Vec<u64> = futures::stream::iter(0..EVAL_RESULT_WINDOW)
            .then(|_| send_result(&w, "j"))
            .collect()
            .await;
        let last = send_update(&w, "j", JobUpdateKind::EvaluatingDerivations).await;
        w.send(completed()).await.unwrap();
        let mut over_limit = std::pin::pin!(sending_result(&w));
        assert!(futures::poll!(over_limit.as_mut()).is_pending());
        assert!(w.remove_acknowledged_job_update(evaluating));
        assert!(futures::poll!(over_limit.as_mut()).is_pending());

        w.detach();
        let mut next = session().await;
        w.attach(next.writer.clone()).await.unwrap();

        let resent = std::iter::once(numbered("j", JobUpdateKind::Fetching, fetching))
            .chain(results.iter().map(|number| result("j", *number)))
            .chain([
                numbered("j", JobUpdateKind::EvaluatingDerivations, last),
                completed(),
            ]);
        assert_received(&mut next.server, resent).await;
        assert_nothing_received(&mut next.server).await;
    }

    #[tokio::test]
    async fn status_update_without_session_does_not_wait_and_is_kept_until_acknowledged() {
        let w = ReconnectingWriter::new();
        let number = send_update(&w, "j", JobUpdateKind::Fetching).await;
        let fetching = numbered("j", JobUpdateKind::Fetching, number);

        for _ in 0..2 {
            let mut peer = session().await;
            w.attach(peer.writer.clone()).await.unwrap();
            assert_received(&mut peer.server, [fetching.clone()]).await;
            w.detach();
        }
        assert!(w.remove_acknowledged_job_update(number));
        let mut peer = session().await;
        w.attach(peer.writer.clone()).await.unwrap();
        assert_nothing_received(&mut peer.server).await;
    }

    #[tokio::test]
    async fn older_server_receives_status_update_once() {
        let w = ReconnectingWriter::new();
        let (mut server, older) = session_without_update_acknowledgements().await;
        send_update(&w, "j", JobUpdateKind::Fetching).await;
        w.attach(older).await.unwrap();
        send_update(&w, "j", JobUpdateKind::EvaluatingFlake).await;
        let received = [
            numbered("j", JobUpdateKind::Fetching, 0),
            numbered("j", JobUpdateKind::EvaluatingFlake, 0),
        ];
        assert_received(&mut server, received).await;

        w.detach();
        let mut newer = session().await;
        w.attach(newer.writer.clone()).await.unwrap();
        assert_nothing_received(&mut newer.server).await;
    }
}
