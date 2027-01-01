/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Postgres claims decide every job hand-out (`gradient_db::scheduling::assignment_record::claim_assignment`), not the in-memory tracker.

use std::sync::Arc;
use std::time::Duration;

use gradient_db::fleet_pass::{FleetPass, OncePerPeriodPass};
use gradient_db::maintenance::recovery::FreeLockSince;
use gradient_db::server_instance::MAX_LIVENESS_LOCK_FAILURE_DETECTION_TIME;
use gradient_util::supervision::{ChildCtx, ChildSpec, Pass};
use tracing::info;

use super::Scheduler;
use crate::draining::DrainingFlagReload;
use crate::job_handlers::ClusterDispatch;
use crate::probe::UpstreamProbe;
use crate::trigger_firing::TriggerDispatch;

mod background;
mod build;
mod compile_cache;
mod early_input_downloads;
mod eval;
mod exec;
mod sbom;
mod sbom_eval_loop;

use background::{
    BuildHistoryRefit, ClosedWorkerJobRequeuer, DeadInstanceTermination, EvalCompletionWatchdog,
    GraphConsistency, GraphStuckReheal, InstanceMetrics, NeededOutputRequeue,
    OrphanedDispatchRequeue, PlannerStatisticsRefresh, RuntimeDepRecheckQueuesClearPass,
    TransientRetryRequeue, UnreclaimedJobSweep, WorkerLiveness, WorkerSample,
};
use eval::EvalDispatch;
use exec::ExecDispatch;
use sbom::SbomOutputsQueueLoop;
use sbom_eval_loop::SbomEvalDispatchLoop;

#[cfg(test)]
pub(crate) use background::{
    closed_worker_job_pass, dead_instance_pass, eval_completion_watchdog_pass, liveness_period,
    orphaned_dispatch_pass, worker_liveness_pass, worker_sample_pass,
};
pub(crate) use build::pending_build_jobs;
pub(crate) use build::{
    BuildKick, CriticalPathRecomputeState, GraphRefreshState, apply_remote_build_events,
    compute_closure_sizes, update_pending_ranks,
};
#[cfg(test)]
pub(crate) use build::{
    admit_startable_moves, admit_untracked_startable_builds, build_kick_pass, build_timer_pass,
    child_spec as build_dispatch_child_spec, rerank_changed_evaluations, resync_startable_set,
    spawn_critical_path_refresh, withdraw_early_assignments,
};
pub(crate) use early_input_downloads::SearchedRunningBuilds;
#[cfg(test)]
pub(crate) use early_input_downloads::{
    DEPENDENT_BUILDS_RECHECK_INTERVAL, stop_and_request_downloads,
};
#[cfg(test)]
pub(crate) use eval::assign_queued_evals;
pub(crate) use eval::{
    evaluations_with_stored_source, pending_eval_jobs, project_id_for_eval, rebuild_eval_job,
};
#[cfg(test)]
pub(crate) use exec::assign_exec_jobs;
pub(crate) use exec::{ProgramClosures, caps_of, pending_exec_job, serves_project};
#[cfg(test)]
pub(crate) use sbom::assign_sbom_outputs_jobs;
pub(crate) use sbom_eval_loop::WaitingEvalOrder;
#[cfg(test)]
pub(crate) use sbom_eval_loop::assign_sbom_eval_flake_jobs;

pub(crate) const ASSIGN_TICK_SECS: u64 = 5;
pub(super) const ASSIGN_TICK: Duration = Duration::from_secs(ASSIGN_TICK_SECS);
pub(super) const STARTABLE_RESYNC: Duration = Duration::from_secs(60);
pub(super) const MIN_DEPENDENCY_GRAPH_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);
pub(super) const ASSIGN_BUDGET: Duration = Duration::from_secs(120);
pub(crate) const WAITING_REFRESH_TIME_BUDGET: Duration = Duration::from_secs(30);
pub const STARTABLE_ENQUEUE_BUDGET: usize = 2_000;
const METRICS_BUDGET: Duration = Duration::from_secs(60);
const CONSISTENCY_BUDGET: Duration = Duration::from_secs(600);
const BUILD_HISTORY_REFIT_PERIOD: Duration = Duration::from_secs(300);
const RECHECK_QUEUE_AND_STUCK_EVAL_RETRY_PERIOD_WITHOUT_CONSISTENCY_CHECK: Duration =
    Duration::from_secs(300);
const EVAL_WATCHDOG_TICK: Duration = Duration::from_secs(60);

pub fn start_assign_loops(scheduler: Arc<Scheduler>) {
    for spec in child_specs(&scheduler) {
        scheduler.db.shutdown.supervise(spec);
    }
}

fn core_child_spec(scheduler: &Arc<Scheduler>) -> ChildSpec {
    let scheduler = Arc::clone(scheduler);
    ChildSpec::Custom {
        stop_last: false,
        name: "scheduler-core",
        spawn: Arc::new(move |ctx: ChildCtx| {
            let scheduler = Arc::clone(&scheduler);
            Box::pin(async move { Ok(scheduler.spawn_core(Some(ctx.parent)).await?.get_cell()) })
        }),
    }
}

fn once_per_period<P: Pass>(scheduler: &Scheduler, fleet_pass: FleetPass, pass: P) -> ChildSpec {
    ChildSpec::pass(OncePerPeriodPass::new(
        fleet_pass,
        scheduler.db.clone(),
        pass,
    ))
}

fn child_specs(scheduler: &Arc<Scheduler>) -> Vec<ChildSpec> {
    let metrics = &scheduler.db.config.metrics_args;
    let mut children = vec![
        ChildSpec::supervisor(
            "scheduler",
            vec![
                core_child_spec(scheduler),
                once_per_period(
                    scheduler,
                    FleetPass::TriggerDispatch,
                    TriggerDispatch {
                        db: scheduler.db.clone(),
                    },
                ),
                ChildSpec::pass(EvalDispatch {
                    scheduler: Arc::clone(scheduler),
                }),
                ChildSpec::pass(ExecDispatch {
                    scheduler: Arc::clone(scheduler),
                }),
                ChildSpec::pass(SbomEvalDispatchLoop {
                    scheduler: Arc::clone(scheduler),
                }),
                ChildSpec::pass(SbomOutputsQueueLoop {
                    scheduler: Arc::clone(scheduler),
                }),
                build::child_spec(scheduler),
                once_per_period(
                    scheduler,
                    FleetPass::TransientRetryRequeue,
                    TransientRetryRequeue {
                        graph: Arc::clone(&scheduler.graph),
                    },
                ),
                once_per_period(
                    scheduler,
                    FleetPass::NeededOutputRequeue,
                    NeededOutputRequeue {
                        graph: Arc::clone(&scheduler.graph),
                    },
                ),
                ChildSpec::pass(ClusterDispatch {
                    scheduler: Arc::clone(scheduler),
                }),
                ChildSpec::pass(UpstreamProbe::new(
                    &scheduler.db,
                    &scheduler.graph,
                    &scheduler.upstream_query,
                )),
            ],
        ),
        ChildSpec::pass(WorkerSample {
            scheduler: Arc::clone(scheduler),
            period: Duration::from_secs(metrics.worker_sample_interval_secs.get()),
        }),
        ChildSpec::pass(InstanceMetrics {
            scheduler: Arc::clone(scheduler),
            period: Duration::from_secs(metrics.instance_interval_secs.get()),
            long_window_fits: tokio::sync::Mutex::default(),
        }),
        ChildSpec::pass(BuildHistoryRefit {
            scheduler: Arc::clone(scheduler),
        }),
        ChildSpec::pass(PlannerStatisticsRefresh {
            db: scheduler
                .db
                .worker_db
                .new_with_separate_connection_pool_and_session_settings(1, &[]),
        }),
        once_per_period(
            scheduler,
            FleetPass::EvalCompletionWatchdog,
            EvalCompletionWatchdog {
                scheduler: Arc::clone(scheduler),
                failed_repair_count: tokio::sync::Mutex::default(),
            },
        ),
        once_per_period(
            scheduler,
            FleetPass::OrphanedDispatchRequeue,
            OrphanedDispatchRequeue {
                scheduler: Arc::clone(scheduler),
            },
        ),
        once_per_period(
            scheduler,
            FleetPass::DeadInstanceTermination,
            DeadInstanceTermination {
                scheduler: Arc::clone(scheduler),
                free_since: FreeLockSince::new(MAX_LIVENESS_LOCK_FAILURE_DETECTION_TIME),
            },
        ),
        once_per_period(
            scheduler,
            FleetPass::ClosedWorkerJobRequeuer,
            ClosedWorkerJobRequeuer {
                scheduler: Arc::clone(scheduler),
            },
        ),
        ChildSpec::pass(UnreclaimedJobSweep {
            scheduler: Arc::clone(scheduler),
        }),
        ChildSpec::pass(DrainingFlagReload {
            draining: scheduler.draining.clone(),
            db: scheduler.db.clone(),
        }),
        ChildSpec::pass(crate::worker_command_apply::WorkerCommandApply {
            scheduler: Arc::clone(scheduler),
        }),
        ChildSpec::pass(crate::fleet_state::WorkerConnectionStateWrite {
            scheduler: Arc::clone(scheduler),
        }),
    ];

    match background::liveness_period(&scheduler.db.config) {
        Some(period) => children.push(ChildSpec::pass(WorkerLiveness {
            scheduler: Arc::clone(scheduler),
            period,
        })),
        None => info!("worker liveness watchdog disabled (worker_heartbeat_timeout_secs = 0)"),
    }

    let stuck_eval_retry_period = match metrics.graph_consistency_interval_secs {
        0 => {
            info!("graph consistency check disabled (graph_consistency_interval_secs = 0)");
            children.push(once_per_period(
                scheduler,
                FleetPass::MissingRuntimeDepsRecheckQueueDrain,
                RuntimeDepRecheckQueuesClearPass {
                    db: scheduler.db.worker_db.clone(),
                    graph: Arc::clone(&scheduler.graph),
                },
            ));
            RECHECK_QUEUE_AND_STUCK_EVAL_RETRY_PERIOD_WITHOUT_CONSISTENCY_CHECK
        }
        secs => {
            let period = Duration::from_secs(secs);
            children.push(once_per_period(
                scheduler,
                FleetPass::GraphConsistency,
                GraphConsistency {
                    graph: Arc::clone(&scheduler.graph),
                    period,
                },
            ));
            period
        }
    };
    children.push(once_per_period(
        scheduler,
        FleetPass::GraphStuckReheal,
        GraphStuckReheal {
            db: scheduler.db.worker_db.clone(),
            graph: Arc::clone(&scheduler.graph),
            period: stuck_eval_retry_period,
        },
    ));

    children
}

#[cfg(test)]
mod tests {
    use gradient_util::supervision::Pass;

    #[test]
    fn graph_consistency_pass_does_not_run_at_scheduler_start() {
        const {
            assert!(
                !<super::GraphConsistency as Pass>::RUN_AT_START,
                "The periodic consistency pass doesn't run until after one interval. The scheduler doesn't run recalculation at startup. Events that change the blocking dependency count update that count in their own transaction."
            )
        };
    }
}
