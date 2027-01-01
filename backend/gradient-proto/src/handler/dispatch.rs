/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gradient_scheduler::cluster::Failure;
use gradient_scheduler::jobs::{
    Assignment, AssignmentMessage, DispatchAction, EarlyBuildInputDownload,
};
use gradient_scheduler::{ReportedTimeline, Scheduler};
use gradient_types::StorePathMapper;
use gradient_types::ids::{DerivationBuildId, DispatchedJobId};
use gradient_util::telemetry::{STATS, metric};
use gradient_wire::messages::{BuildFailureKind, ClusterMembership, ServerMessage};
use gradient_wire::types::{BuildSpec, CachedPath, GradientCapabilities, Job};
use ractor::ActorRef;
use sea_orm::DbErr;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::{Instrument as _, debug_span, info, warn};

use super::SessionHandles;
use super::build_job_inputs::{
    BuildJobToFill, encoded_size, fill_build_jobs_from_closures, mappers_by_project,
};
use super::cache::{
    SharedBuildRequest, query_committed_input_cache_paths_for_builds,
    query_local_cache_entries_for_builds,
};
use super::inbound::{
    ActiveJob, ActiveJobs, EarlyInputDownload, NODE_JOB_TAKEOVER_WAIT_ENDED_REFUSAL,
};
use super::refusal::refuse_waiting_requests;
use super::session_actor::SessionMsg;
use super::socket::{ProtoWriter, SendJobError, send_job_with_credentials, send_server_msg};
use super::store_paths::{outbound_message, project_mapper};

const RESTARTED_SCHEDULER_LOST_DOWNLOAD: &str =
    "the scheduler restarted and lost track of this download";

#[derive(Clone)]
pub(super) struct DispatchSession {
    pub scheduler: Arc<Scheduler>,
    pub writer: ProtoWriter,
    pub handles: SessionHandles,
    pub peer_id: String,
    pub active: ActiveJobs,
    pub session_actor: ActorRef<SessionMsg>,
}

pub(super) async fn claim_and_assign_jobs(
    mut messages: mpsc::UnboundedReceiver<AssignmentMessage>,
    session: DispatchSession,
) {
    let mut committed_cache_retry_tasks = JoinSet::new();
    let mut early_download_preparations = JoinSet::new();
    loop {
        let first = tokio::select! {
            Some(retried) = committed_cache_retry_tasks.join_next() => {
                let sent = match retried {
                    Ok((builds, found)) => commit_batch_inputs(&session, builds, found).await,
                    Err(_) => false,
                };
                if !sent {
                    session.session_actor.stop(Some("write failed".into()));
                    return;
                }
                continue;
            }
            Some(prepared) = early_download_preparations.join_next() => {
                if !send_early_download_requests(&session, prepared.unwrap_or_default()).await {
                    session.session_actor.stop(Some("write failed".into()));
                    return;
                }
                continue;
            }
            message = messages.recv() => match message {
                Some(message) => message,
                None => return,
            },
        };
        let batch: Vec<AssignmentMessage> = std::iter::once(first)
            .chain(std::iter::from_fn(|| messages.try_recv().ok()))
            .collect();
        let mut picked = Vec::new();
        let mut early_downloads = Vec::new();
        for message in batch {
            match message {
                AssignmentMessage::JobAssignment(assignment) => picked.push(assignment),
                AssignmentMessage::AssignmentsSaved(saved) => {
                    if !send_batch_inputs_committed(
                        &session,
                        &mut committed_cache_retry_tasks,
                        saved,
                    )
                    .await
                    {
                        session.session_actor.stop(Some("write failed".into()));
                        return;
                    }
                }
                AssignmentMessage::CancelUnstartedJob { job_id, reason } => {
                    if !claim_and_send_assignments(
                        &session,
                        &mut committed_cache_retry_tasks,
                        std::mem::take(&mut picked),
                    )
                    .await
                    {
                        return;
                    }
                    if !abort_and_remove_job(&session, job_id, reason).await {
                        session.session_actor.stop(Some("write failed".into()));
                        return;
                    }
                }
                AssignmentMessage::CancelJob {
                    job_id,
                    assignment_id,
                    reason,
                } => {
                    if !claim_and_send_assignments(
                        &session,
                        &mut committed_cache_retry_tasks,
                        std::mem::take(&mut picked),
                    )
                    .await
                    {
                        return;
                    }
                    if !abort_running_job(&session, job_id, assignment_id, reason).await {
                        session.session_actor.stop(Some("write failed".into()));
                        return;
                    }
                }
                AssignmentMessage::RequestEarlyInputDownload(download) => {
                    insert_early_download(&session.active, &download);
                    early_downloads.push(*download);
                }
                AssignmentMessage::CancelEarlyInputDownloads => {
                    if !abort_and_remove_early_input_downloads(&session).await {
                        session.session_actor.stop(Some("write failed".into()));
                        return;
                    }
                }
            }
        }
        if !claim_and_send_assignments(&session, &mut committed_cache_retry_tasks, picked).await {
            return;
        }
        if !early_downloads.is_empty() {
            let handles = session.handles.clone();
            early_download_preparations
                .spawn(prepare_early_download_requests(handles, early_downloads));
        }
    }
}

async fn claim_and_send_assignments(
    session: &DispatchSession,
    committed_cache_retry_tasks: &mut JoinSet<CommittedInputLookup>,
    picked: Vec<Assignment>,
) -> bool {
    if picked.is_empty() {
        return true;
    }
    STATS.record(
        metric::PROTO_DISPATCH_PICKED_ASSIGNMENTS,
        "picked",
        picked.len() as f64,
    );
    let started = Instant::now();
    let mut claimed = session
        .scheduler
        .claim_assignments_for_worker(&session.peer_id, picked)
        .await;
    record_step_duration_ms("claim", started);
    let build_probe_words = if session.writer.version() >= gradient_wire::JOB_LIMITS_SINCE {
        match cache_present_closures(&session.handles, &mut claimed).await {
            Ok(carried) => carried,
            Err(error) => {
                warn!(peer_id = %session.peer_id, error = format!("{error:#}"), "The server failed to add the input closure to the requested jobs. The jobs go out without the input closure. The worker can fetch its inputs on its own.");
                HashMap::new()
            }
        }
    } else {
        HashMap::new()
    };
    let started = Instant::now();
    let claimed = session
        .scheduler
        .keep_still_assigned(&session.peer_id, claimed)
        .await;
    record_step_duration_ms("check before send", started);
    let started = Instant::now();
    let sent = send_claimed_assignments(
        session,
        committed_cache_retry_tasks,
        claimed,
        build_probe_words,
    )
    .await;
    record_step_duration_ms("send", started);
    sent
}

pub(super) fn record_step_duration_ms(step: &str, started: Instant) {
    STATS.record(
        metric::DISPATCH_MS,
        step,
        started.elapsed().as_secs_f64() * 1000.0,
    );
}

fn assignment_needs_worker_capabilities(assignment: &Assignment) -> bool {
    !matches!(
        assignment.assignment_kind,
        DispatchAction::EarlyAssignmentInputsCommitted { .. }
    ) && assignment.job.build_spec().is_none()
}

async fn send_claimed_assignments(
    session: &DispatchSession,
    committed_cache_retry_tasks: &mut JoinSet<CommittedInputLookup>,
    claimed: Vec<Assignment>,
    mut build_probe_words: HashMap<DerivationBuildId, Vec<[u64; 2]>>,
) -> bool {
    let worker_caps = if claimed.iter().any(assignment_needs_worker_capabilities) {
        session
            .scheduler
            .worker_gradient_caps(&session.peer_id)
            .await
    } else {
        None
    };
    let (committed, claimed): (Vec<_>, Vec<_>) = claimed.into_iter().partition(|assignment| {
        matches!(
            assignment.assignment_kind,
            DispatchAction::EarlyAssignmentInputsCommitted { .. }
        )
    });
    for assignment in claimed {
        let job_id = assignment.job_id().to_owned();
        let drv_probe_words = assignment
            .pending
            .derivation_build()
            .and_then(|shared_build| build_probe_words.remove(&shared_build))
            .unwrap_or_default();
        match send_assign_job_with_capabilities(
            session,
            assignment,
            None,
            drv_probe_words,
            worker_caps.as_ref(),
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                session.session_actor.stop(Some("write failed".into()));
                return false;
            }
            Err(error) => {
                let _ = session
                    .session_actor
                    .send_message(SessionMsg::WithdrawAssignment { job_id, error });
            }
        }
    }
    if !send_batch_inputs_committed(session, committed_cache_retry_tasks, committed).await {
        session.session_actor.stop(Some("write failed".into()));
        return false;
    }
    true
}

async fn cache_present_closures(
    handles: &SessionHandles,
    claimed: &mut [Assignment],
) -> anyhow::Result<HashMap<DerivationBuildId, Vec<[u64; 2]>>> {
    let jobs = claimed.iter_mut().filter_map(build_job_to_fill).collect();
    fill_build_jobs_from_closures(handles, jobs).await
}

fn build_job_to_fill(assignment: &mut Assignment) -> Option<BuildJobToFill<'_>> {
    let rows = std::mem::take(&mut assignment.input_closure_rows);
    let (derivation_build, pending) = assignment.pending.derivation_build_job()?;
    if pending.substitute
        || matches!(
            assignment.assignment_kind,
            DispatchAction::EarlyAssignmentInputsCommitted { .. }
        )
    {
        return None;
    }
    let job_bytes = encoded_size(&assignment.job);
    let spec = assignment.job.build_spec_mut()?;
    Some(BuildJobToFill {
        project: assignment.project_id,
        derivation_build,
        spec,
        job_bytes,
        rows,
    })
}

pub(super) async fn send_assign_job(
    session: &DispatchSession,
    assignment: Assignment,
    cluster: Option<ClusterMembership>,
    drv_probe_words: Vec<[u64; 2]>,
) -> Result<bool, SendJobError> {
    let worker_caps = if assignment_needs_worker_capabilities(&assignment) {
        session
            .scheduler
            .worker_gradient_caps(&session.peer_id)
            .await
    } else {
        None
    };
    send_assign_job_with_capabilities(
        session,
        assignment,
        cluster,
        drv_probe_words,
        worker_caps.as_ref(),
    )
    .await
}

async fn send_assign_job_with_capabilities(
    session: &DispatchSession,
    assignment: Assignment,
    cluster: Option<ClusterMembership>,
    drv_probe_words: Vec<[u64; 2]>,
    worker_caps: Option<&GradientCapabilities>,
) -> Result<bool, SendJobError> {
    let job_id = assignment.job_id().to_owned();
    if let Some(wait) = session.active.stop_takeover_wait(&job_id) {
        refuse_waiting_requests(
            &session.writer,
            &wait.messages,
            NODE_JOB_TAKEOVER_WAIT_ENDED_REFUSAL,
        )
        .await;
    }
    let assignment_id = assignment.assignment_id();
    let Some(mapper) = project_mapper(&session.handles.db, assignment.project_id).await else {
        fail_unmappable(session, &job_id, assignment_id).await;
        return Ok(true);
    };
    let is_exec = matches!(assignment.job, Job::Exec(_));
    let uncommitted_input_paths = assignment.uncommitted_input_paths().to_vec();
    session.active.insert(
        job_id.clone(),
        ActiveJob {
            assignment_id,
            pending: assignment.pending.clone(),
            cluster: cluster.as_ref().and_then(|m| m.attempt.parse().ok()),
            input_closure_set: Default::default(),
            drv_probe_words,
            cache_full_refusal: false,
            early_build_result: (!uncommitted_input_paths.is_empty()).then(Arc::default),
        },
    );
    let sent = send_job_with_credentials(
        &session.writer,
        &session.handles.db,
        worker_caps,
        &session.peer_id,
        assignment,
        |job, ssh_key, ssh_host_keys, https_git_credentials, git_credential_scope| {
            let assign = ServerMessage::AssignJob {
                job_id: job_id.clone(),
                assignment_id: assignment_id.to_string(),
                job,
                cluster: cluster.map(Box::new),
                ssh_key,
                ssh_host_keys,
                https_git_credentials,
                uncommitted_input_paths,
                git_credential_scope,
            };
            outbound_message(assign, &mapper)
        },
    )
    .instrument(debug_span!("assign_job", %job_id))
    .await;
    match sent {
        Err(SendJobError::JobRefused(message)) if !is_exec => {
            session.active.remove(&job_id);
            let failure = Failure {
                error: message,
                kind: BuildFailureKind::Permanent,
                missing_paths: Vec::new(),
            };
            fail_unsent_job(session, &job_id, assignment_id, failure).await;
            Ok(true)
        }
        sent => sent,
    }
}

const COMMITTED_INPUT_LOOKUP_DELAYS: [Duration; 2] =
    [Duration::from_millis(200), Duration::from_secs(1)];

struct InputsCommittedMessage {
    job_id: String,
    assignment_id: DispatchedJobId,
    derivation_build: DerivationBuildId,
    mapper: StorePathMapper,
}

#[derive(Default)]
struct CommittedInputBuilds {
    messages: Vec<InputsCommittedMessage>,
    requests: Vec<SharedBuildRequest>,
    worker_downloads_inputs: bool,
}

impl CommittedInputBuilds {
    async fn read_cache_entries(&self, handles: &SessionHandles) -> CommittedInputEntries {
        if self.worker_downloads_inputs {
            query_local_cache_entries_for_builds(handles, &self.requests).await
        } else {
            query_committed_input_cache_paths_for_builds(handles, &self.requests).await
        }
    }
}

type CommittedInputEntries = Result<HashMap<DerivationBuildId, Vec<CachedPath>>, DbErr>;
type CommittedInputLookup = (CommittedInputBuilds, CommittedInputEntries);

async fn send_batch_inputs_committed(
    session: &DispatchSession,
    committed_cache_retry_tasks: &mut JoinSet<CommittedInputLookup>,
    committed: Vec<Assignment>,
) -> bool {
    if session.writer.version() < gradient_wire::JOB_LIMITS_SINCE {
        return true;
    }
    let mut builds = CommittedInputBuilds {
        worker_downloads_inputs: session.writer.version()
            < gradient_wire::messages::UNCOMMITTED_INPUTS_SINCE,
        ..Default::default()
    };
    for assignment in committed {
        let job_id = assignment.job_id().to_owned();
        let assignment_id = assignment.assignment_id();
        let compile_cache_is_on = assignment
            .job
            .build_spec()
            .is_some_and(|build| build.compile_cache.is_some());
        let (
            DispatchAction::EarlyAssignmentInputsCommitted {
                committed_input_paths,
            },
            Some(derivation_build),
        ) = (
            assignment.assignment_kind,
            assignment.pending.derivation_build(),
        )
        else {
            continue;
        };
        if !compile_cache_is_on && session.active.sent_with_compile_cache(&job_id) {
            if !requeue_build_without_attempt(session, job_id, CACHE_DISABLED_BEFORE_INPUT_COMMIT)
                .await
            {
                return false;
            }
            continue;
        }
        let Some(mapper) = project_mapper(&session.handles.db, assignment.project_id).await else {
            fail_unmappable(session, &job_id, assignment_id).await;
            if !abort_and_remove_job(session, job_id, UNMAPPABLE_STORE_PATHS.to_owned()).await {
                return false;
            }
            continue;
        };
        builds.requests.push(SharedBuildRequest {
            derivation_build,
            project: assignment.project_id,
            paths: committed_input_paths,
        });
        builds.messages.push(InputsCommittedMessage {
            job_id,
            assignment_id,
            derivation_build,
            mapper,
        });
    }
    if builds.messages.is_empty() {
        return true;
    }
    match builds.read_cache_entries(&session.handles).await {
        Ok(found) => commit_batch_inputs(session, builds, Ok(found)).await,
        Err(error) => {
            warn!(peer_id = %session.peer_id, builds = builds.messages.len(), %error, "Server can't find the cache entries for the committed inputs. Retrying.");
            committed_cache_retry_tasks
                .spawn(retry_committed_lookup(session.handles.clone(), builds));
            true
        }
    }
}

async fn retry_committed_lookup(
    handles: SessionHandles,
    builds: CommittedInputBuilds,
) -> CommittedInputLookup {
    let [first_delay, second_delay] = COMMITTED_INPUT_LOOKUP_DELAYS;
    tokio::time::sleep(first_delay).await;
    let mut found = builds.read_cache_entries(&handles).await;
    if found.is_err() {
        tokio::time::sleep(second_delay).await;
        found = builds.read_cache_entries(&handles).await;
    }
    (builds, found)
}

async fn commit_batch_inputs(
    session: &DispatchSession,
    builds: CommittedInputBuilds,
    found: CommittedInputEntries,
) -> bool {
    let mut found = found
        .inspect_err(|error| {
            warn!(peer_id = %session.peer_id, builds = builds.messages.len(), %error, "The server can't look up the cache entries of the committed inputs. It takes the builds back from the worker and queues them again.");
        })
        .ok();
    for build in builds.messages {
        if session.active.assignment_id(&build.job_id) != Some(build.assignment_id) {
            continue;
        }
        let sent = match &mut found {
            Some(found) => {
                let committed = ServerMessage::InputsCommitted {
                    job_id: build.job_id,
                    paths: found.remove(&build.derivation_build).unwrap_or_default(),
                };
                send_server_msg(&session.writer, &outbound_message(committed, &build.mapper))
                    .await
                    .is_ok()
            }
            None => {
                requeue_build_without_attempt(session, build.job_id, COMMITTED_INPUT_LOOKUP_FAILED)
                    .await
            }
        };
        if !sent {
            return false;
        }
    }
    true
}

async fn requeue_build_without_attempt(
    session: &DispatchSession,
    job_id: String,
    reason: &str,
) -> bool {
    let sent = abort_and_remove_job(session, job_id.clone(), reason.to_owned()).await;
    session
        .scheduler
        .withdraw_assignment(&session.peer_id, &job_id)
        .await;
    sent
}

fn insert_early_download(active: &ActiveJobs, download: &EarlyBuildInputDownload) {
    let downloaded_probe_words = download
        .input_closure_rows
        .iter()
        .filter(|row| row.derivation.is_none())
        .filter_map(|row| row.bloom_probe_words)
        .collect();
    active.insert_early_download(
        download.download_id.clone(),
        EarlyInputDownload {
            pending: download.pending.clone(),
            input_closure_set: Default::default(),
            downloaded_probe_words,
            transfer_stoppers: HashMap::new(),
        },
    );
}

async fn prepare_early_download_requests(
    handles: SessionHandles,
    mut downloads: Vec<EarlyBuildInputDownload>,
) -> Vec<(String, Option<ServerMessage>)> {
    let mut builds: Vec<Option<BuildSpec>> = downloads
        .iter()
        .map(|download| Some(download.pending.derivation_build_job()?.1.job.build.clone()))
        .collect();
    let to_fill: Vec<BuildJobToFill> = downloads
        .iter_mut()
        .zip(&mut builds)
        .filter_map(|(download, build)| {
            let spec = build.as_mut()?;
            Some(BuildJobToFill {
                project: download.pending.project_id(),
                derivation_build: download.pending.derivation_build()?,
                job_bytes: encoded_size(spec),
                spec,
                rows: std::mem::take(&mut download.input_closure_rows),
            })
        })
        .collect();
    let mappers = mappers_by_project(&handles, &to_fill).await;
    let filled = fill_build_jobs_from_closures(&handles, to_fill).await;
    if let Err(error) = &filled {
        warn!(
            error = format!("{error:#}"),
            "The server failed to prepare an early input download for the pending build. The build downloads those inputs at start."
        );
    }
    downloads
        .into_iter()
        .zip(builds)
        .map(|(download, build)| {
            let request = build
                .filter(|_| filled.is_ok())
                .zip(mappers.get(&download.pending.project_id()))
                .map(|(build, mapper)| {
                    let request = ServerMessage::DownloadPendingInputs {
                        download_id: download.download_id.clone(),
                        build,
                        pending_input_paths: download.pending_input_paths,
                    };
                    outbound_message(request, mapper)
                });
            (download.download_id, request)
        })
        .collect()
}

async fn send_early_download_requests(
    session: &DispatchSession,
    prepared: Vec<(String, Option<ServerMessage>)>,
) -> bool {
    for (download_id, request) in prepared {
        let Some(request) = request else {
            session.active.remove_early_download(&download_id);
            session
                .scheduler
                .drop_early_download(&session.peer_id, download_id)
                .await;
            continue;
        };
        if session.active.read_access_project(&download_id).is_some()
            && send_server_msg(&session.writer, &request).await.is_err()
        {
            return false;
        }
    }
    true
}

async fn abort_and_remove_job(session: &DispatchSession, job_id: String, reason: String) -> bool {
    info!(peer_id = %session.peer_id, %job_id, %reason, "sending AbortJob to worker");
    if !session.active.remove_early_download(&job_id)
        && let Some(job) = session.active.remove(&job_id)
    {
        forget_uploads(session, &job_id, job.assignment_id);
    }
    send_server_msg(&session.writer, &ServerMessage::AbortJob { job_id, reason })
        .await
        .is_ok()
}

async fn abort_and_remove_early_input_downloads(session: &DispatchSession) -> bool {
    for job_id in session.active.remove_early_downloads() {
        let abort = ServerMessage::AbortJob {
            job_id,
            reason: RESTARTED_SCHEDULER_LOST_DOWNLOAD.to_owned(),
        };
        if send_server_msg(&session.writer, &abort).await.is_err() {
            return false;
        }
    }
    true
}

fn forget_uploads(session: &DispatchSession, job_id: &str, assignment_id: DispatchedJobId) {
    let _ = session
        .session_actor
        .send_message(SessionMsg::AssignmentTakenBack {
            job_id: job_id.to_owned(),
            assignment_id,
        });
}

async fn abort_running_job(
    session: &DispatchSession,
    job_id: String,
    assignment_id: Option<DispatchedJobId>,
    reason: String,
) -> bool {
    let running = session.active.assignment_id(&job_id);
    if assignment_id.is_some() && running.is_some() && assignment_id != running {
        info!(peer_id = %session.peer_id, %job_id, "abort of an earlier assignment of this job not sent");
        return true;
    }
    info!(peer_id = %session.peer_id, %job_id, %reason, "sending AbortJob to worker");
    session.active.mark_job_aborted(&job_id);
    let abort = ServerMessage::AbortJob {
        job_id: job_id.clone(),
        reason,
    };
    let sent = send_server_msg(&session.writer, &abort).await.is_ok();
    session
        .active
        .remove_aborted_jobs(&session.scheduler, &session.peer_id)
        .await;
    if let Some(assignment_id) = running
        && session.active.assignment_id(&job_id) != running
    {
        forget_uploads(session, &job_id, assignment_id);
    }
    sent
}

const COMMITTED_INPUT_LOOKUP_FAILED: &str =
    "The server can't look up the cache entries of the inputs";

const CACHE_DISABLED_BEFORE_INPUT_COMMIT: &str =
    "The task that waited on this build turned the compile cache off";

const UNMAPPABLE_STORE_PATHS: &str = "the project's store paths cannot be mapped";

async fn fail_unmappable(session: &DispatchSession, job_id: &str, assignment_id: DispatchedJobId) {
    let failure = Failure {
        error: UNMAPPABLE_STORE_PATHS.to_owned(),
        kind: BuildFailureKind::Transient,
        missing_paths: Vec::new(),
    };
    fail_unsent_job(session, job_id, assignment_id, failure).await;
}

async fn fail_unsent_job(
    session: &DispatchSession,
    job_id: &str,
    assignment_id: DispatchedJobId,
    failure: Failure,
) {
    let report = ReportedTimeline::received(Vec::new(), 0);
    let failed = session
        .scheduler
        .handle_job_failed(
            &session.peer_id,
            job_id,
            assignment_id,
            failure,
            None,
            report,
        )
        .await;
    if let Err(e) = failed {
        warn!(peer_id = %session.peer_id, %job_id, error = %e, "releasing an unsent job failed");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use bytes::Bytes;
    use gradient_entity::derivation_build::{BuildStatus, Entity as EDerivationBuild};
    use gradient_entity::dispatched_job::{DispatchedJobOutcome, Entity as EDispatchedJob};
    use gradient_entity::evaluation::EvaluationStatus;
    use gradient_entity::{
        EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping, UnresolvableProjectMapping,
    };
    use gradient_fixtures::shape::shape;
    use gradient_graph::Graph;
    use gradient_pool::ProjectAccess;
    use gradient_scheduler::ConnectionFacts;
    use gradient_scheduler::jobs::{PendingComputeJob, PendingJob, Reattached};
    use gradient_test_support::state::TestState;
    use gradient_types::ids::{
        CacheId, DerivationBuildId, DerivationId, DispatchedJobId, EvaluationId, ProjectId,
    };
    use gradient_wire::PROTO_VERSIONS;
    use gradient_wire::types::{BuildJob, CompileCache};

    use super::super::inbound::fixture::{
        current_assignment, decode, job_assignment, pending_build,
    };
    use super::super::session_actor::tests::DecliningSession;
    use super::*;

    async fn make_dispatch_session(
        state: TestState,
        active: ActiveJobs,
    ) -> (DispatchSession, mpsc::Receiver<Bytes>) {
        let state = state.build();
        let (writer, sent) = ProtoWriter::spy(Duration::from_secs(5));
        let (session_actor, _) = ractor::Actor::spawn(None, DecliningSession, ())
            .await
            .expect("session actor");
        let session = DispatchSession {
            scheduler: Arc::new(Scheduler::new(Arc::clone(&state))),
            writer,
            handles: SessionHandles::from_state(&state),
            peer_id: "w1".into(),
            active,
            session_actor,
        };
        (session, sent)
    }

    fn early_assignment_job(
        project: ProjectId,
        derivation_build: DerivationBuildId,
        committed_input_paths: Vec<String>,
    ) -> Assignment {
        let mut assignment = job_assignment(
            "build:a",
            Job::Build(BuildJob {
                build: BuildSpec::default(),
                requirement: Default::default(),
            }),
            pending_build(derivation_build),
        );
        assignment.project_id = project;
        assignment.assignment_kind = DispatchAction::EarlyAssignmentInputsCommitted {
            committed_input_paths,
        };
        assignment
    }

    fn mark_assignment_active(session: &DispatchSession, job: &Assignment) {
        session.active.insert(
            job.job_id().to_owned(),
            ActiveJob {
                assignment_id: job.assignment_id(),
                pending: job.pending.clone(),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        );
    }

    async fn send_and_commit_batch_inputs(
        session: &DispatchSession,
        jobs: Vec<Assignment>,
    ) -> bool {
        let mut retries = JoinSet::new();
        let mut sent = send_batch_inputs_committed(session, &mut retries, jobs).await;
        while let Some(retried) = retries.join_next().await {
            let (builds, found) = retried.expect("the retry ends");
            sent &= commit_batch_inputs(session, builds, found).await;
        }
        sent
    }

    #[tokio::test]
    async fn a_withdrawn_waiting_job_leaves_the_session_and_reaches_the_worker_as_abort() {
        let active = ActiveJobs::from(HashMap::from([(
            "build:waiting".to_owned(),
            ActiveJob {
                assignment_id: DispatchedJobId::now_v7(),
                pending: pending_build(DerivationBuildId::now_v7()),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        )]));
        let (session, mut sent) = make_dispatch_session(TestState::new(), active).await;

        let written =
            abort_and_remove_job(&session, "build:waiting".into(), "withdrawn".into()).await;

        assert!(written);
        assert!(!session.active.contains("build:waiting"));
        let frame = sent.recv().await.expect("the AbortJob frame is written");
        assert!(matches!(
            decode(frame),
            ServerMessage::AbortJob { job_id, .. } if job_id == "build:waiting"
        ));
    }

    struct EarlyDownloadSession {
        db: gradient_fixtures::database::TestDatabase,
        session: DispatchSession,
        sent: mpsc::Receiver<Bytes>,
        project: ProjectId,
    }

    impl EarlyDownloadSession {
        async fn start() -> Self {
            let evaluation = EvaluationId::now_v7();
            let db = shape().evaluation(evaluation).into_database().await;
            let project = db.project_of(evaluation).await;
            let state = TestState::new()
                .worker_db(db.connection())
                .web_db(db.connection());
            let (session, sent) = make_dispatch_session(state, ActiveJobs::default()).await;
            session
                .scheduler
                .spawn_core(None)
                .await
                .expect("core actor");
            Self {
                db,
                session,
                sent,
                project,
            }
        }

        fn pending(&self) -> PendingJob {
            let mut pending = pending_build(DerivationBuildId::now_v7());
            if let PendingJob::Compute(job) = &mut pending {
                job.project_id = self.project;
            }
            pending
        }

        fn download(&self, download_id: &str) -> EarlyBuildInputDownload {
            EarlyBuildInputDownload {
                download_id: download_id.to_owned(),
                pending: self.pending(),
                input_closure_rows: Vec::new(),
                pending_input_paths: vec![format!("/nix/store/{}-a", "a".repeat(32))],
            }
        }

        async fn prepare(&self, download_ids: &[&str]) -> Vec<(String, Option<ServerMessage>)> {
            let mut downloads = Vec::new();
            for download_id in download_ids {
                let download = self.download(download_id);
                insert_early_download(&self.session.active, &download);
                downloads.push(download);
            }
            prepare_early_download_requests(self.session.handles.clone(), downloads).await
        }

        fn read_access(&self, download_id: &str) -> Option<ProjectId> {
            self.session.active.read_access_project(download_id)
        }

        fn sent_messages(&mut self) -> Vec<ServerMessage> {
            std::iter::from_fn(|| self.sent.try_recv().ok().map(decode)).collect()
        }
    }

    #[tokio::test]
    async fn an_early_input_download_is_sent_registered_and_ends_with_an_abort() {
        let mut early = EarlyDownloadSession::start().await;
        let prepared = early.prepare(&["early-inputs-1"]).await;
        assert_eq!(early.read_access("early-inputs-1"), Some(early.project));

        assert!(send_early_download_requests(&early.session, prepared).await);

        assert!(matches!(
            early.sent_messages().as_slice(),
            [ServerMessage::DownloadPendingInputs { download_id, pending_input_paths, .. }]
                if download_id == "early-inputs-1" && pending_input_paths.len() == 1
        ));

        assert!(abort_and_remove_job(&early.session, "early-inputs-1".into(), "stop".into()).await);

        assert_eq!(early.read_access("early-inputs-1"), None);
        assert!(matches!(
            early.sent_messages().as_slice(),
            [ServerMessage::AbortJob { .. }]
        ));
        early.db.finish().await;
    }

    #[tokio::test]
    async fn assignments_go_out_before_early_download_requests_of_the_same_batch() {
        let mut early = EarlyDownloadSession::start().await;
        let build = Job::Build(BuildJob {
            build: BuildSpec::default(),
            requirement: Default::default(),
        });
        let mut assignment = job_assignment("build:a", build, early.pending());
        assignment.project_id = early.project;
        assignment.assignment_kind = DispatchAction::UncommittedInputAssignment {
            uncommitted_input_paths: Vec::new(),
            uncommitted_indirect_input_paths: Default::default(),
        };
        let (messages, batch) = mpsc::unbounded_channel();
        let download = Box::new(early.download("early-inputs-1"));
        for message in [
            AssignmentMessage::RequestEarlyInputDownload(download),
            AssignmentMessage::JobAssignment(assignment),
        ] {
            assert!(messages.send(message).is_ok());
        }

        let sent = tokio::select! {
            () = claim_and_assign_jobs(batch, early.session.clone()) => panic!("the session ended"),
            sent = async { [early.sent.recv().await, early.sent.recv().await] } => sent,
        };

        let sent = sent.map(|message| decode(message.expect("both messages are sent")));
        assert!(matches!(
            &sent,
            [
                ServerMessage::AssignJob { job_id, .. },
                ServerMessage::DownloadPendingInputs { download_id, .. },
            ] if job_id == "build:a" && download_id == "early-inputs-1"
        ));
        early.db.finish().await;
    }

    #[tokio::test]
    async fn a_download_canceled_before_its_request_is_ready_is_never_sent() {
        let mut early = EarlyDownloadSession::start().await;
        let prepared = early.prepare(&["early-inputs-1", "early-inputs-2"]).await;

        assert!(abort_and_remove_job(&early.session, "early-inputs-1".into(), "stop".into()).await);
        assert!(send_early_download_requests(&early.session, prepared).await);

        assert!(matches!(
            early.sent_messages().as_slice(),
            [
                ServerMessage::AbortJob { job_id, .. },
                ServerMessage::DownloadPendingInputs { download_id, .. },
            ] if job_id == "early-inputs-1" && download_id == "early-inputs-2"
        ));
        early.db.finish().await;
    }

    #[tokio::test]
    async fn a_download_that_cannot_be_prepared_loses_its_read_access() {
        let mut early = EarlyDownloadSession::start().await;
        let mut prepared = early.prepare(&["early-inputs-1", "early-inputs-2"]).await;
        prepared[0].1 = None;

        assert!(send_early_download_requests(&early.session, prepared).await);

        assert_eq!(early.read_access("early-inputs-1"), None);
        assert_eq!(early.read_access("early-inputs-2"), Some(early.project));
        assert_eq!(early.sent_messages().len(), 1);
        early.db.finish().await;
    }

    #[tokio::test]
    async fn a_restarted_scheduler_aborts_every_early_download_of_the_session() {
        let mut early = EarlyDownloadSession::start().await;
        let ids = ["early-inputs-1", "early-inputs-2"];
        let prepared = early.prepare(&ids).await;

        assert!(abort_and_remove_early_input_downloads(&early.session).await);

        let mut aborted: Vec<String> = early
            .sent_messages()
            .into_iter()
            .map(|message| match message {
                ServerMessage::AbortJob { job_id, .. } => job_id,
                other => panic!("unexpected {}", other.variant_name()),
            })
            .collect();
        aborted.sort();
        assert_eq!(aborted, ids);
        assert!(ids.iter().all(|id| early.read_access(id).is_none()));
        assert!(send_early_download_requests(&early.session, prepared).await);
        assert!(early.sent_messages().is_empty());
        early.db.finish().await;
    }

    #[tokio::test]
    async fn an_abort_reaches_only_the_assignment_that_was_aborted() {
        let current = DispatchedJobId::now_v7();
        let active = ActiveJobs::from(HashMap::from([(
            "build:a".to_owned(),
            ActiveJob {
                assignment_id: current,
                pending: pending_build(DerivationBuildId::now_v7()),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        )]));
        let (session, mut sent) = make_dispatch_session(TestState::new(), active).await;
        session
            .scheduler
            .spawn_core(None)
            .await
            .expect("core actor");
        let abort = |assignment_id| {
            abort_running_job(
                &session,
                "build:a".into(),
                Some(assignment_id),
                "aborted".into(),
            )
        };

        assert!(abort(DispatchedJobId::now_v7()).await);
        assert!(session.active.contains("build:a"));
        assert!(sent.try_recv().is_err());

        assert!(abort(current).await);
        assert!(!session.active.contains("build:a"));
        assert!(matches!(
            decode(sent.recv().await.unwrap()),
            ServerMessage::AbortJob { job_id, .. } if job_id == "build:a"
        ));
    }

    struct RecordingSession(mpsc::UnboundedSender<(String, DispatchedJobId)>);

    impl ractor::Actor for RecordingSession {
        type Msg = SessionMsg;
        type State = ();
        type Arguments = ();

        async fn pre_start(
            &self,
            _myself: ractor::ActorRef<Self::Msg>,
            _args: Self::Arguments,
        ) -> Result<Self::State, ractor::ActorProcessingErr> {
            Ok(())
        }

        async fn handle(
            &self,
            _myself: ractor::ActorRef<Self::Msg>,
            msg: Self::Msg,
            _st: &mut Self::State,
        ) -> Result<(), ractor::ActorProcessingErr> {
            if let SessionMsg::AssignmentTakenBack {
                job_id,
                assignment_id,
            } = msg
            {
                self.0.send((job_id, assignment_id))?;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn an_assignment_taken_back_drops_its_uploads() {
        let job = early_assignment_job(ProjectId::now_v7(), DerivationBuildId::now_v7(), vec![]);
        let (mut session, _sent) =
            make_dispatch_session(TestState::new(), ActiveJobs::default()).await;
        let (sender, mut taken_back) = mpsc::unbounded_channel();
        (session.session_actor, _) = ractor::Actor::spawn(None, RecordingSession(sender), ())
            .await
            .expect("session actor");
        session
            .scheduler
            .spawn_core(None)
            .await
            .expect("core actor");
        let expected = Some((job.job_id().to_owned(), job.assignment_id()));

        mark_assignment_active(&session, &job);
        abort_and_remove_job(&session, "build:a".into(), "withdrawn".into()).await;
        assert_eq!(taken_back.recv().await, expected);

        mark_assignment_active(&session, &job);
        let aborted = Some(job.assignment_id());
        abort_running_job(&session, "build:a".into(), aborted, "aborted".into()).await;
        assert_eq!(taken_back.recv().await, expected);
    }

    #[tokio::test]
    async fn only_uploads_of_jobs_with_uncommitted_inputs_wait_for_the_output_report() {
        for (uncommitted, waits) in [
            (vec![format!("/nix/store/{EXAMPLE_STORED_HASH}-b")], true),
            (vec![], false),
        ] {
            let (session, _sent) =
                make_dispatch_session(TestState::new(), ActiveJobs::default()).await;
            let mut job =
                early_assignment_job(ProjectId::now_v7(), DerivationBuildId::now_v7(), vec![]);
            job.assignment_kind = if waits {
                DispatchAction::UncommittedInputAssignment {
                    uncommitted_input_paths: uncommitted,
                    uncommitted_indirect_input_paths: Default::default(),
                }
            } else {
                DispatchAction::ClaimAndAssign
            };

            assert!(
                send_assign_job_with_capabilities(&session, job, None, Vec::new(), None)
                    .await
                    .is_ok()
            );

            assert!(session.active.contains("build:a"));
            assert_eq!(
                current_assignment(&session.active, "build:a")
                    .outputs_reported
                    .must_wait(),
                waits
            );
        }
    }

    #[tokio::test]
    async fn a_commit_without_a_store_path_mapping_aborts_the_job_on_the_worker() {
        let state = TestState::new().store_path_mapping(Arc::new(UnresolvableProjectMapping));
        let (session, mut sent) = make_dispatch_session(state, ActiveJobs::default()).await;
        session
            .scheduler
            .spawn_core(None)
            .await
            .expect("core actor");
        let job = early_assignment_job(ProjectId::now_v7(), DerivationBuildId::now_v7(), vec![]);

        assert!(send_and_commit_batch_inputs(&session, vec![job]).await);

        assert!(matches!(
            decode(sent.recv().await.unwrap()),
            ServerMessage::AbortJob { job_id, .. } if job_id == "build:a"
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_build_job_closes_dispatched_row() {
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .evaluation_status(EvaluationStatus::Building)
            .derivation(&format!("/nix/store/{}-a.drv", "1".repeat(32)))
            .entry_point("packages.x86_64-linux.a")
            .job()
            .build_status(BuildStatus::Building)
            .open_assignment()
            .into_database()
            .await;
        db.execute(
            "CREATE FUNCTION refuse_timeline_assignment_update() RETURNS trigger \
                 LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$; \
             CREATE TRIGGER refuse_timeline_assignment_update \
                 BEFORE UPDATE OF worker_elapsed_ms ON dispatched_job \
                 FOR EACH ROW EXECUTE FUNCTION refuse_timeline_assignment_update();",
        )
        .await;
        let row = db.rows::<EDispatchedJob>().await.remove(0);
        let build = db.rows::<EDerivationBuild>().await.remove(0);
        let graph = Graph::new();
        let state = TestState::new()
            .worker_db(db.connection())
            .web_db(db.connection())
            .cache_db(db.connection())
            .graph(Arc::clone(&graph))
            .store_path_mapping(Arc::new(UnresolvableProjectMapping));
        let (session, _sent) = make_dispatch_session(state, ActiveJobs::default()).await;
        graph
            .spawn(session.handles.db.clone(), None, None)
            .await
            .expect("graph writer");
        session
            .scheduler
            .spawn_core(None)
            .await
            .expect("core actor");
        let mut job = early_assignment_job(row.project, build.id, vec![]);
        job.assignment_record.assignment_id = row.id;
        attach_worker_with_claimed_build(&session, &job).await;

        assert!(send_and_commit_batch_inputs(&session, vec![job]).await);

        let row = db.rows::<EDispatchedJob>().await.remove(0);
        assert!(row.finished_at.is_some());
        assert_eq!(row.outcome, Some(DispatchedJobOutcome::Failed));
        let build = db.rows::<EDerivationBuild>().await.remove(0);
        assert_eq!(build.status, BuildStatus::FailedTransient);
        db.finish().await;
    }

    async fn attach_worker_with_claimed_build(session: &DispatchSession, job: &Assignment) {
        let (port, _signals) = mpsc::unbounded_channel();
        session
            .scheduler
            .reattach_worker(
                &session.peer_id,
                GradientCapabilities {
                    build: true,
                    ..Default::default()
                },
                ProjectAccess::AllProjects,
                Arc::new(port),
                vec![Reattached::single(
                    job.job_id().to_owned(),
                    job.assignment_id(),
                    job.pending.clone(),
                )],
                ConnectionFacts {
                    reclaims_jobs: true,
                    protocol_version: *PROTO_VERSIONS.end(),
                    ..Default::default()
                },
                mpsc::unbounded_channel().0,
            )
            .await
            .expect("the worker registers");
    }

    #[tokio::test]
    async fn one_retry_looks_up_the_inputs_of_every_build_without_delaying_an_abort() {
        let state = TestState::new().cache_db(sea_orm::DatabaseConnection::default());
        let (session, mut sent) = make_dispatch_session(state, ActiveJobs::default()).await;
        session
            .scheduler
            .spawn_core(None)
            .await
            .expect("core actor");
        let jobs = ["build:a", "build:b"].map(|job_id| {
            let input = format!("/nix/store/{EXAMPLE_STORED_HASH}-b");
            let mut job = early_assignment_job(
                ProjectId::now_v7(),
                DerivationBuildId::now_v7(),
                vec![input],
            );
            job.assignment_record.job_id = job_id.into();
            mark_assignment_active(&session, &job);
            job
        });
        let mut retries = JoinSet::new();

        assert!(send_batch_inputs_committed(&session, &mut retries, jobs.into()).await);

        assert_eq!(retries.len(), 1);
        assert!(retries.try_join_next().is_none(), "the retry still waits");
        assert!(abort_running_job(&session, "build:a".into(), None, "aborted".into()).await);
        assert!(matches!(
            decode(sent.try_recv().expect("the abort does not wait for the retry")),
            ServerMessage::AbortJob { job_id, reason } if job_id == "build:a" && reason == "aborted"
        ));
        let (builds, _) = retries.join_next().await.unwrap().expect("the retry ends");
        assert!(commit_batch_inputs(&session, builds, Ok(HashMap::new())).await);
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::InputsCommitted { job_id, .. } if job_id == "build:b"
        ));
        assert!(
            sent.try_recv().is_err(),
            "nothing is sent for the aborted build"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_lookup_of_the_committed_inputs_queues_the_build_again() {
        assert_commit_queues_the_build_again(COMMITTED_INPUT_LOOKUP_FAILED, |_| {}).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_build_sent_with_a_compile_cache_that_was_turned_off_queues_again() {
        assert_commit_queues_the_build_again(CACHE_DISABLED_BEFORE_INPUT_COMMIT, |pending| {
            pending.job.build.compile_cache = Some(CompileCache::default());
        })
        .await;
    }

    async fn assert_commit_queues_the_build_again(
        expected_reason: &str,
        change_sent_build: impl FnOnce(&mut PendingComputeJob),
    ) {
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .evaluation_status(EvaluationStatus::Building)
            .into_cache(CacheId::now_v7())
            .derivation(&format!("/nix/store/{}-a.drv", "1".repeat(32)))
            .inputs_recorded()
            .probed()
            .drv_cached()
            .entry_point("packages.x86_64-linux.a")
            .job()
            .output(&"4".repeat(32))
            .build_status(BuildStatus::Queued)
            .open_assignment()
            .into_database()
            .await;
        gradient_db::graph::can_start::recount_wanted(&db.connection())
            .await
            .unwrap();
        let row = db.rows::<EDispatchedJob>().await.remove(0);
        let build = db.rows::<EDerivationBuild>().await.remove(0);
        let graph = Graph::new();
        let state = TestState::new()
            .worker_db(db.connection())
            .web_db(db.connection())
            .cache_db(sea_orm::DatabaseConnection::default())
            .graph(Arc::clone(&graph));
        let (mut session, mut sent) = make_dispatch_session(state, ActiveJobs::default()).await;
        session.peer_id = row.worker_id.clone();
        graph
            .spawn(session.handles.db.clone(), None, None)
            .await
            .expect("graph writer");
        session
            .scheduler
            .spawn_core(None)
            .await
            .expect("core actor");
        let input = format!("/nix/store/{EXAMPLE_STORED_HASH}-b");
        let mut job = early_assignment_job(row.project, build.id, vec![input]);
        job.assignment_record.assignment_id = row.id;
        job.assignment_record.job_id = row.job_id.clone().unwrap();
        attach_worker_with_claimed_build(&session, &job).await;
        if let PendingJob::Compute(pending) = &mut job.pending {
            change_sent_build(pending);
        }
        mark_assignment_active(&session, &job);

        assert!(send_and_commit_batch_inputs(&session, vec![job]).await);

        assert!(matches!(
            decode(sent.recv().await.unwrap()),
            ServerMessage::AbortJob { job_id, reason }
                if Some(&job_id) == row.job_id.as_ref() && reason == expected_reason
        ));
        assert!(
            sent.try_recv().is_err(),
            "no InputsCommitted without inputs"
        );
        let row = db.rows::<EDispatchedJob>().await.remove(0);
        assert!(row.finished_at.is_some());
        let queued = db.rows::<EDerivationBuild>().await.remove(0);
        assert_eq!(
            (queued.status, queued.attempt),
            (BuildStatus::Queued, build.attempt)
        );
        db.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_commit_sends_the_cached_inputs_under_their_original_paths() {
        let a_drv = format!("/nix/store/{}-a.drv", "1".repeat(32));
        let b_drv = format!("/nix/store/{}-b.drv", "2".repeat(32));
        let b_out = format!("/nix/store/{EXAMPLE_STORED_HASH}-b");
        let uncached = format!("/nix/store/{}-missing", "3".repeat(32));
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building)
            .into_cache(CacheId::now_v7())
            .derivation(&a_drv)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .entry_point("packages.x86_64-linux.a")
            .job()
            .output(&"4".repeat(32))
            .build_status(BuildStatus::Queued)
            .depends_on(&b_drv)
            .derivation(&b_drv)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(EXAMPLE_STORED_HASH)
            .build_status(BuildStatus::Completed)
            .cached_output(&b_drv)
            .into_database()
            .await;
        let project = db.project_of(evaluation).await;
        let a: DerivationId = db.id_of(&a_drv).await;
        let derivation_build = db
            .texts(&format!(
                "SELECT id::text FROM derivation_build WHERE derivation = '{a}'"
            ))
            .await[0]
            .parse()
            .map(DerivationBuildId::new)
            .unwrap();
        let state = TestState::new()
            .worker_db(db.connection())
            .web_db(db.connection())
            .cache_db(db.connection())
            .store_path_mapping(Arc::new(RotatedHashMapping));
        let (mut session, mut sent) = make_dispatch_session(state, ActiveJobs::default()).await;

        let committed = async |session: &DispatchSession, paths: Vec<String>| {
            let mut job = early_assignment_job(project, derivation_build, paths);
            let compile_cache = Some(CompileCache::default());
            job.job.build_spec_mut().unwrap().compile_cache = compile_cache.clone();
            if let PendingJob::Compute(pending) = &mut job.pending {
                pending.job.build.compile_cache = compile_cache;
            }
            mark_assignment_active(session, &job);
            send_and_commit_batch_inputs(session, vec![job]).await
        };
        assert!(committed(&session, vec![b_out.clone()]).await);
        assert!(committed(&session, vec![uncached]).await);

        let ServerMessage::InputsCommitted { job_id, paths } = decode(sent.recv().await.unwrap())
        else {
            panic!("a commit is sent as InputsCommitted")
        };
        assert_eq!(job_id, "build:a");
        assert_eq!(paths.len(), 1);
        assert_eq!(
            paths[0].path,
            format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-b")
        );
        assert!(paths[0].nar_hash.is_some(), "the worker compares contents");
        assert_eq!(paths[0].nar_size, None);
        let ServerMessage::InputsCommitted { paths, .. } = decode(sent.recv().await.unwrap())
        else {
            panic!("a commit is sent as InputsCommitted")
        };
        assert!(paths.is_empty());

        let version = gradient_wire::messages::UNCOMMITTED_INPUTS_SINCE - 1;
        let (writer, mut sent) = ProtoWriter::spy_at_version(Duration::from_secs(5), version);
        session.writer = writer;
        assert!(committed(&session, vec![b_out]).await);
        let message = gradient_wire::codec::from_bytes(sent.recv().await.unwrap(), version);
        let Ok(ServerMessage::InputsCommitted { paths, .. }) = message else {
            panic!("a commit is sent as InputsCommitted")
        };
        assert!(
            paths[0].nar_size.is_some(),
            "an older worker downloads the input"
        );
        db.finish().await;
    }
}
