/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gradient_db::DbContext;
use gradient_db::evaluations::draining::fleet_draining;
use gradient_db::notifications::NotifyChannel;
use gradient_util::supervision::{Pass, PassError};
use sea_orm::{ConnectionTrait, DbErr};
use tokio::sync::Notify;
use tracing::info;

const RELOAD_PERIOD: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default)]
pub struct Draining(Arc<AtomicBool>);

impl Draining {
    pub async fn is_draining(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub async fn set(&self, enabled: bool) {
        self.0.store(enabled, Ordering::Relaxed);
    }

    pub async fn reload_from_postgres<C: ConnectionTrait>(&self, db: &C) -> Result<bool, DbErr> {
        let draining = fleet_draining(db).await?;
        if self.0.swap(draining, Ordering::Relaxed) != draining {
            info!(draining, "Fleet draining flag changed.");
        }
        Ok(draining)
    }
}

pub(crate) struct DrainingFlagReload {
    pub(crate) draining: Draining,
    pub(crate) db: DbContext,
}

impl Pass for DrainingFlagReload {
    const NAME: &'static str = "draining-flag-reload";
    const BUDGET: Duration = RELOAD_PERIOD;

    fn period(&self) -> Duration {
        RELOAD_PERIOD
    }

    fn wake(&self) -> Option<Arc<Notify>> {
        Some(
            self.db
                .wake
                .postgres_notify
                .subscribe(NotifyChannel::FleetSettings),
        )
    }

    async fn run(&self) -> Result<(), PassError> {
        self.draining
            .reload_from_postgres(&self.db.worker_db)
            .await?;
        Ok(())
    }
}
