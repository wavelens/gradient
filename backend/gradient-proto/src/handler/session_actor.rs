/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The reader is delivering one frame per call and is stamping liveness while a frame is in flight.
//! A handler waiting on a slow graph would otherwise look like a silent worker and get a healthy
//! connection unregistered.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use gradient_pool::ProjectAccess;
use gradient_pool::session_port::{SessionPort, SessionSignal};
use gradient_scheduler::jobs::AssignmentMessage;
use gradient_scheduler::{ConnectionFacts, Scheduler};
use gradient_storage::admission::UploadAdmission;
use gradient_types::ids::{DispatchedJobId, ProjectId, WorkerConnectionId};
use gradient_types::{RuntimeConfig, SecretString};
use gradient_util::shutdown::Shutdown;
use gradient_util::sync::Mutex;
use ractor::{Actor, ActorId, ActorProcessingErr, ActorRef, MessagingErr, RpcReplyPort};
use sea_orm::DbErr;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::SessionHandles;
use super::auth::{check_worker_tokens, load_inbound_worker_challenge};
use super::dispatch::{DispatchSession, claim_and_assign_jobs};
use super::guest_channel::outbound_guest_channel;
use super::inbound::{ActiveJobs, InboundContext, RpcContext};
use super::job_events::{JobEvents, SchedulerJobEvents};
use super::log_lane::LogLane;
use super::nar_serve::ConnectionLimits;
use super::proxy_session::{ProxySessionLists, remove_all_workers_of_proxy};
use super::session_authorization::{
    HandshakeProof, SessionAuthorization, derive_session_authorization,
};
use super::socket::{
    InputFetch, ProtoSocket, ProtoWriter, SendJobError, send_error, send_input_fetch,
    send_server_msg,
};
use super::store_paths::{outbound_message, project_mapper};
use super::upload::{TransferReply, UploadSession, UploadTable, abandon_transfer};
use gradient_wire::Rejection;
use gradient_wire::messages::{ClientMessage, FailedPeer, GradientCapabilities, ServerMessage};
use gradient_wire::session::frame::ProtoReader;
use gradient_wire::worker_store_path_bloom_filter::WorkerStorePathBloomFilterChunkCollector;

const IN_FLIGHT_STAMP: Duration = Duration::from_secs(5);
const AUTHORIZATION_RECHECK_INTERVAL: Duration = Duration::from_secs(60);
const WORKER_SESSION_UPLOAD_SWEEP_INTERVAL: Duration = Duration::from_secs(30);
const FAILED_AUTHORIZATION_RECHECKS_BEFORE_CLOSE: u32 = 3;
const REAUTH_MIN_INTERVAL_SECS: u64 = 5;
const MAX_PROXY_WORKER_RECONNECT_TIMEOUT: Duration = Duration::from_secs(120);

pub enum SessionMsg {
    Frame {
        msg: ClientMessage,
        frame_size: usize,
        reply: RpcReplyPort<bool>,
    },
    Signal(SessionSignal),
    Reattach,
    ReaderClosed,
    Admitted(gradient_storage::admission::Admitted),
    TransferReply(TransferReply),
    SweepUploads,
    RecheckAuthorization(RpcReplyPort<bool>),
    WithdrawAssignment {
        job_id: String,
        error: SendJobError,
    },
    AssignmentTakenBack {
        job_id: String,
        assignment_id: DispatchedJobId,
    },
}

pub(super) struct CoreRegistration {
    peer_id: String,
    scheduler: Arc<Scheduler>,
    capabilities: GradientCapabilities,
    authorized_peers: HashSet<ProjectId>,
    pub(super) port: Arc<dyn SessionPort>,
    connection: ConnectionFacts,
    assignment_sender: tokio::sync::mpsc::UnboundedSender<AssignmentMessage>,
    core: Mutex<Option<ActorId>>,
    last_seen: Arc<ArcSwap<AtomicI64>>,
}

impl CoreRegistration {
    pub(super) fn proxy_id(&self) -> Option<&str> {
        self.connection.proxy_worker_id.as_deref()
    }

    pub(super) fn is_current(&self) -> bool {
        *self.core.lock() == self.scheduler.published_core_id()
    }

    pub(super) async fn register_if_core_changed(&self, active: &ActiveJobs) -> anyhow::Result<()> {
        if self.is_current() {
            return Ok(());
        }
        let core = self.scheduler.published_core_id();
        let mut running = active.pending();
        let ids: Vec<DispatchedJobId> = running.iter().map(|job| job.assignment_id).collect();
        let ended = self
            .scheduler
            .finished_or_missing_dispatch_ids(&ids)
            .await
            .unwrap_or_else(|error| {
                warn!(peer_id = %self.peer_id, %error, "The session could not read which of its jobs still run. The restarted scheduler gets all of them.");
                HashSet::new()
            });
        for job in running.extract_if(.., |job| ended.contains(&job.assignment_id)) {
            let _ = self.assignment_sender.send(AssignmentMessage::CancelJob {
                job_id: job.job_id,
                assignment_id: Some(job.assignment_id),
                reason: "the server no longer runs this assignment".to_owned(),
            });
        }
        let registered = self
            .scheduler
            .reattach_worker(
                &self.peer_id,
                self.capabilities.clone(),
                ProjectAccess::OnlyListedProjects(self.authorized_peers.clone()),
                Arc::clone(&self.port),
                running,
                self.connection.clone(),
                self.assignment_sender.clone(),
            )
            .await?;
        self.last_seen.store(registered.last_seen);
        *self.core.lock() = core;
        Ok(())
    }
}

#[derive(Clone)]
pub struct SessionRef(pub ActorRef<SessionMsg>);

impl SessionPort for SessionRef {
    fn signal(&self, signal: SessionSignal) {
        let _ = self.0.send_message(SessionMsg::Signal(signal));
    }
}

pub struct SessionArgs {
    pub peer_id: String,
    pub handles: SessionHandles,
    pub scheduler: Arc<Scheduler>,
    pub socket: ProtoSocket,
    pub advertised_capabilities: GradientCapabilities,
    pub capabilities: GradientCapabilities,
    pub authorized_peers: HashSet<ProjectId>,
    pub proof: HandshakeProof,
}

pub struct SessionState {
    peer_id: String,
    handles: SessionHandles,
    scheduler: Arc<Scheduler>,
    writer: ProtoWriter,
    advertised_capabilities: GradientCapabilities,
    proof: HandshakeProof,
    failed_authorization_rechecks: u32,
    last_accepted_reauth_at: Option<Instant>,
    last_auth_response_at: Option<Instant>,
    registration: CoreRegistration,
    proxy_session_lists: Option<ProxySessionLists>,
    must_delete_proxy_workers: bool,
    worker_connection_id: Option<WorkerConnectionId>,
    uploads: UploadSession,
    limits: ConnectionLimits,
    worker_store_path_bloom_filter_chunk_collector: WorkerStorePathBloomFilterChunkCollector,
    active: ActiveJobs,
    job_events: JobEvents,
    logs: LogLane,
    reader: JoinHandle<()>,
    authorization_recheck_task: JoinHandle<()>,
    upload_sweep_loop_task: JoinHandle<()>,
    assignment_sender: tokio::sync::mpsc::UnboundedSender<AssignmentMessage>,
    dispatch_session: DispatchSession,
    dispatch_task: JoinHandle<()>,
}

impl Drop for SessionState {
    fn drop(&mut self) {
        self.active.cancel_waiting_uploads();
    }
}

pub struct SessionActor;

impl Actor for SessionActor {
    type Msg = SessionMsg;
    type State = SessionState;
    type Arguments = SessionArgs;

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let SessionArgs {
            peer_id,
            handles,
            scheduler,
            mut socket,
            advertised_capabilities,
            capabilities,
            authorized_peers,
            proof,
        } = args;
        let uploads = open_uploads(
            &handles.upload_admission,
            &handles.db.config,
            &handles.db.shutdown,
            &peer_id,
            &myself,
        )
        .map_err(|e| ActorProcessingErr::from(format!("{e:#}")))?;
        let port: Arc<dyn SessionPort> = Arc::new(SessionRef(myself.clone()));
        let protocol_version = socket.version();
        let reconnect_timeout =
            Duration::from_secs(handles.db.config.proto.assignment_reclaim_grace_secs)
                .min(MAX_PROXY_WORKER_RECONNECT_TIMEOUT);
        let connection = ConnectionFacts {
            reclaims_jobs: proof.reclaims_jobs() && protocol_version.is_some(),
            protocol_version: protocol_version.unwrap_or_default(),
            worker_reconnect_timeout: proof.proxy_worker_id().map(|_| reconnect_timeout),
            proxy_worker_id: proof.proxy_worker_id().map(str::to_owned),
            manages_workers: capabilities.federate,
        };
        let (assignment_sender, picked) = tokio::sync::mpsc::unbounded_channel();
        let registered_core = scheduler.published_core_id();
        let registered = match scheduler
            .register_worker(
                &peer_id,
                capabilities.clone(),
                ProjectAccess::OnlyListedProjects(authorized_peers.clone()),
                Arc::clone(&port),
                connection.clone(),
                assignment_sender.clone(),
            )
            .await
        {
            Ok(registered) => registered,
            Err(e) => {
                warn!(%peer_id, error = %e, "The server rejected the registration of the worker's session.");
                let rejection = e.downcast_ref::<Rejection>().copied();
                socket
                    .send_reject(rejection.unwrap_or(Rejection::SchedulerUnavailable))
                    .await;
                return Err(ActorProcessingErr::from(e.to_string()));
            }
        };
        let registration = CoreRegistration {
            peer_id: peer_id.clone(),
            scheduler: Arc::clone(&scheduler),
            capabilities: capabilities.clone(),
            authorized_peers: authorized_peers.clone(),
            port,
            connection,
            assignment_sender: assignment_sender.clone(),
            core: Mutex::new(registered_core),
            last_seen: Arc::new(ArcSwap::new(registered.last_seen)),
        };
        let worker_connection_id = scheduler.current_worker_connection_id(&peer_id);
        let authorization_recheck_task =
            spawn_authorization_rechecks(&handles.db.shutdown, &myself);
        let upload_sweep_loop_task =
            spawn_idle_upload_grant_expiry_loop(&handles.db.shutdown, &myself);

        let nar_cfg = &handles.db.config.nar;
        let send_chunk_timeout = Duration::from_secs(nar_cfg.send_chunk_timeout_secs.get());
        let limits = ConnectionLimits::from(nar_cfg);
        let (reader, writer, _) = socket.split(send_chunk_timeout, None, &handles.db.shutdown);
        let tap = Arc::new(super::tap::ProtoTap {
            bus: handles.db.events.clone(),
            worker_id: peer_id.clone(),
        });
        let reader = reader.with_observer(tap.clone());
        let writer = writer.with_observer(tap);
        let active = ActiveJobs::default();
        let rpc = RpcContext::new(
            handles.clone(),
            Arc::clone(&scheduler),
            writer.clone(),
            peer_id.clone(),
            proof.proxy_worker_id().map(str::to_owned),
            active.clone(),
            Some(myself.clone()),
        );
        let dispatch_session = DispatchSession {
            scheduler: Arc::clone(&scheduler),
            writer: writer.clone(),
            handles: handles.clone(),
            peer_id: peer_id.clone(),
            active: active.clone(),
            session_actor: myself.clone(),
        };
        let dispatch_task = handles
            .db
            .shutdown
            .spawn(claim_and_assign_jobs(picked, dispatch_session.clone()));
        let reader = handles.db.shutdown.spawn(read_loop(
            reader,
            myself,
            Arc::clone(&registration.last_seen),
            IN_FLIGHT_STAMP,
            move |msg| rpc.serve(msg),
        ));
        let job_events = JobEvents::spawn(
            &handles.db.shutdown,
            &peer_id,
            SchedulerJobEvents {
                scheduler: Arc::clone(&scheduler),
                peer_id: peer_id.clone(),
                active: active.clone(),
            },
        );
        scheduler.set_unapplied_report_count_receiver(
            &peer_id,
            job_events.unapplied_report_count_receiver(),
        );

        let logs = LogLane::to_storage(&handles.db, &writer);
        let proxy_session_lists = registration.connection.manages_workers.then(|| {
            ProxySessionLists::new(
                handles.db.worker_db.clone(),
                Arc::clone(&scheduler),
                writer.clone(),
                peer_id.clone(),
                worker_connection_id,
            )
        });

        let must_delete_proxy_workers =
            proxy_session_lists.is_none() && proof.proxy_worker_id().is_none();

        Ok(SessionState {
            peer_id,
            handles,
            scheduler,
            writer,
            advertised_capabilities,
            proof,
            failed_authorization_rechecks: 0,
            last_accepted_reauth_at: None,
            last_auth_response_at: None,
            registration,
            proxy_session_lists,
            must_delete_proxy_workers,
            worker_connection_id,
            uploads,
            limits,
            worker_store_path_bloom_filter_chunk_collector: Default::default(),
            active,
            logs,
            job_events,
            reader,
            authorization_recheck_task,
            upload_sweep_loop_task,
            assignment_sender,
            dispatch_session,
            dispatch_task,
        })
    }

    async fn post_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        st: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        remove_proxy_workers_if_needed(st).await;
        Ok(())
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        st: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match msg {
            SessionMsg::Frame {
                msg: ClientMessage::ReauthRequest,
                reply,
                ..
            } => {
                let keep = answer_reauth_request(st).await;
                let _ = reply.send(keep);
                if !keep {
                    myself.stop(Some("authorization withdrawn".into()));
                }
            }
            SessionMsg::Frame {
                msg: ClientMessage::AuthResponse { tokens },
                reply,
                ..
            } => {
                let keep = record_auth_response(st, tokens).await;
                let _ = reply.send(keep);
                if !keep {
                    myself.stop(Some("authorization withdrawn".into()));
                }
            }
            SessionMsg::Frame {
                msg:
                    msg @ (ClientMessage::SupportedVmKinds { .. } | ClientMessage::AddedWorkers { .. }),
                reply,
                ..
            } if st.proxy_session_lists.is_some() => {
                let keep = match &mut st.proxy_session_lists {
                    Some(proxy) => proxy.handle_proxy_message(&st.proof, msg).await,
                    None => false,
                };
                let _ = reply.send(keep);
                if !keep {
                    myself.stop(Some("list of the proxy not stored".into()));
                }
            }
            SessionMsg::Frame {
                msg,
                frame_size,
                reply,
            } => {
                let keep = {
                    let mut ctx = InboundContext {
                        writer: &st.writer,
                        handles: &st.handles,
                        scheduler: &st.scheduler,
                        peer_id: &st.peer_id,
                        limits: &st.limits,
                        active: &st.active,
                        job_events: &st.job_events,
                        logs: &st.logs,
                        dialed: st.proof.dialed_session(),
                        registration: Some(&st.registration),
                        worker_store_path_bloom_filter_chunk_collector: &mut st
                            .worker_store_path_bloom_filter_chunk_collector,
                    };

                    ctx.handle_frame_with_size(msg, frame_size, &mut st.uploads)
                        .await
                };
                let _ = reply.send(keep);

                if !keep {
                    myself.stop(Some("peer closed".into()));
                }
            }
            SessionMsg::Admitted(admitted) => {
                let (mut ctx, uploads) = split_uploads(st);
                if let Some(opening) = ctx.on_upload_admitted(admitted, uploads).await {
                    let db = st.handles.db.clone();
                    st.handles.db.shutdown.spawn(async move {
                        let reply = SessionMsg::TransferReply(opening.await);
                        if let Err(MessagingErr::SendErr(SessionMsg::TransferReply(reply))) =
                            myself.send_message(reply)
                        {
                            reply.abandon(&db).await;
                        }
                    });
                }
            }
            SessionMsg::TransferReply(reply) => {
                let (mut ctx, uploads) = split_uploads(st);
                ctx.on_upload_admission_result(reply, uploads).await;
            }
            SessionMsg::SweepUploads => {
                let (mut ctx, uploads) = split_uploads(st);
                ctx.sweep_uploads(uploads).await;
                ctx.expire_takeover_waits(std::time::Instant::now()).await;
                st.active
                    .remove_aborted_jobs(&st.scheduler, &st.peer_id)
                    .await;
            }
            SessionMsg::WithdrawAssignment { job_id, error } => {
                let (mut ctx, uploads) = split_uploads(st);
                ctx.fail_or_requeue(&job_id, error, uploads).await;
            }
            SessionMsg::AssignmentTakenBack {
                job_id,
                assignment_id,
            } => {
                let (mut ctx, uploads) = split_uploads(st);
                ctx.forget_uploads(&job_id, Some(assignment_id), uploads)
                    .await;
            }
            SessionMsg::Signal(SessionSignal::Reauth) => {
                if !reauthorize(st).await {
                    myself.stop(Some("authorization withdrawn".into()));
                }
            }
            SessionMsg::RecheckAuthorization(reply) => {
                let keep = recheck_authorization(st).await;
                let _ = reply.send(keep);
                if !keep {
                    myself.stop(Some("authorization withdrawn".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::Abort { job_id, reason }) => {
                let assignment_id = st.active.assignment_id(&job_id);
                {
                    let (mut ctx, uploads) = split_uploads(st);
                    ctx.end_takeover_wait(&job_id).await;
                    ctx.forget_uploads(&job_id, assignment_id, uploads).await;
                }
                let cancel = AssignmentMessage::CancelJob {
                    assignment_id,
                    job_id,
                    reason,
                };
                if st.assignment_sender.send(cancel).is_err() {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::PreWarmVms { count, sizes }) => {
                if send_server_msg(&st.writer, &ServerMessage::PreWarmVms { count, sizes })
                    .await
                    .is_err()
                {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::ImportResult {
                job_id,
                request_id,
                outcome,
            }) => {
                let (ctx, _) = split_uploads(st);
                if !ctx
                    .send_import_result_to_worker_and_clear_cached_input_closure_set_if_completed(
                        job_id, request_id, outcome,
                    )
                    .await
                {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::InputResult {
                job_id,
                request_id,
                outcome,
            }) => {
                let Some(project) = st.active.project(&job_id) else {
                    debug!(peer_id = %st.peer_id, %job_id, "input result for a job this session no longer runs");
                    return Ok(());
                };

                let msg = ServerMessage::InputResult {
                    job_id,
                    request_id,
                    outcome,
                };
                let Some(msg) = outbound_to(st, project, msg).await else {
                    return Ok(());
                };
                if send_server_msg(&st.writer, &msg).await.is_err() {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::InputProgress {
                job_id,
                request_id,
                bytes_done,
                bytes_total,
            }) => {
                if !st.active.contains(&job_id) {
                    return Ok(());
                }

                let msg = ServerMessage::InputProgress {
                    job_id,
                    request_id,
                    bytes_done,
                    bytes_total,
                };
                if send_server_msg(&st.writer, &msg).await.is_err() {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::FetchInput {
                fetch_id,
                project,
                request,
                needs_secrets,
                needs_pure_eval_off,
                hide_other_evaluations,
            }) => {
                st.active.insert_fetch(fetch_id.clone(), project);
                let fetch = InputFetch {
                    fetch_id,
                    project,
                    request,
                    needs_secrets,
                    needs_pure_eval_off,
                    hide_other_evaluations,
                };
                if send_input_fetch(
                    &st.writer,
                    &st.handles.db,
                    &st.scheduler,
                    &st.peer_id,
                    fetch,
                )
                .await
                .is_err()
                {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::StartCluster { attempt, roster }) => {
                let msg = ServerMessage::StartCluster { attempt, roster };
                if send_server_msg(&st.writer, &msg).await.is_err() {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::ClusterSignal {
                attempt,
                from,
                payload,
            }) => {
                let msg = ServerMessage::ClusterSignal {
                    attempt,
                    from,
                    payload: payload.into(),
                };
                if send_server_msg(&st.writer, &msg).await.is_err() {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::AbortCluster { attempt, reason }) => {
                info!(peer_id = %st.peer_id, %attempt, %reason, "sending AbortCluster to worker");
                if let Ok(id) = attempt.parse() {
                    let members = st.active.remove_attempt(id);
                    let (mut ctx, uploads) = split_uploads(st);
                    ctx.abort_cluster_attempt(id).await;
                    for job_id in &members {
                        ctx.forget_uploads(job_id, None, uploads).await;
                    }
                }
                let msg = ServerMessage::AbortCluster { attempt, reason };
                if send_server_msg(&st.writer, &msg).await.is_err() {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::GuestChannel(signal)) => {
                let msg = outbound_guest_channel(signal);
                if send_server_msg(&st.writer, &msg).await.is_err() {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::Draining) => {
                info!(peer_id = %st.peer_id, "sending Draining to worker");
                if send_server_msg(&st.writer, &ServerMessage::Draining)
                    .await
                    .is_err()
                {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::SendJobDemand { kind, ready }) => {
                if st.writer.version() < gradient_wire::JOB_LIMITS_SINCE {
                    return Ok(());
                }
                if send_server_msg(&st.writer, &ServerMessage::JobDemand { kind, ready })
                    .await
                    .is_err()
                {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::WorkTotals {
                queued,
                running,
                queued_by_job_size,
            }) => {
                if st.writer.version() < gradient_wire::JOB_PROXY_WORKERS_TOTALS_SINCE {
                    return Ok(());
                }
                let msg = ServerMessage::QueuedAndRunningWork {
                    queued,
                    running,
                    queued_by_job_size,
                };
                if send_server_msg(&st.writer, &msg).await.is_err() {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::DrainCancelled) => {
                info!(peer_id = %st.peer_id, "sending DrainCancelled to worker");
                if send_server_msg(&st.writer, &ServerMessage::DrainCancelled)
                    .await
                    .is_err()
                {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::ExecKeepVmRunning {
                job_id,
                keep_vm_running,
            }) => {
                let msg = ServerMessage::ExecKeepVmRunning {
                    job_id,
                    keep_vm_running,
                };
                if send_server_msg(&st.writer, &msg).await.is_err() {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::StopJobAtPhaseEnd { job_id }) => {
                if st.writer.version() < gradient_wire::STOP_JOB_AT_PHASE_END_SINCE {
                    let reason = "exec job aborted".to_owned();
                    let _ = myself
                        .send_message(SessionMsg::Signal(SessionSignal::Abort { job_id, reason }));
                    return Ok(());
                }
                let msg = ServerMessage::StopJobAtPhaseEnd { job_id };
                if send_server_msg(&st.writer, &msg).await.is_err() {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::ClusterAssign { job_id }) => {
                let Some(prepared) = st.scheduler.cluster.prepared.take(&job_id).await else {
                    return Ok(());
                };
                let dispatch_session = st.dispatch_session.clone();
                let (mut ctx, uploads) = split_uploads(st);
                if !ctx
                    .hand_out(
                        &dispatch_session,
                        prepared.assignment,
                        Some(prepared.membership),
                        uploads,
                    )
                    .await
                {
                    myself.stop(Some("write failed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::TakeOverCluster { job_id }) => {
                let taken_over = st.scheduler.cluster.taken_over.take(&job_id).await;
                let (mut ctx, uploads) = split_uploads(st);
                if !ctx
                    .attach_taken_over_cluster(&job_id, taken_over, uploads)
                    .await
                {
                    myself.stop(Some("peer closed".into()));
                }
            }
            SessionMsg::Signal(SessionSignal::Close { reason }) => {
                warn!(peer_id = %st.peer_id, %reason, "closing session at the scheduler's request");
                myself.stop(Some(reason));
            }
            SessionMsg::Reattach => {
                if let Err(e) = Box::pin(st.registration.register_if_core_changed(&st.active)).await
                {
                    warn!(peer_id = %st.peer_id, error = %e, "re-registration after scheduler restart failed; closing");
                    myself.stop(Some("reattach failed".into()));
                }
            }
            SessionMsg::ReaderClosed => myself.stop(Some("peer closed".into())),
        }

        Ok(())
    }

    async fn post_stop(
        &self,
        _myself: ActorRef<Self::Msg>,
        st: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        st.reader.abort();
        st.authorization_recheck_task.abort();
        st.upload_sweep_loop_task.abort();
        st.dispatch_task.abort();
        for granted in st.uploads.table.drain_granted() {
            abandon_transfer(&st.handles.db, &granted.key, granted.transfer).await;
        }
        st.job_events.finish().await;
        st.scheduler
            .unregister_worker_if_current(&st.peer_id, st.worker_connection_id)
            .await;
        info!(peer_id = %st.peer_id, "WebSocket connection closed");
        Ok(())
    }
}

async fn outbound_to(
    st: &SessionState,
    project: ProjectId,
    msg: ServerMessage,
) -> Option<ServerMessage> {
    let mapper = project_mapper(&st.handles.db, project).await?;
    Some(outbound_message(msg, &mapper))
}

/// Unanswered frames are budgeted in bytes, not in count: a graph that lags behind holds up many
/// small reports and a frame cap stopped the reader before a lookup the worker awaits.
const READ_AHEAD_BYTES: usize = 32 * 1024 * 1024;

async fn read_loop(
    mut reader: ProtoReader,
    session: ActorRef<SessionMsg>,
    last_seen: Arc<ArcSwap<AtomicI64>>,
    stamp_every: Duration,
    serve: impl Fn(ClientMessage) -> Option<ClientMessage> + Send + 'static,
) {
    let stamp = || {
        last_seen.load().store(
            gradient_types::now().and_utc().timestamp_millis(),
            Ordering::Relaxed,
        )
    };
    let mut unanswered: VecDeque<(oneshot::Receiver<bool>, usize)> = VecDeque::new();
    let mut unanswered_bytes = 0;
    let mut in_flight = tokio::time::interval_at(Instant::now() + stamp_every, stamp_every);
    loop {
        tokio::select! {
            biased;
            answered = async { (&mut unanswered.front_mut().expect("guarded").0).await }, if !unanswered.is_empty() => {
                if let Some((_, bytes)) = unanswered.pop_front() {
                    unanswered_bytes -= bytes;
                }
                if !matches!(answered, Ok(true)) {
                    return;
                }
            }
            inbound = reader.recv_sized(), if unanswered_bytes < READ_AHEAD_BYTES => {
                let Some((inbound, len)) = inbound else { break };
                stamp();
                let Some(msg) = serve(inbound) else { continue };
                let (reply, answered) = oneshot::channel();
                let frame = SessionMsg::Frame {
                    msg,
                    frame_size: len,
                    reply: reply.into(),
                };
                if session.send_message(frame).is_err() {
                    return;
                }
                let bytes = len + size_of::<SessionMsg>();
                unanswered_bytes += bytes;
                unanswered.push_back((answered, bytes));
            }
            _ = in_flight.tick(), if !unanswered.is_empty() => stamp(),
        }
    }

    let _ = session.send_message(SessionMsg::ReaderClosed);
}

fn open_uploads(
    upload_admission: &Arc<UploadAdmission>,
    config: &RuntimeConfig,
    shutdown: &Shutdown,
    peer_id: &str,
    myself: &ActorRef<SessionMsg>,
) -> anyhow::Result<UploadSession> {
    let (admission, mut admitted) = upload_admission.open_session(peer_id);
    let uploads = UploadSession {
        admission,
        table: UploadTable::default(),
        partials: gradient_storage::PartialStore::new(config.server.nar_partial_dir())?,
        retain_up_to: config.nar.small_bytes,
        idle_lease: Duration::from_secs(config.upload.lease_idle_secs.get()),
        upload_storage_by_job_id: Default::default(),
        in_flight_output_bytes_by_job_id: Default::default(),
    };
    let forward = myself.clone();
    shutdown.spawn(async move {
        while let Some(a) = admitted.recv().await {
            if forward.send_message(SessionMsg::Admitted(a)).is_err() {
                break;
            }
        }
    });
    Ok(uploads)
}

fn spawn_idle_upload_grant_expiry_loop(
    shutdown: &Shutdown,
    myself: &ActorRef<SessionMsg>,
) -> JoinHandle<()> {
    spawn_tracked_worker_session_interval_loop(
        shutdown,
        myself,
        WORKER_SESSION_UPLOAD_SWEEP_INTERVAL,
        |session| async move { session.send_message(SessionMsg::SweepUploads).is_ok() },
    )
}

fn spawn_authorization_rechecks(
    shutdown: &Shutdown,
    myself: &ActorRef<SessionMsg>,
) -> JoinHandle<()> {
    spawn_tracked_worker_session_interval_loop(
        shutdown,
        myself,
        AUTHORIZATION_RECHECK_INTERVAL,
        |session| async move {
            let recheck = session.call(SessionMsg::RecheckAuthorization, None).await;
            matches!(recheck, Ok(ractor::rpc::CallResult::Success(true)))
        },
    )
}

fn spawn_tracked_worker_session_interval_loop<Step, StepFuture>(
    shutdown: &Shutdown,
    myself: &ActorRef<SessionMsg>,
    interval: Duration,
    step: Step,
) -> JoinHandle<()>
where
    Step: Fn(ActorRef<SessionMsg>) -> StepFuture + Send + 'static,
    StepFuture: Future<Output = bool> + Send,
{
    let session = myself.clone();
    let server_shutdown_cancel_token = shutdown.token();
    shutdown.spawn(async move {
        let first_tick = Instant::now() + interval.mul_f64(rand::random::<f64>());
        let mut tick = tokio::time::interval_at(first_tick, interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = server_shutdown_cancel_token.cancelled() => break,
                _ = tick.tick() => {}
            }
            if !step(session.clone()).await {
                break;
            }
        }
    })
}

async fn reauthorize(st: &mut SessionState) -> bool {
    reauthorize_reporting_failed_tokens(st, Vec::new()).await
}

async fn recheck_authorization(st: &mut SessionState) -> bool {
    let decision = derive_session_authorization(
        &st.handles.db.worker_db,
        &st.handles.db.config,
        &st.peer_id,
        &st.proof,
        st.advertised_capabilities.clone(),
    )
    .await;
    if decision.is_err() {
        st.failed_authorization_rechecks += 1;
        if st.failed_authorization_rechecks >= FAILED_AUTHORIZATION_RECHECKS_BEFORE_CLOSE {
            warn!(peer_id = %st.peer_id, failed = st.failed_authorization_rechecks, "The session's authorization could not be read for several intervals in a row. Closing the session.");
            return false;
        }
    }
    apply_session_authorization(st, decision, AuthUpdateRule::OnlyWhenProjectsChange).await
}

async fn reauthorize_reporting_failed_tokens(
    st: &mut SessionState,
    failed_tokens: Vec<FailedPeer>,
) -> bool {
    let decision = derive_session_authorization(
        &st.handles.db.worker_db,
        &st.handles.db.config,
        &st.peer_id,
        &st.proof,
        st.advertised_capabilities.clone(),
    )
    .await
    .map(|decision| decision.including_failed_peers(failed_tokens));
    apply_session_authorization(st, decision, AuthUpdateRule::Always).await
}

async fn reject_early_reauthentication(
    writer: &ProtoWriter,
    last_accepted_at: &mut Option<Instant>,
) -> bool {
    let now = Instant::now();
    let min_interval = Duration::from_secs(REAUTH_MIN_INTERVAL_SECS);
    if last_accepted_at.is_some_and(|last| now.duration_since(last) < min_interval) {
        send_error(
            writer,
            429,
            format!("The last message of this type was less than {REAUTH_MIN_INTERVAL_SECS} seconds ago. Send it again later."),
        )
        .await;
        return true;
    }
    *last_accepted_at = Some(now);
    false
}

async fn answer_reauth_request(st: &mut SessionState) -> bool {
    debug!(peer_id = %st.peer_id, "ReauthRequest");
    if reject_early_reauthentication(&st.writer, &mut st.last_accepted_reauth_at).await {
        return true;
    }
    if !reauthorize(st).await {
        return false;
    }
    if st.proof.dialed_session().is_some() || st.proof.proxy_worker_id().is_some() {
        return true;
    }
    let registered = match load_inbound_worker_challenge(&st.handles.db.worker_db, &st.peer_id)
        .await
    {
        Ok((_, registered)) => registered,
        Err(e) => {
            warn!(peer_id = %st.peer_id, error = %e, "Failed to read the worker's registrations for the challenge. The session stays open and no challenge is sent.");
            return true;
        }
    };
    send_server_msg(
        &st.writer,
        &ServerMessage::AuthChallenge {
            peers: registered.into_iter().map(|(peer, _)| peer).collect(),
        },
    )
    .await
    .is_ok()
}

async fn record_auth_response(st: &mut SessionState, tokens: Vec<(String, SecretString)>) -> bool {
    if st.proof.proxy_worker_id().is_some() {
        debug!(peer_id = %st.peer_id, "AuthResponse of a worker that a proxy added ignored");
        return true;
    }
    if st.proof.dialed_session().is_some() {
        warn!(peer_id = %st.peer_id, variant = "AuthResponse", "A message that only a worker-connected session can send reached a server-dialed session. Close the session.");
        send_error(
            &st.writer,
            400,
            "Unexpected AuthResponse in server-dialed session".into(),
        )
        .await;
        return false;
    }
    if reject_early_reauthentication(&st.writer, &mut st.last_auth_response_at).await {
        return true;
    }
    let db = &st.handles.db.worker_db;
    let checked = match load_inbound_worker_challenge(db, &st.peer_id).await {
        Ok((_, registered)) => check_worker_tokens(&registered, &tokens).await,
        Err(e) => Err(e.into()),
    };
    let checked = match checked {
        Ok(checked) => checked,
        Err(e) => {
            warn!(peer_id = %st.peer_id, error = %e, "Failed to check the tokens of a re-authentication. The session stays open with its current projects.");
            send_error(
                &st.writer,
                503,
                "The tokens could not be checked. The session keeps its projects. Send the tokens again later.".into(),
            )
            .await;
            return true;
        }
    };
    st.proof = HandshakeProof::WorkerDialed {
        proven_peer_token_hashes: checked.proven_peer_token_hashes,
    };
    reauthorize_reporting_failed_tokens(st, checked.failed_peers).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthUpdateRule {
    Always,
    OnlyWhenProjectsChange,
}

async fn apply_session_authorization(
    st: &mut SessionState,
    decision: Result<SessionAuthorization, DbErr>,
    rule: AuthUpdateRule,
) -> bool {
    if decision.is_ok() {
        st.failed_authorization_rechecks = 0;
    }
    match decision {
        Ok(SessionAuthorization::Authorized {
            projects,
            failed_peers,
            capabilities,
        }) => {
            if capabilities.federate != st.registration.connection.manages_workers {
                info!(peer_id = %st.peer_id, can_manage_workers = capabilities.federate, "The option for worker management on this worker changed. The server closed the session.");
                clear_worker_assignments(st).await;
                return false;
            }
            st.scheduler
                .replace_worker_authorization(
                    &st.peer_id,
                    ProjectAccess::OnlyListedProjects(projects.clone()),
                    capabilities.clone(),
                )
                .await;
            let projects_changed = projects != st.registration.authorized_peers;
            let authorized_peers = projects.iter().map(ToString::to_string).collect();
            st.registration.authorized_peers = projects;
            st.registration.capabilities = capabilities;
            if let Some(proxy) = &mut st.proxy_session_lists {
                proxy.apply_verified_authorization(&st.proof).await;
            }
            remove_proxy_workers_if_needed(st).await;
            if rule == AuthUpdateRule::OnlyWhenProjectsChange && !projects_changed {
                return true;
            }
            send_server_msg(
                &st.writer,
                &ServerMessage::AuthUpdate {
                    authorized_peers,
                    failed_peers,
                },
            )
            .await
            .is_ok()
        }
        Ok(SessionAuthorization::RedialForUncoveredProject { project }) => {
            info!(peer_id = %st.peer_id, %project, "project not covered by this session's tokens - closing for a redial");
            false
        }
        Ok(SessionAuthorization::Rejected(rejection)) => {
            info!(peer_id = %st.peer_id, code = rejection.code(), reason = %rejection, "worker is no longer authorized - disconnecting");
            release_rejected_worker_jobs(st).await;
            let _ = send_server_msg(&st.writer, &ServerMessage::from(rejection)).await;
            false
        }
        Err(e) => {
            warn!(peer_id = %st.peer_id, error = %e, "failed to read the session's authorization; keeping the current one");
            true
        }
    }
}

async fn remove_proxy_workers_if_needed(st: &mut SessionState) {
    let Some(connection) = st
        .worker_connection_id
        .filter(|_| st.must_delete_proxy_workers)
    else {
        return;
    };
    let db = &st.handles.db.worker_db;
    match remove_all_workers_of_proxy(db, &st.scheduler, &st.peer_id, connection, &st.proof).await {
        Ok(()) => st.must_delete_proxy_workers = false,
        Err(e) => {
            warn!(peer_id = %st.peer_id, error = %e, "Failed to delete the workers that this worker added as a proxy. The server retries at the next access check.");
        }
    }
}

async fn release_rejected_worker_jobs(st: &SessionState) {
    if matches!(st.proof, HandshakeProof::ProxyAddedWorker { .. }) {
        match st
            .scheduler
            .remove_worker_if_not_proxy_added(&st.peer_id)
            .await
        {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => {
                warn!(peer_id = %st.peer_id, error = %e, "Failed to remove the worker, which its proxy no longer lists. Its access to projects ends and its jobs return to the queue.");
            }
        }
    }
    clear_worker_assignments(st).await;
}

async fn clear_worker_assignments(st: &SessionState) {
    st.scheduler
        .replace_worker_authorization(
            &st.peer_id,
            ProjectAccess::no_project_access(),
            GradientCapabilities::default(),
        )
        .await;
}

fn split_uploads(st: &mut SessionState) -> (InboundContext<'_>, &mut UploadSession) {
    (
        InboundContext {
            writer: &st.writer,
            handles: &st.handles,
            scheduler: &st.scheduler,
            peer_id: &st.peer_id,
            limits: &st.limits,
            active: &st.active,
            job_events: &st.job_events,
            logs: &st.logs,
            dialed: st.proof.dialed_session(),
            registration: Some(&st.registration),
            worker_store_path_bloom_filter_chunk_collector: &mut st
                .worker_store_path_bloom_filter_chunk_collector,
        },
        &mut st.uploads,
    )
}

#[cfg(test)]
pub(in crate::handler) mod tests {
    use super::super::sessions::{Sessions, SessionsArgs, SessionsMsg};
    use super::*;
    use bytes::Bytes;
    use futures::{SinkExt, StreamExt};
    use gradient_fixtures::mock::{empty_db, worker_registration_db};
    use gradient_test_support::prelude::*;
    use gradient_wire::PROTO_VERSIONS;
    use gradient_wire::codec::{from_bytes, to_bytes};
    use ractor::rpc::CallResult;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Notify;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    pub(in crate::handler) async fn registration_and_a_running_job(
        db: sea_orm::DatabaseConnection,
        assignment_id: DispatchedJobId,
    ) -> (
        CoreRegistration,
        ActiveJobs,
        tokio::sync::mpsc::UnboundedReceiver<AssignmentMessage>,
    ) {
        use super::super::inbound::ActiveJob;
        use super::super::inbound::fixture::{JOB, pending_eval};

        let scheduler = Arc::new(Scheduler::new(test_state(db)));
        scheduler.spawn_core(None).await.expect("core actor");
        let pending = pending_eval();
        let authorized_peers = HashSet::from([pending.project_id()]);
        let active = ActiveJobs::from(std::collections::HashMap::from([(
            JOB.to_owned(),
            ActiveJob {
                assignment_id,
                pending,
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        )]));
        let (session, _) = Actor::spawn(None, DecliningSession, ())
            .await
            .expect("session actor");
        let (assignment_sender, assignments) = tokio::sync::mpsc::unbounded_channel();
        let registration = CoreRegistration {
            peer_id: "w1".into(),
            scheduler,
            capabilities: GradientCapabilities {
                eval: true,
                ..Default::default()
            },
            authorized_peers,
            port: Arc::new(SessionRef(session)),
            connection: ConnectionFacts {
                reclaims_jobs: true,
                protocol_version: *PROTO_VERSIONS.end(),
                ..Default::default()
            },
            assignment_sender,
            core: Mutex::new(None),
            last_seen: Arc::new(ArcSwap::from_pointee(AtomicI64::new(0))),
        };
        (registration, active, assignments)
    }

    #[tokio::test]
    async fn a_new_scheduler_core_gets_the_running_jobs_and_the_liveness_stamp() {
        use super::super::inbound::fixture::JOB;

        let assignment_id = DispatchedJobId::now_v7();
        let running = gradient_entity::dispatched_job::Model {
            id: assignment_id,
            ..Default::default()
        };
        let db = gradient_fixtures::mock::mock_db()
            .append_query_results([vec![running]])
            .into_connection();
        let (registration, active, _assignments) =
            registration_and_a_running_job(db, assignment_id).await;
        let before = registration.last_seen.load_full();

        registration
            .register_if_core_changed(&active)
            .await
            .unwrap();

        assert!(registration.is_current());
        assert!(!Arc::ptr_eq(&before, &registration.last_seen.load_full()));
        assert!(
            registration
                .scheduler
                .owns_dispatch("w1", JOB, assignment_id)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn an_assignment_that_ended_is_cancelled_instead_of_handed_to_the_new_core() {
        use super::super::inbound::fixture::JOB;

        let db = gradient_fixtures::mock::mock_db()
            .append_query_results([Vec::<gradient_entity::dispatched_job::Model>::new()])
            .into_connection();
        let assignment_id = DispatchedJobId::now_v7();
        let (registration, active, mut assignments) =
            registration_and_a_running_job(db, assignment_id).await;

        registration
            .register_if_core_changed(&active)
            .await
            .unwrap();

        assert!(matches!(
            assignments.try_recv(),
            Ok(AssignmentMessage::CancelJob { job_id, assignment_id: Some(id), .. })
                if job_id == JOB && id == assignment_id
        ));
        assert!(
            !registration
                .scheduler
                .owns_dispatch("w1", JOB, assignment_id)
                .await
                .unwrap()
        );
    }

    pub(in crate::handler) struct DecliningSession;

    impl Actor for DecliningSession {
        type Msg = SessionMsg;
        type State = ();
        type Arguments = ();

        async fn pre_start(
            &self,
            _myself: ActorRef<Self::Msg>,
            _args: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok(())
        }

        async fn handle(
            &self,
            _myself: ActorRef<Self::Msg>,
            msg: Self::Msg,
            _st: &mut Self::State,
        ) -> Result<(), ActorProcessingErr> {
            if let SessionMsg::Frame { reply, .. } = msg {
                let _ = reply.send(false);
            }

            Ok(())
        }
    }

    struct HoldingSession;

    impl Actor for HoldingSession {
        type Msg = SessionMsg;
        type State = (Arc<Notify>, Option<RpcReplyPort<bool>>);
        type Arguments = Arc<Notify>;

        async fn pre_start(
            &self,
            _myself: ActorRef<Self::Msg>,
            received: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok((received, None))
        }

        async fn handle(
            &self,
            _myself: ActorRef<Self::Msg>,
            msg: Self::Msg,
            (received, held): &mut Self::State,
        ) -> Result<(), ActorProcessingErr> {
            match msg {
                SessionMsg::Frame { reply, .. } => {
                    *held = Some(reply);
                    received.notify_one();
                }
                SessionMsg::Reattach => {
                    if let Some(reply) = held.take() {
                        let _ = reply.send(false);
                    }
                }
                _ => {}
            }

            Ok(())
        }
    }

    struct BacklogSession;

    impl Actor for BacklogSession {
        type Msg = SessionMsg;
        type State = tokio::sync::watch::Receiver<bool>;
        type Arguments = tokio::sync::watch::Receiver<bool>;

        async fn pre_start(
            &self,
            _myself: ActorRef<Self::Msg>,
            graph_caught_up: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok(graph_caught_up)
        }

        async fn handle(
            &self,
            _myself: ActorRef<Self::Msg>,
            msg: Self::Msg,
            graph_caught_up: &mut Self::State,
        ) -> Result<(), ActorProcessingErr> {
            if let SessionMsg::Frame { reply, .. } = msg {
                let _ = graph_caught_up.wait_for(|caught_up| *caught_up).await;
                let _ = reply.send(false);
            }

            Ok(())
        }
    }

    struct SweepUploadsCountingSession;

    impl Actor for SweepUploadsCountingSession {
        type Msg = SessionMsg;
        type State = Arc<std::sync::atomic::AtomicUsize>;
        type Arguments = (SessionHandles, Arc<std::sync::atomic::AtomicUsize>);

        async fn pre_start(
            &self,
            myself: ActorRef<Self::Msg>,
            (handles, received_sweep_uploads_message_count): Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            spawn_idle_upload_grant_expiry_loop(&handles.db.shutdown, &myself);
            Ok(received_sweep_uploads_message_count)
        }

        async fn handle(
            &self,
            _myself: ActorRef<Self::Msg>,
            msg: Self::Msg,
            received_sweep_uploads_message_count: &mut Self::State,
        ) -> Result<(), ActorProcessingErr> {
            if matches!(msg, SessionMsg::SweepUploads) {
                received_sweep_uploads_message_count.fetch_add(1, Ordering::Relaxed);
            }

            Ok(())
        }
    }

    async fn spawn_sweep_uploads_counting_session_test_actor(
        state: &Arc<gradient_core::ServerState>,
    ) -> (
        ActorRef<SessionMsg>,
        ractor::concurrency::JoinHandle<()>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let received_sweep_uploads_message_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (session, join) = Actor::spawn(
            None,
            SweepUploadsCountingSession,
            (
                SessionHandles::from_state(state),
                Arc::clone(&received_sweep_uploads_message_count),
            ),
        )
        .await
        .unwrap();
        (session, join, received_sweep_uploads_message_count)
    }

    #[tokio::test(start_paused = true)]
    async fn upload_sweep_loop_started_during_pre_start_sends_sweep_uploads_at_least_twice_after_two_sweep_intervals()
     {
        let state = test_state(empty_db());
        let (session, join, received_sweep_uploads_message_count) =
            spawn_sweep_uploads_counting_session_test_actor(&state).await;

        tokio::time::sleep(WORKER_SESSION_UPLOAD_SWEEP_INTERVAL * 2 + Duration::from_secs(1)).await;
        let upload_sweep_count_after_clock_advance =
            received_sweep_uploads_message_count.load(Ordering::Relaxed);

        session.stop(None);
        join.await.unwrap();
        assert!(
            upload_sweep_count_after_clock_advance >= 2,
            "The upload sweep ran fewer than 2 times after 2 sweep intervals. ran {upload_sweep_count_after_clock_advance} times"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_and_drain_with_a_short_budget_returns_true_while_session_upload_sweep_loop_is_open_and_no_upload_sweep_runs_after_server_shutdown_token_cancellation()
     {
        let state = test_state(empty_db());
        let (session, join, received_sweep_uploads_message_count) =
            spawn_sweep_uploads_counting_session_test_actor(&state).await;

        let drained_all_tasks_in_time = state
            .shutdown
            .cancel_and_drain(Duration::from_millis(200))
            .await;
        let upload_sweeps_after_shutdown =
            received_sweep_uploads_message_count.load(Ordering::Relaxed);
        tokio::time::sleep(WORKER_SESSION_UPLOAD_SWEEP_INTERVAL * 3).await;
        let upload_sweeps_three_intervals_after_shutdown_cancelled =
            received_sweep_uploads_message_count.load(Ordering::Relaxed);

        session.stop(None);
        join.await.unwrap();
        assert!(
            drained_all_tasks_in_time,
            "The loop that ran upload sweeps blocked tracked tasks from draining after cancellation of the shutdown token."
        );
        assert_eq!(
            upload_sweeps_three_intervals_after_shutdown_cancelled, upload_sweeps_after_shutdown,
            "upload sweep ran after cancellation of the shutdown token"
        );
    }

    pub(in crate::handler) async fn connected_pair()
    -> (ProtoSocket, WebSocketStream<MaybeTlsStream<TcpStream>>) {
        capped_protocol_pair(*PROTO_VERSIONS.end()).await
    }

    pub(in crate::handler) async fn capped_protocol_pair(
        version: u16,
    ) -> (ProtoSocket, WebSocketStream<MaybeTlsStream<TcpStream>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dial = tokio_tungstenite::connect_async(format!("ws://{addr}/proto"));
        let accept = async {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(MaybeTlsStream::Plain(tcp))
                .await
                .unwrap()
        };
        let (client, server) = tokio::join!(dial, accept);

        (
            ProtoSocket::tungstenite(server).with_version(version),
            client.unwrap().0,
        )
    }

    #[tokio::test]
    async fn an_abort_cluster_signal_reaches_the_worker() {
        let (socket, mut client) = connected_pair().await;
        let state = test_state(worker_registration_db());
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler.spawn_core(None).await.unwrap();
        let (actor, _join) = Actor::spawn(
            None,
            SessionActor,
            SessionArgs {
                peer_id: "w1".into(),
                handles: SessionHandles::from_state(&state),
                scheduler: Arc::clone(&scheduler),
                socket,
                advertised_capabilities: GradientCapabilities::default(),
                capabilities: GradientCapabilities::default(),
                authorized_peers: HashSet::new(),
                proof: HandshakeProof::WorkerDialed {
                    proven_peer_token_hashes: Vec::new(),
                },
            },
        )
        .await
        .unwrap();

        actor
            .send_message(SessionMsg::Signal(SessionSignal::AbortCluster {
                attempt: "a1".into(),
                reason: "member lost".into(),
            }))
            .unwrap();

        let frame = client
            .next()
            .await
            .expect("a frame")
            .expect("no transport error");
        let Message::Binary(bytes) = frame else {
            panic!("expected a binary frame, got {frame:?}");
        };
        assert_eq!(
            from_bytes::<ServerMessage>(bytes, *PROTO_VERSIONS.end()).unwrap(),
            ServerMessage::AbortCluster {
                attempt: "a1".into(),
                reason: "member lost".into(),
            }
        );
    }

    #[tokio::test]
    async fn pre_warm_vms_reaches_the_worker() {
        let (socket, mut client) = connected_pair().await;
        let state = test_state(worker_registration_db());
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler.spawn_core(None).await.unwrap();
        let (actor, _join) = Actor::spawn(
            None,
            SessionActor,
            SessionArgs {
                peer_id: "w1".into(),
                handles: SessionHandles::from_state(&state),
                scheduler: Arc::clone(&scheduler),
                socket,
                advertised_capabilities: GradientCapabilities::default(),
                capabilities: GradientCapabilities::default(),
                authorized_peers: HashSet::new(),
                proof: HandshakeProof::WorkerDialed {
                    proven_peer_token_hashes: Vec::new(),
                },
            },
        )
        .await
        .unwrap();

        actor
            .send_message(SessionMsg::Signal(SessionSignal::PreWarmVms {
                count: 2,
                sizes: Vec::new(),
            }))
            .unwrap();

        let frame = client
            .next()
            .await
            .expect("a frame")
            .expect("no transport error");
        let Message::Binary(bytes) = frame else {
            panic!("expected a binary frame, got {frame:?}");
        };
        assert_eq!(
            from_bytes::<ServerMessage>(bytes, *PROTO_VERSIONS.end()).unwrap(),
            ServerMessage::PreWarmVms {
                count: 2,
                sizes: Vec::new()
            }
        );
    }

    #[tokio::test]
    async fn stopping_the_sessions_closes_every_socket_without_a_draining_frame() {
        let (socket, mut client) = connected_pair().await;
        let state = test_state(worker_registration_db());
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler.spawn_core(None).await.unwrap();
        let (sessions, sessions_join) = Actor::spawn(
            None,
            Sessions,
            SessionsArgs {
                scheduler: Arc::clone(&scheduler),
                shutdown: state.shutdown.clone(),
            },
        )
        .await
        .unwrap();
        let args = SessionArgs {
            peer_id: "w1".into(),
            handles: SessionHandles::from_state(&state),
            scheduler: Arc::clone(&scheduler),
            socket,
            advertised_capabilities: GradientCapabilities::default(),
            capabilities: GradientCapabilities::default(),
            authorized_peers: HashSet::new(),
            proof: HandshakeProof::WorkerDialed {
                proven_peer_token_hashes: Vec::new(),
            },
        };
        let CallResult::Success(Ok((_session, session_join))) = sessions
            .call(|reply| SessionsMsg::Attach(Box::new(args), reply), None)
            .await
            .unwrap()
        else {
            panic!("the session attaches");
        };
        assert!(scheduler.is_worker_connected("w1").await);

        sessions.stop(None);
        sessions_join.await.unwrap();
        session_join.await.unwrap();

        let frames = tokio::time::timeout(Duration::from_secs(5), async {
            let mut frames = Vec::new();
            while let Some(Ok(Message::Binary(bytes))) = client.next().await {
                frames.push(from_bytes::<ServerMessage>(bytes, *PROTO_VERSIONS.end()).unwrap());
            }
            frames
        })
        .await
        .expect("the server closes the socket");
        assert!(!frames.contains(&ServerMessage::Draining), "{frames:?}");
        assert!(!scheduler.is_worker_connected("w1").await);
    }

    #[tokio::test]
    async fn cancel_and_drain_with_a_short_budget_returns_true_while_a_session_authorization_recheck_task_is_open()
     {
        let shutdown = Shutdown::new();
        let (session, join) = Actor::spawn(None, DecliningSession, ()).await.unwrap();
        spawn_authorization_rechecks(&shutdown, &session);

        let drained_all_tasks_in_time = shutdown.cancel_and_drain(Duration::from_millis(200)).await;

        session.stop(None);
        join.await.unwrap();
        assert!(drained_all_tasks_in_time);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_shutdown_token_when_interval_tick_is_due_never_runs_the_tracked_worker_session_step_repeated_two_hundred_times()
     {
        let (session, join) = Actor::spawn(None, DecliningSession, ()).await.unwrap();
        let interval_loop_step_run_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        for _ in 0..200 {
            let shutdown = Shutdown::new();
            let server_shutdown_cancel_token = shutdown.token();
            let interval_loop_step_run_count = Arc::clone(&interval_loop_step_run_count);
            spawn_tracked_worker_session_interval_loop(
                &shutdown,
                &session,
                AUTHORIZATION_RECHECK_INTERVAL,
                move |_| {
                    let server_shutdown_cancel_token = server_shutdown_cancel_token.clone();
                    let interval_loop_step_run_count = Arc::clone(&interval_loop_step_run_count);
                    async move {
                        interval_loop_step_run_count.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(AUTHORIZATION_RECHECK_INTERVAL).await;
                        server_shutdown_cancel_token.cancel();
                        true
                    }
                },
            )
            .await
            .unwrap();
        }

        session.stop(None);
        join.await.unwrap();
        let interval_loop_step_run_count = interval_loop_step_run_count.load(Ordering::Relaxed);
        assert_eq!(
            interval_loop_step_run_count, 200,
            "A step of the interval loop ran even though cancellation of the shutdown token came at the same time as the tick. Run count: {interval_loop_step_run_count}"
        );
    }

    #[tokio::test]
    async fn stopping_worker_session_actor_ends_tracked_tasks_without_server_shutdown() {
        let (socket, _client) = connected_pair().await;
        let state = test_state(worker_registration_db());
        let second_server_state = test_state(empty_db());
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler.spawn_core(None).await.unwrap();
        let (actor, join) = Actor::spawn(
            None,
            SessionActor,
            SessionArgs {
                peer_id: "w1".into(),
                handles: SessionHandles::from_state(&second_server_state),
                scheduler: Arc::clone(&scheduler),
                socket,
                advertised_capabilities: GradientCapabilities::default(),
                capabilities: GradientCapabilities::default(),
                authorized_peers: HashSet::new(),
                proof: HandshakeProof::WorkerDialed {
                    proven_peer_token_hashes: Vec::new(),
                },
            },
        )
        .await
        .unwrap();

        actor.stop(None);
        join.await.unwrap();

        tokio::time::timeout(Duration::from_secs(1), async {
            while second_server_state.shutdown.pending() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!second_server_state.shutdown.is_cancelled());
    }

    #[tokio::test]
    async fn uploads_that_wait_for_an_output_report_are_refused_once_the_session_ends() {
        use super::super::inbound::fixture::{JOB, current_assignment, job_waiting_for_output};

        let (socket, _client) = connected_pair().await;
        let state = test_state(worker_registration_db());
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler.spawn_core(None).await.unwrap();
        let (session, _join) = Actor::spawn(None, DecliningSession, ()).await.unwrap();
        let args = SessionArgs {
            peer_id: "w1".into(),
            handles: SessionHandles::from_state(&state),
            scheduler,
            socket,
            advertised_capabilities: GradientCapabilities::default(),
            capabilities: GradientCapabilities::default(),
            authorized_peers: HashSet::new(),
            proof: HandshakeProof::WorkerDialed {
                proven_peer_token_hashes: Vec::new(),
            },
        };
        let Ok(session_state) = SessionActor.pre_start(session, args).await else {
            panic!("the session starts")
        };
        let active = session_state.active.clone();
        let assignment = gradient_types::ids::DispatchedJobId::now_v7();
        let job = job_waiting_for_output(assignment).remove(JOB).unwrap();
        active.insert(JOB.into(), job);
        let waiting = current_assignment(&active, JOB).outputs_reported;

        drop(session_state);

        active.record_waiting_uploads(JOB, assignment);
        let ended =
            tokio::time::timeout(Duration::from_secs(5), waiting.wait_until_write_allowed());
        assert!(ended.await.expect("the wait ends").is_err());
    }

    #[tokio::test]
    async fn the_reader_stamps_liveness_on_receipt() {
        let (socket, mut client) = connected_pair().await;
        let state = test_state(empty_db());
        let (reader, _writer, _) = socket.split(Duration::from_secs(5), None, &state.shutdown);
        let (session, join) = Actor::spawn(None, DecliningSession, ()).await.unwrap();
        let last_seen = Arc::new(ArcSwap::from_pointee(AtomicI64::new(0)));

        client
            .send(Message::Binary(
                to_bytes(&ClientMessage::ReauthRequest, *PROTO_VERSIONS.end()).unwrap(),
            ))
            .await
            .unwrap();
        read_loop(
            reader,
            session.clone(),
            Arc::clone(&last_seen),
            IN_FLIGHT_STAMP,
            Some,
        )
        .await;
        session.stop(None);
        join.await.unwrap();

        assert!(
            last_seen.load().load(Ordering::Relaxed) > 0,
            "the reader, not the handler, stamps the frame it just received"
        );
    }

    #[tokio::test]
    async fn the_reader_keeps_stamping_while_a_frame_is_in_flight() {
        let (socket, mut client) = connected_pair().await;
        let state = test_state(empty_db());
        let (reader, _writer, _) = socket.split(Duration::from_secs(5), None, &state.shutdown);
        let received = Arc::new(Notify::new());
        let (session, join) = Actor::spawn(None, HoldingSession, Arc::clone(&received))
            .await
            .unwrap();
        let last_seen = Arc::new(ArcSwap::from_pointee(AtomicI64::new(0)));

        client
            .send(Message::Binary(
                to_bytes(&ClientMessage::ReauthRequest, *PROTO_VERSIONS.end()).unwrap(),
            ))
            .await
            .unwrap();
        let reading = state.shutdown.spawn(read_loop(
            reader,
            session.clone(),
            Arc::clone(&last_seen),
            Duration::from_millis(20),
            Some,
        ));
        received.notified().await;
        last_seen.load().store(0, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let stamped = last_seen.load().load(Ordering::Relaxed);

        session.send_message(SessionMsg::Reattach).unwrap();
        reading.await.unwrap();
        session.stop(None);
        join.await.unwrap();

        assert!(
            stamped > 0,
            "a worker whose frame is still being handled is not silent"
        );
    }

    #[tokio::test]
    async fn a_cache_query_is_served_while_an_earlier_frame_is_held() {
        let (socket, mut client) = connected_pair().await;
        let state = test_state(empty_db());
        let (reader, _writer, _) = socket.split(Duration::from_secs(5), None, &state.shutdown);
        let received = Arc::new(Notify::new());
        let (session, join) = Actor::spawn(None, HoldingSession, Arc::clone(&received))
            .await
            .unwrap();
        let (served_tx, mut served) = tokio::sync::mpsc::unbounded_channel();

        for msg in [
            ClientMessage::ReauthRequest,
            ClientMessage::CacheQuery {
                job_id: "j1".into(),
                query_id: "q1".into(),
                paths: Vec::new(),
                nar_sizes: Vec::new(),
                mode: gradient_wire::types::QueryMode::Pull,
                external: false,
            },
        ] {
            client
                .send(Message::Binary(
                    to_bytes(&msg, *PROTO_VERSIONS.end()).unwrap(),
                ))
                .await
                .unwrap();
        }
        let reading = state.shutdown.spawn(read_loop(
            reader,
            session.clone(),
            Arc::new(ArcSwap::from_pointee(AtomicI64::new(0))),
            IN_FLIGHT_STAMP,
            move |msg| match msg {
                ClientMessage::CacheQuery { query_id, .. } => {
                    let _ = served_tx.send(query_id);
                    None
                }
                other => Some(other),
            },
        ));
        received.notified().await;
        let query = tokio::time::timeout(Duration::from_secs(5), served.recv())
            .await
            .expect("the lookup is not queued behind the held frame");

        session.send_message(SessionMsg::Reattach).unwrap();
        reading.await.unwrap();
        session.stop(None);
        join.await.unwrap();

        assert_eq!(query.as_deref(), Some("q1"));
    }

    #[tokio::test]
    async fn a_cache_query_behind_hundreds_of_unanswered_log_chunks_is_served() {
        let (socket, mut client) = connected_pair().await;
        let state = test_state(empty_db());
        let (reader, _writer, _) = socket.split(Duration::from_secs(5), None, &state.shutdown);
        let (catch_up, graph_caught_up) = tokio::sync::watch::channel(false);
        let (session, join) = Actor::spawn(None, BacklogSession, graph_caught_up)
            .await
            .unwrap();
        let (served_tx, mut served) = tokio::sync::mpsc::unbounded_channel();

        let log_chunks = (0..500).map(|_| ClientMessage::LogChunk {
            job_id: "j1".into(),
            data: Bytes::from_static(b"building\n"),
        });
        let query = ClientMessage::CacheQuery {
            job_id: "j1".into(),
            query_id: "q1".into(),
            paths: Vec::new(),
            nar_sizes: Vec::new(),
            mode: gradient_wire::types::QueryMode::Pull,
            external: false,
        };
        for msg in log_chunks.chain([query]) {
            client
                .feed(Message::Binary(
                    to_bytes(&msg, *PROTO_VERSIONS.end()).unwrap(),
                ))
                .await
                .unwrap();
        }
        client.flush().await.unwrap();
        let reading = state.shutdown.spawn(read_loop(
            reader,
            session.clone(),
            Arc::new(ArcSwap::from_pointee(AtomicI64::new(0))),
            IN_FLIGHT_STAMP,
            move |msg| match msg {
                ClientMessage::CacheQuery { query_id, .. } => {
                    let _ = served_tx.send(query_id);
                    None
                }
                other => Some(other),
            },
        ));
        let query = tokio::time::timeout(Duration::from_secs(5), served.recv())
            .await
            .expect("the lookup is read while the session is behind the graph");

        catch_up.send(true).unwrap();
        reading.await.unwrap();
        session.stop(None);
        join.await.unwrap();

        assert_eq!(query.as_deref(), Some("q1"));
    }
}
