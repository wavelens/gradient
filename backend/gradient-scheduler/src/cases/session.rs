/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use chrono::NaiveDateTime;
use gradient_entity::dispatched_job;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{DispatchedJobId, EvaluationId, ProjectId};
use gradient_pool::ProjectAccess;
use gradient_pool::session_port::SessionSignal;
use gradient_wire::types::{
    BuildFailureKind, BuildMetrics, BuildOutput, BuildStage, BumpedInputWire, DiscoveredDerivation,
    EvalMessageLevel, EvalStatsReport, GradientCapabilities, InputOutcome, JobKind, JobPhaseSpan,
    VmKind,
};
use gradient_wire::worker_store_path_bloom_filter::WorkerStorePathBloomFilter;

use super::aliases;
use super::shapes::{Profile, eval_key, w_all};
use super::{InputsCommitted, SchedulerCase, Session, SessionJob, lock, new_port};
use crate::actor::{Registered, SchedulerMsg};
use crate::jobs::{
    Assignment, AssignmentMessage, DispatchAction, PendingJob, Reattached, build_job_key,
};
use crate::reclaim::Reclaimed;
use crate::{ReportedTimeline, test_jobs};

const BUILD_PREFIX: &str = "build:";
const EVAL_PREFIX: &str = "eval:";
const NEWEST_PROTOCOL: u16 = *gradient_wire::PROTO_VERSIONS.end();
const ADDED_WORKER_RECONNECT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug)]
pub(crate) struct Failure {
    kind: BuildFailureKind,
    error: String,
    missing_paths: Vec<String>,
    spans: Vec<JobPhaseSpan>,
    elapsed_ms: u64,
    metrics: Option<BuildMetrics>,
}

pub(crate) fn failure(kind: BuildFailureKind) -> Failure {
    Failure {
        kind,
        error: String::new(),
        missing_paths: Vec::new(),
        spans: Vec::new(),
        elapsed_ms: 0,
        metrics: None,
    }
}

fn only_projects(projects: &[ProjectId]) -> ProjectAccess {
    ProjectAccess::OnlyListedProjects(projects.iter().copied().collect::<HashSet<_>>())
}

impl Failure {
    pub fn error(mut self, error: &str) -> Self {
        self.error = error.into();
        self
    }

    pub fn missing(mut self, paths: &[String]) -> Self {
        self.missing_paths = paths.to_vec();
        self
    }

    pub fn spans(mut self, spans: Vec<JobPhaseSpan>) -> Self {
        self.spans = spans;
        self
    }

    pub fn elapsed_ms(mut self, elapsed_ms: u64) -> Self {
        self.elapsed_ms = elapsed_ms;
        self
    }

    pub fn metrics(mut self, metrics: BuildMetrics) -> Self {
        self.metrics = Some(metrics);
        self
    }
}

pub(crate) struct ReceivedSignals(Vec<SessionSignal>);

impl ReceivedSignals {
    pub fn aborts(&self) -> Vec<String> {
        self.aborts_with_reasons()
            .into_iter()
            .map(|(job_id, _)| job_id)
            .collect()
    }

    pub fn aborts_with_reasons(&self) -> Vec<(String, String)> {
        self.0
            .iter()
            .filter_map(|signal| match signal {
                SessionSignal::Abort { job_id, reason } => Some((job_id.clone(), reason.clone())),
                _ => None,
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClusterAssignment {
    pub assignment_id: DispatchedJobId,
    pub attempt: String,
    pub role: String,
    pub index: u32,
    pub prepare_secs: u32,
}

impl SchedulerCase {
    pub async fn connect(&self, worker: &str, profile: Profile) {
        self.register(
            worker,
            profile,
            ProjectAccess::AllProjects,
            false,
            NEWEST_PROTOCOL,
        )
        .await;
    }

    pub async fn connect_for_projects(
        &self,
        worker: &str,
        profile: Profile,
        projects: &[ProjectId],
    ) {
        self.register(
            worker,
            profile,
            only_projects(projects),
            false,
            NEWEST_PROTOCOL,
        )
        .await;
    }

    pub async fn connect_reclaiming(&self, worker: &str, profile: Profile) {
        self.register(
            worker,
            profile,
            ProjectAccess::AllProjects,
            true,
            NEWEST_PROTOCOL,
        )
        .await;
    }

    pub async fn connect_reclaiming_for_projects(
        &self,
        worker: &str,
        profile: Profile,
        projects: &[ProjectId],
    ) {
        self.register(
            worker,
            profile,
            only_projects(projects),
            true,
            NEWEST_PROTOCOL,
        )
        .await;
    }

    pub async fn requeue_unreclaimed_after(&self, elapsed: Duration) {
        self.scheduler
            .requeue_unreclaimed(Instant::now() + elapsed)
            .await;
    }

    pub async fn run_input_fetch_expiry_after(&self, elapsed: Duration) {
        let now = Instant::now() + elapsed;
        self.scheduler
            .fail_evaluations_waiting_on_inputs_without_worker_fetch_before_timeout(now)
            .await;
        self.scheduler
            .move_timed_out_input_fetches_to_another_worker(now)
            .await;
    }

    pub async fn connect_old_protocol(
        &self,
        worker: &str,
        profile: Profile,
        protocol_version: u16,
    ) {
        self.register(
            worker,
            profile,
            ProjectAccess::AllProjects,
            false,
            protocol_version,
        )
        .await;
    }

    pub async fn connect_proxy_session(&self, proxy: &str) {
        self.register_session_with_connection_facts(
            proxy,
            w_all(),
            ProjectAccess::AllProjects,
            crate::ConnectionFacts {
                protocol_version: NEWEST_PROTOCOL,
                worker_reconnect_timeout: Some(ADDED_WORKER_RECONNECT_TIMEOUT),
                manages_workers: true,
                ..Default::default()
            },
        )
        .await;
    }

    pub async fn connect_proxy_with_vm_kinds(&self, proxy: &str, kinds: Vec<VmKind>) {
        self.connect_proxy_session(proxy).await;
        self.scheduler
            .set_vm_kinds(proxy, kinds)
            .await
            .expect("the scheduler stores the VM kinds of the proxy");
    }

    pub async fn connect_added_worker(&self, worker: &str, proxy: &str, profile: Profile) {
        self.db
            .execute(&format!(
                "INSERT INTO proxy_added_workers \
                 (worker_id, proxy_worker_id, display_name, proxy_proof, added_at) \
                 VALUES ('{worker}', '{proxy}', 'VM {worker}', '{{}}'::jsonb, \
                         now() AT TIME ZONE 'UTC') \
                 ON CONFLICT DO NOTHING"
            ))
            .await;
        self.register_session_with_connection_facts(
            worker,
            profile,
            ProjectAccess::AllProjects,
            crate::ConnectionFacts {
                reclaims_jobs: true,
                protocol_version: NEWEST_PROTOCOL,
                worker_reconnect_timeout: Some(ADDED_WORKER_RECONNECT_TIMEOUT),
                proxy_worker_id: Some(proxy.to_owned()),
                manages_workers: false,
            },
        )
        .await;
    }

    pub async fn try_register_added_worker(
        &self,
        worker: &str,
        proxy: &str,
        profile: Profile,
    ) -> anyhow::Result<Registered> {
        self.scheduler
            .register_worker(
                worker,
                profile.caps,
                ProjectAccess::AllProjects,
                self.port_of(worker),
                crate::ConnectionFacts {
                    protocol_version: NEWEST_PROTOCOL,
                    proxy_worker_id: Some(proxy.to_owned()),
                    ..Default::default()
                },
                tokio::sync::mpsc::unbounded_channel().0,
            )
            .await
    }

    async fn register(
        &self,
        worker: &str,
        profile: Profile,
        project_access: ProjectAccess,
        reclaims_jobs: bool,
        protocol_version: u16,
    ) {
        self.register_session_with_connection_facts(
            worker,
            profile,
            project_access,
            crate::ConnectionFacts {
                reclaims_jobs,
                protocol_version,
                ..Default::default()
            },
        )
        .await;
    }

    async fn register_session_with_connection_facts(
        &self,
        worker: &str,
        profile: Profile,
        project_access: ProjectAccess,
        facts: crate::ConnectionFacts,
    ) {
        let port = self.port_of(worker);
        let (assignment_sender, assignment_receiver) = tokio::sync::mpsc::unbounded_channel();
        let registered = self
            .scheduler
            .register_worker(
                worker,
                profile.caps.clone(),
                project_access.clone(),
                port,
                facts.clone(),
                assignment_sender,
            )
            .await
            .expect("the worker registers");
        lock(&self.assignment_receivers).insert(worker.to_owned(), assignment_receiver);
        if let Some(hardware) = profile.hardware {
            self.scheduler
                .update_worker_capabilities(worker, hardware)
                .await;
        }
        if let Some(session) = lock(&self.sessions).get_mut(worker) {
            session.caps = profile.caps;
            session.project_access = project_access;
            session.connection_facts = facts;
            session.last_seen = registered.last_seen;
        }
        lock(&self.connected_workers).insert(worker.to_owned());
        lock(&self.connected_on_any_instance).insert(worker.to_owned());
    }

    fn port_of(
        &self,
        worker: &str,
    ) -> std::sync::Arc<dyn gradient_pool::session_port::SessionPort> {
        let mut sessions = lock(&self.sessions);
        let session = sessions.entry(worker.to_owned()).or_insert_with(|| {
            let (port, inbox) = new_port();
            Session {
                port,
                inbox,
                caps: Default::default(),
                project_access: ProjectAccess::no_project_access(),
                connection_facts: Default::default(),
                last_seen: Default::default(),
                jobs: HashMap::new(),
                sent_ready_jobs: HashMap::new(),
                work_totals: Vec::new(),
                withdrawn_waiting_job_reasons: Vec::new(),
                received_inputs_committed_messages: Vec::new(),
                saved_early_builds: Vec::new(),
                should_drop_inputs_committed: false,
            }
        });
        std::sync::Arc::clone(&session.port)
    }

    pub async fn capabilities(&self, worker: &str, profile: Profile) {
        self.scheduler
            .update_worker_capabilities(worker, profile.hardware.unwrap_or_default())
            .await;
    }

    pub async fn disconnect(&self, worker: &str) {
        self.scheduler.unregister_worker(worker).await;
        if let Some(session) = lock(&self.sessions).get_mut(worker) {
            session.jobs.clear();
        }
    }

    pub fn heartbeat(&self, worker: &str, at: NaiveDateTime) {
        if let Some(session) = lock(&self.sessions).get(worker) {
            session
                .last_seen
                .store(at.and_utc().timestamp_millis(), Ordering::Relaxed);
        }
    }

    pub async fn draining(&self, worker: &str) {
        self.scheduler.mark_worker_draining(worker).await;
    }

    pub async fn replace_authorization(
        &self,
        worker: &str,
        project_access: ProjectAccess,
        capabilities: GradientCapabilities,
    ) {
        self.scheduler
            .replace_worker_authorization(worker, project_access.clone(), capabilities.clone())
            .await;
        if let Some(session) = lock(&self.sessions).get_mut(worker) {
            session.project_access = project_access;
            session.caps = capabilities;
        }
    }

    pub async fn authorize(&self, worker: &str, projects: &[ProjectId]) {
        let capabilities = self.session_caps(worker);
        self.replace_authorization(worker, only_projects(projects), capabilities)
            .await;
    }

    pub async fn reauth_result(&self, worker: &str, projects: &[ProjectId]) {
        self.authorize(worker, projects).await;
    }

    pub async fn revoke(&self, worker: &str, projects: &[ProjectId]) {
        let remaining: Vec<ProjectId> = match self.session_project_access(worker) {
            ProjectAccess::OnlyListedProjects(granted) => granted
                .into_iter()
                .filter(|project| !projects.contains(project))
                .collect(),
            ProjectAccess::AllProjects => {
                panic!("connect {worker} with connect_for_projects before revoking projects")
            }
        };
        self.authorize(worker, &remaining).await;
    }

    fn session_caps(&self, worker: &str) -> GradientCapabilities {
        lock(&self.sessions)
            .get(worker)
            .unwrap_or_else(|| panic!("connect {worker} first"))
            .caps
            .clone()
    }

    fn session_project_access(&self, worker: &str) -> ProjectAccess {
        lock(&self.sessions)
            .get(worker)
            .unwrap_or_else(|| panic!("connect {worker} first"))
            .project_access
            .clone()
    }

    pub async fn request_reauth(&self, worker: &str) {
        self.scheduler.request_reauth(worker).await;
        self.wait_for_scheduler().await;
    }

    pub async fn wait_for_scheduler(&self) {
        self.scheduler
            .counts()
            .await
            .expect("the scheduler core counts");
    }

    pub async fn install_worker_local_store_bloom_filter(
        &self,
        worker: &str,
        present_store_path_hash_parts: &[&str],
    ) {
        let filter =
            WorkerStorePathBloomFilter::from_store_path_hash_parts(present_store_path_hash_parts);
        self.scheduler
            .set_worker_local_store_bloom_filter(worker, filter)
            .await;
    }

    pub async fn request_job(&self, worker: &str, kind: JobKind) -> Option<Assignment> {
        let used = self.assigned_job_count(worker, &kind).await;
        let claimed = self.job_limit(worker, kind.clone(), used + 1).await;
        self.scheduler.update_job_limit(worker, kind, 0).await;
        self.wait_for_scheduler().await;
        claimed.into_iter().next()
    }

    pub async fn limit_above_used_returns_none(&self, worker: &str, kind: JobKind) {
        let used = self.assigned_job_count(worker, &kind).await;
        let claimed = self.job_limit(worker, kind, used + 1).await;
        assert!(
            claimed.is_empty(),
            "{worker} can hold a free slot only with no job assignment, but {worker} received {:?}.",
            claimed.iter().map(|a| a.job_id()).collect::<Vec<_>>()
        );
    }

    async fn assigned_job_count(&self, worker: &str, kind: &JobKind) -> u32 {
        self.scheduler
            .call(|reply| SchedulerMsg::WorkerJobKindCount {
                worker: worker.to_owned(),
                kind: kind.clone(),
                reply,
            })
            .await
            .expect("the scheduler counts the worker's jobs")
    }

    pub async fn job_limit(&self, worker: &str, kind: JobKind, limit: u32) -> Vec<Assignment> {
        self.scheduler.update_job_limit(worker, kind, limit).await;
        self.wait_for_scheduler().await;
        self.claim_waiting_assignments(worker).await
    }

    pub async fn claim_waiting_assignments(&self, worker: &str) -> Vec<Assignment> {
        let mut claimed = Vec::new();
        loop {
            let picked = self.drain_picked_assignments(worker);
            if picked.is_empty() {
                return claimed;
            }
            claimed.extend(self.claim_picked_assignments(worker, picked).await);
        }
    }

    pub async fn next_assignment(&self, worker: &str) -> Assignment {
        self.wait_for_scheduler().await;
        loop {
            let message = lock(&self.assignment_receivers)
                .get_mut(worker)
                .and_then(|receiver| receiver.try_recv().ok())
                .unwrap_or_else(|| {
                    panic!(
                        "{worker} has no job assignment after the scheduler handled every earlier message"
                    )
                });
            if let Some(assignment) = self.apply_assignment_message(worker, message) {
                return assignment;
            }
        }
    }

    pub fn take_queued_scheduler_messages(&self, worker: &str) -> Vec<AssignmentMessage> {
        let mut receivers = lock(&self.assignment_receivers);
        let Some(receiver) = receivers.get_mut(worker) else {
            return Vec::new();
        };
        std::iter::from_fn(|| receiver.try_recv().ok()).collect()
    }

    pub fn drain_picked_assignments(&self, worker: &str) -> Vec<Assignment> {
        self.take_queued_scheduler_messages(worker)
            .into_iter()
            .filter_map(|message| self.apply_assignment_message(worker, message))
            .collect()
    }

    pub async fn process_queued_dispatch(&self, worker: &str) -> Vec<Assignment> {
        let mut claimed = Vec::new();
        let mut picked = Vec::new();
        for message in self.take_queued_scheduler_messages(worker) {
            match message {
                AssignmentMessage::JobAssignment(assignment) => picked.push(assignment),
                cancel @ AssignmentMessage::CancelUnstartedJob { .. } => {
                    claimed.extend(
                        self.claim_picked_assignments(worker, std::mem::take(&mut picked))
                            .await,
                    );
                    self.apply_assignment_message(worker, cancel);
                }
                saved @ AssignmentMessage::AssignmentsSaved(_) => {
                    self.apply_assignment_message(worker, saved);
                }
                AssignmentMessage::CancelJob { .. }
                | AssignmentMessage::RequestEarlyInputDownload(_)
                | AssignmentMessage::CancelEarlyInputDownloads => {}
            }
        }
        claimed.extend(self.claim_picked_assignments(worker, picked).await);
        claimed
    }

    fn apply_assignment_message(
        &self,
        worker: &str,
        message: AssignmentMessage,
    ) -> Option<Assignment> {
        match message {
            AssignmentMessage::JobAssignment(assignment) => Some(assignment),
            AssignmentMessage::CancelUnstartedJob { job_id, reason } => {
                self.forget(worker, &job_id);
                if let Some(session) = lock(&self.sessions).get_mut(worker) {
                    session.withdrawn_waiting_job_reasons.push((job_id, reason));
                }
                None
            }
            AssignmentMessage::AssignmentsSaved(saved) => {
                if let Some(session) = lock(&self.sessions).get_mut(worker) {
                    session
                        .saved_early_builds
                        .extend(saved.iter().map(|a| a.job_id().to_owned()));
                }
                None
            }
            AssignmentMessage::CancelJob { .. }
            | AssignmentMessage::RequestEarlyInputDownload(_)
            | AssignmentMessage::CancelEarlyInputDownloads => None,
        }
    }

    pub async fn claim_picked_assignments(
        &self,
        worker: &str,
        picked: Vec<Assignment>,
    ) -> Vec<Assignment> {
        let claimed = self
            .scheduler
            .claim_assignments_for_worker(worker, picked)
            .await;
        for assignment in &claimed {
            self.remember(
                worker,
                assignment.job_id(),
                assignment.assignment_id(),
                assignment.pending.clone(),
            );
            if let DispatchAction::EarlyAssignmentInputsCommitted {
                committed_input_paths,
            } = &assignment.assignment_kind
                && let Some(session) = lock(&self.sessions).get_mut(worker)
                && !std::mem::take(&mut session.should_drop_inputs_committed)
            {
                session
                    .received_inputs_committed_messages
                    .push(InputsCommitted {
                        job_id: assignment.job_id().to_owned(),
                        paths: committed_input_paths.clone(),
                    });
            }
        }
        self.wait_for_scheduler().await;
        claimed
    }

    pub async fn idle(&self, worker: &str, kind: JobKind) {
        let assignment = self.request_job(worker, kind).await;
        assert!(
            assignment.is_none(),
            "{worker} idles only while nothing is handed to it, got {:?}",
            assignment.map(|a| a.job_id().to_owned())
        );
    }

    fn remember(&self, worker: &str, key: &str, assignment_id: DispatchedJobId, job: PendingJob) {
        if let Some(session) = lock(&self.sessions).get_mut(worker) {
            session
                .jobs
                .insert(key.to_owned(), SessionJob { assignment_id, job });
        }
    }

    fn forget(&self, worker: &str, key: &str) -> Option<SessionJob> {
        lock(&self.sessions)
            .get_mut(worker)
            .and_then(|s| s.jobs.remove(key))
    }

    async fn owns_remembered(&self, worker: &str, key: &str) -> bool {
        let remembered = lock(&self.sessions)
            .get(worker)
            .and_then(|s| s.jobs.get(key))
            .map(|j| j.assignment_id);
        match remembered {
            Some(assignment) => self
                .scheduler
                .owns_dispatch(worker, key, assignment)
                .await
                .unwrap_or(false),
            None => false,
        }
    }

    pub async fn accept(&self, _worker: &str, key: &str) {
        self.scheduler.cluster_member_accepted(key, None).await;
    }

    pub async fn accept_at(&self, _worker: &str, key: &str, endpoint: &str) {
        self.scheduler
            .cluster_member_accepted(key, Some(endpoint.to_owned()))
            .await;
    }

    pub fn sent_to(&self, worker: &str) -> ReceivedSignals {
        ReceivedSignals(self.signals(worker))
    }

    pub async fn reject(&self, worker: &str, key: &str) -> bool {
        self.reject_pending_assignment(worker, key, false).await
    }

    pub async fn reject_over_limit(&self, worker: &str, key: &str) -> bool {
        self.reject_pending_assignment(worker, key, true).await
    }

    async fn reject_pending_assignment(
        &self,
        worker: &str,
        key: &str,
        job_limit_exceeded: bool,
    ) -> bool {
        if let Some(job) = self.forget(worker, key) {
            let cluster = self
                .open_assignment(key)
                .await
                .and_then(|row| row.cluster_attempt);
            match (&job.job, cluster) {
                (PendingJob::Compute(_), None) => {
                    self.scheduler
                        .requeue_unaccepted_assignments(worker, vec![key.to_owned()])
                        .await;
                }
                _ => aliases::abandon_row(&self.scheduler.db.worker_db, job.assignment_id).await,
            }
        }
        let member = self.scheduler.cluster_member_rejected(key).await;
        if !member {
            self.scheduler
                .job_rejected(worker, key, job_limit_exceeded)
                .await;
        }
        member
    }

    pub async fn take_cluster_assignment(&self, worker: &str, key: &str) -> ClusterAssignment {
        self.take_cluster_job(worker, key).await.0
    }

    pub async fn take_cluster_job(
        &self,
        worker: &str,
        key: &str,
    ) -> (ClusterAssignment, gradient_wire::types::Job) {
        let prepared = self
            .scheduler
            .cluster
            .prepared
            .take(key)
            .await
            .unwrap_or_else(|| panic!("no prepared cluster member {key}"));
        let assignment = &prepared.assignment;
        self.remember(
            worker,
            key,
            assignment.assignment_id(),
            assignment.pending.clone(),
        );
        let membership = ClusterAssignment {
            assignment_id: assignment.assignment_id(),
            attempt: prepared.membership.attempt.clone(),
            role: prepared.membership.role.clone(),
            index: prepared.membership.index,
            prepare_secs: aliases::prepare_secs(&prepared.membership),
        };
        (membership, assignment.job.clone())
    }

    pub async fn enter_stage(&self, worker: &str, key: &str, stage: BuildStage) {
        self.scheduler
            .enter_build_stage(worker, key, stage, Vec::new())
            .await;
        self.scheduler
            .counts()
            .await
            .expect("the scheduler handles the stage before the next step");
    }

    pub async fn report_building(&self, worker: &str, key: &str) {
        if !self.owns_remembered(worker, key).await {
            return;
        }
        self.scheduler
            .handle_build_status_update(build_id(key), worker)
            .await;
    }

    pub async fn report_build_output(
        &self,
        worker: &str,
        key: &str,
        outputs: Vec<BuildOutput>,
        substituted: bool,
        metrics: Option<BuildMetrics>,
    ) {
        if !self.owns_remembered(worker, key).await {
            return;
        }
        let _ = self
            .scheduler
            .handle_build_output(worker, key, outputs, metrics, substituted, false)
            .await;
    }

    pub async fn complete(
        &self,
        worker: &str,
        key: &str,
        assignment: DispatchedJobId,
        spans: Vec<JobPhaseSpan>,
        elapsed_ms: u64,
    ) {
        self.forget(worker, key);
        if !self
            .scheduler
            .owns_dispatch(worker, key, assignment)
            .await
            .unwrap_or(false)
        {
            return;
        }
        self.scheduler
            .release_worker_slot(worker, key, assignment, true)
            .await;
        let report = ReportedTimeline::received(spans, elapsed_ms);
        let _ = self
            .scheduler
            .handle_job_completed(worker, key, assignment, report)
            .await;
        self.wait_for_timelines().await;
    }

    pub async fn fail(
        &self,
        worker: &str,
        key: &str,
        assignment: DispatchedJobId,
        failure: Failure,
    ) {
        self.forget(worker, key);
        if !self
            .scheduler
            .owns_dispatch(worker, key, assignment)
            .await
            .unwrap_or(false)
            || self.scheduler.cluster_member_released(key).await
        {
            return;
        }
        self.scheduler
            .release_worker_slot(worker, key, assignment, false)
            .await;
        let _ = self
            .scheduler
            .handle_job_failed(
                worker,
                key,
                assignment,
                crate::cluster::Failure {
                    error: failure.error,
                    kind: failure.kind,
                    missing_paths: failure.missing_paths,
                },
                failure.metrics,
                ReportedTimeline::received(failure.spans, failure.elapsed_ms),
            )
            .await;
        self.wait_for_timelines().await;
    }

    pub async fn evalrun(&self, worker: &str, evaluation: EvaluationId) -> DispatchedJobId {
        if !lock(&self.connected_workers).contains(worker) {
            self.connect(worker, w_all()).await;
        }
        self.assign_queued_evals().await;
        let assignment = self
            .request_job(worker, JobKind::Flake)
            .await
            .unwrap_or_else(|| panic!("{worker} gets the eval job of {evaluation}"));
        assert_eq!(
            assignment.job_id(),
            eval_key(evaluation),
            "the evaluation run hands {worker} the earliest queued evaluation"
        );
        assignment.assignment_id()
    }

    pub async fn report_status(&self, worker: &str, key: &str, status: EvaluationStatus) {
        if !self.owns_remembered(worker, key).await {
            return;
        }
        self.scheduler
            .handle_eval_status_update(worker, key, status)
            .await
            .unwrap();
    }

    pub async fn advance_evaluation(&self, worker: &str, key: &str, to: EvaluationStatus) {
        for status in [
            EvaluationStatus::Fetching,
            EvaluationStatus::EvaluatingFlake,
            EvaluationStatus::EvaluatingDerivation,
        ] {
            self.report_status(worker, key, status).await;
            if status == to {
                return;
            }
        }
    }

    pub async fn report_flake_source(&self, worker: &str, key: &str, path: &str) {
        if !self.owns_remembered(worker, key).await {
            return;
        }
        self.scheduler
            .persist_fetch_result(worker, key, Some(path.to_owned()), false, Vec::new())
            .await
            .unwrap();
    }

    pub async fn report_eval_result(
        &self,
        worker: &str,
        key: &str,
        derivations: Vec<DiscoveredDerivation>,
    ) {
        if !self.owns_remembered(worker, key).await {
            return;
        }
        let mut uploaded = Vec::with_capacity(derivations.len());
        for reported in &derivations {
            uploaded.push(self.upload_drv(key, reported).await);
        }
        let _ = self
            .scheduler
            .handle_eval_result(worker, key, uploaded, Vec::new(), Vec::new())
            .await;
    }

    pub async fn upload_drv(
        &self,
        key: &str,
        reported: &DiscoveredDerivation,
    ) -> DiscoveredDerivation {
        match self.scheduler.active_or_held_job(key).await {
            Some(PendingJob::Eval(job)) => {
                self.upload_reported_derivation_as_evaluation_project_worker(
                    job.project_id,
                    reported,
                )
                .await
            }
            _ => reported.clone(),
        }
    }

    pub async fn eval_result(
        &self,
        key: &str,
        derivations: Vec<DiscoveredDerivation>,
    ) -> anyhow::Result<()> {
        let Some(PendingJob::Eval(job)) = self.scheduler.active_or_held_job(key).await else {
            anyhow::bail!("{key} is no active evaluation job");
        };
        let worker = self
            .open_assignment(key)
            .await
            .expect("a worker runs the active evaluation job")
            .worker_id;
        self.scheduler
            .handle_eval_result(&worker, key, derivations, Vec::new(), Vec::new())
            .await?;
        if self.evaluation(job.evaluation_id).await.status != EvaluationStatus::Failed {
            return Ok(());
        }
        let failure = self
            .messages(job.evaluation_id)
            .await
            .into_iter()
            .rfind(|message| {
                message.level == gradient_entity::evaluation_message::MessageLevel::Error
            })
            .map_or_else(|| "the evaluation failed".to_owned(), |m| m.message);
        Err(anyhow::anyhow!(failure))
    }

    pub async fn assert_report_eval_result_matches_seeded_derivations_and_row_count_unchanged(
        &self,
        worker: &str,
        key: &str,
        derivations: Vec<DiscoveredDerivation>,
    ) {
        let before = self.db.rows::<gradient_entity::derivation::Entity>().await;
        self.report_eval_result(worker, key, derivations).await;
        let after = self.db.rows::<gradient_entity::derivation::Entity>().await;
        assert_eq!(
            after.len(),
            before.len(),
            "Seeded derivations are the only rows in the report. New derivations get no row."
        );
    }

    pub async fn report_eval_message(
        &self,
        worker: &str,
        key: &str,
        level: EvalMessageLevel,
        source: &str,
        message: &str,
    ) {
        let _ = aliases::store_eval_message(
            &self.scheduler,
            worker,
            key,
            level,
            source.to_owned(),
            message.to_owned(),
        )
        .await;
    }

    pub async fn report_eval_stats(&self, worker: &str, key: &str, stats: EvalStatsReport) {
        if !self.owns_remembered(worker, key).await {
            return;
        }
        let _ = aliases::store_eval_stats(&self.scheduler, worker, key, stats).await;
    }

    pub async fn report_input_update_result(
        &self,
        worker: &str,
        key: &str,
        candidate_lock: &str,
        bumped: Vec<BumpedInputWire>,
    ) {
        if !self.owns_remembered(worker, key).await {
            return;
        }
        self.scheduler
            .persist_input_update_result(worker, key, candidate_lock.to_owned(), bumped)
            .await
            .unwrap();
    }

    pub async fn report_input_update_expansion(&self, worker: &str, key: &str, matched: &[&str]) {
        if !self.owns_remembered(worker, key).await {
            return;
        }
        self.scheduler
            .persist_input_update_expansion(
                worker,
                key,
                matched.iter().map(|m| (*m).to_owned()).collect(),
            )
            .await
            .unwrap();
    }

    pub async fn import_request(
        &self,
        worker: &str,
        key: &str,
        request_id: &str,
        paths: &[String],
    ) {
        let evaluation: EvaluationId = key
            .strip_prefix(EVAL_PREFIX)
            .and_then(|id| id.parse().ok())
            .unwrap_or_else(|| panic!("{key} is no eval job key"));
        if !self.owns_remembered(worker, key).await {
            return;
        }
        let _ = self
            .scheduler
            .handle_import_request(
                worker,
                key,
                evaluation,
                request_id.to_owned(),
                paths.to_vec(),
            )
            .await;
    }

    pub async fn input_request(&self, worker: &str, key: &str, request_id: &str, request: &str) {
        if !self.owns_remembered(worker, key).await {
            return;
        }
        let _ = self
            .scheduler
            .handle_input_request(worker, key, request_id.to_owned(), request.to_owned())
            .await;
    }

    pub async fn input_fetched(&self, worker: &str, fetch_id: &str, outcome: InputOutcome) {
        self.scheduler
            .handle_input_fetched(worker, fetch_id, outcome)
            .await;
    }

    pub async fn input_fetch_progress(
        &self,
        worker: &str,
        fetch_id: &str,
        bytes_done: u64,
        bytes_total: Option<u64>,
    ) {
        self.scheduler
            .handle_input_fetch_progress(worker, fetch_id, bytes_done, bytes_total)
            .await;
    }

    pub async fn respawn_core(&self) {
        self.stop_core().await;
        self.start_core().await;
    }

    pub async fn stop_core(&self) {
        let old = lock(&self.core).clone();
        old.stop_and_wait(None, None)
            .await
            .expect("the scheduler core stops");
    }

    pub async fn start_core(&self) {
        let new = self
            .scheduler
            .spawn_core(None)
            .await
            .expect("the scheduler core starts again");
        *lock(&self.core) = new;
    }

    pub async fn restart_server(&self) {
        self.stop_core().await;
        lock(&self.connected_workers).clear();
        self.startup_recovery().await;
        self.start_core().await;
    }

    pub async fn reclaim(&self, worker: &str, listed: &[DispatchedJobId]) -> Reclaimed {
        let reclaimed = self
            .scheduler
            .reclaim_assignments(worker, listed.to_vec())
            .await;
        for job in &reclaimed.reattached {
            self.remember(worker, &job.job_id, job.assignment_id, job.job.clone());
        }
        reclaimed
    }

    pub async fn reattach(&self, worker: &str, jobs: &[(&str, DispatchedJobId)]) {
        let mut active = Vec::new();
        for (key, assignment_id) in jobs {
            let job = match self.remembered(worker, key, *assignment_id) {
                Some(job) => job,
                None => self.job_of_row(key, *assignment_id).await,
            };
            self.remember(worker, key, *assignment_id, job.clone());
            active.push(Reattached::single((*key).to_owned(), *assignment_id, job));
        }
        let (caps, project_access, facts, port) = {
            let sessions = lock(&self.sessions);
            let session = sessions
                .get(worker)
                .unwrap_or_else(|| panic!("connect {worker} first"));
            (
                session.caps.clone(),
                session.project_access.clone(),
                session.connection_facts.clone(),
                std::sync::Arc::clone(&session.port),
            )
        };
        let (assignment_sender, assignment_receiver) = tokio::sync::mpsc::unbounded_channel();
        let registered = self
            .scheduler
            .reattach_worker(
                worker,
                caps,
                project_access,
                port,
                active,
                crate::ConnectionFacts {
                    reclaims_jobs: false,
                    protocol_version: NEWEST_PROTOCOL,
                    ..facts
                },
                assignment_sender,
            )
            .await
            .expect("the worker reattaches");
        lock(&self.assignment_receivers).insert(worker.to_owned(), assignment_receiver);
        if let Some(session) = lock(&self.sessions).get_mut(worker) {
            session.last_seen = registered.last_seen;
        }
    }

    fn remembered(
        &self,
        worker: &str,
        key: &str,
        assignment_id: DispatchedJobId,
    ) -> Option<PendingJob> {
        lock(&self.sessions)
            .get(worker)
            .and_then(|s| s.jobs.get(key))
            .filter(|j| j.assignment_id == assignment_id)
            .map(|j| j.job.clone())
    }

    async fn job_of_row(&self, key: &str, assignment_id: DispatchedJobId) -> PendingJob {
        let row = self
            .db
            .find::<dispatched_job::Entity>(assignment_id)
            .await
            .unwrap_or_else(|| panic!("no dispatched_job row {assignment_id}"));
        if let Some(id) = key.strip_prefix(BUILD_PREFIX) {
            let shared_build = id.parse().expect("a shared build id");
            let build = self
                .db
                .find::<gradient_entity::derivation_build::Entity>(shared_build)
                .await
                .expect("the shared build of the row");
            let mut job = test_jobs::build_job(row.evaluation_id, row.project, shared_build);
            job.derivation = build.derivation;
            assert_eq!(build_job_key(shared_build), key);
            return PendingJob::Compute(job);
        }
        let mut job = test_jobs::eval_job(row.project);
        job.evaluation_id = row.evaluation_id;
        job.task_id = row.task;
        PendingJob::Eval(job)
    }
}

fn build_id(key: &str) -> &str {
    key.strip_prefix(BUILD_PREFIX)
        .unwrap_or_else(|| panic!("{key} is no build job key"))
}

#[tokio::test]
async fn a_completed_job_event_returns_before_its_timeline_is_written() {
    use super::{A, A_OUT, B, B_OUT, CaseShapes, output_nar, span};
    use gradient_entity::build::BuildStatus;
    use gradient_wire::types::JobPhase;

    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(gradient_fixtures::shape::shape().two(e1)).await;
    case.connect("w1", w_all()).await;
    case.connect("w2", w_all()).await;
    case.admit_startable_moves().await;
    let first = case
        .request_job("w1", JobKind::Build)
        .await
        .expect("w1 gets a build");
    let second = case
        .request_job("w2", JobKind::Build)
        .await
        .expect("w2 gets a build");
    case.commit_nar(output_nar(A, A_OUT)).await;
    case.commit_nar(output_nar(B, B_OUT)).await;

    case.pause_timeline_writer().await;
    for (worker, assignment) in [("w1", &first), ("w2", &second)] {
        tokio::time::timeout(
            Duration::from_secs(5),
            case.complete(
                worker,
                assignment.job_id(),
                assignment.assignment_id(),
                vec![span(JobPhase::Build, 100, 900)],
                1_000,
            ),
        )
        .await
        .unwrap_or_else(|_| {
            panic!("the completion of {worker} returns while the writer is paused")
        });
    }
    assert_eq!(
        (case.sb(A).await.status, case.sb(B).await.status),
        (BuildStatus::Completed, BuildStatus::Completed),
        "both completions are applied before any timeline is written"
    );
    let elapsed = |rows: Vec<dispatched_job::Model>| -> Vec<Option<i64>> {
        rows.into_iter().map(|row| row.worker_elapsed_ms).collect()
    };
    assert_eq!(
        elapsed(case.assignments(first.job_id()).await),
        vec![None],
        "the paused writer has not written the first timeline"
    );

    case.resume_timeline_writer();
    case.wait_for_timelines().await;
    for assignment in [&first, &second] {
        assert_eq!(
            elapsed(case.assignments(assignment.job_id()).await),
            vec![Some(1_000)],
            "the timeline of {} is written after the writer resumes",
            assignment.job_id()
        );
    }
    case.check("after the writer resumes").await;
    case.finish().await;
}
