/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod abort;
mod aliases;
mod build_counter_repair;
mod case_layer;
mod claims;
mod clusters;
mod compile_cache;
mod control;
mod dependency_chains;
mod early_input_downloads;
mod estimates;
mod eval_queue;
mod evaluation_retry_scheduler_test_cases;
mod exec;
mod exec_cluster;
mod finished_builds;
mod imports;
mod inputs;
mod invariants;
mod outside;
mod probe;
mod readers;
mod rebuild_builder_by_cores_and_ram;
mod reports;
mod sbom;
mod scenarios;
mod scheduler_action_sequence_property_tests;
mod scoring;
mod session;
mod shapes;
mod short_entries;
mod storage_backlog;
mod throughput;
mod triggers;
mod workers;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gradient_db::DbContext;
use gradient_db::scheduling::job_timeline::QueuedJobTimeline;
use gradient_entity::build::BuildStatus;
use gradient_entity::derivation_build;
use gradient_entity::ids::DispatchedJobId;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::Shape;
use gradient_graph::build_dispatch_writer::BuildDispatchMsg;
use gradient_graph::writer::GraphMsg;
use gradient_graph::{Graph, testing};
use gradient_pool::session_port::{SessionPort, SessionSignal};
use gradient_pool::{EveryJobAllowed, ProjectAccess, WorkerJobPolicy};
use gradient_test_support::state::TestState;
use gradient_types::{BuildArgs, RuntimeConfig};
use gradient_util::shutdown::Shutdown;
use gradient_util::telemetry::MinuteStats;
use gradient_wire::types::{GradientCapabilities, JobKind};
use ractor::{Actor, ActorProcessingErr, ActorRef};
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use tempfile::NamedTempFile;
use tokio::sync::OwnedMutexGuard;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::Scheduler;
use crate::actor::SchedulerMsg;
use crate::jobs::{AssignmentMessage, PendingJob};
use crate::proxy_work_totals::ProxyWorkTotals;
use crate::test_jobs;
use invariants::{Observed, Rows};

pub(crate) use crate::cluster::SlotKind;
pub(crate) use outside::{CacheRequestCounts, GitRepo, UpstreamServer};
pub(crate) use readers::{Totals, UpstreamTally, planned_targets};
pub(crate) use session::{ClusterAssignment, Failure, failure};
pub(crate) use shapes::*;

const SETTLE_TIMEOUT: Duration = Duration::from_secs(60);
const SETTLE_POLL: Duration = Duration::from_millis(10);

pub(crate) struct SchedulerCase {
    pub db: Arc<TestDatabase>,
    pub ctx: DbContext,
    started_at: DateTime<Utc>,
    shutdown: Shutdown,
    pub scheduler: Arc<Scheduler>,
    pub graph: Arc<Graph>,
    writer: Mutex<ActorRef<GraphMsg>>,
    core: Mutex<ActorRef<SchedulerMsg>>,
    sessions: Mutex<HashMap<String, Session>>,
    connected_workers: Mutex<HashSet<String>>,
    connected_on_any_instance: Arc<Mutex<HashSet<String>>>,
    observed: Mutex<Observed>,
    held_for_reclaim: Mutex<HashSet<String>>,
    assignment_receivers: Mutex<HashMap<String, UnboundedReceiver<AssignmentMessage>>>,
    unstored_outputs: AtomicI64,
    secret: Arc<NamedTempFile>,
    probe: crate::probe::UpstreamProbe,
    timeline_writer_pause_guard:
        Mutex<Option<OwnedMutexGuard<UnboundedReceiver<QueuedJobTimeline>>>>,
}

struct Session {
    port: Arc<dyn SessionPort>,
    inbox: UnboundedReceiver<SessionSignal>,
    caps: GradientCapabilities,
    project_access: ProjectAccess,
    connection_facts: crate::ConnectionFacts,
    last_seen: Arc<AtomicI64>,
    jobs: HashMap<String, SessionJob>,
    sent_ready_jobs: HashMap<JobKind, u32>,
    work_totals: Vec<ProxyWorkTotals>,
    withdrawn_waiting_job_reasons: Vec<(String, String)>,
    received_inputs_committed_messages: Vec<InputsCommitted>,
    saved_early_builds: Vec<String>,
    should_drop_inputs_committed: bool,
}

#[derive(Debug)]
pub(crate) struct AssignJob {
    pub assignment_id: DispatchedJobId,
    pub job_id: String,
    pub uncommitted_input_paths: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct InputsCommitted {
    pub job_id: String,
    pub paths: Vec<String>,
}

#[derive(Clone)]
struct SessionJob {
    assignment_id: DispatchedJobId,
    job: PendingJob,
}

impl SchedulerCase {
    pub async fn start(shape: Shape) -> Self {
        Self::start_with(shape, |_| {}).await
    }

    pub async fn start_with(
        shape: Shape,
        config: impl FnOnce(&mut RuntimeConfig) + 'static,
    ) -> Self {
        let case = Self::start_seeded(shape, config).await;
        case.assert_drift("the seed").await;
        case
    }

    pub async fn start_with_job_policy(shape: Shape, job_policy: Arc<dyn WorkerJobPolicy>) -> Self {
        let case = Self::start_seeded_with(shape, |_| {}, job_policy, None).await;
        case.assert_drift("the seed").await;
        case
    }

    pub async fn start_with_store_path_mapping(
        shape: Shape,
        store_path_mapping: Arc<dyn gradient_types::StorePathMapping>,
    ) -> Self {
        let case = Self::start_seeded_with(
            shape,
            |_| {},
            Arc::new(EveryJobAllowed),
            Some(store_path_mapping),
        )
        .await;
        case.assert_drift("the seed").await;
        case
    }

    pub async fn start_then(shape: Shape, seed: impl AsyncFnOnce(&Self)) -> Self {
        Self::start_with_then(shape, |_| {}, seed).await
    }

    pub async fn start_with_then(
        shape: Shape,
        config: impl FnOnce(&mut RuntimeConfig) + 'static,
        seed: impl AsyncFnOnce(&Self),
    ) -> Self {
        let case = Self::start_seeded(shape, config).await;
        seed(&case).await;
        case.assert_drift("the seed").await;
        case
    }

    pub async fn start_with_unstored_outputs(shape: Shape, unstored: i64) -> Self {
        let case = Self::start_seeded(shape, |_| {}).await;
        case.set_unstored_outputs(unstored);
        case.assert_drift("the seed").await;
        case
    }

    pub fn set_unstored_outputs(&self, unstored: i64) {
        self.unstored_outputs.store(unstored, Ordering::SeqCst);
    }

    async fn assert_drift(&self, after: &str) {
        let unstored = self.unstored_outputs.load(Ordering::SeqCst);
        testing::assert_only_unstored_outputs(testing::drift(&self.ctx).await, unstored, after);
    }

    async fn start_seeded(shape: Shape, config: impl FnOnce(&mut RuntimeConfig) + 'static) -> Self {
        Self::start_seeded_with(shape, config, Arc::new(EveryJobAllowed), None).await
    }

    async fn start_seeded_with(
        shape: Shape,
        config: impl FnOnce(&mut RuntimeConfig) + 'static,
        job_policy: Arc<dyn WorkerJobPolicy>,
        store_path_mapping: Option<Arc<dyn gradient_types::StorePathMapping>>,
    ) -> Self {
        let started_at = Utc::now();
        let declared = shape.declared_statuses();
        let db = shape.into_database().await;
        let (secret, _) = testing::secret_file();
        let secret = Arc::new(secret);
        let graph = Graph::new();
        let instance = instance(
            &db,
            &graph,
            started_at,
            &secret,
            config,
            job_policy,
            store_path_mapping,
        );

        testing::settle_seed(&instance.ctx, &db, declared).await;
        enter_queued_builds(&instance.ctx, &db, None).await;

        Self::spawn(Arc::new(db), instance, graph, secret, Arc::default()).await
    }

    pub async fn second_instance(&self) -> SchedulerCase {
        let config = RuntimeConfig::clone(&self.ctx.config);
        let graph = Graph::new();
        let instance = instance(
            &self.db,
            &graph,
            Utc::now(),
            &self.secret,
            move |c| {
                *c = config;
            },
            Arc::clone(&self.scheduler.job_policy),
            Some(Arc::clone(&self.ctx.store_path_mapping)),
        );
        Self::spawn(
            Arc::clone(&self.db),
            instance,
            graph,
            Arc::clone(&self.secret),
            Arc::clone(&self.connected_on_any_instance),
        )
        .await
    }

    pub fn signing_key() -> String {
        let (secret, _) = testing::secret_file();
        testing::signing_key(&secret.path().to_string_lossy())
    }

    async fn spawn(
        db: Arc<TestDatabase>,
        instance: Instance,
        graph: Arc<Graph>,
        secret: Arc<NamedTempFile>,
        connected_on_any_instance: Arc<Mutex<HashSet<String>>>,
    ) -> Self {
        let Instance {
            ctx,
            started_at,
            shutdown,
            scheduler,
        } = instance;
        let writer = graph
            .spawn(ctx.clone(), None, None)
            .await
            .expect("the graph writer starts");
        let core = scheduler
            .spawn_core(None)
            .await
            .expect("the scheduler core starts");
        let observed = Mutex::new(Observed::of(&Rows::read(&db).await));
        let probe = crate::probe::UpstreamProbe::new(&ctx, &graph, &scheduler.upstream_query);

        Self {
            db,
            ctx,
            started_at,
            shutdown,
            scheduler,
            graph,
            writer: Mutex::new(writer),
            core: Mutex::new(core),
            sessions: Mutex::default(),
            connected_workers: Mutex::default(),
            connected_on_any_instance,
            observed,
            held_for_reclaim: Mutex::default(),
            assignment_receivers: Mutex::default(),
            unstored_outputs: AtomicI64::new(0),
            secret,
            probe,
            timeline_writer_pause_guard: Mutex::default(),
        }
    }

    pub async fn seed(&self, shape: Shape) {
        let declared = shape.declared_statuses();
        shape.insert_into(&self.db.connection()).await;
        testing::settle_seed(&self.ctx, &self.db, declared.clone()).await;
        enter_queued_builds(&self.ctx, &self.db, Some(declared)).await;
    }

    pub fn signals(&self, worker: &str) -> Vec<SessionSignal> {
        let mut sessions = lock(&self.sessions);
        let Some(session) = sessions.get_mut(worker) else {
            return Vec::new();
        };
        let mut signals = Vec::new();
        while let Ok(signal) = session.inbox.try_recv() {
            match signal {
                SessionSignal::SendJobDemand { kind, ready } => {
                    session.sent_ready_jobs.insert(kind, ready);
                }
                SessionSignal::WorkTotals {
                    queued,
                    running,
                    queued_by_job_size,
                } => {
                    session.work_totals.push(ProxyWorkTotals {
                        queued,
                        running,
                        queued_by_job_size,
                    });
                }
                other => signals.push(other),
            }
        }
        signals
    }

    pub fn job_demand(&self, worker: &str, kind: JobKind) -> u32 {
        self.signals(worker);
        lock(&self.sessions)
            .get(worker)
            .and_then(|session| session.sent_ready_jobs.get(&kind).copied())
            .unwrap_or_default()
    }

    pub async fn wait_for_work_totals(
        &self,
        proxy: &str,
        expected: impl Fn(&ProxyWorkTotals) -> bool,
    ) -> Vec<ProxyWorkTotals> {
        let received = || {
            self.signals(proxy);
            lock(&self.sessions)
                .get(proxy)
                .map(|session| session.work_totals.clone())
                .unwrap_or_default()
        };
        let arrived = tokio::time::timeout(SETTLE_TIMEOUT, async {
            while !received().last().is_some_and(&expected) {
                tokio::time::sleep(SETTLE_POLL).await;
            }
        })
        .await;
        assert!(
            arrived.is_ok(),
            "{proxy} received no matching work totals within {SETTLE_TIMEOUT:?}: {:?}",
            received()
        );
        received()
    }

    pub async fn last_abort_job(&self, worker: &str) -> Option<String> {
        self.last_abort_job_with_reason(worker)
            .await
            .map(|(job_id, _)| job_id)
    }

    pub async fn last_abort_job_with_reason(&self, worker: &str) -> Option<(String, String)> {
        self.withdrawn_waiting_jobs(worker)
            .await
            .into_iter()
            .chain(self.sent_to(worker).aborts_with_reasons())
            .last()
    }

    pub async fn withdrawn_waiting_jobs(&self, worker: &str) -> Vec<(String, String)> {
        self.scheduler
            .counts()
            .await
            .expect("the scheduler core counts");
        self.process_queued_dispatch(worker).await;
        lock(&self.sessions)
            .get_mut(worker)
            .map(|session| std::mem::take(&mut session.withdrawn_waiting_job_reasons))
            .unwrap_or_default()
    }

    pub fn take_saved_early_builds(&self, worker: &str) -> Vec<String> {
        lock(&self.sessions)
            .get_mut(worker)
            .map(|session| std::mem::take(&mut session.saved_early_builds))
            .unwrap_or_default()
    }

    pub async fn last_assign_job(&self, worker: &str) -> AssignJob {
        self.scheduler
            .counts()
            .await
            .expect("the scheduler core counts");
        let last = self
            .process_queued_dispatch(worker)
            .await
            .pop()
            .unwrap_or_else(|| panic!("{worker} received no job assignment"));
        AssignJob {
            assignment_id: last.assignment_id(),
            job_id: last.job_id().to_owned(),
            uncommitted_input_paths: last.uncommitted_input_paths().to_vec(),
        }
    }

    pub async fn dispatched_jobs_of(
        &self,
        path: &str,
    ) -> Vec<gradient_entity::dispatched_job::Model> {
        self.assignments(&self.key(path).await).await
    }

    pub async fn job_waits_for_input_commit(&self, worker: &str, job_id: &str) -> Option<bool> {
        let (worker, job_id) = (worker.to_owned(), job_id.to_owned());
        self.scheduler
            .call(|reply| SchedulerMsg::JobWaitsForInputCommit {
                worker,
                job_id,
                reply,
            })
            .await
            .expect("the scheduler core reads the worker's job")
    }

    pub async fn last_inputs_committed(&self, worker: &str) -> Option<InputsCommitted> {
        self.scheduler
            .counts()
            .await
            .expect("the scheduler core counts");
        self.process_queued_dispatch(worker).await;
        lock(&self.sessions)
            .get_mut(worker)
            .and_then(|session| session.received_inputs_committed_messages.pop())
    }

    pub async fn pool_reserved_cores(&self, worker: &str) -> u32 {
        let worker = worker.to_owned();
        self.scheduler
            .call(|reply| SchedulerMsg::GetReservedMillicores { worker, reply })
            .await
            .expect("the scheduler core reads the reserved cores")
            .div_ceil(1000)
    }

    pub async fn fill_cores(&self, worker: &str) {
        let worker = worker.to_owned();
        self.scheduler
            .call(|reply| SchedulerMsg::ReserveAllCores { worker, reply })
            .await
            .expect("the scheduler core reserves every core");
    }

    pub fn drop_next_inputs_committed(&self, worker: &str) {
        lock(&self.sessions)
            .get_mut(worker)
            .unwrap_or_else(|| panic!("{worker} has no session"))
            .should_drop_inputs_committed = true;
    }

    fn workers_of_other_instances(&self) -> HashSet<String> {
        let own = lock(&self.connected_workers).clone();
        lock(&self.connected_on_any_instance)
            .iter()
            .filter(|worker| !own.contains(*worker))
            .cloned()
            .collect()
    }

    pub async fn pause_timeline_writer(&self) {
        let receiver = Arc::clone(&self.scheduler.timeline_batch_writer.receiver);
        let guard = receiver.lock_owned().await;
        *lock(&self.timeline_writer_pause_guard) = Some(guard);
    }

    pub fn resume_timeline_writer(&self) {
        lock(&self.timeline_writer_pause_guard).take();
    }

    pub async fn wait_for_timelines(&self) {
        if lock(&self.timeline_writer_pause_guard).is_some() {
            return;
        }
        let receiver = &self.scheduler.timeline_batch_writer.receiver;
        while !receiver.lock().await.is_empty() {
            tokio::task::yield_now().await;
        }
    }

    pub async fn settled(&self) {
        let shutdown = &self.shutdown;
        let drained = tokio::time::timeout(SETTLE_TIMEOUT, async {
            while shutdown.pending() > 0 {
                tokio::time::sleep(SETTLE_POLL).await;
            }
        })
        .await;
        assert!(
            drained.is_ok(),
            "detached tasks still running after {SETTLE_TIMEOUT:?}: {}",
            shutdown.pending()
        );
    }

    pub async fn check(&self, after: &str) {
        self.check_rows(after).await;
        self.check_core(after).await;
    }

    async fn check_rows(&self, after: &str) {
        self.settled().await;
        self.assert_drift(after).await;

        let rows = Rows::read(&self.db).await;
        rows.assert_invariants(after, &self.held_for_reclaim().await);
        lock(&self.observed).advance(&rows, after);
        let connected = lock(&self.connected_workers).clone();
        rows.s7_open_dispatches_record_worker_connection(
            &connected,
            self.started_at.naive_utc(),
            after,
        );
    }

    async fn held_for_reclaim(&self) -> HashSet<String> {
        match self
            .scheduler
            .call(|reply| SchedulerMsg::TrackedKeys { reply })
            .await
        {
            Ok(tracked) => {
                let held: HashSet<String> = tracked.awaiting_reclaim.into_iter().collect();
                lock(&self.held_for_reclaim).clone_from(&held);
                held
            }
            Err(_) => lock(&self.held_for_reclaim).clone(),
        }
    }

    async fn check_core(&self, after: &str) {
        self.settled().await;
        let tracked = self
            .scheduler
            .call(|reply| SchedulerMsg::TrackedKeys { reply })
            .await
            .expect("the scheduler core lists its job keys");
        invariants::s11_a_single_job_list_per_key(&tracked, after);

        let rows = Rows::read(&self.db).await;
        rows.s8_open_builds_within_slots(
            &self
                .scheduler
                .board_workers()
                .await
                .expect("the scheduler core lists workers"),
            after,
        );
        rows.s12_no_open_job_pending(&self.scheduler, &self.workers_of_other_instances(), after)
            .await;
    }

    pub async fn kill_graph_writer_actor(&self) {
        let writer = lock(&self.writer).clone();
        writer
            .kill_and_wait(None)
            .await
            .expect("The test killed the graph writer.");
    }

    pub async fn start_graph_writer_after_kill(&self) {
        let writer = self
            .graph
            .spawn(self.ctx.clone(), None, None)
            .await
            .expect("Graph writers start again.");
        *lock(&self.writer) = writer;
    }

    pub async fn finish(self) {
        self.check_core("the last step").await;
        let core = lock(&self.core).clone();
        core.stop_and_wait(None, None)
            .await
            .expect("the scheduler core stops");
        let writer = lock(&self.writer).clone();
        writer
            .stop_and_wait(None, None)
            .await
            .expect("the graph writer stops");
        self.check_rows("the last step").await;

        let Self {
            db,
            ctx,
            scheduler,
            graph,
            probe,
            ..
        } = self;
        drop((ctx, scheduler, graph, probe));
        drop_database_if_last(db).await;
    }

    pub async fn stop_actors_and_delete_test_database_without_final_checks(self) {
        let core = lock(&self.core).clone();
        let _ = tokio::time::timeout(SETTLE_TIMEOUT, core.stop_and_wait(None, None)).await;
        let writer = lock(&self.writer).clone();
        let _ = tokio::time::timeout(SETTLE_TIMEOUT, writer.stop_and_wait(None, None)).await;

        let Self {
            db,
            ctx,
            scheduler,
            graph,
            probe,
            ..
        } = self;
        drop((ctx, scheduler, graph, probe));
        drop_database_if_last(db).await;
    }

    pub async fn admit_and_record_order(
        &self,
        after_first_enqueue_many: impl FnOnce(&Scheduler) -> Recorded + Send + 'static,
    ) -> (Vec<Recorded>, Recorded) {
        let log = RecordedLog::default();
        let kick = Arc::new(Mutex::new(None));
        let core = lock(&self.core).clone();
        let build_dispatch_writer = self
            .graph
            .build_dispatch_writer()
            .expect("the graph writer started the build dispatch writer");
        let (core_forwarder, _) = Actor::spawn(
            None,
            RecordingForwarder,
            SchedulerMessageForwarder {
                core: core.clone(),
                log: Arc::clone(&log),
                scheduler: Arc::clone(&self.scheduler),
                after_first_enqueue_many: Some(Box::new(after_first_enqueue_many)),
                kick: Arc::clone(&kick),
            },
        )
        .await
        .expect("the recording forwarder in front of the scheduler core starts");
        let (writer_forwarder, _) = Actor::spawn(
            None,
            ReadyStampRecordingForwarder,
            (build_dispatch_writer.clone(), Arc::clone(&log)),
        )
        .await
        .expect("Start the recording forwarder in front of the build dispatch writer.");
        self.scheduler
            .core
            .send_replace(Some(core_forwarder.clone()));
        self.graph
            .replace_build_dispatch_writer(writer_forwarder.clone());

        self.admit_startable_moves().await;

        self.scheduler.core.send_replace(Some(core));
        self.graph
            .replace_build_dispatch_writer(build_dispatch_writer);
        for drained in [
            core_forwarder.drain_and_wait(None).await,
            writer_forwarder.drain_and_wait(None).await,
        ] {
            drained.expect("the recording forwarders forward their last messages and stop");
        }
        let events = std::mem::take(&mut *lock(&log));
        let kick = lock(&kick)
            .take()
            .expect("the admit pass sent no EnqueueMany message");
        (events, kick)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "The test can count rows with SQL outside the entity set."
    )]
    pub async fn count(&self, sql: &str) -> i64 {
        self.db
            .connection()
            .query_one_raw(Statement::from_string(DbBackend::Postgres, sql))
            .await
            .ok()
            .flatten()
            .and_then(|row| row.try_get_by_index::<i64>(0).ok())
            .expect("The count query can return one integer.")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recorded {
    Ready(usize),
    EnqueueMany(usize),
    Message(&'static str),
}

type RecordedLog = Arc<Mutex<Vec<Recorded>>>;
type AfterFirstEnqueueManyCallback = Box<dyn FnOnce(&Scheduler) -> Recorded + Send>;

pub(crate) fn position(events: &[Recorded], event: &Recorded) -> usize {
    events
        .iter()
        .position(|recorded| recorded == event)
        .unwrap_or_else(|| panic!("{event:?} is not among {events:?}"))
}

pub(crate) fn position_of_last_enqueue_many(events: &[Recorded]) -> usize {
    events
        .iter()
        .rposition(|recorded| matches!(recorded, Recorded::EnqueueMany(_)))
        .expect("The recorded events contain no EnqueueMany message.")
}

struct RecordingForwarder;

struct SchedulerMessageForwarder {
    core: ActorRef<SchedulerMsg>,
    log: RecordedLog,
    scheduler: Arc<Scheduler>,
    after_first_enqueue_many: Option<AfterFirstEnqueueManyCallback>,
    kick: Arc<Mutex<Option<Recorded>>>,
}

impl Actor for RecordingForwarder {
    type Msg = SchedulerMsg;
    type State = SchedulerMessageForwarder;
    type Arguments = SchedulerMessageForwarder;

    async fn pre_start(
        &self,
        _: ActorRef<SchedulerMsg>,
        forwarder: SchedulerMessageForwarder,
    ) -> Result<SchedulerMessageForwarder, ActorProcessingErr> {
        Ok(forwarder)
    }

    async fn handle(
        &self,
        _: ActorRef<SchedulerMsg>,
        msg: SchedulerMsg,
        forwarder: &mut SchedulerMessageForwarder,
    ) -> Result<(), ActorProcessingErr> {
        let event = match &msg {
            SchedulerMsg::EnqueueMany { entries, .. } => Recorded::EnqueueMany(entries.len()),
            other => Recorded::Message(other.variant_name()),
        };
        lock(&forwarder.log).push(event);
        if matches!(event, Recorded::EnqueueMany(_))
            && let Some(after_first_enqueue_many) = forwarder.after_first_enqueue_many.take()
        {
            *lock(&forwarder.kick) = Some(after_first_enqueue_many(&forwarder.scheduler));
        }
        forwarder
            .core
            .send_message(msg)
            .map_err(|_| ActorProcessingErr::from("the scheduler core stopped"))
    }
}

struct ReadyStampRecordingForwarder;

impl Actor for ReadyStampRecordingForwarder {
    type Msg = BuildDispatchMsg;
    type State = (ActorRef<BuildDispatchMsg>, RecordedLog);
    type Arguments = (ActorRef<BuildDispatchMsg>, RecordedLog);

    async fn pre_start(
        &self,
        _: ActorRef<BuildDispatchMsg>,
        forwarder: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(forwarder)
    }

    async fn handle(
        &self,
        _: ActorRef<BuildDispatchMsg>,
        msg: BuildDispatchMsg,
        (writer, log): &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if let BuildDispatchMsg::MarkReadyBuilds { shared_builds, .. } = &msg {
            lock(log).push(Recorded::Ready(shared_builds.len()));
        }
        writer
            .send_message(msg)
            .map_err(|_| ActorProcessingErr::from("the build dispatch writer stopped"))
    }
}

struct Instance {
    ctx: DbContext,
    started_at: DateTime<Utc>,
    shutdown: Shutdown,
    scheduler: Arc<Scheduler>,
}

fn instance(
    db: &TestDatabase,
    graph: &Arc<Graph>,
    started_at: DateTime<Utc>,
    secret: &NamedTempFile,
    config: impl FnOnce(&mut RuntimeConfig) + 'static,
    job_policy: Arc<dyn WorkerJobPolicy>,
    store_path_mapping: Option<Arc<dyn gradient_types::StorePathMapping>>,
) -> Instance {
    let crypt_file = secret.path().to_string_lossy().into_owned();
    let mut state = TestState::new()
        .worker_db(db.connection())
        .web_db(db.connection())
        .cache_db(db.connection())
        .cli(|cli| {
            cli.secrets.crypt_file = crypt_file;
            cli.build = BuildArgs::default();
        })
        .graph(Arc::clone(graph))
        .started_at(started_at)
        .config(config)
        .worker_job_policy(job_policy);
    if let Some(mapping) = store_path_mapping {
        state = state.store_path_mapping(mapping);
    }
    let state = state.build();

    Instance {
        ctx: state.db(),
        started_at: state.started_at,
        shutdown: state.shutdown.clone(),
        scheduler: Arc::new(Scheduler {
            minute_stats: Box::leak(Box::new(MinuteStats::default())),
            ..Scheduler::new(state)
        }),
    }
}

async fn enter_queued_builds(
    ctx: &DbContext,
    db: &TestDatabase,
    declared: Option<Vec<(String, BuildStatus)>>,
) {
    let only = match declared {
        Some(declared) => {
            let mut ids = HashSet::new();
            for (path, _) in declared {
                ids.insert(db.id_of(&path).await);
            }
            Some(ids)
        }
        None => None,
    };
    let queued = db
        .rows::<derivation_build::Entity>()
        .await
        .into_iter()
        .filter(|build| build.status == BuildStatus::Queued)
        .map(|build| build.derivation)
        .filter(|derivation| only.as_ref().is_none_or(|ids| ids.contains(derivation)));
    ctx.memory.startable_set.enter(queued);
}

async fn drop_database_if_last(db: Arc<TestDatabase>) {
    if let Ok(db) = Arc::try_unwrap(db) {
        db.finish().await;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn new_port() -> (Arc<dyn SessionPort>, UnboundedReceiver<SessionSignal>) {
    test_jobs::port()
}

pub(crate) fn count_of(stats: &MinuteStats, metric: &str, label: &str) -> u64 {
    stats
        .snapshot()
        .into_iter()
        .filter(|(key, _)| key.metric == metric && key.label == label)
        .map(|(_, agg)| agg.count as u64)
        .sum()
}
