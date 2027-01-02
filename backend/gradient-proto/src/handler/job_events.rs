/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Reports are applied off the session's read loop. Waiting inline on a loaded graph writer was
//! stalling reads, and the worker's other jobs timed out on unread `CacheQuery` replies.

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use gradient_graph::writer::RECORD_ROW_COUNT_RANGE;
use gradient_scheduler::cluster::Failure;
use gradient_scheduler::{
    CheckedEvaluationReport, GraphWriterDidNotSaveReportBatchError, ReportedTimeline, Scheduler,
};
use gradient_types::ids::{DispatchedJobId, EvaluationId};
use gradient_util::shutdown::Shutdown;
use gradient_util::sync::Mutex;
use gradient_util::telemetry::STATS;
use gradient_wire::types::{BuildMetrics, ExecMetrics, FinishedShard, InputOutcome};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tracing::{Instrument as _, debug, debug_span, error, info, info_span, warn};

use gradient_wire::MAX_UNSAVED_EVAL_RESULT_BYTES;
use gradient_wire::messages::JobUpdateKind;
use gradient_wire::types::BuildStage;

use super::inbound::ActiveJobs;

pub(super) const JOB_EVENT_QUEUE: usize = 64;
const FINAL_JOB_REPORT_QUEUE: usize = 1024;
const MAX_CONCURRENT_REPORT_CHECKS: usize = 4;
const SLOW_JOB_EVENT: Duration = Duration::from_secs(5);
const JOB_UPDATE_RETRY_DELAY: Duration = Duration::from_secs(2);
const REPORT_LANE_WAIT_MS: &str = "proto.report_lane_wait_ms";
const EVAL_RESULT_KIND: &str = "eval_result";
const EVALUATION_PANIC_MESSAGE: &str = "The server stopped with an internal error while it checked or saved this result. The server log has the cause. Run the evaluation again.";

pub(super) enum JobEvent {
    Update {
        job_id: String,
        update: JobUpdateKind,
    },
    ResultWithDerivationCheck {
        job_id: String,
        merged_derivation_count: usize,
        report_tasks: Vec<JoinHandle<anyhow::Result<Option<CheckedEvaluationReport>>>>,
    },
    ResultRejected {
        job_id: String,
        reason: String,
    },
    Completed {
        job_id: String,
        assignment_id: DispatchedJobId,
        report: ReportedTimeline,
    },
    Failed {
        job_id: String,
        assignment_id: DispatchedJobId,
        failure: Failure,
        metrics: Option<BuildMetrics>,
        report: ReportedTimeline,
    },
    ImportRequest {
        job_id: String,
        evaluation: EvaluationId,
        request_id: String,
        drv_paths: Vec<String>,
    },
    InputRequest {
        job_id: String,
        request_id: String,
        request: String,
    },
    InputFetched {
        fetch_id: String,
        outcome: InputOutcome,
    },
    FinishedShardReport {
        job_id: String,
        finished: FinishedShard,
        registration: PendingShardFinishRegistration,
    },
    Phase {
        job_id: String,
        name: String,
        payload: Vec<u8>,
        finish_on_abort: bool,
    },
    ExecUsageWindow {
        job_id: String,
        metrics: ExecMetrics,
    },
}

impl JobEvent {
    fn job_id(&self) -> &str {
        match self {
            JobEvent::Update { job_id, .. }
            | JobEvent::ResultWithDerivationCheck { job_id, .. }
            | JobEvent::ResultRejected { job_id, .. }
            | JobEvent::Completed { job_id, .. }
            | JobEvent::Failed { job_id, .. }
            | JobEvent::ImportRequest { job_id, .. }
            | JobEvent::InputRequest { job_id, .. }
            | JobEvent::FinishedShardReport { job_id, .. }
            | JobEvent::Phase { job_id, .. }
            | JobEvent::ExecUsageWindow { job_id, .. }
            | JobEvent::InputFetched {
                fetch_id: job_id, ..
            } => job_id,
        }
    }

    fn is_eval_result(&self) -> bool {
        self.kind() == EVAL_RESULT_KIND
    }

    fn kind(&self) -> &'static str {
        match self {
            JobEvent::Update {
                update: JobUpdateKind::EvalResult { .. },
                ..
            }
            | JobEvent::ResultWithDerivationCheck { .. } => EVAL_RESULT_KIND,
            JobEvent::Update {
                update: JobUpdateKind::SbomEvalReport(..),
                ..
            } => "sbom_eval_report",
            JobEvent::Update {
                update: JobUpdateKind::Building { .. },
                ..
            } => "building",
            JobEvent::Update {
                update: JobUpdateKind::Stage(..),
                ..
            } => "stage",
            JobEvent::Update {
                update: JobUpdateKind::BuildOutput { .. },
                ..
            } => "build_output",
            JobEvent::Update { .. } => "update",
            JobEvent::ResultRejected { .. } => "result_rejected",
            JobEvent::Completed { .. } => "completed",
            JobEvent::Failed { .. } => "failed",
            JobEvent::ImportRequest { .. } => "import_request",
            JobEvent::InputRequest { .. } => "input_request",
            JobEvent::InputFetched { .. } => "input_fetched",
            JobEvent::FinishedShardReport { .. } => "finished_shard_report",
            JobEvent::Phase { .. } => "phase",
            JobEvent::ExecUsageWindow { .. } => "exec_usage_window",
        }
    }

    fn absorb(&mut self, other: JobEvent) -> Option<JobEvent> {
        if let JobEvent::ResultWithDerivationCheck {
            merged_derivation_count,
            report_tasks,
            ..
        } = self
        {
            return match other {
                JobEvent::ResultWithDerivationCheck {
                    merged_derivation_count: more_derivations,
                    report_tasks: more_report_tasks,
                    ..
                } if *merged_derivation_count + more_derivations
                    <= *RECORD_ROW_COUNT_RANGE.end() =>
                {
                    *merged_derivation_count += more_derivations;
                    report_tasks.extend(more_report_tasks);
                    None
                }
                other => Some(other),
            };
        }
        let JobEvent::Update {
            job_id,
            update:
                JobUpdateKind::EvalResult {
                    derivations,
                    warnings,
                    errors,
                    ..
                },
        } = self
        else {
            return Some(other);
        };
        match other {
            JobEvent::Update {
                job_id: other_job_id,
                update:
                    JobUpdateKind::EvalResult {
                        derivations: more_derivations,
                        warnings: more_warnings,
                        errors: more_errors,
                        ..
                    },
            } if other_job_id == *job_id
                && derivations.len() + more_derivations.len() <= *RECORD_ROW_COUNT_RANGE.end() =>
            {
                derivations.extend(more_derivations);
                warnings.extend(more_warnings);
                errors.extend(more_errors);
                None
            }
            other => Some(other),
        }
    }
}

pub(super) trait ApplyJobEvent: Send + Sync + 'static {
    fn apply(
        &self,
        event: JobEvent,
        kept_until_acknowledged: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    fn apply_queued_independent(
        &self,
        event: JobEvent,
        _report_check_limit: &Arc<Semaphore>,
    ) -> JobEvent {
        event
    }

    fn apply_job_not_ended(&self, _job_id: &str) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }
}

struct AppliedReport {
    elapsed: Duration,
    needs_resend: bool,
}

#[derive(Default)]
struct ApplyingReport {
    job_id: String,
    kept_until_acknowledged: bool,
}

struct QueuedJobReport {
    accepted_at: Instant,
    job_event: JobEvent,
    kept_until_acknowledged: bool,
    applied_senders: Vec<oneshot::Sender<()>>,
    unapplied_report_guards: Vec<UnappliedReportGuard>,
    capacity_permits: Vec<OwnedSemaphorePermit>,
    combined_report_count: u32,
    wait_for_log_and_permit: Option<BoxFuture<'static, Option<OwnedSemaphorePermit>>>,
}

/// Finish messages wait in the lane behind the eval results that the worker sent before them. Shards become Done only at the commit of that eval result. Takes of that job count the shard as held until then.
#[derive(Clone, Default)]
struct QueuedFinishedShardReportRegistry(Arc<Mutex<Vec<(String, String)>>>);

pub(super) struct PendingShardFinishRegistration {
    registry: QueuedFinishedShardReportRegistry,
    job_id: String,
    shard_id: String,
}

impl Drop for PendingShardFinishRegistration {
    fn drop(&mut self) {
        let mut queued = self.registry.0.lock();
        if let Some(at) = queued
            .iter()
            .position(|(job_id, shard_id)| *job_id == self.job_id && *shard_id == self.shard_id)
        {
            queued.swap_remove(at);
        }
    }
}

struct UnappliedReportGuard(watch::Sender<usize>);

impl UnappliedReportGuard {
    fn new(count: &watch::Sender<usize>) -> Self {
        count.send_modify(|count| *count += 1);
        Self(count.clone())
    }
}

impl Drop for UnappliedReportGuard {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

pub(super) struct JobEvents {
    tx: Option<mpsc::Sender<QueuedJobReport>>,
    drained: Option<JoinHandle<()>>,
    report_limit: Arc<Semaphore>,
    result_bytes_limit: Arc<Semaphore>,
    final_report_limit: Arc<Semaphore>,
    report_apply_limit: Arc<Semaphore>,
    queued_finishes: QueuedFinishedShardReportRegistry,
    unapplied_report_count_tx: watch::Sender<usize>,
}

impl JobEvents {
    pub(super) fn spawn(
        shutdown: &Shutdown,
        peer_id: &str,
        handler: impl ApplyJobEvent + Clone,
    ) -> Self {
        let (tx, rx) = mpsc::channel(JOB_EVENT_QUEUE);
        let drained = shutdown.spawn(drain(rx, peer_id.to_owned(), handler));
        Self {
            tx: Some(tx),
            drained: Some(drained),
            report_limit: Arc::new(Semaphore::new(JOB_EVENT_QUEUE)),
            result_bytes_limit: Arc::new(Semaphore::new(MAX_UNSAVED_EVAL_RESULT_BYTES)),
            final_report_limit: Arc::new(Semaphore::new(FINAL_JOB_REPORT_QUEUE)),
            report_apply_limit: Arc::new(Semaphore::new(JOB_EVENT_QUEUE)),
            queued_finishes: QueuedFinishedShardReportRegistry::default(),
            unapplied_report_count_tx: watch::Sender::new(0),
        }
    }

    #[cfg(test)]
    pub(super) fn unapplied_report_count(&self) -> usize {
        *self.unapplied_report_count_tx.borrow()
    }

    pub(super) fn unapplied_report_count_receiver(&self) -> watch::Receiver<usize> {
        self.unapplied_report_count_tx.subscribe()
    }

    pub(super) async fn push(&self, event: JobEvent) {
        self.send(event, &self.report_limit, 1, false, None, None)
            .await;
    }

    pub(super) async fn push_budgeted_report(
        &self,
        event: JobEvent,
        size: usize,
    ) -> oneshot::Receiver<()> {
        let (applied, done) = oneshot::channel();
        let bytes = u32::try_from(size.min(MAX_UNSAVED_EVAL_RESULT_BYTES)).unwrap_or(u32::MAX);
        self.send(
            event,
            &self.result_bytes_limit,
            bytes,
            true,
            Some(applied),
            None,
        )
        .await;
        done
    }

    pub(super) async fn push_final_report(
        &self,
        event: JobEvent,
        logs_flushed: oneshot::Receiver<()>,
    ) {
        self.send(
            event,
            &self.final_report_limit,
            1,
            false,
            None,
            Some(logs_flushed),
        )
        .await;
    }

    pub(super) async fn queue_finished_shard_report_as_unapplied(
        &self,
        job_id: String,
        finished: FinishedShard,
    ) {
        self.queued_finishes
            .0
            .lock()
            .push((job_id.clone(), finished.id.clone()));
        let registration = PendingShardFinishRegistration {
            registry: self.queued_finishes.clone(),
            job_id: job_id.clone(),
            shard_id: finished.id.clone(),
        };
        self.push(JobEvent::FinishedShardReport {
            job_id,
            finished,
            registration,
        })
        .await;
    }

    pub(super) fn finished_shard_ids_with_unsaved_reports(
        &self,
        job_id: &str,
    ) -> impl Fn() -> Vec<String> + Send + use<> {
        let (queued_finishes, job_id) = (self.queued_finishes.clone(), job_id.to_owned());
        move || {
            queued_finishes
                .0
                .lock()
                .iter()
                .filter(|(queued_job_id, _)| *queued_job_id == job_id)
                .map(|(_, shard_id)| shard_id.clone())
                .collect()
        }
    }

    pub(super) async fn push_awaited(&self, event: JobEvent) -> oneshot::Receiver<()> {
        let (applied, done) = oneshot::channel();
        self.send(event, &self.report_limit, 1, false, Some(applied), None)
            .await;
        done
    }

    async fn send(
        &self,
        event: JobEvent,
        capacity: &Arc<Semaphore>,
        permits: u32,
        kept_until_acknowledged: bool,
        applied: Option<oneshot::Sender<()>>,
        logs_flushed: Option<oneshot::Receiver<()>>,
    ) {
        let Some(tx) = &self.tx else {
            error!(
                job_id = event.job_id(),
                "job event lane finished; report dropped"
            );
            return;
        };
        let permit = tokio::select! {
            biased;
            () = tx.closed() => None,
            acquired = Arc::clone(capacity).acquire_many_owned(permits) => acquired.ok(),
        };
        let Some(permit) = permit else {
            error!(
                job_id = event.job_id(),
                "job event lane closed; report dropped"
            );
            return;
        };
        let guard = UnappliedReportGuard::new(&self.unapplied_report_count_tx);
        let report = QueuedJobReport {
            accepted_at: Instant::now(),
            job_event: event,
            kept_until_acknowledged,
            applied_senders: applied.into_iter().collect(),
            unapplied_report_guards: vec![guard],
            capacity_permits: vec![permit],
            combined_report_count: 1,
            wait_for_log_and_permit: logs_flushed.map(|logs_flushed| {
                let report_apply_limit = Arc::clone(&self.report_apply_limit);
                async move {
                    let _ = logs_flushed.await;
                    report_apply_limit.acquire_owned().await.ok()
                }
                .boxed()
            }),
        };
        if let Err(lost) = tx.send(report).await {
            error!(
                job_id = lost.0.job_event.job_id(),
                "job event lane closed; report dropped"
            );
        }
    }

    pub(super) async fn finish(&mut self) {
        self.tx.take();
        if let Some(drained) = self.drained.take() {
            let _ = drained.await;
        }
    }
}

async fn drain(
    mut rx: mpsc::Receiver<QueuedJobReport>,
    peer_id: String,
    handler: impl ApplyJobEvent + Clone,
) {
    let mut queues: HashMap<String, VecDeque<QueuedJobReport>> = HashMap::new();
    let mut applying: HashMap<tokio::task::Id, ApplyingReport> = HashMap::new();
    let mut tasks: JoinSet<AppliedReport> = JoinSet::new();
    let mut inbound_open = true;
    let report_check_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_REPORT_CHECKS));
    let mut unsaved_job_ids: HashSet<String> = HashSet::new();
    let queue_worker_report = |queues: &mut HashMap<String, VecDeque<QueuedJobReport>>,
                               unsaved_job_ids: &HashSet<String>,
                               mut report: QueuedJobReport| {
        if unsaved_job_ids.contains(report.job_event.job_id()) {
            return;
        }
        report.job_event = handler.apply_queued_independent(report.job_event, &report_check_limit);
        push_report(queues, report);
    };

    loop {
        if !inbound_open && tasks.is_empty() {
            break;
        }
        tokio::select! {
            biased;
            finished = tasks.join_next_with_id(), if !tasks.is_empty() => {
                if let Some(finished) = finished {
                    finish_apply_task(finished, &peer_id, &mut queues, &mut applying, &mut unsaved_job_ids, rx.len());
                }
                while let Some(finished) = tasks.try_join_next_with_id() {
                    finish_apply_task(finished, &peer_id, &mut queues, &mut applying, &mut unsaved_job_ids, rx.len());
                }
                if inbound_open {
                    drain_inbound_reports(&mut rx, &mut queues, &unsaved_job_ids, &mut inbound_open, &queue_worker_report);
                }
                start_queued_report_applies(&mut queues, &mut applying, &mut tasks, &handler, &peer_id);
            }
            incoming = rx.recv(), if inbound_open => {
                match incoming {
                    Some(report) => {
                        queue_worker_report(&mut queues, &unsaved_job_ids, report);
                        drain_inbound_reports(&mut rx, &mut queues, &unsaved_job_ids, &mut inbound_open, &queue_worker_report);
                        start_queued_report_applies(&mut queues, &mut applying, &mut tasks, &handler, &peer_id);
                    }
                    None => {
                        inbound_open = false;
                    }
                }
            }
        }
    }
    for job_id in &unsaved_job_ids {
        handler.apply_job_not_ended(job_id).await;
    }
}

fn push_report(queues: &mut HashMap<String, VecDeque<QueuedJobReport>>, incoming: QueuedJobReport) {
    let job_id = incoming.job_event.job_id().to_owned();
    let queue = queues.entry(job_id).or_default();
    let unmerged = match queue.back_mut() {
        Some(back) => match back.job_event.absorb(incoming.job_event) {
            None => {
                back.combined_report_count = back
                    .combined_report_count
                    .saturating_add(incoming.combined_report_count);
                back.applied_senders.extend(incoming.applied_senders);
                back.unapplied_report_guards
                    .extend(incoming.unapplied_report_guards);
                back.capacity_permits.extend(incoming.capacity_permits);
                None
            }
            Some(job_event) => Some(QueuedJobReport {
                accepted_at: incoming.accepted_at,
                job_event,
                kept_until_acknowledged: incoming.kept_until_acknowledged,
                applied_senders: incoming.applied_senders,
                unapplied_report_guards: incoming.unapplied_report_guards,
                capacity_permits: incoming.capacity_permits,
                combined_report_count: incoming.combined_report_count,
                wait_for_log_and_permit: incoming.wait_for_log_and_permit,
            }),
        },
        None => Some(incoming),
    };
    if let Some(report) = unmerged {
        queue.push_back(report);
    }
}

fn drain_inbound_reports(
    rx: &mut mpsc::Receiver<QueuedJobReport>,
    queues: &mut HashMap<String, VecDeque<QueuedJobReport>>,
    unsaved_job_ids: &HashSet<String>,
    inbound_open: &mut bool,
    queue_worker_report: &impl Fn(
        &mut HashMap<String, VecDeque<QueuedJobReport>>,
        &HashSet<String>,
        QueuedJobReport,
    ),
) {
    loop {
        match rx.try_recv() {
            Ok(report) => queue_worker_report(queues, unsaved_job_ids, report),
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                *inbound_open = false;
                break;
            }
        }
    }
}

fn start_queued_report_applies(
    queues: &mut HashMap<String, VecDeque<QueuedJobReport>>,
    applying: &mut HashMap<tokio::task::Id, ApplyingReport>,
    tasks: &mut JoinSet<AppliedReport>,
    handler: &(impl ApplyJobEvent + Clone),
    peer_id: &str,
) {
    queues.retain(|job_id, queue| {
        if applying.values().any(|report| report.job_id == *job_id) {
            return !queue.is_empty();
        }
        let Some(report) = queue.pop_front() else {
            return false;
        };
        let kept_until_acknowledged = report.kept_until_acknowledged;
        let task = spawn_report_apply(
            tasks,
            handler.clone(),
            peer_id.to_owned(),
            job_id.clone(),
            report,
        );
        applying.insert(
            task,
            ApplyingReport {
                job_id: job_id.clone(),
                kept_until_acknowledged,
            },
        );
        !queue.is_empty()
    });
}

fn spawn_report_apply(
    tasks: &mut JoinSet<AppliedReport>,
    handler: impl ApplyJobEvent,
    peer_id: String,
    job_id: String,
    report: QueuedJobReport,
) -> tokio::task::Id {
    let queue_wait = report.accepted_at.elapsed();
    let queue_wait_us = u64::try_from(queue_wait.as_micros()).unwrap_or(u64::MAX);
    let kind = report.job_event.kind();
    STATS.record(REPORT_LANE_WAIT_MS, kind, queue_wait.as_secs_f64() * 1000.0);
    let span = debug_span!(
        "job_event",
        %job_id,
        kind,
        combined_report_count = report.combined_report_count,
        queue_wait_us,
    );
    tasks
        .spawn(
            async move {
                let _apply_permit = match report.wait_for_log_and_permit {
                    Some(permit) => permit.await,
                    None => None,
                };
                let started = Instant::now();
                let applied = apply_job_event_with_reject_on_panic(
                    &handler,
                    &peer_id,
                    report.job_event,
                    report.kept_until_acknowledged,
                )
                .await;
                drop(report.unapplied_report_guards);
                if applied.is_ok() {
                    for applied in report.applied_senders {
                        let _ = applied.send(());
                    }
                }
                drop(report.capacity_permits);
                AppliedReport {
                    elapsed: started.elapsed(),
                    needs_resend: applied.is_err() && report.kept_until_acknowledged,
                }
            }
            .instrument(span),
        )
        .id()
}

async fn apply_job_event_with_reject_on_panic(
    handler: &impl ApplyJobEvent,
    peer_id: &str,
    event: JobEvent,
    kept_until_acknowledged: bool,
) -> anyhow::Result<()> {
    let job_id = event.job_id().to_owned();
    let fails_evaluation = kept_until_acknowledged || event.is_eval_result();
    let apply = handler.apply(event, kept_until_acknowledged);
    let panic = match AssertUnwindSafe(apply).catch_unwind().await {
        Ok(applied) => return applied,
        Err(panic) => panic,
    };
    if !fails_evaluation {
        std::panic::resume_unwind(panic);
    }

    error!(%peer_id, %job_id, "A panic occurred while checking or saving an evaluation result. The evaluation fails.");
    let reason = EVALUATION_PANIC_MESSAGE.to_owned();
    let rejected = JobEvent::ResultRejected { job_id, reason };
    handler.apply(rejected, kept_until_acknowledged).await
}

fn finish_apply_task(
    finished: Result<(tokio::task::Id, AppliedReport), JoinError>,
    peer_id: &str,
    queues: &mut HashMap<String, VecDeque<QueuedJobReport>>,
    applying: &mut HashMap<tokio::task::Id, ApplyingReport>,
    unsaved_job_ids: &mut HashSet<String>,
    inbound_queued: usize,
) {
    let task = match &finished {
        Ok((task, _)) => *task,
        Err(error) => error.id(),
    };
    let ApplyingReport {
        job_id,
        kept_until_acknowledged,
    } = applying.remove(&task).unwrap_or_default();
    let needs_resend = match finished {
        Ok((_, applied)) => {
            if applied.elapsed > SLOW_JOB_EVENT {
                warn!(
                    %peer_id,
                    %job_id,
                    took_ms = u64::try_from(applied.elapsed.as_millis()).unwrap_or(u64::MAX),
                    queued = count_queued_reports(queues) + inbound_queued,
                    "job event applied slowly; the graph is behind",
                );
            }
            applied.needs_resend
        }
        Err(error) => {
            error!(%peer_id, %job_id, %error, "job event apply task failed");
            kept_until_acknowledged
        }
    };
    if needs_resend {
        warn!(%peer_id, %job_id, "The server did not save an update of this job and dropped the later reports of the job in this session. The worker can send all of them again after the reconnect.");
        queues.remove(&job_id);
        unsaved_job_ids.insert(job_id);
    }
}

fn count_queued_reports(queues: &HashMap<String, VecDeque<QueuedJobReport>>) -> usize {
    queues.values().map(VecDeque::len).sum()
}

#[derive(Clone)]
pub(super) struct SchedulerJobEvents {
    pub scheduler: Arc<Scheduler>,
    pub peer_id: String,
    pub active: ActiveJobs,
}

impl ApplyJobEvent for SchedulerJobEvents {
    async fn apply(&self, event: JobEvent, kept_until_acknowledged: bool) -> anyhow::Result<()> {
        match event {
            JobEvent::Update {
                job_id,
                update:
                    JobUpdateKind::EvalResult {
                        derivations,
                        warnings,
                        errors,
                        ..
                    },
            } => {
                let saved = self
                    .scheduler
                    .handle_eval_result(&self.peer_id, &job_id, derivations, warnings, errors)
                    .await;
                return self.saved_or_evaluation_failed(&job_id, saved, kept_until_acknowledged);
            }
            JobEvent::Update { job_id, update } => {
                return self
                    .save_update_or_mark_failed(&job_id, update, kept_until_acknowledged)
                    .await;
            }
            JobEvent::ResultWithDerivationCheck {
                job_id,
                report_tasks,
                ..
            } => {
                let saved = self.merge_and_save_reports(&job_id, report_tasks).await;
                return self.saved_or_evaluation_failed(&job_id, saved, kept_until_acknowledged);
            }
            JobEvent::ResultRejected { job_id, reason } => {
                let marked = self
                    .scheduler
                    .mark_evaluation_failed_for_refused_message(
                        &self.peer_id,
                        &job_id,
                        &format!(
                            "The server rejected the evaluation result from the worker: {reason}"
                        ),
                    )
                    .await;
                return self.saved_or_evaluation_failed(&job_id, marked, kept_until_acknowledged);
            }
            JobEvent::Completed {
                job_id,
                assignment_id,
                report,
            } => {
                self.completed(&job_id, assignment_id, report).await;
                self.active.remove_if_assignment_id(&job_id, assignment_id);
            }
            JobEvent::Failed {
                job_id,
                assignment_id,
                failure,
                metrics,
                report,
            } => {
                self.failed(&job_id, assignment_id, failure, metrics, report)
                    .await;
                self.active.remove_if_assignment_id(&job_id, assignment_id);
            }
            JobEvent::ImportRequest {
                job_id,
                evaluation,
                request_id,
                drv_paths,
            } => {
                self.import_request(job_id, evaluation, request_id, drv_paths)
                    .await
            }
            JobEvent::InputRequest {
                job_id,
                request_id,
                request,
            } => {
                let peer_id = self.peer_id.as_str();
                if let Err(e) = self
                    .scheduler
                    .handle_input_request(peer_id, &job_id, request_id, request)
                    .await
                {
                    error!(%peer_id, %job_id, error = %e, "handle_input_request failed");
                }
            }
            JobEvent::InputFetched { fetch_id, outcome } => {
                self.scheduler
                    .handle_input_fetched(&self.peer_id, &fetch_id, outcome)
                    .await;
            }
            JobEvent::FinishedShardReport {
                job_id,
                finished,
                registration,
            } => {
                if let Err(e) = self
                    .scheduler
                    .mark_shard_done_and_insert_deferred_shards(&self.peer_id, &job_id, finished)
                    .await
                {
                    error!(peer_id = %self.peer_id, %job_id, error = %e, "failed to mark reported shard complete -> requeue on job's next shard take");
                }
                drop(registration);
            }
            JobEvent::Phase {
                job_id,
                name,
                payload,
                finish_on_abort,
            } => {
                self.scheduler
                    .handle_exec_phase(&self.peer_id, &job_id, name, payload, finish_on_abort)
                    .await;
            }
            JobEvent::ExecUsageWindow { job_id, metrics } => {
                self.scheduler
                    .record_exec_usage_window(&self.peer_id, &job_id, metrics)
                    .await;
            }
        }
        Ok(())
    }

    fn apply_queued_independent(
        &self,
        event: JobEvent,
        report_check_limit: &Arc<Semaphore>,
    ) -> JobEvent {
        match event {
            JobEvent::Update {
                job_id,
                update:
                    JobUpdateKind::EvalResult {
                        derivations,
                        warnings,
                        errors,
                        ..
                    },
            } if derivations
                .iter()
                .all(|derivation| derivation.drv_bytes.is_some() || derivation.already_stored) =>
            {
                let merged_derivation_count = derivations.len();
                let (this, limit) = (self.clone(), Arc::clone(report_check_limit));
                let checked_job_id = job_id.clone();
                let check = self.scheduler.db.shutdown.spawn(async move {
                    let _permit = limit.acquire_owned().await?;
                    this.scheduler
                        .store_derivation_files(
                            &this.peer_id,
                            &checked_job_id,
                            derivations,
                            warnings,
                            errors,
                        )
                        .await
                });
                JobEvent::ResultWithDerivationCheck {
                    job_id,
                    merged_derivation_count,
                    report_tasks: vec![check],
                }
            }
            event => event,
        }
    }

    async fn apply_job_not_ended(&self, job_id: &str) {
        self.scheduler
            .apply_job_not_ended(&self.peer_id, job_id)
            .await;
    }
}

impl SchedulerJobEvents {
    async fn merge_and_save_reports(
        &self,
        job_id: &str,
        report_tasks: Vec<JoinHandle<anyhow::Result<Option<CheckedEvaluationReport>>>>,
    ) -> anyhow::Result<()> {
        let mut merged: Option<CheckedEvaluationReport> = None;
        let mut first_check_error = None;
        for task in report_tasks {
            let checked = match task.await {
                Ok(checked) => checked,
                Err(stopped) if stopped.is_panic() => {
                    std::panic::resume_unwind(stopped.into_panic())
                }
                Err(stopped) => Err(stopped.into()),
            };
            let checked = match checked {
                Ok(Some(checked)) => checked,
                Ok(None) => continue,
                Err(error) => {
                    first_check_error = Some(error);
                    break;
                }
            };
            match &mut merged {
                Some(earlier) => earlier.merge_later(checked),
                None => merged = Some(checked),
            }
        }
        let saved = match merged {
            Some(checked) => {
                self.scheduler
                    .save_checked_report(&self.peer_id, job_id, checked)
                    .await
            }
            None => Ok(()),
        };
        match (saved, first_check_error) {
            (Err(save_error), Some(error)) => Err(error.context(format!("{save_error:#}"))),
            (saved, None) => saved,
            (Ok(()), Some(error)) => Err(error),
        }
    }

    fn saved_or_evaluation_failed(
        &self,
        job_id: &str,
        saved: anyhow::Result<()>,
        kept_until_acknowledged: bool,
    ) -> anyhow::Result<()> {
        let Err(error) = saved else {
            return Ok(());
        };
        let peer_id = &self.peer_id;
        if error.is::<GraphWriterDidNotSaveReportBatchError>() {
            error!(%peer_id, %job_id, error = %format!("{error:#}"), "handle_eval_result failed");
            return Ok(());
        }
        error!(%peer_id, %job_id, error = %format!("{error:#}"), "The server didn't save the evaluation result and didn't mark the evaluation as failed. The worker has to resend the result.");
        if !kept_until_acknowledged {
            self.scheduler.record_dropped_result(peer_id, job_id);
        }
        Err(error)
    }

    async fn save_update_or_mark_failed(
        &self,
        job_id: &str,
        update: JobUpdateKind,
        kept_until_acknowledged: bool,
    ) -> anyhow::Result<()> {
        let (peer_id, kind) = (&self.peer_id, update.variant_name());
        let second_try = kept_until_acknowledged.then(|| update.clone());
        let Err(error) = self.update(job_id, update).await else {
            return Ok(());
        };
        let Some(update) = second_try else {
            error!(%peer_id, %job_id, kind, error = %format!("{error:#}"), "The server did not save the job update.");
            return Ok(());
        };

        warn!(%peer_id, %job_id, kind, error = %format!("{error:#}"), "The server did not save the job update. The server tries once more after a short wait.");
        tokio::time::sleep(JOB_UPDATE_RETRY_DELAY).await;
        let evaluation_needs_update = !matches!(update, JobUpdateKind::InputSources { .. });
        let Err(error) = self.update(job_id, update).await else {
            return Ok(());
        };
        if !evaluation_needs_update {
            warn!(%peer_id, %job_id, error = %format!("{error:#}"), "The server didn't store the flake input sources on the second attempt either. The evaluation continued without them. The next evaluation can report them again.");
            return Ok(());
        }

        error!(%peer_id, %job_id, kind, error = %format!("{error:#}"), "The server did not save the job update on the second try either. The evaluation fails.");
        let reason = format!(
            "{kind}: The server did not save this update from the worker on two tries. The server log has the cause. Run the evaluation again."
        );
        let marked = self
            .scheduler
            .mark_evaluation_failed_for_refused_message(peer_id, job_id, &reason)
            .await;
        self.saved_or_evaluation_failed(job_id, marked, kept_until_acknowledged)
    }

    async fn update(&self, job_id: &str, update: JobUpdateKind) -> anyhow::Result<()> {
        use gradient_entity::evaluation::EvaluationStatus;

        let (scheduler, peer_id) = (&self.scheduler, self.peer_id.as_str());
        match update {
            JobUpdateKind::Fetching => {
                scheduler
                    .handle_eval_status_update(peer_id, job_id, EvaluationStatus::Fetching)
                    .await?;
            }
            JobUpdateKind::FetchResult {
                flake_source,
                flake_generated,
                nix_channel_pins,
            } => {
                debug!(%peer_id, %job_id, ?flake_source, "FetchResult");
                scheduler
                    .persist_fetch_result(
                        peer_id,
                        job_id,
                        flake_source,
                        flake_generated,
                        nix_channel_pins,
                    )
                    .await?;
            }
            JobUpdateKind::EvaluatingFlake => {
                scheduler
                    .handle_eval_status_update(peer_id, job_id, EvaluationStatus::EvaluatingFlake)
                    .await?;
            }
            JobUpdateKind::EvaluatingDerivations => {
                scheduler
                    .handle_eval_status_update(
                        peer_id,
                        job_id,
                        EvaluationStatus::EvaluatingDerivation,
                    )
                    .await?;
            }
            JobUpdateKind::EvalResult { .. } => {}
            JobUpdateKind::Building { build_id } => {
                scheduler
                    .handle_build_status_update(&build_id, peer_id)
                    .await;
            }
            JobUpdateKind::BuildOutput {
                build_id: _,
                outputs,
                metrics,
                substituted,
                used_compile_cache,
            } => {
                if let Err(e) = scheduler
                    .handle_build_output(
                        peer_id,
                        job_id,
                        outputs,
                        metrics,
                        substituted,
                        used_compile_cache,
                    )
                    .await
                {
                    error!(%peer_id, %job_id, error = %e, "handle_build_output failed");
                }
            }
            JobUpdateKind::Compressing
            | JobUpdateKind::EarlyBuildFailed
            | JobUpdateKind::EarlyBuildOutput { .. } => {}
            JobUpdateKind::SbomEvalReport(reports) => {
                scheduler
                    .persist_derivation_meta_reports(peer_id, job_id, &reports)
                    .instrument(info_span!("persist_derivation_meta_reports", %peer_id, %job_id))
                    .await?;
            }
            JobUpdateKind::StepResult(result) => {
                let Some(job) =
                    gradient_db::scheduling::assignment_record::sbom_outputs_job_of_key(job_id)
                else {
                    warn!(%peer_id, %job_id, "A worker reported the result of a step for a job that doesn't belong to an SBOM evaluation. The server can ignore that result.");
                    return Ok(());
                };
                if let Err(e) = gradient_db::evaluations::compute_pipeline::store_compute_result(
                    &scheduler.db.worker_db,
                    &job,
                    result,
                )
                .instrument(info_span!("store_compute_result", %peer_id, %job_id))
                .await
                {
                    error!(%peer_id, %job_id, error = %e, "Failed to store the step result that the worker reported.");
                    return Ok(());
                }
                let db = &scheduler.db;
                let publisher = &db.memory.release_state_publisher;
                if let Err(e) = publisher
                    .publish_if_due(&db.worker_db, &db.events, job.evaluation)
                    .await
                {
                    debug!(%peer_id, %job_id, error = %e, "no live update for the release");
                }
            }
            JobUpdateKind::ProgramStarted => {
                scheduler.handle_exec_started(peer_id, job_id).await;
            }
            JobUpdateKind::ProgramExited { code } => {
                scheduler
                    .handle_exec_program_exited(peer_id, job_id, code)
                    .await;
            }
            JobUpdateKind::AbortRequested => {
                scheduler.handle_exec_abort_requested(peer_id, job_id).await;
            }
            JobUpdateKind::Stage(stage) => {
                let held_drv_probe_words = match stage {
                    BuildStage::Prefetch => Vec::new(),
                    BuildStage::Build | BuildStage::Upload => {
                        self.active.take_drv_probe_words(job_id)
                    }
                };
                scheduler
                    .enter_build_stage(peer_id, job_id, stage, held_drv_probe_words)
                    .await;
            }
            JobUpdateKind::EvalStats(report) => {
                if let Err(e) = scheduler.record_eval_metrics(peer_id, job_id, report).await {
                    error!(%peer_id, %job_id, error = %e, "record_eval_metrics failed");
                }
            }
            JobUpdateKind::InputUpdateResult {
                candidate_lock,
                bumped,
            } => {
                scheduler
                    .persist_input_update_result(peer_id, job_id, candidate_lock, bumped)
                    .await?;
            }
            JobUpdateKind::InputUpdateExpansion { matched } => {
                scheduler
                    .persist_input_update_expansion(peer_id, job_id, matched)
                    .await?;
            }
            JobUpdateKind::InputSources { sources } => {
                scheduler
                    .persist_flake_input_sources(peer_id, job_id, sources)
                    .await?;
            }
        }
        Ok(())
    }

    async fn completed(
        &self,
        job_id: &str,
        assignment_id: DispatchedJobId,
        report: ReportedTimeline,
    ) {
        let peer_id = self.peer_id.as_str();
        info!(%peer_id, %job_id, phases = report.spans.len(), "job completed");
        if let Err(e) = self
            .scheduler
            .handle_job_completed(peer_id, job_id, assignment_id, report)
            .await
        {
            error!(%peer_id, %job_id, error = %e, "handle_job_completed failed");
        }
    }

    async fn import_request(
        &self,
        job_id: String,
        evaluation: EvaluationId,
        request_id: String,
        drv_paths: Vec<String>,
    ) {
        let peer_id = self.peer_id.as_str();
        if let Err(e) = self
            .scheduler
            .handle_import_request(peer_id, &job_id, evaluation, request_id, drv_paths)
            .await
        {
            error!(%peer_id, %job_id, error = %e, "handle_import_request failed");
        }
    }

    async fn failed(
        &self,
        job_id: &str,
        assignment_id: DispatchedJobId,
        failure: Failure,
        metrics: Option<BuildMetrics>,
        report: ReportedTimeline,
    ) {
        let peer_id = self.peer_id.as_str();
        if let Err(e) = self
            .scheduler
            .handle_job_failed(peer_id, job_id, assignment_id, failure, metrics, report)
            .await
        {
            error!(%peer_id, %job_id, error = %e, "handle_job_failed failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::types::DiscoveredDerivation;
    use tokio::sync::{Notify, mpsc::UnboundedSender};

    #[derive(Clone)]
    struct Recording {
        applied: UnboundedSender<String>,
        gate: Arc<Notify>,
    }

    impl ApplyJobEvent for Recording {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            if event.job_id() == "blocked" {
                self.gate.notified().await;
            }
            let _ = self.applied.send(event.job_id().to_owned());
            Ok(())
        }
    }

    fn update(job_id: &str) -> JobEvent {
        JobEvent::Update {
            job_id: job_id.to_owned(),
            update: JobUpdateKind::Compressing,
        }
    }

    fn lane() -> (JobEvents, mpsc::UnboundedReceiver<String>, Arc<Notify>) {
        let (applied, rx) = mpsc::unbounded_channel();
        let gate = Arc::new(Notify::new());
        let events = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            Recording {
                applied,
                gate: Arc::clone(&gate),
            },
        );
        (events, rx, gate)
    }

    fn building_job_event(job_id: &str) -> JobEvent {
        JobEvent::Update {
            job_id: job_id.to_owned(),
            update: JobUpdateKind::Building {
                build_id: job_id.to_owned(),
            },
        }
    }

    fn stage_job_event(job_id: &str, stage: BuildStage) -> JobEvent {
        JobEvent::Update {
            job_id: job_id.to_owned(),
            update: JobUpdateKind::Stage(stage),
        }
    }

    fn build_output_event(job_id: &str) -> JobEvent {
        JobEvent::Update {
            job_id: job_id.to_owned(),
            update: JobUpdateKind::BuildOutput {
                build_id: job_id.to_owned(),
                outputs: Vec::new(),
                metrics: None,
                substituted: false,
                used_compile_cache: false,
            },
        }
    }

    #[derive(Clone)]
    struct BlockingApplyRecorder {
        blocking_job_id: String,
        blocked_report_kind: Option<&'static str>,
        apply_started: Arc<Notify>,
        gate: Arc<Notify>,
        applied: UnboundedSender<(String, &'static str)>,
    }

    impl ApplyJobEvent for BlockingApplyRecorder {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            let job_id = event.job_id().to_owned();
            let kind = event.kind();
            let matches_kind = self
                .blocked_report_kind
                .is_none_or(|blocked| blocked == kind);
            if job_id == self.blocking_job_id && matches_kind {
                self.apply_started.notify_one();
                self.gate.notified().await;
            }
            let _ = self.applied.send((job_id, kind));
            Ok(())
        }
    }

    #[derive(Clone)]
    struct SemaphoreWaitApplyJobEvent {
        apply_semaphore: Arc<Semaphore>,
    }

    impl ApplyJobEvent for SemaphoreWaitApplyJobEvent {
        async fn apply(
            &self,
            _event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            if let Ok(permit) = self.apply_semaphore.acquire().await {
                permit.forget();
            }
            Ok(())
        }
    }

    #[derive(Clone)]
    struct FirstEvalResultPauseRecorder {
        blocking_job_id: String,
        already_paused: Arc<std::sync::atomic::AtomicBool>,
        apply_started: Arc<Notify>,
        gate: Arc<Notify>,
        applied: UnboundedSender<String>,
    }

    impl ApplyJobEvent for FirstEvalResultPauseRecorder {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            let job_id = event.job_id().to_owned();
            if job_id == self.blocking_job_id
                && !self
                    .already_paused
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                self.apply_started.notify_one();
                self.gate.notified().await;
            }
            let label = match &event {
                JobEvent::Update {
                    update: JobUpdateKind::EvalResult { derivations, .. },
                    ..
                } => format!("{job_id}:{}", derivations.len()),
                _ => job_id,
            };
            let _ = self.applied.send(label);
            Ok(())
        }
    }

    #[test]
    fn an_eval_result_is_told_apart_from_other_updates() {
        let eval_result = JobEvent::Update {
            job_id: "j".into(),
            update: JobUpdateKind::EvalResult {
                derivations: vec![],
                warnings: vec![],
                errors: vec![],
            },
        };
        assert_eq!(eval_result.kind(), "eval_result");
        assert_eq!(building_job_event("j").kind(), "building");
        assert_eq!(stage_job_event("j", BuildStage::Build).kind(), "stage");
        assert_eq!(build_output_event("j").kind(), "build_output");
        assert_eq!(update("j").kind(), "update");
    }

    #[derive(Clone)]
    struct Labels(UnboundedSender<String>);

    impl ApplyJobEvent for Labels {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            let label = match &event {
                JobEvent::Update {
                    update: JobUpdateKind::EvalResult { derivations, .. },
                    ..
                } => format!("{}:{}", event.job_id(), derivations.len()),
                _ => event.job_id().to_owned(),
            };
            let _ = self.0.send(label);
            Ok(())
        }
    }

    fn eval_result(job_id: &str, derivations: usize) -> JobEvent {
        JobEvent::Update {
            job_id: job_id.to_owned(),
            update: JobUpdateKind::EvalResult {
                derivations: vec![Default::default(); derivations],
                warnings: vec![],
                errors: vec![],
            },
        }
    }

    async fn drained(events: Vec<JobEvent>) -> Vec<String> {
        let (tx, rx) = mpsc::channel(JOB_EVENT_QUEUE);
        let report_limit = Arc::new(Semaphore::new(JOB_EVENT_QUEUE));
        let unapplied_report_count = watch::Sender::new(0);
        for job_event in events {
            let guard = UnappliedReportGuard::new(&unapplied_report_count);
            let permit = Arc::clone(&report_limit).acquire_owned().await.unwrap();
            tx.send(QueuedJobReport {
                accepted_at: Instant::now(),
                job_event,
                kept_until_acknowledged: false,
                applied_senders: Vec::new(),
                unapplied_report_guards: vec![guard],
                capacity_permits: vec![permit],
                combined_report_count: 1,
                wait_for_log_and_permit: None,
            })
            .await
            .unwrap();
        }
        drop(tx);
        let (labels, mut applied) = mpsc::unbounded_channel();
        drain(rx, "w1".into(), Labels(labels)).await;

        let mut order = Vec::new();
        while let Ok(label) = applied.try_recv() {
            order.push(label);
        }
        order
    }

    #[tokio::test]
    async fn queued_eval_results_of_a_job_apply_together() {
        let order = drained(vec![
            eval_result("j", 50),
            eval_result("j", 50),
            eval_result("j", 7),
            update("j"),
        ])
        .await;

        assert_eq!(order, ["j:107", "j"]);
    }

    #[tokio::test]
    async fn eval_results_of_one_job_are_merged_only_with_their_own_job() {
        let (applied_tx, mut applied_rx) = mpsc::unbounded_channel();
        let apply_started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let mut events = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            FirstEvalResultPauseRecorder {
                blocking_job_id: "a".into(),
                already_paused: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                apply_started: Arc::clone(&apply_started),
                gate: Arc::clone(&gate),
                applied: applied_tx,
            },
        );

        events.push(eval_result("a", 1)).await;
        tokio::time::timeout(Duration::from_secs(1), apply_started.notified())
            .await
            .expect("job a first batch starts applying");
        events.push(eval_result("a", 2)).await;
        events.push(eval_result("a", 4)).await;
        events.push(eval_result("b", 1)).await;
        events.push(eval_result("b", 2)).await;
        events.push(eval_result("b", 4)).await;

        let mut b_derivations = 0usize;
        while b_derivations < 7 {
            let label = tokio::time::timeout(Duration::from_secs(1), applied_rx.recv())
                .await
                .expect("job b batches apply while job a is gated")
                .expect("recorder channel stays open");
            let count = label
                .strip_prefix("b:")
                .unwrap_or_else(|| panic!("expected job b batch while job a is gated, got {label}"))
                .parse::<usize>()
                .unwrap();
            b_derivations += count;
        }
        assert_eq!(b_derivations, 7);
        assert!(
            applied_rx.try_recv().is_err(),
            "job a waits until its gate opens"
        );

        gate.notify_one();
        events.finish().await;

        let mut a_labels = Vec::new();
        while let Ok(label) = applied_rx.try_recv() {
            a_labels.push(label);
        }
        assert_eq!(a_labels, ["a:1", "a:6"]);
    }

    #[tokio::test]
    async fn eval_results_of_a_job_do_not_merge_across_a_non_eval_result_event() {
        let order = drained(vec![
            eval_result("j", 1),
            eval_result("j", 2),
            update("j"),
            eval_result("j", 4),
            eval_result("j", 8),
        ])
        .await;

        assert_eq!(order, ["j:3", "j", "j:12"]);
    }

    #[tokio::test]
    async fn two_awaited_reports_in_one_batch_signal_applied_after_batch_applied() {
        let (applied_tx, _applied_rx) = mpsc::unbounded_channel();
        let apply_started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let events = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            BlockingApplyRecorder {
                blocking_job_id: "j".into(),
                blocked_report_kind: Some("update"),
                apply_started: Arc::clone(&apply_started),
                gate: Arc::clone(&gate),
                applied: applied_tx,
            },
        );
        events.push(update("j")).await;
        tokio::time::timeout(Duration::from_secs(1), apply_started.notified())
            .await
            .expect("the blocking update starts applying");
        let first = events.push_awaited(eval_result("j", 1)).await;
        let second = events.push_awaited(eval_result("j", 1)).await;
        let other = events.push_awaited(update("other")).await;
        tokio::time::timeout(Duration::from_secs(1), other)
            .await
            .expect("other job applies once drain pulled earlier reports")
            .expect("other job signals");

        gate.notify_one();
        for done in [first, second] {
            tokio::time::timeout(Duration::from_secs(1), done)
                .await
                .expect("signalled after the apply")
                .expect("the apply sends the signal");
        }
    }

    #[tokio::test]
    async fn a_merged_batch_stays_within_the_graph_row_budget() {
        let half = RECORD_ROW_COUNT_RANGE.end() / 2 + 1;
        let order = drained(vec![eval_result("j", half), eval_result("j", half)]).await;

        assert_eq!(order, [format!("j:{half}"), format!("j:{half}")]);
    }

    #[derive(Clone)]
    struct ResultCheckRecorder {
        checks: UnboundedSender<usize>,
        applied: UnboundedSender<(usize, usize)>,
        gate: Arc<Notify>,
    }

    impl ApplyJobEvent for ResultCheckRecorder {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            if let JobEvent::ResultWithDerivationCheck {
                merged_derivation_count,
                report_tasks,
                ..
            } = event
            {
                self.gate.notified().await;
                let _ = self
                    .applied
                    .send((merged_derivation_count, report_tasks.len()));
            }
            Ok(())
        }

        fn apply_queued_independent(
            &self,
            event: JobEvent,
            _report_check_limit: &Arc<Semaphore>,
        ) -> JobEvent {
            let JobEvent::Update {
                job_id,
                update: JobUpdateKind::EvalResult { derivations, .. },
            } = event
            else {
                return event;
            };
            let _ = self.checks.send(derivations.len());
            JobEvent::ResultWithDerivationCheck {
                job_id,
                merged_derivation_count: derivations.len(),
                report_tasks: vec![Shutdown::new().spawn(async { Ok(None) })],
            }
        }
    }

    #[tokio::test]
    async fn queued_results_are_checked_while_an_earlier_one_is_still_applying() {
        let (checks, mut checks_rx) = mpsc::unbounded_channel();
        let (applied, mut applied_rx) = mpsc::unbounded_channel();
        let gate = Arc::new(Notify::new());
        let mut events = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            ResultCheckRecorder {
                checks,
                applied,
                gate: Arc::clone(&gate),
            },
        );
        for derivations in [1, 2, 3] {
            events.push(eval_result("j", derivations)).await;
            let checked = tokio::time::timeout(Duration::from_secs(1), checks_rx.recv())
                .await
                .expect("the check starts before the first result is applied");
            assert_eq!(checked, Some(derivations));
        }
        assert!(applied_rx.try_recv().is_err());

        gate.notify_one();
        assert_eq!(applied_rx.recv().await, Some((1, 1)));
        gate.notify_one();
        assert_eq!(applied_rx.recv().await, Some((5, 2)));
        events.finish().await;
    }

    #[tokio::test]
    async fn a_result_with_already_stored_entry_points_is_checked_while_it_waits() {
        let state = gradient_test_support::state::test_state(gradient_fixtures::mock::empty_db());
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler.spawn_core(None).await.unwrap();
        let handler = SchedulerJobEvents {
            scheduler,
            peer_id: "w1".into(),
            active: ActiveJobs::default(),
        };
        let short = DiscoveredDerivation {
            already_stored: true,
            ..Default::default()
        };
        let inline = DiscoveredDerivation {
            drv_bytes: Some(Vec::new()),
            ..Default::default()
        };
        let uploaded = DiscoveredDerivation::default();

        for (derivations, checked) in [
            (vec![short.clone(), inline.clone()], true),
            (vec![short, inline, uploaded], false),
        ] {
            let event = JobEvent::Update {
                job_id: "j".into(),
                update: JobUpdateKind::EvalResult {
                    derivations,
                    warnings: vec![],
                    errors: vec![],
                },
            };
            let queued = handler.apply_queued_independent(event, &Arc::new(Semaphore::new(1)));
            assert_eq!(
                matches!(queued, JobEvent::ResultWithDerivationCheck { .. }),
                checked
            );
        }
    }

    #[derive(Clone)]
    struct PanicOnBuilding {
        apply_started: Arc<Notify>,
        applied: UnboundedSender<&'static str>,
    }

    impl ApplyJobEvent for PanicOnBuilding {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            let kind = event.kind();
            if kind == "building" {
                self.apply_started.notify_one();
                panic!("apply of building failed");
            }
            let _ = self.applied.send(kind);
            Ok(())
        }
    }

    #[derive(Clone)]
    struct FailingKeptUpdates(UnboundedSender<String>);

    impl ApplyJobEvent for FailingKeptUpdates {
        async fn apply(
            &self,
            event: JobEvent,
            kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            let _ = self.0.send(event.job_id().to_owned());
            anyhow::ensure!(!kept_until_acknowledged, "the save fails");
            Ok(())
        }
    }

    #[tokio::test]
    async fn failed_save_drops_later_reports_for_same_job_only() {
        let (applied, mut applied_rx) = mpsc::unbounded_channel();
        let mut events = JobEvents::spawn(&Shutdown::new(), "w1", FailingKeptUpdates(applied));

        let unsaved = events.push_budgeted_report(update("failed"), 1).await;
        let later = [
            events.push_awaited(update("failed")).await,
            events
                .push_budgeted_report(eval_result("failed", 1), 1)
                .await,
        ];
        let other = events.push_awaited(update("other")).await;

        assert!(unsaved.await.is_err());
        for report in later {
            assert!(report.await.is_err());
        }
        other.await.expect("the report of the other job is applied");
        assert!(events.push_awaited(update("failed")).await.await.is_err());
        events.finish().await;
        let mut applied = Vec::new();
        while let Ok(job_id) = applied_rx.try_recv() {
            applied.push(job_id);
        }
        applied.sort();
        assert_eq!(applied, ["failed", "other"]);
    }

    #[derive(Clone)]
    struct PanicOnKeptUpdates {
        applied: UnboundedSender<&'static str>,
        jobs_not_ended: UnboundedSender<String>,
    }

    impl ApplyJobEvent for PanicOnKeptUpdates {
        async fn apply(
            &self,
            event: JobEvent,
            kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            let _ = self.applied.send(event.kind());
            assert!(!kept_until_acknowledged, "the save panics");
            Ok(())
        }

        async fn apply_job_not_ended(&self, job_id: &str) {
            let _ = self.jobs_not_ended.send(job_id.to_owned());
        }
    }

    #[tokio::test]
    async fn panic_in_save_and_in_failure_save_drops_the_final_report() {
        let (applied, mut applied_rx) = mpsc::unbounded_channel();
        let (jobs_not_ended, mut jobs_not_ended_rx) = mpsc::unbounded_channel();
        let mut events = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            PanicOnKeptUpdates {
                applied,
                jobs_not_ended,
            },
        );

        let unsaved = events
            .push_budgeted_report(eval_result("job-a", 1), 1)
            .await;
        events.push(completed("job-a")).await;
        events.finish().await;

        assert!(unsaved.await.is_err());
        let applied: Vec<_> = std::iter::from_fn(|| applied_rx.try_recv().ok()).collect();
        assert_eq!(applied, ["eval_result", "result_rejected"]);
        assert_eq!(jobs_not_ended_rx.try_recv().ok().as_deref(), Some("job-a"));
    }

    #[tokio::test]
    async fn a_panicked_report_frees_the_lane_of_its_job() {
        let (applied, mut applied_rx) = mpsc::unbounded_channel();
        let apply_started = Arc::new(Notify::new());
        let mut events = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            PanicOnBuilding {
                apply_started: Arc::clone(&apply_started),
                applied,
            },
        );
        events.push(building_job_event("job-a")).await;
        tokio::time::timeout(Duration::from_secs(1), apply_started.notified())
            .await
            .expect("building starts applying");
        events.push(build_output_event("job-a")).await;

        tokio::time::timeout(Duration::from_secs(1), events.finish())
            .await
            .expect("the lane drains after the panic");
        assert_eq!(applied_rx.try_recv().ok(), Some("build_output"));
    }

    #[tokio::test]
    async fn a_report_is_accepted_while_an_earlier_one_is_still_applying() {
        let (events, _applied, _gate) = lane();
        events.push(update("blocked")).await;

        tokio::time::timeout(Duration::from_secs(1), events.push(update("next")))
            .await
            .expect("the read loop must not wait for the graph");
    }

    #[tokio::test]
    async fn reports_apply_in_the_order_they_arrived() {
        let (applied_tx, mut applied_rx) = mpsc::unbounded_channel();
        let apply_started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let mut events = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            BlockingApplyRecorder {
                blocking_job_id: "job-a".into(),
                blocked_report_kind: Some("building"),
                apply_started: Arc::clone(&apply_started),
                gate: Arc::clone(&gate),
                applied: applied_tx,
            },
        );
        events.push(building_job_event("job-a")).await;
        tokio::time::timeout(Duration::from_secs(1), apply_started.notified())
            .await
            .expect("first report starts applying");
        events
            .push(stage_job_event("job-a", BuildStage::Build))
            .await;
        events.push(build_output_event("job-a")).await;
        gate.notify_one();
        events.finish().await;

        let mut order = Vec::new();
        while let Ok(entry) = applied_rx.try_recv() {
            order.push(entry);
        }
        assert_eq!(
            order,
            [
                ("job-a".to_owned(), "building"),
                ("job-a".to_owned(), "stage"),
                ("job-a".to_owned(), "build_output"),
            ]
        );
    }

    #[tokio::test]
    async fn an_awaited_report_signals_once_applied() {
        let (events, _applied, gate) = lane();
        let mut done = events.push_awaited(update("blocked")).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(done.try_recv().is_err(), "signalled before the apply");

        gate.notify_one();
        tokio::time::timeout(Duration::from_secs(1), done)
            .await
            .expect("signalled after the apply")
            .expect("the apply sends the signal");
    }

    #[derive(Clone)]
    struct GatedRecordingApplyJobEvent {
        applied: UnboundedSender<&'static str>,
        gate: Arc<Notify>,
    }

    impl ApplyJobEvent for GatedRecordingApplyJobEvent {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            if event.kind() == "eval_result" {
                self.gate.notified().await;
            }
            let _ = self.applied.send(event.kind());
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_lane_reports_unapplied_reports_until_the_last_one_is_applied() {
        let (applied, mut kinds) = mpsc::unbounded_channel();
        let gate = Arc::new(Notify::new());
        let mut events = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            GatedRecordingApplyJobEvent {
                applied,
                gate: Arc::clone(&gate),
            },
        );
        let mut count = events.unapplied_report_count_receiver();
        for job_id in ["a", "b", "c"] {
            events.push(eval_result(job_id, 1)).await;
        }
        assert_eq!(events.unapplied_report_count(), 3);

        for left in [2, 1, 0] {
            gate.notify_one();
            assert_eq!(kinds.recv().await, Some("eval_result"));
            tokio::time::timeout(Duration::from_secs(1), count.wait_for(|c| *c == left))
                .await
                .expect("the count drops after the apply")
                .expect("the lane keeps its count");
            assert_eq!(events.unapplied_report_count(), left);
        }
        events.finish().await;
    }

    fn finished(id: &str) -> FinishedShard {
        FinishedShard {
            id: id.to_owned(),
            deferred: Vec::new(),
        }
    }

    #[tokio::test]
    async fn finished_shard_report_waits_for_earlier_eval_result_and_shard_is_held_for_that_job_until_applied()
     {
        let (applied, mut kinds) = mpsc::unbounded_channel();
        let gate = Arc::new(Notify::new());
        let mut events = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            GatedRecordingApplyJobEvent {
                applied,
                gate: Arc::clone(&gate),
            },
        );
        events.push(eval_result("j", 1)).await;
        events
            .queue_finished_shard_report_as_unapplied("j".into(), finished("x"))
            .await;

        assert_eq!(events.finished_shard_ids_with_unsaved_reports("j")(), ["x"]);
        assert_eq!(
            events.finished_shard_ids_with_unsaved_reports("other")(),
            Vec::<String>::new()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(kinds.try_recv().is_err(), "applied before the eval result");

        gate.notify_one();
        events.finish().await;

        assert_eq!(kinds.try_recv().unwrap(), "eval_result");
        assert_eq!(kinds.try_recv().unwrap(), "finished_shard_report");
        assert!(events.finished_shard_ids_with_unsaved_reports("j")().is_empty());
    }

    #[tokio::test]
    async fn failed_eval_save_drops_shard_finished_report() {
        let (applied, mut applied_rx) = mpsc::unbounded_channel();
        let (jobs_not_ended, _jobs_not_ended_rx) = mpsc::unbounded_channel();
        let mut events = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            PanicOnKeptUpdates {
                applied,
                jobs_not_ended,
            },
        );

        let unsaved = events.push_budgeted_report(eval_result("j", 1), 1).await;
        events
            .queue_finished_shard_report_as_unapplied("j".into(), finished("x"))
            .await;
        events.finish().await;

        assert!(unsaved.await.is_err());
        let applied: Vec<_> = std::iter::from_fn(|| applied_rx.try_recv().ok()).collect();
        assert!(!applied.contains(&"finished_shard_report"), "{applied:?}");
    }

    #[tokio::test]
    async fn finished_shard_report_to_closed_lane_is_dropped_and_shard_no_longer_counts_as_held() {
        let (mut events, _applied, _gate) = lane();
        events.finish().await;

        events
            .queue_finished_shard_report_as_unapplied("j".into(), finished("x"))
            .await;

        assert!(events.finished_shard_ids_with_unsaved_reports("j")().is_empty());
    }

    #[derive(Clone)]
    struct SaverOfPanickingReports {
        applied: UnboundedSender<&'static str>,
        scheduler: Arc<Scheduler>,
        shutdown: Shutdown,
        panics_during_check: bool,
    }

    impl ApplyJobEvent for SaverOfPanickingReports {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            let _ = self.applied.send(event.kind());
            let result_job = match event {
                JobEvent::ResultWithDerivationCheck { job_id, .. } => job_id,
                _ => return Ok(()),
            };
            if !self.panics_during_check {
                panic!("the save panics");
            }
            let checks = vec![
                self.shutdown.spawn(async { Ok(None) }),
                self.shutdown.spawn(async { panic!("the check panics") }),
                self.shutdown.spawn(async { Ok(None) }),
            ];
            let _ = SchedulerJobEvents {
                scheduler: Arc::clone(&self.scheduler),
                peer_id: "w1".into(),
                active: ActiveJobs::default(),
            }
            .merge_and_save_reports(&result_job, checks)
            .await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn reports_checked_before_a_failed_check_are_saved() {
        use crate::handler::inbound::fixture::{JOB, TestSession};

        let state = gradient_test_support::state::test_state(gradient_fixtures::mock::empty_db());
        let (session, _sent, _admitted) = TestSession::new(&state).await;
        session.register_test_worker_with_job().await;
        let checked = session
            .scheduler
            .store_derivation_files("w1", JOB, vec![], vec![], vec![])
            .await
            .unwrap();
        let checks = vec![
            state.shutdown.spawn(async { Ok(checked) }),
            state
                .shutdown
                .spawn(async { Err(anyhow::anyhow!("the second check fails")) }),
        ];
        tokio::time::pause();

        let error = SchedulerJobEvents {
            scheduler: Arc::new(Scheduler::new(Arc::clone(&state))),
            peer_id: "w1".into(),
            active: ActiveJobs::default(),
        }
        .merge_and_save_reports(JOB, checks)
        .await
        .unwrap_err();

        let causes: Vec<String> = error.chain().map(ToString::to_string).collect();
        assert!(
            causes.len() > 1 && causes.contains(&"the second check fails".to_owned()),
            "the scheduler without a core refuses the save of the first report: {causes:?}"
        );
    }

    #[tokio::test]
    async fn panicking_check_or_save_rejects_the_result_before_the_job_completes() {
        for panics_during_check in [true, false] {
            let state =
                gradient_test_support::state::test_state(gradient_fixtures::mock::empty_db());
            let (applied, mut kinds) = mpsc::unbounded_channel();
            let mut events = JobEvents::spawn(
                &state.shutdown,
                "w1",
                SaverOfPanickingReports {
                    applied,
                    scheduler: Arc::new(Scheduler::new(Arc::clone(&state))),
                    shutdown: state.shutdown.clone(),
                    panics_during_check,
                },
            );

            let applied = events
                .push_awaited(JobEvent::ResultWithDerivationCheck {
                    job_id: "j".into(),
                    merged_derivation_count: 0,
                    report_tasks: Vec::new(),
                })
                .await;
            events.push(completed("j")).await;
            events.finish().await;

            applied.await.expect("the worker gets its acknowledgement");
            let order: Vec<_> = std::iter::from_fn(|| kinds.try_recv().ok()).collect();
            assert_eq!(order, ["eval_result", "result_rejected", "completed"]);
        }
    }

    #[tokio::test]
    async fn mark_reported_shard_done_database_error_releases_shard_to_next_take() {
        let key = format!("eval:{}:1", EvaluationId::now_v7());
        let open_assignment = gradient_entity::dispatched_job::Model {
            worker_id: "w1".into(),
            job_id: Some(key.clone()),
            ..Default::default()
        };
        let db = gradient_fixtures::mock::mock_db()
            .append_query_results([vec![open_assignment]])
            .append_query_results([Vec::<std::collections::BTreeMap<&str, sea_orm::Value>>::new()])
            .into_connection();
        let log_db = db.clone();
        let state = gradient_test_support::state::test_state(db);
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler.spawn_core(None).await.unwrap();
        let mut events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            SchedulerJobEvents {
                scheduler,
                peer_id: "w1".into(),
                active: ActiveJobs::default(),
            },
        );

        events
            .queue_finished_shard_report_as_unapplied(
                key,
                finished(&gradient_types::ids::EvalShardId::now_v7().to_string()),
            )
            .await;
        events.finish().await;

        assert!(
            log_db
                .into_transaction_log()
                .iter()
                .flat_map(|t| t.statements())
                .any(|s| s.sql.starts_with("UPDATE \"eval_shard\"")),
            "The database marked the shard done."
        );
        assert!(
            events.queued_finishes.0.lock().is_empty(),
            "A failed finish must not leave the shard held by the job."
        );
    }

    #[derive(Clone, Default)]
    struct FlushGatedRecording {
        applied_event_labels: Arc<Mutex<Vec<String>>>,
        label_recorded: Arc<Notify>,
    }

    impl ApplyJobEvent for FlushGatedRecording {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            let label = format!("{} {}", event.kind(), event.job_id());
            tokio::task::yield_now().await;
            self.applied_event_labels.lock().push(label);
            self.label_recorded.notify_waiters();
            Ok(())
        }
    }

    impl FlushGatedRecording {
        fn applied(&self) -> Vec<String> {
            self.applied_event_labels.lock().clone()
        }

        async fn wait_for(&self, count: usize) {
            let reached = async {
                loop {
                    let recorded = self.label_recorded.notified();
                    if self.applied_event_labels.lock().len() >= count {
                        return;
                    }
                    recorded.await;
                }
            };
            tokio::time::timeout(Duration::from_secs(1), reached)
                .await
                .expect("the events were applied");
        }
    }

    fn spawn_lane_with_recorder() -> (JobEvents, FlushGatedRecording) {
        let recording = FlushGatedRecording::default();
        let lane = JobEvents::spawn(&Shutdown::new(), "w1", recording.clone());
        (lane, recording)
    }

    fn completed(job_id: &str) -> JobEvent {
        JobEvent::Completed {
            job_id: job_id.to_owned(),
            assignment_id: DispatchedJobId::now_v7(),
            report: ReportedTimeline::received(Vec::new(), 0),
        }
    }

    #[tokio::test]
    async fn a_completed_job_waiting_for_its_log_flush_does_not_delay_another_job() {
        let (mut lane, recording) = spawn_lane_with_recorder();
        let (flush_a_tx, flush_a_rx) = oneshot::channel();

        lane.push_final_report(completed("job-a"), flush_a_rx).await;
        lane.push(update("job-b")).await;
        recording.wait_for(1).await;
        assert_eq!(recording.applied(), vec!["update job-b"]);

        flush_a_tx.send(()).unwrap();
        lane.finish().await;
        assert_eq!(recording.applied(), vec!["update job-b", "completed job-a"]);
    }

    #[tokio::test]
    async fn a_jobs_completion_is_applied_after_its_build_output_returned() {
        let (applied_tx, mut applied_rx) = mpsc::unbounded_channel();
        let apply_started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let mut lane = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            BlockingApplyRecorder {
                blocking_job_id: "job-a".into(),
                blocked_report_kind: Some("build_output"),
                apply_started: Arc::clone(&apply_started),
                gate: Arc::clone(&gate),
                applied: applied_tx,
            },
        );
        let (flush_a_tx, flush_a_rx) = oneshot::channel();
        flush_a_tx.send(()).unwrap();

        lane.push(build_output_event("job-a")).await;
        tokio::time::timeout(Duration::from_secs(1), apply_started.notified())
            .await
            .expect("build_output starts applying");
        lane.push_final_report(completed("job-a"), flush_a_rx).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            applied_rx.try_recv().is_err(),
            "completion must not apply while build_output is still running"
        );

        gate.notify_one();
        lane.finish().await;

        assert_eq!(
            applied_rx.try_recv().unwrap(),
            ("job-a".to_owned(), "build_output")
        );
        assert_eq!(
            applied_rx.try_recv().unwrap(),
            ("job-a".to_owned(), "completed")
        );
    }

    #[tokio::test]
    async fn a_report_of_one_job_is_applied_while_another_jobs_report_is_still_applying() {
        let (applied_tx, mut applied_rx) = mpsc::unbounded_channel();
        let apply_started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let mut lane = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            BlockingApplyRecorder {
                blocking_job_id: "job-a".into(),
                blocked_report_kind: Some("build_output"),
                apply_started: Arc::clone(&apply_started),
                gate: Arc::clone(&gate),
                applied: applied_tx,
            },
        );

        lane.push(build_output_event("job-a")).await;
        tokio::time::timeout(Duration::from_secs(1), apply_started.notified())
            .await
            .expect("job-a build_output starts applying");
        lane.push(stage_job_event("job-b", BuildStage::Build)).await;

        let applied = tokio::time::timeout(Duration::from_secs(1), applied_rx.recv())
            .await
            .expect("job-b stage applies while job-a is gated")
            .unwrap();
        assert_eq!(applied, ("job-b".to_owned(), "stage"));
        assert!(
            applied_rx.try_recv().is_err(),
            "job-a stays blocked while its gate is closed"
        );

        gate.notify_one();
        lane.finish().await;
        assert_eq!(
            applied_rx.try_recv().unwrap(),
            ("job-a".to_owned(), "build_output")
        );
    }

    #[tokio::test]
    async fn reports_of_one_job_apply_in_the_order_they_arrived() {
        let (applied_tx, mut applied_rx) = mpsc::unbounded_channel();
        let apply_started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let mut lane = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            BlockingApplyRecorder {
                blocking_job_id: "job-a".into(),
                blocked_report_kind: Some("building"),
                apply_started: Arc::clone(&apply_started),
                gate: Arc::clone(&gate),
                applied: applied_tx,
            },
        );
        let (flush_a_tx, flush_a_rx) = oneshot::channel();
        let (flush_b_tx, flush_b_rx) = oneshot::channel();
        flush_a_tx.send(()).unwrap();
        flush_b_tx.send(()).unwrap();

        lane.push(building_job_event("job-a")).await;
        tokio::time::timeout(Duration::from_secs(1), apply_started.notified())
            .await
            .expect("job-a building starts applying");
        lane.push(building_job_event("job-b")).await;
        lane.push(stage_job_event("job-a", BuildStage::Build)).await;
        lane.push(stage_job_event("job-b", BuildStage::Build)).await;
        lane.push(build_output_event("job-a")).await;
        lane.push(build_output_event("job-b")).await;
        lane.push_final_report(completed("job-a"), flush_a_rx).await;
        lane.push_final_report(completed("job-b"), flush_b_rx).await;

        let mut before_gate = Vec::new();
        for _ in 0..4 {
            before_gate.push(
                tokio::time::timeout(Duration::from_secs(1), applied_rx.recv())
                    .await
                    .expect("job-b reports apply while job-a is gated")
                    .unwrap(),
            );
        }
        assert_eq!(
            before_gate,
            [
                ("job-b".to_owned(), "building"),
                ("job-b".to_owned(), "stage"),
                ("job-b".to_owned(), "build_output"),
                ("job-b".to_owned(), "completed"),
            ]
        );
        assert!(
            applied_rx.try_recv().is_err(),
            "none of job-a's reports apply before its gate opens"
        );

        gate.notify_one();
        lane.finish().await;

        let mut after_gate = Vec::new();
        while let Ok(entry) = applied_rx.try_recv() {
            after_gate.push(entry);
        }
        assert_eq!(
            after_gate,
            [
                ("job-a".to_owned(), "building"),
                ("job-a".to_owned(), "stage"),
                ("job-a".to_owned(), "build_output"),
                ("job-a".to_owned(), "completed"),
            ]
        );
    }

    #[tokio::test]
    async fn no_more_than_the_queue_bound_is_accepted_while_applies_are_blocked() {
        let apply_semaphore = Arc::new(Semaphore::new(0));
        let mut lane = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            SemaphoreWaitApplyJobEvent {
                apply_semaphore: Arc::clone(&apply_semaphore),
            },
        );

        for index in 0..JOB_EVENT_QUEUE {
            tokio::time::timeout(
                Duration::from_secs(1),
                lane.push(update(&format!("job-{}", index % 16))),
            )
            .await
            .expect("reports up to the 64-report bound are accepted");
        }

        {
            let mut sixty_fifth = std::pin::pin!(lane.push(update("job-0")));
            assert!(
                tokio::time::timeout(Duration::from_millis(50), &mut sixty_fifth)
                    .await
                    .is_err(),
                "the 65th report waits while 64 reports are queued or applying"
            );

            apply_semaphore.add_permits(1);
            tokio::time::timeout(Duration::from_secs(1), &mut sixty_fifth)
                .await
                .expect("opening one gate admits one waiting report");
        }
        {
            let mut sixty_sixth = std::pin::pin!(lane.push(update("job-1")));
            assert!(
                tokio::time::timeout(Duration::from_millis(50), &mut sixty_sixth)
                    .await
                    .is_err(),
                "opening one gate admits no more than one report"
            );

            apply_semaphore.add_permits(80);
            sixty_sixth.await;
        }
        for index in 66..80 {
            lane.push(update(&format!("job-{}", index % 16))).await;
        }
        lane.finish().await;
    }

    #[tokio::test]
    async fn report_lane_wait_ms_is_recorded_per_kind() {
        let count_for = |kind: &str| -> i64 {
            STATS
                .snapshot()
                .into_iter()
                .filter(|(key, _)| key.metric == REPORT_LANE_WAIT_MS && key.label == kind)
                .map(|(_, agg)| agg.count)
                .sum()
        };
        let stage_before = count_for("stage");
        let output_before = count_for("build_output");
        let (applied_tx, _applied_rx) = mpsc::unbounded_channel();
        let mut lane = JobEvents::spawn(
            &Shutdown::new(),
            "w1",
            BlockingApplyRecorder {
                blocking_job_id: String::new(),
                blocked_report_kind: None,
                apply_started: Arc::new(Notify::new()),
                gate: Arc::new(Notify::new()),
                applied: applied_tx,
            },
        );

        lane.push(stage_job_event("job-a", BuildStage::Build)).await;
        lane.push(build_output_event("job-a")).await;
        lane.finish().await;

        assert!(count_for("stage") > stage_before);
        assert!(count_for("build_output") > output_before);
    }

    #[tokio::test]
    async fn finishing_applies_every_queued_report_first() {
        let (mut events, mut applied, gate) = lane();
        for job_id in ["blocked", "failed"] {
            events.push(update(job_id)).await;
        }
        gate.notify_one();

        events.finish().await;

        let mut got = Vec::new();
        while let Ok(job_id) = applied.try_recv() {
            got.push(job_id);
        }
        got.sort();
        assert_eq!(got, ["blocked", "failed"]);
    }
}
