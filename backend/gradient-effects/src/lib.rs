/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod actor;
pub mod consume;
pub mod deliver;
pub mod enrich;
mod receiver_cooldown;

use std::sync::Arc;
use std::time::Duration;

use gradient_core::ServerState;
use gradient_db::deliveries::pending::DeliveryLocation;
use gradient_db::notifications::NotifyChannel;
use gradient_scheduler::Scheduler;
use gradient_util::supervision::{ChildCtx, ChildSpec};
use ractor::factory::queues::DefaultQueue;
use ractor::factory::routing::QueuerRouting;
use ractor::factory::{DiscardSettings, Factory, FactoryArguments, worker::worker_builder};
use ractor::{Actor, ActorCell, SpawnErr};
use tracing::warn;

use actor::{EffectsActor, EffectsArgs, EffectsMsg};
use deliver::{DbStore, DeliverJob, Deliverer, EffectsCtx, FactoryHandoff};

/// Each kind of delivery has its own workers. Slow outside services cannot delay work inside the server.
struct WorkerPoolSettings {
    location: DeliveryLocation,
    health_name: &'static str,
    workers: usize,
    max_in_flight_rows: usize,
}

const INTERNAL_DELIVERY_POOL_SETTINGS: WorkerPoolSettings = WorkerPoolSettings {
    location: DeliveryLocation::Internal,
    health_name: "effects",
    workers: 8,
    max_in_flight_rows: 64,
};

const EXTERNAL_DELIVERY_POOL_SETTINGS: WorkerPoolSettings = WorkerPoolSettings {
    location: DeliveryLocation::ExternalDelivery,
    health_name: "external-delivery",
    workers: 16,
    max_in_flight_rows: 16,
};

/// A lost wake is costing this much latency, never a delivery.
pub const TICK: Duration = Duration::from_secs(30);

type EffectsFactory = Factory<
    gradient_types::ids::PendingDeliveryId,
    DeliverJob,
    (),
    Deliverer,
    QueuerRouting<gradient_types::ids::PendingDeliveryId, DeliverJob>,
    DefaultQueue<gradient_types::ids::PendingDeliveryId, DeliverJob>,
>;

pub fn delivery_pool_children(
    state: Arc<ServerState>,
    scheduler: Arc<Scheduler>,
) -> [ChildSpec; 2] {
    [
        INTERNAL_DELIVERY_POOL_SETTINGS,
        EXTERNAL_DELIVERY_POOL_SETTINGS,
    ]
    .map(|pool| {
        let state = Arc::clone(&state);
        let scheduler = Arc::clone(&scheduler);
        let name = pool.health_name;
        let pool = Arc::new(pool);
        ChildSpec::Custom {
            name,
            stop_last: false,
            spawn: Arc::new(move |child: ChildCtx| {
                let state = Arc::clone(&state);
                let scheduler = Arc::clone(&scheduler);
                let pool = Arc::clone(&pool);
                Box::pin(async move { spawn(&pool, state, scheduler, child).await })
            }),
        }
    })
}

async fn spawn(
    pool: &WorkerPoolSettings,
    state: Arc<ServerState>,
    scheduler: Arc<Scheduler>,
    child: ChildCtx,
) -> Result<ActorCell, SpawnErr> {
    let ctx = EffectsCtx::new(state.ci(), scheduler);
    let (factory, _) = Actor::spawn_linked(
        None,
        EffectsFactory::default(),
        FactoryArguments {
            worker_builder: Box::new(worker_builder(move |_wid| {
                (
                    Deliverer {
                        ctx: Arc::clone(&ctx),
                    },
                    (),
                )
            })),
            num_initial_workers: pool.workers,
            router: QueuerRouting::default(),
            queue: DefaultQueue::default(),
            discard_handler: None,
            discard_settings: DiscardSettings::None,
            dead_mans_switch: None,
            capacity_controller: None,
            lifecycle_hooks: None,
            stats: None,
        },
        child.parent.clone(),
    )
    .await?;

    child.health.register(pool.health_name);
    let (effects, _) = Actor::spawn_linked(
        None,
        EffectsActor::<DbStore, FactoryHandoff>::default(),
        EffectsArgs {
            store: DbStore::new(
                state.worker_db.clone(),
                pool.location,
                state.server_instance_id,
            ),
            hand_off: Arc::new(FactoryHandoff { factory }),
            capacity: pool.max_in_flight_rows,
            tick: TICK,
            health: Some((pool.health_name, Arc::clone(&child.health))),
        },
        child.parent,
    )
    .await?;

    let waker = effects.clone();
    let due = state
        .wake
        .postgres_notify
        .subscribe(NotifyChannel::PendingDelivery);
    let shutdown = state.shutdown.clone();
    shutdown.spawn(async move {
        loop {
            tokio::select! {
                () = child.cancel.cancelled() => break,
                () = due.notified() => {
                    if waker.cast(EffectsMsg::Wake).is_err() {
                        warn!("the effects actor is gone; stopping the delivery waker");
                        break;
                    }
                }
            }
        }
    });

    Ok(effects.get_cell())
}
