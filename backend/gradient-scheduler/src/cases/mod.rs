/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod abort;
mod aliases;
mod case_layer;
mod claims;
mod clusters;
mod control;
mod estimates;
mod eval_queue;
mod evaluation_retry_scheduler_test_cases;
mod exec;
mod exec_cluster;
mod imports;
mod inputs;
mod invariants;
mod outside;
mod probe;
mod readers;
mod reports;
mod scenarios;
mod scheduler_action_sequence_property_tests;
mod scoring;
mod session;
mod shapes;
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
use gradient_entity::build::BuildStatus;
use gradient_entity::derivation_build;
use gradient_entity::ids::DispatchedJobId;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::Shape;
use gradient_graph::writer::GraphMsg;
use gradient_graph::{Graph, testing};
use gradient_pool::session_port::{SessionPort, SessionSignal};
use gradient_pool::{EveryJobAllowed, ProjectAccess, WorkerJobPolicy};
use gradient_test_support::state::TestState;
use gradient_types::{BuildArgs, RuntimeConfig};
use gradient_util::shutdown::Shutdown;
use gradient_util::telemetry::MinuteStats;
use gradient_wire::types::{GradientCapabilities, JobKind};
use ractor::ActorRef;
use tempfile::NamedTempFile;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::Scheduler;
use crate::actor::SchedulerMsg;
use crate::jobs::PendingJob;
use crate::test_jobs;
use invariants::{Observed, Rows};

pub(crate) use crate::cluster::SlotKind;
pub(crate) use outside::{GitRepo, UpstreamServer};
pub(crate) use readers::{Totals, UpstreamTally, planned_targets};
pub(crate) use session::{ClusterAssignment, Failure, failure};
pub(crate) use shapes::*;

const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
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
    assignment_receivers: Mutex<HashMap<String, UnboundedReceiver<crate::jobs::Assignment>>>,
    unstored_outputs: AtomicI64,
    secret: Arc<NamedTempFile>,
    probe: crate::probe::UpstreamProbe,
}

struct Session {
    port: Arc<dyn SessionPort>,
    inbox: UnboundedReceiver<SessionSignal>,
    caps: GradientCapabilities,
    project_access: ProjectAccess,
    last_seen: Arc<AtomicI64>,
    jobs: HashMap<String, SessionJob>,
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
        let case = Self::start_seeded_with(shape, |_| {}, job_policy).await;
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
        Self::start_seeded_with(shape, config, Arc::new(EveryJobAllowed)).await
    }

    async fn start_seeded_with(
        shape: Shape,
        config: impl FnOnce(&mut RuntimeConfig) + 'static,
        job_policy: Arc<dyn WorkerJobPolicy>,
    ) -> Self {
        let started_at = Utc::now();
        let declared = shape.declared_statuses();
        let db = shape.into_database().await;
        let (secret, _) = testing::secret_file();
        let secret = Arc::new(secret);
        let graph = Graph::new();
        let instance = instance(&db, &graph, started_at, &secret, config, job_policy);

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
        std::iter::from_fn(|| session.inbox.try_recv().ok()).collect()
    }

    fn workers_of_other_instances(&self) -> HashSet<String> {
        let own = lock(&self.connected_workers).clone();
        lock(&self.connected_on_any_instance)
            .iter()
            .filter(|worker| !own.contains(*worker))
            .cloned()
            .collect()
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
) -> Instance {
    let crypt_file = secret.path().to_string_lossy().into_owned();
    let state = TestState::new()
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
        .worker_job_policy(job_policy)
        .build();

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

pub(crate) fn remove_jobs_available_for_requested_kinds_signals(
    signals: Vec<SessionSignal>,
) -> Vec<SessionSignal> {
    signals
        .into_iter()
        .filter(|signal| !matches!(signal, SessionSignal::JobsAvailableForRequestedKinds { .. }))
        .collect()
}

pub(crate) fn jobs_available_signal_for_one_kind(kind: JobKind) -> SessionSignal {
    SessionSignal::JobsAvailableForRequestedKinds {
        requested_job_kinds_with_new_work: vec![kind],
    }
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
