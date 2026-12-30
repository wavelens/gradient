/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::NaiveDateTime;
use gradient_entity::first_key_hash::{
    ActiveModel as AFirstKeyHash, Entity as EFirstKeyHash, ROW_ID as FIRST_KEY_HASH_ROW_ID,
};
use gradient_entity::server_instance::{
    Column as CServerInstance, Entity as EServerInstance, Model as MServerInstance,
};
use gradient_types::ServerInstanceId;
use gradient_types::cli::EffectiveConfigOption;
use gradient_util::shutdown::Shutdown;
use sea_orm::sea_query::Expr;
use sea_orm::sqlx::{AssertSqlSafe, PgConnection, query_scalar, raw_sql};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbErr,
    EntityTrait, QueryFilter, Select,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::{error, info};

use crate::advisory_locks::LIVE_SERVER_LOCK_CLASS;

const LOCK_CONNECTION_CHECK_INTERVAL: Duration = Duration::from_secs(1);

const LOCK_CHECK_QUERY_TIMEOUT: Duration = Duration::from_secs(5);

pub const MAX_LIVENESS_LOCK_FAILURE_DETECTION_TIME: Duration =
    LOCK_CONNECTION_CHECK_INTERVAL.saturating_add(LOCK_CHECK_QUERY_TIMEOUT);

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

    CURRENT_DATABASE_TIME_SQL = "SELECT now() AT TIME ZONE 'UTC' AS now",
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
    pub state_file_hash: Option<String>,
    pub shared_database_settings: SharedServerSettings,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedServerSettings(BTreeMap<String, String>);

impl SharedServerSettings {
    pub const EVAL_MAX_KEEP: &'static str = "eval-max-keep";

    const FLAGS: [&'static str; 12] = [
        Self::EVAL_MAX_KEEP,
        "trust-isolate-projects",
        "trust-restrict-listings",
        "trust-require-active-evaluator",
        "gc-nar-ttl-hours",
        "gc-nar-upload-grace-hours",
        "gc-orphan-derivation-hours",
        "metrics-retention-raw-days",
        "metrics-retention-minute-days",
        "metrics-retention-rollup-days",
        "cache-max-storage-gb",
        "cache-max-user-storage-gb",
    ];

    pub fn from_effective_options(options: &[EffectiveConfigOption]) -> Self {
        Self(
            options
                .iter()
                .filter(|option| Self::FLAGS.contains(&option.flag.as_str()))
                .filter_map(|option| Some((option.flag.clone(), option.value.clone()?)))
                .collect(),
        )
    }

    fn differing_flags(&self, other: &Self) -> Vec<String> {
        self.0
            .iter()
            .filter(|(flag, value)| other.0.get(*flag).is_some_and(|other| other != *value))
            .map(|(flag, _)| flag.clone())
            .collect()
    }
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

    let started_at: NaiveDateTime = query_scalar(AssertSqlSafe(CURRENT_DATABASE_TIME_SQL.text()))
        .fetch_one(&mut connection)
        .await
        .context("Read the start time of the server instance from Postgres.")?;
    let id = ServerInstanceId::now_v7();
    crate::rows::insert::<EServerInstance, _>(
        db,
        MServerInstance {
            id,
            lock_number,
            started_at,
            ended_at: None,
            host_name: row.host_name,
            version: row.version,
            storage_identity: row.storage_identity,
            secrets_fingerprint: row.secrets_fingerprint,
            state_file_hash: row.state_file_hash,
            shared_database_settings: Some(serde_json::to_value(row.shared_database_settings)?),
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

fn previous_release_metric_time_and_now_sql(recent_sample_duration: Duration) -> String {
    format!(
        "SELECT max(s.at) AS newest, now() AT TIME ZONE 'UTC' AS db_now \
         FROM worker_connection wc \
         JOIN worker_sample s ON s.worker_id = wc.worker_id \
           AND s.at > (now() AT TIME ZONE 'UTC') - make_interval(secs => {secs}) \
         WHERE wc.disconnected_at IS NULL AND wc.server_instance IS NULL",
        secs = recent_sample_duration.as_secs(),
    )
}

crate::sql_fn! {
    PREVIOUS_RELEASE_METRIC_TIME_AND_NOW_SQL =
        || previous_release_metric_time_and_now_sql(Duration::from_secs(60)),
        params = [];
}

async fn query_previous_release_worker_sample_and_db_time(
    db: &DatabaseConnection,
    recent_sample_duration: Duration,
) -> Result<(Option<NaiveDateTime>, NaiveDateTime)> {
    let row = db
        .query_one_raw(PREVIOUS_RELEASE_METRIC_TIME_AND_NOW_SQL.bind_built(
            previous_release_metric_time_and_now_sql(recent_sample_duration),
            [],
        ))
        .await
        .context("read the worker samples of the previous release")?
        .context("the aggregate returned no row")?;
    Ok((
        row.try_get("", "newest")
            .context("read the newest worker sample")?,
        row.try_get("", "db_now")
            .context("read the database time")?,
    ))
}

/// A worker_connection row with no server_instance comes from the previous release. New samples of
/// that worker after the wait show that the previous release is still active for that worker.
pub async fn wait_for_previous_release_to_stop(
    db: &DatabaseConnection,
    recent_sample_duration: Duration,
) -> Result<()> {
    let (Some(first), now) =
        query_previous_release_worker_sample_and_db_time(db, recent_sample_duration).await?
    else {
        return Ok(());
    };
    info!(
        "Workers from the previous release still fetch metric samples. The server instance must wait for those samples to stop before startup."
    );
    let age = (now - first).to_std().unwrap_or_default();
    tokio::time::sleep(recent_sample_duration.saturating_sub(age)).await;
    let (latest, _) =
        query_previous_release_worker_sample_and_db_time(db, recent_sample_duration).await?;
    if latest.is_some_and(|latest| latest > first) {
        bail!(
            "A server from the previous release can still hold workers on this database. Stop all servers of the previous release before the new release can start."
        );
    }
    Ok(())
}

pub async fn store_or_verify_key_hash(db: &DatabaseConnection, key_hash: &str) -> Result<bool> {
    EFirstKeyHash::insert(AFirstKeyHash {
        id: Set(FIRST_KEY_HASH_ROW_ID),
        first_key_hash: Set(key_hash.to_owned()),
    })
    .on_conflict_do_nothing()
    .exec_without_returning(db)
    .await
    .context("store the hash of the encryption key")?;
    let stored = EFirstKeyHash::find_by_id(FIRST_KEY_HASH_ROW_ID)
        .one(db)
        .await
        .context("read the stored hash of the encryption key")?;
    Ok(stored.is_some_and(|row| row.first_key_hash == key_hash))
}

fn select_running_servers() -> Select<EServerInstance> {
    EServerInstance::find()
        .filter(CServerInstance::EndedAt.is_null())
        .filter(Expr::cust(liveness_advisory_lock_is_held(
            "\"server_instance\".\"lock_number\"",
        )))
}

pub async fn is_delete_mark_server_running<C: ConnectionTrait>(
    db: &C,
    marked: ServerInstanceId,
    this_server: ServerInstanceId,
) -> Result<bool, DbErr> {
    if marked == this_server {
        return Ok(true);
    }
    let running = select_running_servers().filter(CServerInstance::Id.eq(marked));
    Ok(running.one(db).await?.is_some())
}

pub async fn find_other_running_servers<C: ConnectionTrait>(
    db: &C,
    this_server: ServerInstanceId,
) -> Result<Vec<MServerInstance>, DbErr> {
    select_running_servers()
        .filter(CServerInstance::Id.ne(this_server))
        .all(db)
        .await
}

pub async fn load_differing_settings_and_hosts<C: ConnectionTrait>(
    db: &C,
    this_server: ServerInstanceId,
    settings: &SharedServerSettings,
) -> Result<Vec<(String, Vec<String>)>, DbErr> {
    Ok(find_other_running_servers(db, this_server)
        .await?
        .into_iter()
        .filter_map(|other| {
            let other_settings = serde_json::from_value(other.shared_database_settings?).ok()?;
            let differing = settings.differing_flags(&other_settings);
            (!differing.is_empty()).then_some((other.host_name, differing))
        })
        .collect())
}

async fn check_other_server_identity(
    db: &DatabaseConnection,
    row: &ServerInstanceRow,
) -> Result<()> {
    let other = select_running_servers()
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

    pub async fn release_lock_and_close_connection(&self) -> Result<()> {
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::ids::{WorkerConnectionId, WorkerSampleId};
    use gradient_entity::{worker_connection, worker_sample};
    use gradient_fixtures::shape::shape;
    use sea_orm::IntoActiveModel;

    const RECENT: Duration = Duration::from_secs(2);

    async fn connect(db: &DatabaseConnection, worker: &str) {
        crate::rows::insert::<worker_connection::Entity, _>(
            db,
            worker_connection::Model {
                id: WorkerConnectionId::now_v7(),
                worker_id: worker.into(),
                connected_at: gradient_types::now(),
                capabilities: serde_json::json!({}),
                ..Default::default()
            },
        )
        .await
        .expect("the connection is written");
    }

    async fn sample(db: &DatabaseConnection, worker: &str, age: chrono::Duration) {
        worker_sample::Entity::insert(
            worker_sample::Model {
                id: WorkerSampleId::now_v7(),
                worker_id: worker.into(),
                at: chrono::Utc::now().naive_utc() - age,
                capabilities: serde_json::json!({}),
                ..Default::default()
            }
            .into_active_model(),
        )
        .exec_without_returning(db)
        .await
        .expect("the sample is written");
    }

    fn settings(values: [(&str, &str); 2]) -> SharedServerSettings {
        SharedServerSettings(
            values
                .map(|(flag, value)| (flag.to_owned(), value.to_owned()))
                .into(),
        )
    }

    #[test]
    fn each_shared_setting_is_a_visible_server_option() {
        for flag in SharedServerSettings::FLAGS {
            assert!(
                gradient_types::Cli::options()
                    .iter()
                    .any(|option| option.flag == flag && !option.secret),
                "{flag}"
            );
        }
    }

    #[tokio::test]
    async fn a_running_server_with_other_settings_is_named_with_the_settings() {
        let db = shape().into_database().await;
        let conn = db.connection();
        let shutdown = Shutdown::new();
        let row = |host: &str, shared_database_settings| ServerInstanceRow {
            host_name: host.into(),
            version: "test".into(),
            storage_identity: "s3:bucket".into(),
            secrets_fingerprint: "fingerprint".into(),
            state_file_hash: None,
            shared_database_settings,
        };
        let on_a = settings([("eval-max-keep", "10"), ("gc-nar-ttl-hours", "336")]);
        let on_b = settings([("eval-max-keep", "30"), ("gc-nar-ttl-hours", "336")]);
        let a = register_server_instance(&conn, row("a", on_a.clone()), &shutdown)
            .await
            .expect("a starts");
        let b = register_server_instance(&conn, row("b", on_b.clone()), &shutdown)
            .await
            .expect("b starts");

        assert_eq!(
            load_differing_settings_and_hosts(&conn, b.id(), &on_b)
                .await
                .expect("the settings are compared"),
            vec![("a".to_owned(), vec!["eval-max-keep".to_owned()])]
        );
        assert_eq!(
            load_differing_settings_and_hosts(&conn, b.id(), &on_a)
                .await
                .expect("the settings are compared"),
            vec![]
        );

        a.release_lock_and_close_connection()
            .await
            .expect("a stops");
        assert_eq!(
            load_differing_settings_and_hosts(&conn, b.id(), &on_b)
                .await
                .expect("the settings are compared"),
            vec![],
            "a stopped server doesn't count"
        );
        shutdown.cancel();
        drop((a, b));
        db.finish().await;
    }

    #[tokio::test]
    async fn the_first_encryption_key_of_a_database_is_the_only_accepted_one() {
        let db = shape().into_database().await;
        let conn = db.connection();
        for (key_hash, accepted) in [("first", true), ("first", true), ("second", false)] {
            assert_eq!(
                store_or_verify_key_hash(&conn, key_hash)
                    .await
                    .expect("the key hash is compared"),
                accepted,
                "{key_hash}"
            );
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn a_start_waits_out_quiet_previous_release_workers_and_refuses_a_live_previous_release()
    {
        let db = shape().into_database().await;
        let conn = db.connection();
        wait_for_previous_release_to_stop(&conn, RECENT)
            .await
            .expect("no previous release, no wait");

        connect(&conn, "quiet").await;
        sample(&conn, "quiet", chrono::Duration::milliseconds(500)).await;
        let started = std::time::Instant::now();
        wait_for_previous_release_to_stop(&conn, RECENT)
            .await
            .expect("the samples stopped");
        assert!(started.elapsed() >= Duration::from_secs(1));

        connect(&conn, "live").await;
        sample(&conn, "live", chrono::Duration::zero()).await;
        let (waited, ()) = tokio::join!(wait_for_previous_release_to_stop(&conn, RECENT), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            sample(&conn, "live", chrono::Duration::zero()).await;
        });
        assert!(
            waited.is_err(),
            "a newer sample shows a live previous release"
        );
        db.finish().await;
    }
}
