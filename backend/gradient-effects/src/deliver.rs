/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;
use gradient_ci::CiContext;
use gradient_db::deliveries::pending::{DeliveryLocation, Outcome, PendingDelivery};
use gradient_db::{DbContext, WorkerDb};
use gradient_scheduler::Scheduler;
use gradient_types::ids::{PendingDeliveryId, ServerInstanceId};
use ractor::factory::{FactoryMessage, Job, JobOptions, Worker, WorkerId};
use ractor::{ActorProcessingErr, ActorRef};

use crate::actor::{EffectsMsg, Handoff, PendingDeliveryStore};
use crate::consume::{
    ConsumedDeliveryWork, consume_delivery_job_with_row_outcomes,
    split_claimed_rows_into_delivery_jobs,
};
use crate::receiver_cooldown::ReceiverCooldown;

pub struct EffectsCtx {
    ci: CiContext,
    scheduler: Arc<Scheduler>,
    receivers: ReceiverCooldown,
}

impl EffectsCtx {
    pub fn new(ci: CiContext, scheduler: Arc<Scheduler>) -> Arc<Self> {
        Arc::new(Self {
            ci,
            scheduler,
            receivers: ReceiverCooldown::default(),
        })
    }

    pub(crate) fn receivers(&self) -> &ReceiverCooldown {
        &self.receivers
    }

    pub fn scheduler(&self) -> &Scheduler {
        &self.scheduler
    }

    pub fn ci(&self) -> CiContext {
        self.ci.clone()
    }

    pub fn db(&self) -> DbContext {
        self.ci.db.clone()
    }
}

pub type DeliverJob = (ConsumedDeliveryWork, ActorRef<EffectsMsg>);

pub struct DbStore {
    db: WorkerDb,
    location: DeliveryLocation,
    server_instance: ServerInstanceId,
}

impl DbStore {
    pub fn new(
        db: WorkerDb,
        location: DeliveryLocation,
        server_instance: ServerInstanceId,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            location,
            server_instance,
        })
    }
}

impl PendingDeliveryStore for DbStore {
    async fn claim_due(&self, limit: usize) -> anyhow::Result<Vec<PendingDelivery>> {
        Ok(gradient_db::deliveries::pending::claim_due(
            &self.db,
            self.location,
            limit,
            self.server_instance,
        )
        .await?)
    }

    async fn mark(&self, settled: &[(PendingDelivery, Outcome)]) -> anyhow::Result<()> {
        Ok(gradient_db::deliveries::pending::mark(&self.db, settled).await?)
    }
}

pub struct Deliverer {
    pub ctx: Arc<EffectsCtx>,
}

impl Worker for Deliverer {
    type Key = PendingDeliveryId;
    type Message = DeliverJob;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _wid: WorkerId,
        _factory: &ActorRef<FactoryMessage<Self::Key, Self::Message>>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(args)
    }

    async fn handle(
        &self,
        _wid: WorkerId,
        _factory: &ActorRef<FactoryMessage<Self::Key, Self::Message>>,
        Job {
            key,
            msg: (job, reply),
            ..
        }: Job<Self::Key, Self::Message>,
        _state: &mut Self::State,
    ) -> Result<Self::Key, ActorProcessingErr> {
        let rows = job.pending_deliveries().to_vec();
        let finished_rows_with_outcomes = consume_delivery_job_with_row_retry_on_panic(
            rows,
            consume_delivery_job_with_row_outcomes(&self.ctx, job),
        )
        .await;
        let _ = reply.cast(EffectsMsg::Done {
            finished_rows_with_outcomes,
        });

        Ok(key)
    }
}

async fn consume_delivery_job_with_row_retry_on_panic(
    rows: Vec<PendingDelivery>,
    job: impl Future<Output = Vec<(PendingDelivery, Outcome)>>,
) -> Vec<(PendingDelivery, Outcome)> {
    match AssertUnwindSafe(job).catch_unwind().await {
        Ok(outcomes) => outcomes,
        Err(_) => rows
            .into_iter()
            .map(|row| {
                (
                    row,
                    Outcome::Retry("the server failed with a panic during this delivery".into()),
                )
            })
            .collect(),
    }
}

pub struct FactoryHandoff {
    pub factory: ActorRef<FactoryMessage<PendingDeliveryId, DeliverJob>>,
}

impl Handoff for FactoryHandoff {
    fn hand_off(&self, rows: Vec<PendingDelivery>, reply: ActorRef<EffectsMsg>) {
        for job in split_claimed_rows_into_delivery_jobs(rows) {
            let _ = self.factory.cast(FactoryMessage::Dispatch(Job {
                key: job.first_pending_delivery_id(),
                msg: (job, reply.clone()),
                options: JobOptions::default(),
                accepted: None,
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::pending_delivery::PendingDeliveryKind;

    #[tokio::test]
    async fn a_panicking_job_retries_all_of_its_rows() {
        let rows: Vec<_> = (0..2)
            .map(|n| PendingDelivery {
                id: PendingDeliveryId::now_v7(),
                kind: PendingDeliveryKind::Event,
                key: n.to_string(),
                payload: serde_json::json!({}),
                attempts: 0,
                revision: 0,
            })
            .collect();

        let outcomes = consume_delivery_job_with_row_retry_on_panic(rows.clone(), async {
            panic!("a payload without a plan")
        })
        .await;

        assert_eq!(
            outcomes.iter().map(|(row, _)| row.id).collect::<Vec<_>>(),
            rows.iter().map(|row| row.id).collect::<Vec<_>>()
        );
        assert!(
            outcomes
                .iter()
                .all(|(_, outcome)| matches!(outcome, Outcome::Retry(_)))
        );
    }
}
