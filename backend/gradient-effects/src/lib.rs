/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod actor;
pub mod consume;
pub mod deliver;
pub mod enrich;

use std::sync::Arc;
use std::time::Duration;

use gradient_core::ServerState;
use gradient_db::notifications::NotifyChannel;
use gradient_scheduler::Scheduler;
use gradient_util::supervision::{ChildCtx, ChildSpec};
use ractor::factory::queues::DefaultQueue;
use ractor::factory::routing::QueuerRouting;
use ractor::factory::{DiscardSettings, Factory, FactoryArguments, worker::worker_builder};
use ractor::{Actor, ActorCell, SpawnErr};
use tracing::warn;

use actor::{EffectsActor, EffectsArgs, EffectsMsg, HEALTH_NAME};
use deliver::{DbStore, DeliverJob, Deliverer, EffectsCtx, FactoryHandoff};

/// A mass status wave is firing one event per shared build. Unbounded execution exhausted the DB
/// pool.
pub const EFFECTS_WORKERS: usize = 8;
pub const MAX_IN_FLIGHT_PENDING_DELIVERY_ROWS: usize = EFFECTS_WORKERS * 8;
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

pub fn child_spec(state: Arc<ServerState>, scheduler: Arc<Scheduler>) -> ChildSpec {
    ChildSpec::Custom {
        name: HEALTH_NAME,
        stop_last: false,
        spawn: Arc::new(move |child: ChildCtx| {
            let state = Arc::clone(&state);
            let scheduler = Arc::clone(&scheduler);
            Box::pin(async move { spawn(state, scheduler, child).await })
        }),
    }
}

async fn spawn(
    state: Arc<ServerState>,
    scheduler: Arc<Scheduler>,
    child: ChildCtx,
) -> Result<ActorCell, SpawnErr> {
    let ctx = EffectsCtx::new(state.ci(), scheduler);
    let (factory, _) = Actor::spawn_linked(
        Some("effects-workers".to_owned()),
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
            num_initial_workers: EFFECTS_WORKERS,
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

    child.health.register(HEALTH_NAME);
    let (effects, _) = Actor::spawn_linked(
        None,
        EffectsActor::<DbStore, FactoryHandoff>::default(),
        EffectsArgs {
            store: DbStore::new(state.worker_db.clone(), state.server_instance_id),
            hand_off: Arc::new(FactoryHandoff { factory }),
            capacity: MAX_IN_FLIGHT_PENDING_DELIVERY_ROWS,
            tick: TICK,
            health: Some(Arc::clone(&child.health)),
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
