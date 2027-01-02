/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ractor::{
    Actor, ActorCell, ActorId, ActorProcessingErr, ActorRef, RpcReplyPort, SpawnErr,
    SupervisionEvent,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{info, warn};

use crate::error_cause_chain_formatting::error_chain;

pub type PassError = Box<dyn std::error::Error + Send + Sync + 'static>;
pub type PassFuture = Pin<Box<dyn Future<Output = Result<(), PassError>> + Send>>;
pub type PassFn = Arc<dyn Fn(PassRunReason) -> PassFuture + Send + Sync>;
pub type SpawnFuture = Pin<Box<dyn Future<Output = Result<ActorCell, SpawnErr>> + Send>>;
pub type SpawnFn = Arc<dyn Fn(ChildCtx) -> SpawnFuture + Send + Sync>;

const BACKOFF_BASE: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
const HEALTHY_RESET: Duration = Duration::from_secs(300);
pub const GRACEFUL_SERVER_SHUTDOWN_TIME_BUDGET: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Default)]
pub struct SharedServerShutdownDeadline(Arc<OnceLock<tokio::time::Instant>>);

impl SharedServerShutdownDeadline {
    pub fn set_deadline_to_now_plus_budget_if_unset_and_return_deadline(
        &self,
        budget: Duration,
    ) -> tokio::time::Instant {
        *self.0.get_or_init(|| tokio::time::Instant::now() + budget)
    }

    pub fn deadline_or_start_with_default_shutdown_budget(&self) -> tokio::time::Instant {
        self.set_deadline_to_now_plus_budget_if_unset_and_return_deadline(
            GRACEFUL_SERVER_SHUTDOWN_TIME_BUDGET,
        )
    }
}

/// A `wake` is starting the next pass at once instead of at the end of the period. A wake arriving
/// during a pass is starting another one right after it.
#[derive(Clone)]
pub struct PeriodicSpec {
    pub(crate) name: &'static str,
    pub(crate) period: Duration,
    pub(crate) budget: Duration,
    pub(crate) run: PassFn,
    pub(crate) wake: Option<Arc<Notify>>,
    pub(crate) run_at_start: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassRunReason {
    Start,
    Timer,
    Wake,
}

pub trait Pass: Send + Sync + 'static {
    const NAME: &'static str;
    const BUDGET: Duration;
    const RUN_AT_START: bool = false;

    fn period(&self) -> Duration;

    fn wake(&self) -> Option<Arc<Notify>> {
        None
    }

    fn run(&self) -> impl Future<Output = Result<(), PassError>> + Send;

    fn run_with_reason(
        &self,
        _reason: PassRunReason,
    ) -> impl Future<Output = Result<(), PassError>> + Send {
        self.run()
    }
}

#[derive(Clone)]
pub enum ChildSpec {
    Periodic(PeriodicSpec),
    /// `stop_last` children are stopped after every sibling. Late callers can still find them.
    Custom {
        name: &'static str,
        spawn: SpawnFn,
        stop_last: bool,
    },
    Supervisor {
        name: &'static str,
        children: Vec<ChildSpec>,
    },
}

impl ChildSpec {
    pub fn pass<P: Pass>(pass: P) -> Self {
        let pass = Arc::new(pass);
        Self::Periodic(PeriodicSpec {
            name: P::NAME,
            period: pass.period(),
            budget: P::BUDGET,
            wake: pass.wake(),
            run_at_start: P::RUN_AT_START,
            run: Arc::new(move |reason| {
                let pass = Arc::clone(&pass);
                Box::pin(async move { pass.run_with_reason(reason).await })
            }),
        })
    }

    pub fn supervisor(name: &'static str, children: Vec<ChildSpec>) -> Self {
        Self::Supervisor { name, children }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Periodic(p) => p.name,
            Self::Custom { name, .. } => name,
            Self::Supervisor { name, .. } => name,
        }
    }
}

#[derive(Clone)]
pub struct ChildCtx {
    pub parent: ActorCell,
    pub health: Arc<SupervisorHealth>,
    pub cancel: CancellationToken,
}

#[derive(Clone, Debug, Default)]
pub struct LoopHealth {
    pub restarts: u32,
    pub pass_errors: u64,
    pub pass_timeouts: u64,
    pub last_ok_at: Option<Instant>,
    pub last_error: Option<String>,
}

#[derive(Default)]
pub struct SupervisorHealth {
    loops: Mutex<HashMap<&'static str, LoopHealth>>,
}

impl SupervisorHealth {
    pub fn register(&self, name: &'static str) {
        self.with(name, |_| {});
    }

    pub fn with(&self, name: &'static str, f: impl FnOnce(&mut LoopHealth)) {
        let mut map = self.loops.lock().unwrap_or_else(|e| e.into_inner());
        f(map.entry(name).or_default());
    }

    pub fn snapshot(&self) -> Vec<(&'static str, LoopHealth)> {
        let map = self.loops.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<_> = map.iter().map(|(k, v)| (*k, v.clone())).collect();
        rows.sort_by_key(|(k, _)| *k);
        rows
    }

    pub fn get(&self, name: &str) -> LoopHealth {
        let map = self.loops.lock().unwrap_or_else(|e| e.into_inner());
        map.get(name).cloned().unwrap_or_default()
    }
}

pub async fn run_pass(
    name: &'static str,
    budget: Duration,
    cancel: &CancellationToken,
    health: &SupervisorHealth,
    pass: PassFuture,
) -> bool {
    let started = Instant::now();
    let outcome = tokio::select! {
        _ = cancel.cancelled() => return false,
        r = tokio::time::timeout(budget, pass) => r,
    };
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match outcome {
        Ok(Ok(())) => health.with(name, |h| h.last_ok_at = Some(Instant::now())),
        Ok(Err(e)) => {
            let error = error_chain(&*e);
            warn!(loop_name = name, elapsed_ms, %error, "pass failed");
            health.with(name, |h| {
                h.pass_errors += 1;
                h.last_error = Some(error);
            });
        }
        Err(_) => {
            warn!(
                loop_name = name,
                elapsed_ms, "pass exceeded its budget and was cancelled"
            );
            health.with(name, |h| h.pass_timeouts += 1);
        }
    }
    true
}

async fn wait_for_turn(spec: &PeriodicSpec, cancel: &CancellationToken) -> Option<PassRunReason> {
    let woken = async {
        match &spec.wake {
            Some(wake) => wake.notified().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = cancel.cancelled() => None,
        _ = tokio::time::sleep(spec.period) => Some(PassRunReason::Timer),
        _ = woken => Some(PassRunReason::Wake),
    }
}

pub struct Periodic;

pub enum PeriodicMsg {
    Wait,
    Tick(PassRunReason),
}

pub struct PeriodicArgs {
    pub spec: PeriodicSpec,
    pub ctx: ChildCtx,
}

impl Actor for Periodic {
    type Msg = PeriodicMsg;
    type State = PeriodicArgs;
    type Arguments = PeriodicArgs;

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let first = if args.spec.run_at_start {
            PeriodicMsg::Tick(PassRunReason::Start)
        } else {
            PeriodicMsg::Wait
        };
        let _ = myself.send_message(first);
        Ok(args)
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let spec = &state.spec;
        let next = match msg {
            PeriodicMsg::Wait => wait_for_turn(spec, &state.ctx.cancel)
                .await
                .map(PeriodicMsg::Tick),
            PeriodicMsg::Tick(reason) => run_pass(
                spec.name,
                spec.budget,
                &state.ctx.cancel,
                &state.ctx.health,
                (spec.run)(reason),
            )
            .await
            .then_some(PeriodicMsg::Wait),
        };
        match next {
            Some(next) => {
                let _ = myself.send_message(next);
            }
            None => myself.stop(Some("shutdown".into())),
        }
        Ok(())
    }
}

pub struct Root;

pub enum RootMsg {
    Add(ChildSpec, RpcReplyPort<Result<(), String>>),
    Respawn(&'static str),
}

pub struct RootArgs {
    pub children: Vec<ChildSpec>,
    pub health: Arc<SupervisorHealth>,
    pub cancel: CancellationToken,
    pub deadline: SharedServerShutdownDeadline,
}

pub struct RootState {
    args: RootArgs,
    live: HashMap<ActorId, &'static str>,
    stop_last: HashSet<ActorId>,
    failures: HashMap<&'static str, (u32, Instant)>,
}

impl RootState {
    fn spec(&self, name: &str) -> Option<ChildSpec> {
        self.args
            .children
            .iter()
            .find(|c| c.name() == name)
            .cloned()
    }

    fn backoff(&mut self, name: &'static str) -> Duration {
        let now = Instant::now();
        let entry = self.failures.entry(name).or_insert((0, now));
        if now.duration_since(entry.1) > HEALTHY_RESET {
            entry.0 = 0;
        }
        let delay = BACKOFF_BASE
            .saturating_mul(1u32 << entry.0.min(6))
            .min(BACKOFF_MAX);
        *entry = (entry.0.saturating_add(1), now);
        delay
    }

    fn respawn_after_failure(
        &mut self,
        myself: &ActorRef<RootMsg>,
        name: &'static str,
        reason: String,
    ) {
        let delay = self.backoff(name);
        warn!(loop_name = name, %reason, restart_in_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX), "supervised loop died; restarting");
        self.args.health.with(name, |h| {
            h.restarts += 1;
            h.last_error = Some(reason);
        });
        myself.send_after(delay, move || RootMsg::Respawn(name));
    }
}

async fn spawn_child(
    myself: &ActorRef<RootMsg>,
    spec: &ChildSpec,
    state: &mut RootState,
) -> Result<(), SpawnErr> {
    let ctx = ChildCtx {
        parent: myself.get_cell(),
        health: Arc::clone(&state.args.health),
        cancel: state.args.cancel.clone(),
    };
    let cell = match spec {
        ChildSpec::Periodic(p) => {
            let args = PeriodicArgs {
                spec: p.clone(),
                ctx: ctx.clone(),
            };
            let (child, _) = Actor::spawn_linked(None, Periodic, args, ctx.parent).await?;
            child.get_cell()
        }
        ChildSpec::Custom { spawn, .. } => spawn(ctx).await?,
        ChildSpec::Supervisor { children, .. } => {
            let args = RootArgs {
                children: children.clone(),
                health: Arc::clone(&ctx.health),
                cancel: ctx.cancel.clone(),
                deadline: state.args.deadline.clone(),
            };
            let (child, _) = Actor::spawn_linked(None, Root, args, ctx.parent).await?;
            child.get_cell()
        }
    };
    state.live.insert(cell.get_id(), spec.name());
    if matches!(
        spec,
        ChildSpec::Custom {
            stop_last: true,
            ..
        }
    ) {
        state.stop_last.insert(cell.get_id());
    }
    if !matches!(spec, ChildSpec::Supervisor { .. }) {
        state.args.health.register(spec.name());
    }

    info!(loop_name = spec.name(), "supervised loop started");
    Ok(())
}

impl Actor for Root {
    type Msg = RootMsg;
    type State = RootState;
    type Arguments = RootArgs;

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let mut state = RootState {
            args,
            live: HashMap::new(),
            stop_last: HashSet::new(),
            failures: HashMap::new(),
        };
        for spec in state.args.children.clone() {
            spawn_child(&myself, &spec, &mut state).await?;
        }
        Ok(state)
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match msg {
            RootMsg::Add(spec, reply) => {
                let result = spawn_child(&myself, &spec, state)
                    .await
                    .map_err(|e| e.to_string());
                if result.is_ok() {
                    state.args.children.push(spec);
                }
                let _ = reply.send(result);
            }
            RootMsg::Respawn(name) => {
                if state.args.cancel.is_cancelled() {
                    return Ok(());
                }
                if let Some(spec) = state.spec(name)
                    && let Err(error) = spawn_child(&myself, &spec, state).await
                {
                    state.respawn_after_failure(&myself, name, error.to_string());
                }
            }
        }
        Ok(())
    }

    async fn handle_supervisor_evt(
        &self,
        myself: ActorRef<Self::Msg>,
        event: SupervisionEvent,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let (cell, reason) = match event {
            SupervisionEvent::ActorFailed(cell, err) => (cell, err.to_string()),
            SupervisionEvent::ActorTerminated(cell, _, reason) => {
                (cell, reason.unwrap_or_else(|| "exited".into()))
            }
            _ => return Ok(()),
        };
        let Some(name) = state.live.remove(&cell.get_id()) else {
            return Ok(());
        };
        if state.args.cancel.is_cancelled() {
            return Ok(());
        }
        state.respawn_after_failure(&myself, name, reason);
        Ok(())
    }

    async fn post_stop(
        &self,
        myself: ActorRef<Self::Msg>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let (last, first): (Vec<ActorCell>, Vec<ActorCell>) = myself
            .get_cell()
            .get_children()
            .into_iter()
            .partition(|c| state.stop_last.contains(&c.get_id()));
        let deadline = state
            .args
            .deadline
            .deadline_or_start_with_default_shutdown_budget();
        let first_wave_end =
            deadline - deadline.saturating_duration_since(tokio::time::Instant::now()) / 3;
        stop_wave(first, first_wave_end).await;
        stop_wave(last, deadline).await;
        Ok(())
    }
}

async fn stop_wave(cells: Vec<ActorCell>, until: tokio::time::Instant) {
    let timeout = until.saturating_duration_since(tokio::time::Instant::now());
    futures::future::join_all(cells.into_iter().map(|cell| async move {
        let _ = cell
            .stop_and_wait(Some("shutdown".into()), Some(timeout))
            .await;
    }))
    .await;
}

#[derive(Clone)]
pub struct Supervisor {
    root: ActorRef<RootMsg>,
    health: Arc<SupervisorHealth>,
}

impl std::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Supervisor").finish_non_exhaustive()
    }
}

impl Supervisor {
    pub async fn start(
        token: CancellationToken,
        tracker: TaskTracker,
        deadline: SharedServerShutdownDeadline,
    ) -> Result<Self, SpawnErr> {
        let health = Arc::new(SupervisorHealth::default());
        let args = RootArgs {
            children: Vec::new(),
            health: Arc::clone(&health),
            cancel: token.clone(),
            deadline: deadline.clone(),
        };
        let (root, _) = Actor::spawn(None, Root, args).await?;
        let stop = root.clone();
        tracker.spawn(async move {
            token.cancelled().await;
            let remaining = deadline
                .deadline_or_start_with_default_shutdown_budget()
                .saturating_duration_since(tokio::time::Instant::now());
            if let Err(e) = stop
                .stop_and_wait(Some("shutdown".into()), Some(remaining))
                .await
            {
                warn!(error = %e, "supervision tree did not stop cleanly");
            }
        });
        Ok(Self { root, health })
    }

    pub async fn add(&self, spec: ChildSpec) -> Result<(), String> {
        match ractor::call!(self.root, RootMsg::Add, spec) {
            Ok(result) => result,
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn health(&self) -> Arc<SupervisorHealth> {
        Arc::clone(&self.health)
    }

    pub fn root_status(&self) -> ractor::ActorStatus {
        self.root.get_cell().get_status()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shutdown::Shutdown;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

    struct Counting {
        calls: Arc<AtomicU32>,
        panic_on: Option<u32>,
    }

    impl Pass for Counting {
        const NAME: &'static str = "t";
        const BUDGET: Duration = Duration::from_millis(50);

        fn period(&self) -> Duration {
            Duration::from_millis(10)
        }

        async fn run(&self) -> Result<(), PassError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if self.panic_on == Some(n) {
                panic!("boom on call {n}");
            }
            Ok(())
        }
    }

    async fn poll_until_true(condition: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the condition is true in time");
    }

    fn counting_pass(calls: Arc<AtomicU32>, panic_on: Option<u32>) -> ChildSpec {
        ChildSpec::pass(Counting { calls, panic_on })
    }

    fn spec<F, Fut>(
        name: &'static str,
        period: Duration,
        budget: Duration,
        wake: Option<Arc<Notify>>,
        run: F,
    ) -> ChildSpec
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), PassError>> + Send + 'static,
    {
        ChildSpec::Periodic(PeriodicSpec {
            name,
            period,
            budget,
            run: Arc::new(move |_| Box::pin(run())),
            wake,
            run_at_start: false,
        })
    }

    #[tokio::test]
    async fn a_panicking_pass_is_restarted_and_keeps_ticking() {
        let shutdown = Shutdown::new();
        let calls = Arc::new(AtomicU32::new(0));
        shutdown
            .supervise_now(counting_pass(Arc::clone(&calls), Some(2)))
            .await
            .expect("supervise");
        poll_until_true(|| calls.load(Ordering::SeqCst) > 3).await;
        let h = shutdown.supervision_health().expect("tree").get("t");
        assert_eq!(h.restarts, 1, "one restart after the panic: {h:?}");
        assert!(h.last_ok_at.is_some());
        shutdown.cancel_and_drain(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn a_wake_runs_the_pass_before_its_period() {
        let shutdown = Shutdown::new();
        let calls = Arc::new(AtomicU32::new(0));
        let wake = Arc::new(Notify::new());
        let counted = Arc::clone(&calls);
        shutdown
            .supervise_now(spec(
                "woken",
                Duration::from_secs(3600),
                Duration::from_secs(60),
                Some(Arc::clone(&wake)),
                move || {
                    let calls = Arc::clone(&counted);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                },
            ))
            .await
            .expect("supervise");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0, "the period has not passed");

        wake.notify_one();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the wake ran one pass");
        shutdown.cancel_and_drain(Duration::from_secs(2)).await;
    }

    struct CountingPass {
        calls: Arc<AtomicU32>,
    }

    impl Pass for CountingPass {
        const NAME: &'static str = "start";
        const BUDGET: Duration = Duration::from_secs(60);
        const RUN_AT_START: bool = true;

        fn period(&self) -> Duration {
            Duration::from_secs(3600)
        }

        async fn run(&self) -> Result<(), PassError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn run_at_start_pass_runs_once_immediately_despite_hour_period() {
        let shutdown = Shutdown::new();
        let calls = Arc::new(AtomicU32::new(0));
        shutdown
            .supervise_now(ChildSpec::pass(CountingPass {
                calls: Arc::clone(&calls),
            }))
            .await
            .expect("supervise");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        shutdown.cancel_and_drain(Duration::from_secs(2)).await;
    }

    struct ReasonRecorder {
        reasons: Arc<Mutex<Vec<PassRunReason>>>,
        wake: Arc<Notify>,
    }

    impl Pass for ReasonRecorder {
        const NAME: &'static str = "reasons";
        const BUDGET: Duration = Duration::from_secs(60);
        const RUN_AT_START: bool = true;

        fn period(&self) -> Duration {
            Duration::from_millis(300)
        }

        fn wake(&self) -> Option<Arc<Notify>> {
            Some(Arc::clone(&self.wake))
        }

        async fn run(&self) -> Result<(), PassError> {
            unreachable!("the supervisor passes the run reason")
        }

        async fn run_with_reason(&self, reason: PassRunReason) -> Result<(), PassError> {
            self.reasons.lock().unwrap().push(reason);
            Ok(())
        }
    }

    #[tokio::test]
    async fn each_run_gets_the_reason_it_started_for() {
        let shutdown = Shutdown::new();
        let reasons = Arc::new(Mutex::new(Vec::new()));
        let wake = Arc::new(Notify::new());
        shutdown
            .supervise_now(ChildSpec::pass(ReasonRecorder {
                reasons: Arc::clone(&reasons),
                wake: Arc::clone(&wake),
            }))
            .await
            .expect("supervise");
        tokio::time::sleep(Duration::from_millis(100)).await;
        wake.notify_one();
        tokio::time::sleep(Duration::from_millis(500)).await;
        shutdown.cancel_and_drain(Duration::from_secs(2)).await;

        assert_eq!(
            reasons.lock().unwrap()[..3],
            [
                PassRunReason::Start,
                PassRunReason::Wake,
                PassRunReason::Timer
            ]
        );
    }

    #[tokio::test]
    async fn a_child_is_listed_in_health_before_its_first_pass() {
        let shutdown = Shutdown::new();
        let spec = spec(
            "hourly",
            Duration::from_secs(3600),
            Duration::from_secs(60),
            None,
            || async { Ok(()) },
        );
        shutdown.supervise_now(spec).await.expect("supervise");
        let health = shutdown.supervision_health().expect("tree");
        let names: Vec<_> = health.snapshot().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["hourly"]);
        let h = health.get("hourly");
        assert!(h.last_ok_at.is_none() && h.restarts == 0, "{h:?}");
        shutdown.cancel_and_drain(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn a_nested_supervisor_restarts_its_own_child_and_stops_with_the_tree() {
        let shutdown = Shutdown::new();
        let calls = Arc::new(AtomicU32::new(0));
        shutdown
            .supervise_now(ChildSpec::supervisor(
                "node",
                vec![counting_pass(Arc::clone(&calls), Some(2))],
            ))
            .await
            .expect("supervise");
        poll_until_true(|| calls.load(Ordering::SeqCst) > 3).await;
        let health = shutdown.supervision_health().expect("tree");
        assert_eq!(
            health.get("t").restarts,
            1,
            "the nested root respawned its child"
        );
        let names: Vec<_> = health.snapshot().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["t"], "the node name is not a health row");
        assert!(shutdown.cancel_and_drain(Duration::from_secs(5)).await);
        let after = calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            after,
            "no ticks after shutdown"
        );
    }

    #[tokio::test]
    async fn a_pass_past_its_budget_is_cancelled_and_counted() {
        let shutdown = Shutdown::new();
        let spec = spec(
            "slow",
            Duration::from_millis(10),
            Duration::from_millis(20),
            None,
            || async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(())
            },
        );
        shutdown.supervise_now(spec).await.expect("supervise");
        let health = || shutdown.supervision_health().expect("tree").get("slow");
        poll_until_true(|| health().pass_timeouts >= 2).await;
        assert_eq!(health().restarts, 0);
        shutdown.cancel_and_drain(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn shutdown_stops_the_tree_and_never_restarts() {
        let shutdown = Shutdown::new();
        let calls = Arc::new(AtomicU32::new(0));
        shutdown
            .supervise_now(counting_pass(Arc::clone(&calls), None))
            .await
            .expect("supervise");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(shutdown.cancel_and_drain(Duration::from_secs(2)).await);
        let after = calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            after,
            "no ticks after shutdown"
        );
        assert_eq!(
            shutdown.tree().expect("tree").root_status(),
            ractor::ActorStatus::Stopped
        );
    }

    #[tokio::test]
    async fn supervise_from_a_sync_context_lands_in_the_tree() {
        let shutdown = Shutdown::new();
        let calls = Arc::new(AtomicU32::new(0));
        shutdown.supervise(counting_pass(Arc::clone(&calls), None));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(calls.load(Ordering::SeqCst) > 0, "the loop ticked");
        assert_eq!(
            shutdown
                .supervision_health()
                .expect("tree")
                .snapshot()
                .len(),
            1
        );
        shutdown.cancel_and_drain(Duration::from_secs(2)).await;
    }

    struct Slow;

    enum SlowMsg {
        Work,
        Ping(ractor::RpcReplyPort<u64>),
    }

    impl Actor for Slow {
        type Msg = SlowMsg;
        type State = Arc<AtomicU64>;
        type Arguments = Arc<AtomicU64>;

        async fn pre_start(
            &self,
            _: ActorRef<Self::Msg>,
            done: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok(done)
        }

        async fn handle(
            &self,
            _: ActorRef<Self::Msg>,
            msg: Self::Msg,
            done: &mut Self::State,
        ) -> Result<(), ActorProcessingErr> {
            tokio::time::sleep(Duration::from_millis(1)).await;
            let n = done.fetch_add(1, Ordering::SeqCst) + 1;
            if let SlowMsg::Ping(reply) = msg {
                let _ = reply.send(n);
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn casts_queue_without_bound_and_a_call_waits_behind_them() {
        let done = Arc::new(AtomicU64::new(0));
        let (actor, _) = Actor::spawn(None, Slow, Arc::clone(&done))
            .await
            .expect("spawn");
        let burst = 2000u64;
        let started = Instant::now();
        for _ in 0..burst {
            actor.send_message(SlowMsg::Work).expect("cast");
        }
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "casts never wait"
        );
        let queued = burst - done.load(Ordering::SeqCst);
        assert!(
            queued > burst / 2,
            "{queued} of {burst} still queued after the burst"
        );
        let processed = ractor::call!(actor, SlowMsg::Ping).expect("call");
        assert_eq!(
            processed,
            burst + 1,
            "the call was answered only after the backlog"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(1000),
            "head-of-line wait behind the burst"
        );
        actor.stop(None);
    }

    struct Recorder(&'static str, Arc<Mutex<Vec<&'static str>>>);

    impl Actor for Recorder {
        type Msg = ();
        type State = ();
        type Arguments = ();

        async fn pre_start(&self, _: ActorRef<()>, _: ()) -> Result<(), ActorProcessingErr> {
            Ok(())
        }

        async fn post_stop(&self, _: ActorRef<()>, _: &mut ()) -> Result<(), ActorProcessingErr> {
            self.1.lock().unwrap().push(self.0);
            Ok(())
        }
    }

    fn recorder_spec(
        name: &'static str,
        stop_last: bool,
        log: &Arc<Mutex<Vec<&'static str>>>,
    ) -> ChildSpec {
        let log = Arc::clone(log);
        ChildSpec::Custom {
            name,
            stop_last,
            spawn: Arc::new(move |ctx: ChildCtx| {
                let log = Arc::clone(&log);
                Box::pin(async move {
                    let (actor, _) =
                        Actor::spawn_linked(None, Recorder(name, log), (), ctx.parent).await?;
                    Ok(actor.get_cell())
                })
            }),
        }
    }

    #[tokio::test]
    async fn a_stop_last_child_is_stopped_after_its_siblings() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Shutdown::new();
        shutdown
            .supervise_now(recorder_spec("last", true, &log))
            .await
            .unwrap();
        shutdown
            .supervise_now(recorder_spec("first", false, &log))
            .await
            .unwrap();
        shutdown.cancel_and_drain(Duration::from_secs(5)).await;
        assert_eq!(*log.lock().unwrap(), vec!["first", "last"]);
    }

    #[tokio::test]
    async fn a_child_that_cannot_start_again_is_retried_and_its_siblings_keep_running() {
        let shutdown = Shutdown::new();
        let sibling_calls = Arc::new(AtomicU32::new(0));
        shutdown
            .supervise_now(counting_pass(Arc::clone(&sibling_calls), None))
            .await
            .expect("supervise");
        let starts = Arc::new(AtomicU32::new(0));
        let running: Arc<Mutex<Option<ActorCell>>> = Arc::default();
        let (counted, started) = (Arc::clone(&starts), Arc::clone(&running));
        shutdown
            .supervise_now(ChildSpec::Custom {
                name: "refuses-second-start",
                stop_last: false,
                spawn: Arc::new(move |ctx: ChildCtx| {
                    let (starts, running) = (Arc::clone(&counted), Arc::clone(&started));
                    Box::pin(async move {
                        if starts.fetch_add(1, Ordering::SeqCst) == 1 {
                            return Err(SpawnErr::StartupFailed("refused".into()));
                        }
                        let recorder = Recorder("child", Arc::default());
                        let (actor, _) =
                            Actor::spawn_linked(None, recorder, (), ctx.parent).await?;
                        *running.lock().unwrap() = Some(actor.get_cell());
                        Ok(actor.get_cell())
                    })
                }),
            })
            .await
            .expect("supervise");

        running.lock().unwrap().take().expect("child").kill();
        poll_until_true(|| running.lock().unwrap().is_some()).await;

        assert_eq!(starts.load(Ordering::SeqCst), 3);
        let before = sibling_calls.load(Ordering::SeqCst);
        poll_until_true(|| sibling_calls.load(Ordering::SeqCst) > before).await;
        shutdown.cancel_and_drain(Duration::from_secs(2)).await;
    }

    struct SlowToStop;

    impl Actor for SlowToStop {
        type Msg = ();
        type State = ();
        type Arguments = ();

        async fn pre_start(&self, _: ActorRef<()>, _: ()) -> Result<(), ActorProcessingErr> {
            Ok(())
        }

        async fn post_stop(&self, _: ActorRef<()>, _: &mut ()) -> Result<(), ActorProcessingErr> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn slow_first_wave_child_does_not_take_time_from_last_stopped_children() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Shutdown::new();
        shutdown
            .supervise_now(recorder_spec("last", true, &log))
            .await
            .unwrap();
        shutdown
            .supervise_now(ChildSpec::Custom {
                name: "slow",
                stop_last: false,
                spawn: Arc::new(|ctx: ChildCtx| {
                    Box::pin(async move {
                        let (actor, _) =
                            Actor::spawn_linked(None, SlowToStop, (), ctx.parent).await?;
                        Ok(actor.get_cell())
                    })
                }),
            })
            .await
            .unwrap();

        let started = Instant::now();
        shutdown.cancel_and_drain(Duration::from_millis(900)).await;
        assert_eq!(*log.lock().unwrap(), vec!["last"]);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn backoff_grows_and_caps() {
        let cancel = CancellationToken::new();
        let mut st = RootState {
            args: RootArgs {
                children: vec![],
                health: Arc::default(),
                cancel,
                deadline: SharedServerShutdownDeadline::default(),
            },
            live: HashMap::new(),
            stop_last: HashSet::new(),
            failures: HashMap::new(),
        };
        let delays: Vec<u64> = (0..8).map(|_| st.backoff("x").as_secs()).collect();
        assert_eq!(delays, vec![1, 2, 4, 8, 16, 32, 60, 60]);
    }
}
