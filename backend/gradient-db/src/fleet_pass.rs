/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Periodic passes handle state that all server instances share on one Postgres. Pass runs take an
//! advisory lock on their session for that pass. A pass run can only start when the previous start
//! on any instance is older than the pass period. Wake requests ignore the period. They retry taking
//! the lock with another instance as the owner of the lock, instead of dropping the wake. Pass runs
//! place the lock on a dedicated connection of the task, because pooled connections leave the
//! session lock behind after a pass timeout.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use gradient_types::ServerInstanceId;
use gradient_util::shutdown::{CancellationToken, Shutdown};
use gradient_util::supervision::{Pass, PassError, PassRunReason};
use sea_orm::ConnectionTrait;
use sea_orm::sqlx::{AssertSqlSafe, PgConnection, PgPool, query_scalar, raw_sql};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};

use crate::advisory_locks::PERIODIC_MAINTENANCE_LOCK_CLASS;
use crate::server_instance::LOCK_CONNECTION_TCP_TIMEOUT_SQL;
use crate::{DbContext, WorkerDb};

const PASS_LOCK_QUERY_TIMEOUT: Duration = Duration::from_secs(5);

const WAKE_LOCK_RETRY_DELAY: Duration = Duration::from_millis(100);

#[repr(i16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FleetPass {
    DeadInstanceTermination = 1,
    ClosedWorkerJobRequeuer = 2,
    OrphanedDispatchRequeue = 3,
    EvalCompletionWatchdog = 4,
    GraphConsistency = 5,
    GraphStuckReheal = 6,
    TransientRetryRequeue = 7,
    NeededOutputRequeue = 8,
    TriggerDispatch = 9,
    MissingRuntimeDepsRecheckQueueDrain = 10,
    Retention = 11,
    Rollup = 12,
    CacheUsageRecount = 13,
    YearlyInstanceRecapSnapshot = 14,
    CacheMaintenance = 15,
    StorageMaintenance = 16,
    SignatureBackfill = 17,
    DebugIndex = 18,
    EvalCacheSweep = 19,
    CreateUntrackedRepositoryTasks = 20,
    PastCountRecalculation = 21,
}

impl FleetPass {
    fn number(self) -> i16 {
        self as i16
    }
}

crate::sql_fn! {
    TRY_PASS_LOCK_SQL = || format!(
        "SELECT pg_try_advisory_lock({PERIODIC_MAINTENANCE_LOCK_CLASS}, $1::int4) AS locked"
    ),
        params = [Int(1)];

    RELEASE_PASS_LOCK_SQL = || format!(
        "SELECT pg_advisory_unlock({PERIODIC_MAINTENANCE_LOCK_CLASS}, $1::int4) AS unlocked"
    ),
        params = [Int(1)];
}

crate::sql! {
    START_RUN_IF_DUE =
        "INSERT INTO fleet_pass_run AS run (pass, last_started_at, server_instance) \
         VALUES ($1::int2, now() AT TIME ZONE 'UTC', $2::uuid) \
         ON CONFLICT (pass) DO UPDATE SET last_started_at = excluded.last_started_at, \
             last_finished_at = NULL, server_instance = excluded.server_instance \
         WHERE $3::bool \
            OR run.last_started_at <= excluded.last_started_at - $4::int8 * interval '1 millisecond' \
         RETURNING pass",
        params = [Int(1), NewUuid, Bool(false), Int(1000)];

    STORE_PASS_RUN_FINISH_TIME =
        "UPDATE fleet_pass_run SET last_finished_at = now() AT TIME ZONE 'UTC' \
         WHERE pass = $1::int2 AND server_instance = $2::uuid",
        params = [Int(1), NewUuid];
}

enum PassLockCommand {
    Lock(FleetPass, oneshot::Sender<Result<bool>>),
    Release(FleetPass, Option<oneshot::Sender<()>>),
}

#[derive(Clone, Debug, Default)]
pub struct SessionLockTask {
    commands: Arc<OnceLock<mpsc::UnboundedSender<PassLockCommand>>>,
}

impl std::fmt::Debug for PassLockCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lock(pass, _) => f.debug_tuple("Lock").field(pass).finish(),
            Self::Release(pass, _) => f.debug_tuple("Release").field(pass).finish(),
        }
    }
}

#[derive(Debug)]
pub struct PassLockGuard {
    pass: FleetPass,
    commands: mpsc::UnboundedSender<PassLockCommand>,
    released: bool,
}

impl PassLockGuard {
    pub async fn release_and_wait(mut self) {
        self.released = true;
        let (ack, released) = oneshot::channel();
        if self
            .commands
            .send(PassLockCommand::Release(self.pass, Some(ack)))
            .is_ok()
        {
            let _ = released.await;
        }
    }
}

impl Drop for PassLockGuard {
    fn drop(&mut self) {
        if !self.released {
            let _ = self
                .commands
                .send(PassLockCommand::Release(self.pass, None));
        }
    }
}

impl SessionLockTask {
    pub async fn try_lock(
        &self,
        pool: &PgPool,
        shutdown: &Shutdown,
        pass: FleetPass,
    ) -> Result<Option<PassLockGuard>> {
        let commands = self
            .commands
            .get_or_init(|| {
                let (sender, receiver) = mpsc::unbounded_channel();
                shutdown.spawn(serve_pass_requests(
                    pool.clone(),
                    receiver,
                    shutdown.token(),
                ));
                sender
            })
            .clone();
        let (reply, locked) = oneshot::channel();
        commands
            .send(PassLockCommand::Lock(pass, reply))
            .map_err(|_| anyhow!("The task holding pass locks stopped."))?;
        let locked = locked
            .await
            .map_err(|_| anyhow!("The task holding pass locks stopped."))??;
        Ok(locked.then_some(PassLockGuard {
            pass,
            commands,
            released: false,
        }))
    }
}

async fn serve_pass_requests(
    pool: PgPool,
    mut commands: mpsc::UnboundedReceiver<PassLockCommand>,
    cancelled: CancellationToken,
) {
    let mut connection: Option<PgConnection> = None;
    let mut held: HashSet<FleetPass> = HashSet::new();
    loop {
        let command = tokio::select! {
            biased;
            () = cancelled.cancelled() => return,
            command = commands.recv() => match command {
                Some(command) => command,
                None => return,
            },
        };
        match command {
            PassLockCommand::Lock(pass, reply) if held.contains(&pass) => {
                let _ = reply.send(Ok(false));
            }
            PassLockCommand::Lock(pass, reply) => {
                let locked = run_lock_query(&pool, &mut connection, &TRY_PASS_LOCK_SQL, pass).await;
                if locked.is_err() {
                    held.clear();
                }
                let taken = matches!(locked, Ok(true));
                if taken {
                    held.insert(pass);
                }
                if reply.send(locked).is_err() && taken {
                    held.remove(&pass);
                    release(&pool, &mut connection, &mut held, pass).await;
                }
            }
            PassLockCommand::Release(pass, ack) => {
                if held.remove(&pass) {
                    release(&pool, &mut connection, &mut held, pass).await;
                }
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
            }
        }
    }
}

async fn release(
    pool: &PgPool,
    connection: &mut Option<PgConnection>,
    held: &mut HashSet<FleetPass>,
    pass: FleetPass,
) {
    if run_lock_query(pool, connection, &RELEASE_PASS_LOCK_SQL, pass)
        .await
        .is_err()
    {
        held.clear();
    }
}

async fn open_lock_connection(pool: &PgPool) -> Result<PgConnection> {
    let mut connection = pool
        .acquire()
        .await
        .context("Open a database connection dedicated to pass locks.")?
        .detach();
    raw_sql(AssertSqlSafe(LOCK_CONNECTION_TCP_TIMEOUT_SQL))
        .execute(&mut connection)
        .await?;
    Ok(connection)
}

async fn run_lock_query(
    pool: &PgPool,
    connection: &mut Option<PgConnection>,
    query: &crate::sql::Query,
    pass: FleetPass,
) -> Result<bool> {
    let answered = tokio::time::timeout(PASS_LOCK_QUERY_TIMEOUT, async {
        if connection.is_none() {
            *connection = Some(open_lock_connection(pool).await?);
        }
        let Some(open) = connection.as_mut() else {
            unreachable!("the connection was opened above");
        };
        let answer = query_scalar::<_, bool>(AssertSqlSafe(query.text()))
            .bind(i32::from(pass.number()))
            .fetch_one(open)
            .await?;
        anyhow::Ok(answer)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|answered| answered);
    if let Err(e) = &answered {
        connection.take();
        warn!(error = %e, ?pass, "Failed to connect for the pass lock. The running pass lost its lock.");
    }
    answered
}

async fn start_run_if_due(
    db: &WorkerDb,
    pass: FleetPass,
    server_instance: ServerInstanceId,
    reason: PassRunReason,
    period: Duration,
) -> Result<bool, sea_orm::DbErr> {
    let period_ms = i64::try_from(period.as_millis()).unwrap_or(i64::MAX);
    let started = db
        .query_one_raw(START_RUN_IF_DUE.bind([
            pass.number().into(),
            server_instance.into(),
            (reason == PassRunReason::Wake).into(),
            period_ms.into(),
        ]))
        .await?;
    Ok(started.is_some())
}

async fn store_pass_run_finish_time(
    db: &WorkerDb,
    pass: FleetPass,
    server_instance: ServerInstanceId,
) -> Result<(), sea_orm::DbErr> {
    db.execute_raw(STORE_PASS_RUN_FINISH_TIME.bind([pass.number().into(), server_instance.into()]))
        .await?;
    Ok(())
}

pub struct OncePerPeriodPass<P> {
    fleet_pass: FleetPass,
    db: DbContext,
    pass: P,
}

impl<P: Pass> OncePerPeriodPass<P> {
    pub fn new(fleet_pass: FleetPass, db: DbContext, pass: P) -> Self {
        Self {
            fleet_pass,
            db,
            pass,
        }
    }
}

impl<P: Pass> Pass for OncePerPeriodPass<P> {
    const NAME: &'static str = P::NAME;
    const BUDGET: Duration = P::BUDGET;
    const RUN_AT_START: bool = P::RUN_AT_START;

    fn period(&self) -> Duration {
        self.pass.period()
    }

    fn wake(&self) -> Option<Arc<tokio::sync::Notify>> {
        self.pass.wake()
    }

    async fn run(&self) -> Result<(), PassError> {
        self.run_with_reason(PassRunReason::Timer).await
    }

    async fn run_with_reason(&self, reason: PassRunReason) -> Result<(), PassError> {
        let Some(pool) = self.db.worker_db.postgres_pool() else {
            return self.pass.run_with_reason(reason).await;
        };
        let Some(lock) = self.acquire_pass_lock(pool, reason).await? else {
            debug!(pass = P::NAME, "another server instance runs this pass");
            return Ok(());
        };
        let ran = self.run_pass_if_due(reason).await;
        lock.release_and_wait().await;
        ran
    }
}

impl<P: Pass> OncePerPeriodPass<P> {
    async fn acquire_pass_lock(
        &self,
        pool: &PgPool,
        reason: PassRunReason,
    ) -> Result<Option<PassLockGuard>> {
        let gives_up_at = tokio::time::Instant::now() + P::BUDGET / 2;
        loop {
            let lock = self
                .db
                .memory
                .session_lock_task
                .try_lock(pool, &self.db.shutdown, self.fleet_pass)
                .await?;
            if lock.is_some()
                || reason != PassRunReason::Wake
                || tokio::time::Instant::now() >= gives_up_at
            {
                return Ok(lock);
            }
            tokio::time::sleep(WAKE_LOCK_RETRY_DELAY).await;
        }
    }

    async fn run_pass_if_due(&self, reason: PassRunReason) -> Result<(), PassError> {
        let db = &self.db.worker_db;
        let server_instance = self.db.server_instance_id;
        if !start_run_if_due(db, self.fleet_pass, server_instance, reason, self.period()).await? {
            debug!(
                pass = P::NAME,
                "another server instance ran this pass within its period"
            );
            return Ok(());
        }
        let ran = self.pass.run_with_reason(reason).await;
        let finished = store_pass_run_finish_time(db, self.fleet_pass, server_instance).await;
        ran?;
        finished?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use gradient_fixtures::shape::shape;

    use super::*;

    #[derive(Clone, Default)]
    struct CountingPass {
        runs: Arc<AtomicUsize>,
        blocks: bool,
    }

    impl Pass for CountingPass {
        const NAME: &'static str = "counting";
        const BUDGET: Duration = Duration::from_secs(5);

        fn period(&self) -> Duration {
            Duration::from_secs(3600)
        }

        async fn run(&self) -> Result<(), PassError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            if self.blocks {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn one_instance_runs_a_pass_per_period_and_a_wake_skips_the_period() {
        let db = shape().into_database().await;
        let (first, _) = crate::test_ctx::ctx(db.connection()).await;
        let (second, _) = crate::test_ctx::ctx(db.connection()).await;
        let inner = CountingPass::default();
        let on_first = OncePerPeriodPass::new(FleetPass::Retention, first.clone(), inner.clone());
        let on_second = OncePerPeriodPass::new(FleetPass::Retention, second.clone(), inner.clone());

        on_first
            .run_with_reason(PassRunReason::Start)
            .await
            .unwrap();
        on_second
            .run_with_reason(PassRunReason::Start)
            .await
            .unwrap();
        on_second
            .run_with_reason(PassRunReason::Timer)
            .await
            .unwrap();
        on_first
            .run_with_reason(PassRunReason::Timer)
            .await
            .unwrap();
        assert_eq!(inner.runs.load(Ordering::SeqCst), 1);

        on_second
            .run_with_reason(PassRunReason::Wake)
            .await
            .unwrap();
        assert_eq!(inner.runs.load(Ordering::SeqCst), 2);
        let run = db
            .find::<gradient_entity::fleet_pass_run::Entity>(FleetPass::Retention.number())
            .await
            .expect("the run row");
        assert_eq!(run.server_instance, Some(second.server_instance_id));
        assert!(run.last_finished_at.is_some());

        crate::test_ctx::settle(first).await;
        crate::test_ctx::settle(second).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn a_wake_waits_for_the_pass_lock_another_instance_holds() {
        let db = shape().into_database().await;
        let (first, _) = crate::test_ctx::ctx(db.connection()).await;
        let (second, _) = crate::test_ctx::ctx(db.connection()).await;
        let pool = first.worker_db.postgres_pool().expect("a Postgres pool");
        let held = first
            .memory
            .session_lock_task
            .try_lock(pool, &first.shutdown, FleetPass::CacheUsageRecount)
            .await
            .unwrap()
            .expect("the pass lock is free");
        let inner = CountingPass::default();
        let on_second =
            OncePerPeriodPass::new(FleetPass::CacheUsageRecount, second.clone(), inner.clone());

        let mut woken = tokio::task::JoinSet::new();
        woken.spawn(async move { on_second.run_with_reason(PassRunReason::Wake).await });
        tokio::time::sleep(3 * WAKE_LOCK_RETRY_DELAY).await;
        let runs_while_held = inner.runs.load(Ordering::SeqCst);
        held.release_and_wait().await;
        woken
            .join_next()
            .await
            .expect("the wake task")
            .expect("the wake task ends")
            .expect("the wake runs");

        assert_eq!(runs_while_held, 0);
        assert_eq!(inner.runs.load(Ordering::SeqCst), 1);
        crate::test_ctx::settle(first).await;
        crate::test_ctx::settle(second).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn a_timed_out_run_releases_the_pass_lock() {
        let db = shape().into_database().await;
        let (first, _) = crate::test_ctx::ctx(db.connection()).await;
        let (second, _) = crate::test_ctx::ctx(db.connection()).await;
        let stuck = CountingPass {
            blocks: true,
            ..CountingPass::default()
        };
        let on_first = OncePerPeriodPass::new(FleetPass::Rollup, first.clone(), stuck.clone());
        let timed_out = tokio::time::timeout(
            Duration::from_millis(500),
            on_first.run_with_reason(PassRunReason::Timer),
        )
        .await;
        assert!(timed_out.is_err());
        assert_eq!(stuck.runs.load(Ordering::SeqCst), 1);

        let inner = CountingPass::default();
        let on_second = OncePerPeriodPass::new(FleetPass::Rollup, second.clone(), inner.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while inner.runs.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
            on_second
                .run_with_reason(PassRunReason::Wake)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(inner.runs.load(Ordering::SeqCst), 1);

        crate::test_ctx::settle(first).await;
        crate::test_ctx::settle(second).await;
        db.finish().await;
    }
}
