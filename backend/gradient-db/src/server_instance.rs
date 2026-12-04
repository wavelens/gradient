/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use gradient_entity::server_instance::{
    Column as CServerInstance, Entity as EServerInstance, Model as MServerInstance,
};
use gradient_types::ServerInstanceId;
use gradient_util::shutdown::Shutdown;
use sea_orm::sea_query::Expr;
use sea_orm::sqlx::{AssertSqlSafe, PgConnection, query_scalar, raw_sql};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
};
use tokio::sync::Mutex;
use tracing::{error, info};

use crate::advisory_locks::LIVE_SERVER_LOCK_CLASS;

const LOCK_CONNECTION_CHECK_INTERVAL: Duration = Duration::from_secs(5);

const LOCK_CHECK_QUERY_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) const LOCK_CONNECTION_TCP_TIMEOUT_SQL: &str = "SET tcp_keepalives_idle = 5; \
     SET tcp_keepalives_interval = 5; \
     SET tcp_keepalives_count = 3; \
     SET tcp_user_timeout = 20000;";

crate::sql! {
    SERVER_INSTANCE_LOCK_NUMBER_NEXT =
        "SELECT nextval('server_instance_lock_number_seq')::int4 AS lock_number",
        params = [];

    LOCK_CONNECTION_CHECK = "SELECT 1 AS alive",
        params = [];
}

crate::sql_fn! {
    TRY_SERVER_ALIVE_LOCK_SQL = || format!(
        "SELECT pg_try_advisory_lock({LIVE_SERVER_LOCK_CLASS}, $1::int4) AS locked"
    ),
        params = [Int(1)];

    RELEASE_SERVER_ALIVE_LOCK_SQL = || format!(
        "SELECT pg_advisory_unlock({LIVE_SERVER_LOCK_CLASS}, $1::int4) AS unlocked"
    ),
        params = [Int(1)];
}

#[derive(Debug, Clone)]
pub struct ServerInstanceRow {
    pub host_name: String,
    pub version: String,
    pub storage_identity: String,
    pub secrets_fingerprint: String,
}

#[derive(Debug)]
pub struct LockedServerInstance {
    id: ServerInstanceId,
    lock_number: i32,
    connection: Mutex<Option<PgConnection>>,
    lost: AtomicBool,
}

pub fn liveness_advisory_lock_is_held(lock_number_sql: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM pg_locks l WHERE l.locktype = 'advisory' AND l.granted \
         AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
         AND l.classid = {LIVE_SERVER_LOCK_CLASS}::oid AND l.objid = ({lock_number_sql})::oid \
         AND l.objsubid = 2)"
    )
}

pub async fn register_server_instance(
    db: &DatabaseConnection,
    row: ServerInstanceRow,
    shutdown: &Shutdown,
) -> Result<Arc<LockedServerInstance>> {
    check_other_server_identity(db, &row).await?;

    let mut connection = db
        .get_postgres_connection_pool()
        .acquire()
        .await
        .context(
            "Open a database connection dedicated to the liveness lock of the server instance.",
        )?
        .detach();
    raw_sql(AssertSqlSafe(LOCK_CONNECTION_TCP_TIMEOUT_SQL))
        .execute(&mut connection)
        .await
        .context("Set the TCP timeout on the connection for the liveness lock.")?;
    let lock_number: i32 = query_scalar(AssertSqlSafe(SERVER_INSTANCE_LOCK_NUMBER_NEXT.text()))
        .fetch_one(&mut connection)
        .await
        .context("Acquire the liveness lock for the server instance")?;
    let locked: bool = query_scalar(AssertSqlSafe(TRY_SERVER_ALIVE_LOCK_SQL.text()))
        .bind(lock_number)
        .fetch_one(&mut connection)
        .await
        .context("Acquire the liveness lock for the server instance")?;
    if !locked {
        bail!(
            "Another process already acquired the liveness lock for the new server instance {lock_number}."
        );
    }

    let id = ServerInstanceId::now_v7();
    crate::rows::insert::<EServerInstance, _>(
        db,
        MServerInstance {
            id,
            lock_number,
            started_at: gradient_types::now(),
            ended_at: None,
            host_name: row.host_name,
            version: row.version,
            storage_identity: row.storage_identity,
            secrets_fingerprint: row.secrets_fingerprint,
        },
    )
    .await
    .context("Write the row for the server instance.")?;

    let instance = Arc::new(LockedServerInstance {
        id,
        lock_number,
        connection: Mutex::new(Some(connection)),
        lost: AtomicBool::new(false),
    });
    shutdown.spawn(Arc::clone(&instance).poll_lock_connection(shutdown.clone()));
    info!(server_instance = %id, lock_number, "registered server instance");
    Ok(instance)
}

async fn check_other_server_identity(
    db: &DatabaseConnection,
    row: &ServerInstanceRow,
) -> Result<()> {
    let other = EServerInstance::find()
        .filter(CServerInstance::EndedAt.is_null())
        .filter(Expr::cust(liveness_advisory_lock_is_held(
            "\"server_instance\".\"lock_number\"",
        )))
        .filter(
            Condition::any()
                .add(CServerInstance::StorageIdentity.ne(row.storage_identity.as_str()))
                .add(CServerInstance::SecretsFingerprint.ne(row.secrets_fingerprint.as_str())),
        )
        .one(db)
        .await
        .context("read the running server instances")?;
    match other {
        Some(MServerInstance {
            id,
            host_name: host,
            ..
        }) => bail!(
            "The server instance {id} on host {host} is up with a different NAR storage or a different secret. All server instances on one database share the same storage and the same secret."
        ),
        None => Ok(()),
    }
}

impl LockedServerInstance {
    pub fn id(&self) -> ServerInstanceId {
        self.id
    }

    pub fn lock_connection_failed(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    async fn poll_lock_connection(self: Arc<Self>, shutdown: Shutdown) {
        let mut interval = tokio::time::interval(LOCK_CONNECTION_CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = interval.tick() => {}
            }
            if let Err(e) = self.check_lock_connection().await {
                error!(
                    server_instance = %self.id,
                    error = %e,
                    "The database connection that held the liveness lock for this server instance failed. The server shut down and restarted as a new instance."
                );
                self.lost.store(true, Ordering::SeqCst);
                shutdown.cancel();
                return;
            }
        }
    }

    async fn check_lock_connection(&self) -> Result<()> {
        let mut connection = self.connection.lock().await;
        let Some(open) = connection.as_mut() else {
            return Ok(());
        };
        let checked = tokio::time::timeout(
            LOCK_CHECK_QUERY_TIMEOUT,
            query_scalar::<_, i32>(AssertSqlSafe(LOCK_CONNECTION_CHECK.text())).fetch_one(open),
        )
        .await;
        match checked {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => {
                connection.take();
                Err(e.into())
            }
            Err(_) => {
                connection.take();
                Err(anyhow!(
                    "The check query for the liveness lock connection took too long."
                ))
            }
        }
    }

    pub async fn release_lock_and_end_instance<C>(
        &self,
        db: &C,
        reclaim_grace: Duration,
    ) -> Result<Option<crate::maintenance::recovery::EndedServerProcess>>
    where
        C: sea_orm::TransactionTrait<Transaction = sea_orm::DatabaseTransaction> + ConnectionTrait,
    {
        if self.lock_connection_failed() {
            bail!(
                "This server instance lost the liveness lock. Another instance can already handle the work."
            );
        }
        if let Some(mut connection) = self.connection.lock().await.take() {
            query_scalar::<_, bool>(AssertSqlSafe(RELEASE_SERVER_ALIVE_LOCK_SQL.text()))
                .bind(self.lock_number)
                .fetch_one(&mut connection)
                .await?;
            let _ = sea_orm::sqlx::Connection::close(connection).await;
        }
        Ok(crate::maintenance::recovery::end_dead_instance(
            db,
            self.id,
            self.lock_number,
            reclaim_grace,
        )
        .await?)
    }
}
