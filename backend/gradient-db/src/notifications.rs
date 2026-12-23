/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Each server instance can listen for all channels through one dedicated connection. Notifications that peers send while that connection is down never arrive. Reconnects wake all subscribers on all channels. Subscribers also keep timers of their own.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use gradient_util::shutdown::Shutdown;
use sea_orm::sqlx::postgres::{PgListener, PgPoolOptions};
use sea_orm::sqlx::{AssertSqlSafe, PgPool, raw_sql};
use sea_orm::{ConnectionTrait, DbErr, Value};
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::server_instance::LOCK_CONNECTION_TCP_TIMEOUT_SQL;

const IDLE_PROBE_INTERVAL: Duration = Duration::from_secs(15);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

crate::sql! {
    NOTIFY_CHANNEL = "SELECT pg_notify($1, '') AS sent",
        params = [Text("fleet_settings")];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NotifyChannel {
    PendingDelivery,
    FleetSettings,
    InstanceEventBatch,
    WorkerControlChange,
}

impl NotifyChannel {
    pub const ALL: [Self; 4] = [
        Self::PendingDelivery,
        Self::FleetSettings,
        Self::InstanceEventBatch,
        Self::WorkerControlChange,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::PendingDelivery => "pending_delivery",
            Self::FleetSettings => "fleet_settings",
            Self::InstanceEventBatch => "instance_event_batch",
            Self::WorkerControlChange => "worker_control_change",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|channel| channel.name() == name)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Listener {
    subscribers: Arc<Mutex<HashMap<NotifyChannel, Vec<Arc<Notify>>>>>,
}

impl Listener {
    pub async fn connect_and_listen(source: &PgPool, shutdown: &Shutdown) -> Result<Self> {
        let listener = open(source)
            .await
            .context("Open a database connection to wait for Postgres notifications.")?;
        let this = Self::default();
        shutdown.spawn(
            this.clone()
                .receive(source.clone(), listener, shutdown.clone()),
        );
        Ok(this)
    }

    pub fn subscribe(&self, channel: NotifyChannel) -> Arc<Notify> {
        let wake = Arc::new(Notify::new());
        self.subscribers()
            .entry(channel)
            .or_default()
            .push(Arc::clone(&wake));
        wake
    }

    fn wake(&self, channel: NotifyChannel) {
        for wake in self.subscribers().get(&channel).into_iter().flatten() {
            wake.notify_one();
        }
    }

    fn wake_all(&self) {
        for wake in self.subscribers().values().flatten() {
            wake.notify_one();
        }
    }

    fn subscribers(&self) -> MutexGuard<'_, HashMap<NotifyChannel, Vec<Arc<Notify>>>> {
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn receive(self, source: PgPool, mut listener: PgListener, shutdown: Shutdown) {
        loop {
            let received = tokio::select! {
                () = shutdown.cancelled() => return,
                received = tokio::time::timeout(IDLE_PROBE_INTERVAL, listener.try_recv()) => received,
            };
            let healthy = match received {
                Ok(Ok(Some(notification))) => {
                    if let Some(channel) = NotifyChannel::from_name(notification.channel()) {
                        self.wake(channel);
                    }
                    true
                }
                Ok(Ok(None)) => {
                    warn!(
                        "The connection for Postgres notifications dropped. The listener can reconnect on the next read. Wake all subscribers, because messages can get lost."
                    );
                    self.wake_all();
                    true
                }
                Ok(Err(e)) => {
                    warn!(error = %e, "The connection for Postgres notifications failed. Opening a new connection.");
                    false
                }
                Err(_) => probe(&mut listener).await,
            };
            if !healthy {
                match self.reconnect(&source, &shutdown).await {
                    Some(reopened) => listener = reopened,
                    None => return,
                }
            }
        }
    }

    async fn reconnect(&self, source: &PgPool, shutdown: &Shutdown) -> Option<PgListener> {
        loop {
            match open(source).await {
                Ok(listener) => {
                    self.wake_all();
                    info!(
                        "Opened a new connection for Postgres notifications and woke all subscribers."
                    );
                    return Some(listener);
                }
                Err(e) => warn!(
                    error = %e,
                    "Failed to open a new connection to wait for Postgres notifications. Retrying."
                ),
            }
            tokio::select! {
                () = shutdown.cancelled() => return None,
                () = tokio::time::sleep(RECONNECT_DELAY) => {}
            }
        }
    }
}

pub async fn notify_channel<C: ConnectionTrait>(
    db: &C,
    channel: NotifyChannel,
) -> Result<(), DbErr> {
    db.query_one_raw(NOTIFY_CHANNEL.bind([Value::from(channel.name())]))
        .await?;
    Ok(())
}

async fn open(source: &PgPool) -> Result<PgListener, sea_orm::sqlx::Error> {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .after_connect(|connection, _| {
            Box::pin(async move {
                raw_sql(AssertSqlSafe(LOCK_CONNECTION_TCP_TIMEOUT_SQL))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_lazy_with((*source.connect_options()).clone());
    let mut listener = PgListener::connect_with(&pool).await?;
    listener
        .listen_all(NotifyChannel::ALL.map(NotifyChannel::name))
        .await?;
    Ok(listener)
}

async fn probe(listener: &mut PgListener) -> bool {
    matches!(
        tokio::time::timeout(
            PROBE_TIMEOUT,
            raw_sql(AssertSqlSafe("SELECT 1")).execute(listener)
        )
        .await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deliveries::pending::{DeliveryLocation, PendingDeliveryKind, claim_due, enqueue};
    use gradient_fixtures::shape::shape;
    use gradient_types::ServerInstanceId;

    const WAKE_TIMEOUT: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn a_due_outbox_row_wakes_a_listener_on_another_connection_and_a_claim_does_not() {
        let db = shape().into_database().await;
        let conn = db.connection();
        let shutdown = Shutdown::new();
        let listener = Listener::connect_and_listen(conn.get_postgres_connection_pool(), &shutdown)
            .await
            .expect("the listener connects");
        let deliveries = listener.subscribe(NotifyChannel::PendingDelivery);
        let settings = listener.subscribe(NotifyChannel::FleetSettings);

        enqueue(
            &conn,
            PendingDeliveryKind::Event,
            "event:1".into(),
            serde_json::json!({}),
        )
        .await
        .expect("the row is written");
        let insert_woke = tokio::time::timeout(WAKE_TIMEOUT, deliveries.notified())
            .await
            .is_ok();
        let claimed = claim_due(
            &conn,
            DeliveryLocation::Internal,
            8,
            ServerInstanceId::now_v7(),
        )
        .await
        .expect("the row is claimed")
        .len();
        let claim_woke = tokio::time::timeout(Duration::from_millis(500), deliveries.notified())
            .await
            .is_ok();
        notify_channel(&conn, NotifyChannel::FleetSettings)
            .await
            .expect("the notification is sent");
        let settings_woke = tokio::time::timeout(WAKE_TIMEOUT, settings.notified())
            .await
            .is_ok();
        shutdown.cancel();
        db.finish().await;

        assert!(insert_woke, "an insert of a due row wakes the listener");
        assert_eq!(claimed, 1);
        assert!(!claim_woke, "a claim leases the row and wakes nobody");
        assert!(settings_woke);
    }
}
