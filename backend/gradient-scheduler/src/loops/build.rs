/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use futures::FutureExt;
use gradient_db::lookup::by_ids;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use crate::assign_mode::decide_build_spec_kind;
use crate::count::clamp_to_u32;
use gradient_db::scheduling::dependency_graph::DependencyGraph;
use gradient_db::scheduling::dependency_graph_load::{
    load_finished_or_deleted_evaluation_ids, load_in_flight_evaluations,
    load_missing_in_flight_evaluations, unfinished_evaluation_ids,
};
use gradient_db::scheduling::startable_set::{StartableMoves, StartableSet};
use gradient_db::{DbContext, WorkerDb};
use gradient_types::*;
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter, QuerySelect};

use gradient_types::events::{Event, EventRx};
use gradient_util::error_cause_chain_formatting::redact_and_truncate;
use gradient_util::shutdown::Shutdown;
use gradient_util::supervision::{ChildCtx, ChildSpec, run_pass};
use gradient_util::telemetry::{MinuteStats, metric};
use ractor::{Actor, ActorProcessingErr, ActorRef};
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, error, warn};

use crate::Scheduler;
use crate::actor::{SchedulerMsg, WAITING_ASSIGNMENT_ABORT_REASON};
use crate::build_time_longest_chain::{
    CriticalPathRecomputeRule, EvaluationCriticalPathCache, all_cached_evaluations,
    critical_path_and_rank, derivation_rank_map, refresh_critical_paths, take_changed_evaluations,
    update_pending_build_rank,
};
use crate::cluster::{Membership, Route};
use crate::jobs::PendingComputeJob;
use crate::missing_download_paths::{
    NodesByHash, PendingBuildNodeMap, stored_store_path_to_bloom_filter_probe_words,
};
use crate::scoring::Scoring;
use gradient_entity::build::BuildStatus;
use gradient_entity::store_path_mapping::StorePathMapper;
use gradient_pool::estimate::{BuildEstimate, DerivationTraits, GroupKey, estimated_build_seconds};
use gradient_wire::types::{
    BuildRequirement, BuildSpec, BuildSpecKind, CompileCache, ComputeJob, ComputeStep,
    DerivationOutput, Realisation,
};

use super::compile_cache::{AwaitingBuildEvaluation, compile_cache_settings_for_build};
use super::early_input_downloads::{
    EARLY_INPUT_DOWNLOAD_MIN_BUILD_AGE, stop_and_request_downloads,
};
use super::{
    ASSIGN_BUDGET, ASSIGN_TICK, MIN_DEPENDENCY_GRAPH_MAINTENANCE_INTERVAL,
    STARTABLE_ENQUEUE_BUDGET, STARTABLE_RESYNC,
};

fn record_pass_duration(stats: &MinuteStats, part: &str, started: Instant) {
    stats.record(
        metric::SCHEDULER_DISPATCH_PASS_MS,
        part,
        started.elapsed().as_secs_f64() * 1000.0,
    );
}

pub(crate) async fn build_kick_pass(scheduler: &Scheduler) {
    if let Err(e) = admit_startable_moves(scheduler).await {
        error!(
            error = redact_and_truncate(&format!("{e:#}")),
            "startable-set admission error"
        );
    }
    settle_input_waits(scheduler).await;
    settle_import_waits(scheduler).await;
}

async fn measure_pass_part<T>(stats: &MinuteStats, part: &str, work: impl Future<Output = T>) -> T {
    let started = Instant::now();
    let output = work.await;
    record_pass_duration(stats, part, started);
    output
}

pub(crate) async fn build_timer_pass(scheduler: &Arc<Scheduler>, resync: bool) {
    let stats = scheduler.minute_stats;
    // `rescore_count` is an anti-starvation timeout measured in dispatch intervals. Only the timer
    // may advance it, since kicks can fire many times per interval.
    let _ = measure_pass_part(
        stats,
        "timer.bump_rescore",
        scheduler.call(|reply| SchedulerMsg::BumpRescore { reply }),
    )
    .await;

    if let Err(e) = measure_pass_part(stats, "timer.admit", admit_startable_moves(scheduler)).await
    {
        error!(
            error = redact_and_truncate(&format!("{e:#}")),
            "startable-set admission error"
        );
    }
    if resync
        && let Err(e) =
            measure_pass_part(stats, "timer.resync", resync_startable_set(scheduler)).await
    {
        error!(
            error = redact_and_truncate(&format!("{e:#}")),
            "startable-set resync error"
        );
    }
    if resync
        && let Err(e) = measure_pass_part(
            stats,
            "timer.early_assignments",
            withdraw_early_assignments(scheduler),
        )
        .await
    {
        error!(
            error = redact_and_truncate(&format!("{e:#}")),
            "Failed to check the builds that wait for an input upload."
        );
    }
    if let Err(e) = measure_pass_part(
        stats,
        "timer.early_input_downloads",
        stop_and_request_downloads(scheduler, EARLY_INPUT_DOWNLOAD_MIN_BUILD_AGE),
    )
    .await
    {
        error!(
            error = redact_and_truncate(&format!("{e:#}")),
            "The search failed with an error. The search looked for builds that wait for running builds and whose inputs can be pre-downloaded. Retry attempts happen on the next pass in 5 seconds."
        );
    }
    refresh_evaluation_graph(scheduler);
    if scheduler.scoring.policy.uses_history() {
        measure_pass_part(stats, "timer.reestimate", reestimate_pending(scheduler)).await;
    }
    measure_pass_part(stats, "timer.rerank", rerank_changed_evaluations(scheduler)).await;
    spawn_critical_path_refresh(scheduler, resync);
    measure_pass_part(stats, "timer.input_waits", settle_input_waits(scheduler)).await;
    if let Err(e) = measure_pass_part(
        stats,
        "timer.waiting_state",
        scheduler.refresh_waiting_state(),
    )
    .await
    {
        error!(
            error = redact_and_truncate(&format!("{e:#}")),
            "refresh_waiting_state in dispatch loop failed"
        );
    }
    measure_pass_part(stats, "timer.import_waits", settle_import_waits(scheduler)).await;
    if let Err(e) = measure_pass_part(
        stats,
        "timer.stuck_evaluations",
        crate::waiting_state::recover_drv_stuck_evals(scheduler),
    )
    .await
    {
        error!(
            error = redact_and_truncate(&format!("{e:#}")),
            "recover_drv_stuck_evals in dispatch loop failed"
        );
    }

    let _ = scheduler.cast(SchedulerMsg::ReOffer).await;
}

#[derive(Default)]
pub(crate) struct GraphRefreshState {
    last_maintenance_started_at: Option<Instant>,
    evaluations_loaded: bool,
}

fn refresh_evaluation_graph(scheduler: &Scheduler) {
    let Ok(mut state) = Arc::clone(&scheduler.maintenance_state).try_lock_owned() else {
        return;
    };
    if state
        .last_maintenance_started_at
        .is_some_and(|at| at.elapsed() < MIN_DEPENDENCY_GRAPH_MAINTENANCE_INTERVAL)
    {
        return;
    }
    state.last_maintenance_started_at = Some(Instant::now());
    let (db, graph) = (
        scheduler.db.worker_db.clone(),
        scheduler.db.memory.derivation_dependencies.clone(),
    );
    scheduler.db.shutdown.spawn(async move {
        let loaded = if state.evaluations_loaded {
            load_missing_in_flight_evaluations(&db, &graph).await
        } else {
            load_in_flight_evaluations(&db, &graph).await
        };
        match loaded {
            Ok(()) => state.evaluations_loaded = true,
            Err(e) => warn!(error = %e, "Failed to load running evaluations into the in-memory dependency graph. The next maintenance run is due in 60 seconds and can retry then. Builds for these evaluations use the database walk in the meantime."),
        }
        match load_finished_or_deleted_evaluation_ids(&db, &graph).await {
            Ok(finished) => {
                let _ = tokio::task::spawn_blocking(move || {
                    graph.remove_evaluations_and_unreachable_derivations(&finished);
                })
                .await;
            }
            Err(e) => warn!(error = %e, "Failed to find finished evaluations. Finished evaluations remain in the in-memory dependency graph until the next maintenance run 60 seconds later."),
        }
    });
}

#[derive(Default)]
pub(crate) struct CriticalPathRecomputeState {
    pub(crate) critical_path_task: Option<tokio::task::JoinHandle<()>>,
    pub(crate) resync_pending: bool,
}

pub(crate) fn spawn_critical_path_refresh(scheduler: &Arc<Scheduler>, resync: bool) {
    let mut state = scheduler.critical_path_recompute_state.lock();
    state.resync_pending |= resync;
    if let Some(finished) = state.critical_path_task.take_if(|task| task.is_finished())
        && let Some(Err(e)) = finished.now_or_never()
    {
        warn!(error = %e, "A background task panicked while it recalculated critical path seconds. Ready builds keep the critical path seconds from the last successful recompute. The next full resync (at most 60 seconds later) can recompute all cached evaluations.");
    }
    if state.critical_path_task.is_some() {
        return;
    }
    let mut evaluations = std::mem::take(&mut *scheduler.admitted_evaluations.lock());
    let rule = if std::mem::take(&mut state.resync_pending) {
        evaluations.extend(all_cached_evaluations(&scheduler.critical_path_cache));
        CriticalPathRecomputeRule::RecomputeAll
    } else {
        CriticalPathRecomputeRule::NewOrIncreasedBuildCount
    };
    if evaluations.is_empty() {
        return;
    }
    let refresh_scheduler = Arc::clone(scheduler);
    state.critical_path_task = Some(scheduler.db.shutdown.spawn(async move {
        recompute_critical_paths(&refresh_scheduler, &evaluations, rule).await;
    }));
}

pub(crate) async fn rerank_changed_evaluations(scheduler: &Scheduler) {
    update_pending_ranks(
        scheduler,
        &take_changed_evaluations(&scheduler.critical_path_cache),
    )
    .await;
}

async fn settle_input_waits(scheduler: &Scheduler) {
    if let Err(e) = scheduler.settle_input_waits().await {
        error!(error = %e, "settling input waits in dispatch loop failed");
    }
}

async fn settle_import_waits(scheduler: &Scheduler) {
    if let Err(e) = scheduler.settle_import_waits().await {
        error!(error = %e, "settling import waits in dispatch loop failed");
    }
}

async fn reestimate_pending(scheduler: &Scheduler) {
    let history = Arc::clone(&scheduler.scoring.build_history);
    if let Err(e) = scheduler
        .scoring
        .refresh_build_history(&scheduler.db.worker_db)
        .await
    {
        warn!(error = %e, "build history refresh failed; pending estimates stay as they were");
        return;
    }

    let changes = history.take_changes();
    if changes.is_empty() {
        return;
    }

    let Ok(wanted) = scheduler
        .call(|reply| SchedulerMsg::EstimatesToRefresh { changes, reply })
        .await
    else {
        return;
    };
    if wanted.is_empty() {
        return;
    }

    match tokio::task::spawn_blocking(move || history.estimate_all(wanted)).await {
        Ok(estimates) => {
            let _ = scheduler
                .cast(SchedulerMsg::LearnEstimates { estimates })
                .await;
        }
        Err(e) => warn!(error = %e, "estimating pending builds failed"),
    }
}

pub(crate) enum BuildMsg {
    Tick,
    Kick,
}

#[derive(Clone, Default)]
pub(crate) struct BuildKick {
    pub(crate) assigner: Arc<arc_swap::ArcSwapOption<ActorRef<BuildMsg>>>,
    pub(crate) generation: Arc<AtomicU64>,
    pub(crate) builds_changed: Arc<AtomicBool>,
}

impl BuildKick {
    pub(crate) fn kick(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        if let Some(actor) = self.assigner.load_full() {
            let _ = actor.send_message(BuildMsg::Kick);
        }
    }

    pub(crate) fn request_startable_reload(&self) {
        self.builds_changed.store(true, Ordering::Relaxed);
    }
}

pub(crate) async fn apply_remote_build_events(
    mut events: EventRx,
    build_kick: BuildKick,
    startable_set: StartableSet,
    shutdown: Shutdown,
) {
    loop {
        let received = tokio::select! {
            () = shutdown.cancelled() => return,
            received = events.recv() => received,
        };
        let envelope = match received {
            Ok(envelope) => envelope,
            Err(RecvError::Lagged(_)) => {
                build_kick.request_startable_reload();
                continue;
            }
            Err(RecvError::Closed) => return,
        };
        match &envelope.event {
            Event::GraphStartableSetChanged(changed)
                if envelope.publisher_instance_id.is_some() =>
            {
                startable_set.record_received_moves(StartableMoves {
                    entered: changed.entered.iter().copied().collect(),
                    left: changed.left.iter().copied().collect(),
                });
            }
            Event::MissedEventsNotice(_) => build_kick.request_startable_reload(),
            _ => {}
        }
    }
}

pub(crate) struct BuildAssigner;

pub(crate) struct BuildAssignerState {
    scheduler: Arc<Scheduler>,
    ctx: ChildCtx,
    kicks_seen: u64,
    resynced_at: Option<Instant>,
}

impl Actor for BuildAssigner {
    type Msg = BuildMsg;
    type State = BuildAssignerState;
    type Arguments = (Arc<Scheduler>, ChildCtx);

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        (scheduler, ctx): Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        myself.send_after(ASSIGN_TICK, || BuildMsg::Tick);
        Ok(BuildAssignerState {
            scheduler,
            ctx,
            kicks_seen: 0,
            resynced_at: None,
        })
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let timer_tick = matches!(msg, BuildMsg::Tick);
        let kick_gen = state
            .scheduler
            .build_kick
            .generation
            .load(Ordering::Relaxed);
        if !timer_tick && kick_gen == state.kicks_seen {
            return Ok(());
        }

        let resync = timer_tick
            && (state
                .resynced_at
                .is_none_or(|at| at.elapsed() >= STARTABLE_RESYNC)
                | state
                    .scheduler
                    .build_kick
                    .builds_changed
                    .swap(false, Ordering::Relaxed));
        let scheduler = Arc::clone(&state.scheduler);
        let alive = run_pass(
            "build-dispatch",
            ASSIGN_BUDGET,
            &state.ctx.cancel,
            &state.ctx.health,
            Box::pin(async move {
                let started = Instant::now();
                if timer_tick {
                    build_timer_pass(&scheduler, resync).await;
                    record_pass_duration(scheduler.minute_stats, "timer", started);
                } else {
                    build_kick_pass(&scheduler).await;
                    record_pass_duration(scheduler.minute_stats, "kick", started);
                }
                Ok(())
            }),
        )
        .await;
        state.kicks_seen = kick_gen;
        if resync {
            state.resynced_at = Some(Instant::now());
        }

        if !alive {
            myself.stop(Some("shutdown".into()));
        } else if timer_tick {
            myself.send_after(ASSIGN_TICK, || BuildMsg::Tick);
        }
        Ok(())
    }
}

pub(crate) fn child_spec(scheduler: &Arc<Scheduler>) -> ChildSpec {
    let scheduler = Arc::clone(scheduler);
    ChildSpec::Custom {
        stop_last: false,
        name: "build-dispatch",
        spawn: Arc::new(move |ctx: ChildCtx| {
            let scheduler = Arc::clone(&scheduler);
            Box::pin(async move {
                let parent = ctx.parent.clone();
                let (actor, _) =
                    Actor::spawn_linked(None, BuildAssigner, (Arc::clone(&scheduler), ctx), parent)
                        .await?;
                scheduler
                    .build_kick
                    .assigner
                    .store(Some(Arc::new(actor.clone())));
                Ok(actor.get_cell())
            })
        }),
    }
}

struct BuildAssignMaps {
    derivations: HashMap<DerivationId, MDerivation>,
    evaluations: HashMap<EvaluationId, MEvaluation>,
    tasks: HashMap<TaskId, MTask>,
    features_by_drv: HashMap<DerivationId, Vec<FeatureId>>,
    feature_names: HashMap<FeatureId, String>,
    dep_counts: HashMap<DerivationId, u32>,
    direct_input_hashes: HashMap<DerivationId, Vec<String>>,
    direct_input_nodes_by_project: HashMap<ProjectId, NodesByHash>,
    input_realisations: HashMap<DerivationId, Vec<Realisation>>,
    self_outputs: HashMap<DerivationId, Vec<DerivationOutput>>,
    missing_output_keys: HashMap<DerivationId, HashMap<String, Option<String>>>,
    output_nar_sizes: HashMap<DerivationId, Option<u64>>,
    substitution_upload_bytes_per_output_byte: HashMap<DerivationId, f64>,
    closure_sizes: HashMap<DerivationId, Option<i64>>,
    computed_sizes: HashMap<DerivationId, i64>,
    estimates: HashMap<(DerivationId, ProjectId), (GroupKey, BuildEstimate)>,
    driving_eval: HashMap<DerivationBuildId, EvaluationId>,
    evaluations_by_shared_build: HashMap<DerivationBuildId, Vec<EvaluationId>>,
    entry_points_by_derivation: HashMap<DerivationId, Vec<MEntryPoint>>,
    critical_path_cache: Arc<EvaluationCriticalPathCache>,
    prioritized_by_eval: HashSet<DerivationBuildId>,
    build_request_by_eval: HashSet<DerivationBuildId>,
    ifd_lifted: HashSet<DerivationBuildId>,
    project_store_path_mappers: HashMap<ProjectId, StorePathMapper>,
    config: AssignConfig,
}

struct AssignConfig {
    default_timeout_secs: Option<u64>,
    default_max_silent_secs: Option<u64>,
    max_timeout_secs: Option<u64>,
    max_silent_secs: Option<u64>,
}

impl AssignConfig {
    fn from_config(config: &RuntimeConfig) -> Self {
        Self {
            default_timeout_secs: nonzero(config.build.default_timeout_secs),
            default_max_silent_secs: nonzero(config.build.default_max_silent_secs),
            max_timeout_secs: nonzero(config.build.max_timeout_secs),
            max_silent_secs: nonzero(config.build.max_silent_secs),
        }
    }
}

impl BuildAssignMaps {
    async fn load(
        ctx: &DbContext,
        shared_builds: &[MDerivationBuild],
        scoring: Option<&Scoring>,
        waited_imports: &[DerivationBuildId],
        critical_path_cache: Arc<EvaluationCriticalPathCache>,
        stats: &MinuteStats,
    ) -> anyhow::Result<Self> {
        // Every load below must propagate its error and abort the pass. Reading a failed query as
        // no rows was dispatching builds against phantom-empty inputs.
        let (db, config) = (&ctx.worker_db, &*ctx.config);
        let drv_ids: Vec<DerivationId> = shared_builds.iter().map(|a| a.derivation).collect();

        let mut driving_eval: HashMap<DerivationBuildId, EvaluationId> = HashMap::new();
        let jobs_by_drv =
            gradient_db::graph::reachability::build_jobs_for_derivations(db, &drv_ids).await?;
        let mut evaluations_by_shared_build: HashMap<DerivationBuildId, Vec<EvaluationId>> =
            HashMap::new();
        for shared_build in shared_builds {
            let evals = jobs_by_drv
                .get(&shared_build.derivation)
                .map(|jobs| jobs.iter().map(|j| j.evaluation).collect())
                .unwrap_or_default();
            evaluations_by_shared_build.insert(shared_build.id, evals);
        }

        let eval_ids: Vec<EvaluationId> = evaluations_by_shared_build
            .values()
            .flatten()
            .copied()
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();

        let derivations = gradient_db::graph::reachability::derivations_by_id(db, &drv_ids).await?;

        let evaluations: HashMap<EvaluationId, MEvaluation> =
            by_ids::<EEvaluation, _>(db, &eval_ids).await?;

        for (shared_build_id, eval_list) in &evaluations_by_shared_build {
            let chosen = eval_list
                .iter()
                .find(|e| {
                    evaluations
                        .get(*e)
                        .is_some_and(|ev| !ev.status.is_terminal())
                })
                .or_else(|| eval_list.first());
            if let Some(e) = chosen {
                driving_eval.insert(*shared_build_id, *e);
            }
        }

        let prioritized_by_eval =
            lifted_by_live_eval(&evaluations_by_shared_build, &evaluations, |ev| {
                ev.prioritized
            });

        let task_ids: Vec<TaskId> = evaluations
            .values()
            .filter_map(|e| e.task)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let task_rows = gradient_db::fetch_in_chunks(&task_ids, |chunk| async move {
            ETask::find().filter(CTask::Id.is_in(chunk)).all(db).await
        })
        .await?;
        let build_request_tasks: HashSet<TaskId> = task_rows
            .iter()
            .filter(|t| gradient_db::build_request_task::is_build_request_task(t))
            .map(|t| t.id)
            .collect();
        let build_request_by_eval =
            lifted_by_live_eval(&evaluations_by_shared_build, &evaluations, |ev| {
                ev.task.is_some_and(|t| build_request_tasks.contains(&t))
            });
        let tasks: HashMap<TaskId, MTask> = task_rows.into_iter().map(|t| (t.id, t)).collect();
        let entry_points_by_derivation =
            load_entry_points(db, &evaluations, &tasks, &drv_ids).await?;

        let ifd_lifted =
            gradient_db::scheduling::priority::import_lifted_shared_builds(db, waited_imports)
                .await?;

        let (features_by_drv, feature_names) = required_feature_ids_and_names(db, &drv_ids).await?;
        let dep_edges = build_dependency_edges(db, &drv_ids).await?;

        let mut deps_by_drv: HashMap<DerivationId, Vec<DerivationId>> = HashMap::new();
        let mut named_inputs: HashMap<(DerivationId, DerivationId), &[String]> = HashMap::new();
        for e in &dep_edges {
            deps_by_drv
                .entry(e.derivation)
                .or_default()
                .push(e.dependency);
            if let Some(names) = &e.dependency_outputs {
                named_inputs.insert((e.derivation, e.dependency), names);
            }
        }
        let dep_counts: HashMap<DerivationId, u32> = deps_by_drv
            .iter()
            .map(|(k, v)| (*k, clamp_to_u32(v.len())))
            .collect();

        let dep_drv_ids: Vec<DerivationId> = dep_edges
            .iter()
            .map(|e| e.dependency)
            .collect::<HashSet<DerivationId>>()
            .into_iter()
            .collect();

        let outputs_by_drv: HashMap<DerivationId, Vec<MDerivationOutput>> =
            if dep_drv_ids.is_empty() {
                HashMap::new()
            } else {
                let outs = gradient_db::fetch_in_chunks(&dep_drv_ids, |chunk| async move {
                    EDerivationOutput::find()
                        .filter(CDerivationOutput::Derivation.is_in(chunk))
                        .all(db)
                        .await
                })
                .await?;
                let mut map: HashMap<DerivationId, Vec<MDerivationOutput>> = HashMap::new();
                for o in outs {
                    map.entry(o.derivation).or_default().push(o);
                }
                map
            };

        let mut direct_input_hashes: HashMap<DerivationId, Vec<String>> = HashMap::new();
        for (drv_id, dep_drvs) in &deps_by_drv {
            let hashes = dep_drvs
                .iter()
                .filter_map(|dep_id| Some((dep_id, outputs_by_drv.get(dep_id)?)))
                .flat_map(|(dep_id, outputs)| {
                    let named = named_inputs.get(&(*drv_id, *dep_id));
                    outputs
                        .iter()
                        .filter(move |o| named.is_none_or(|names| names.contains(&o.name)))
                })
                .filter_map(|o| o.hash.clone())
                .collect();
            direct_input_hashes.insert(*drv_id, hashes);
        }
        for (derivation, hash) in load_input_source_hashes(db, &drv_ids).await? {
            direct_input_hashes
                .entry(derivation)
                .or_default()
                .push(hash);
        }
        let input_realisations = input_realisations(db, &deps_by_drv, &dep_drv_ids).await?;

        let mut self_outputs: HashMap<DerivationId, Vec<DerivationOutput>> = HashMap::new();
        let mut output_nar_sizes: HashMap<DerivationId, Option<u64>> = HashMap::new();
        let output_rows = gradient_db::fetch_in_chunks(&drv_ids, |chunk| async move {
            EDerivationOutput::find()
                .filter(CDerivationOutput::Derivation.is_in(chunk))
                .all(db)
                .await
        })
        .await?;
        let unneeded_outputs_by_substitution: HashMap<DerivationId, &Vec<String>> = shared_builds
            .iter()
            .filter(|b| b.cache_available)
            .map(|b| (b.derivation, &b.unneeded_outputs))
            .collect();
        let substituted_outputs: Vec<&MDerivationOutput> = output_rows
            .iter()
            .filter(|o| unneeded_outputs_by_substitution.contains_key(&o.derivation))
            .collect();
        let missing_output_keys =
            verifying_keys_of_missing_outputs(db, &substituted_outputs).await?;
        let mut rows_by_substitution: HashMap<DerivationId, Vec<&MDerivationOutput>> =
            HashMap::new();
        for output in &substituted_outputs {
            rows_by_substitution
                .entry(output.derivation)
                .or_default()
                .push(output);
        }
        let substitution_upload_bytes_per_output_byte = rows_by_substitution
            .iter()
            .filter_map(|(derivation, outputs)| {
                let ratio = uncached_output_compression_ratio(outputs, |output| {
                    missing_output_keys
                        .get(derivation)
                        .is_some_and(|missing| missing.contains_key(&output.name))
                        && !unneeded_outputs_by_substitution[derivation].contains(&output.name)
                })?;
                Some((*derivation, ratio))
            })
            .collect();
        for o in output_rows {
            let path = o.store_path().map(|p| p.full()).unwrap_or_default();
            let size = output_nar_sizes.entry(o.derivation).or_insert(Some(0));
            *size = size.zip(o.nar_size).map(|(sum, n)| sum + n.max(0) as u64);
            self_outputs
                .entry(o.derivation)
                .or_default()
                .push(DerivationOutput { name: o.name, path });
        }

        let closure_sizes_started = Instant::now();
        let (closure_sizes, computed_sizes) = load_closure_sizes(
            db,
            &ctx.memory.derivation_dependencies,
            &derivations,
            scoring.is_some(),
        )
        .await;
        record_pass_duration(stats, "kick.closure_sizes", closure_sizes_started);
        let estimates = match scoring {
            Some(scoring) => {
                let driving_project_by_derivation: HashMap<DerivationId, ProjectId> = shared_builds
                    .iter()
                    .filter_map(|shared_build| {
                        let eval = evaluations.get(driving_eval.get(&shared_build.id)?)?;
                        let project = tasks.get(&eval.task?)?.project;
                        Some((shared_build.derivation, project))
                    })
                    .collect();
                let output_counts: HashMap<DerivationId, usize> = self_outputs
                    .iter()
                    .map(|(id, outputs)| (*id, outputs.len()))
                    .collect();
                let traits_by_derivation = traits_by_derivation(
                    &derivations,
                    &features_by_drv,
                    &feature_names,
                    &output_counts,
                );
                estimates_for(
                    db,
                    scoring,
                    &derivations,
                    &traits_by_derivation,
                    &driving_project_by_derivation,
                    &deps_by_drv,
                    &dep_drv_ids,
                )
                .await?
            }
            None => HashMap::new(),
        };

        Ok(Self {
            derivations,
            evaluations,
            tasks,
            features_by_drv,
            feature_names,
            dep_counts,
            direct_input_hashes,
            direct_input_nodes_by_project: HashMap::new(),
            input_realisations,
            self_outputs,
            missing_output_keys,
            output_nar_sizes,
            substitution_upload_bytes_per_output_byte,
            closure_sizes,
            computed_sizes,
            estimates,
            driving_eval,
            evaluations_by_shared_build,
            entry_points_by_derivation,
            critical_path_cache,
            prioritized_by_eval,
            build_request_by_eval,
            ifd_lifted,
            project_store_path_mappers: HashMap::new(),
            config: AssignConfig::from_config(config),
        })
    }

    fn resolve_project_id(&self, eval: &MEvaluation) -> Option<ProjectId> {
        Some(self.tasks.get(&eval.task?)?.project)
    }

    fn live_evaluations(&self) -> HashMap<EvaluationId, ProjectId> {
        self.evaluations
            .iter()
            .filter(|(_, evaluation)| !evaluation.status.is_terminal())
            .filter_map(|(id, evaluation)| Some((*id, self.resolve_project_id(evaluation)?)))
            .collect()
    }

    async fn load_build_input_store_paths(
        &mut self,
        db: &WorkerDb,
        shared_builds: &[MDerivationBuild],
        pending_build_nodes: &PendingBuildNodeMap,
    ) -> anyhow::Result<()> {
        let mut hashes_by_project: HashMap<ProjectId, HashSet<String>> = HashMap::new();
        for shared_build in shared_builds {
            let project = self
                .driving_eval
                .get(&shared_build.id)
                .and_then(|evaluation| self.evaluations.get(evaluation))
                .and_then(|evaluation| self.resolve_project_id(evaluation));
            let hashes = self.direct_input_hashes.get(&shared_build.derivation);
            if let (Some(project), Some(hashes), false) =
                (project, hashes, shared_build.cache_available)
            {
                hashes_by_project
                    .entry(project)
                    .or_default()
                    .extend(hashes.iter().cloned());
            }
        }
        for (project, hashes) in hashes_by_project {
            let mapper = self.project_store_path_mappers.get(&project);
            let nodes = pending_build_nodes
                .load_missing_nodes(db, project, mapper, hashes)
                .await?;
            self.direct_input_nodes_by_project.insert(project, nodes);
        }
        Ok(())
    }

    fn estimate_of(&self, derivation: DerivationId, project: ProjectId) -> BuildEstimate {
        let mut estimate = self
            .estimates
            .get(&(derivation, project))
            .map(|(_, estimate)| estimate.clone())
            .unwrap_or_default();
        if let Some(Some(size)) = self.output_nar_sizes.get(&derivation) {
            estimate.output_nar_bytes = Some(*size);
            estimate.output_nar_bytes_known = true;
        }
        if let Some(ratio) = self
            .substitution_upload_bytes_per_output_byte
            .get(&derivation)
        {
            estimate.compressed_per_output_byte = Some(*ratio);
        }
        estimate
    }

    fn outputs_to_produce(
        &self,
        shared_build: &MDerivationBuild,
        substitute: bool,
    ) -> Vec<DerivationOutput> {
        let outputs = self
            .self_outputs
            .get(&shared_build.derivation)
            .cloned()
            .unwrap_or_default();
        if !substitute {
            return outputs;
        }

        outputs
            .into_iter()
            .filter(|o| !shared_build.unneeded_outputs.contains(&o.name))
            .collect()
    }

    fn verifying_keys(
        &self,
        derivation: DerivationId,
        outputs: &[DerivationOutput],
    ) -> Vec<Option<String>> {
        let Some(missing) = self.missing_output_keys.get(&derivation) else {
            return Vec::new();
        };
        outputs
            .iter()
            .filter_map(|o| missing.get(&o.name).cloned())
            .collect()
    }

    fn required_features(&self, derivation_id: DerivationId) -> Vec<String> {
        self.features_by_drv
            .get(&derivation_id)
            .map(|ids| {
                ids.iter()
                    .filter_map(|i| self.feature_names.get(i).cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn compile_cache_settings(
        &self,
        shared_build: &MDerivationBuild,
        derivation: &MDerivation,
        driving: EvaluationId,
        kind: BuildSpecKind,
    ) -> Option<CompileCache> {
        if kind != BuildSpecKind::Build
            || derivation.is_fixed_output
            || !derivation.architecture.ends_with("-linux")
        {
            return None;
        }
        let entry_points = self
            .entry_points_by_derivation
            .get(&derivation.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let waiting: Vec<AwaitingBuildEvaluation<'_>> = self
            .evaluations_by_shared_build
            .get(&shared_build.id)?
            .iter()
            .filter_map(|id| self.evaluations.get(id))
            .map(|evaluation| AwaitingBuildEvaluation {
                evaluation,
                task: evaluation.task.and_then(|task| self.tasks.get(&task)),
                entry_point_names: entry_points
                    .iter()
                    .filter(|entry_point| entry_point.evaluation == evaluation.id)
                    .map(|entry_point| entry_point.eval.as_str())
                    .collect(),
            })
            .collect();
        compile_cache_settings_for_build(&waiting, driving, shared_build.attempt)
    }

    fn classify_assignment(&self, shared_build: &MDerivationBuild) -> AssignOutcome {
        let Some(derivation) = self.derivations.get(&shared_build.derivation) else {
            return AssignOutcome::Skip("derivation not found for shared build");
        };
        let Some(eval_id) = self.driving_eval.get(&shared_build.id).copied() else {
            return AssignOutcome::Skip("no driving evaluation for shared build");
        };
        let Some(eval) = self.evaluations.get(&eval_id) else {
            return AssignOutcome::Skip("driving evaluation row not found");
        };
        let Some(project_id) = self.resolve_project_id(eval) else {
            return AssignOutcome::Skip("could not resolve project_id for shared build");
        };

        let kind = decide_build_spec_kind(
            shared_build.cache_available,
            &derivation.architecture,
            derivation.is_fixed_output,
        );
        let (job_id, pending) =
            self.assemble_job(shared_build, derivation, eval_id, project_id, kind);
        AssignOutcome::Assign(job_id, Box::new(pending))
    }

    fn assemble_job(
        &self,
        shared_build: &MDerivationBuild,
        derivation: &MDerivation,
        eval_id: EvaluationId,
        project_id: ProjectId,
        kind: BuildSpecKind,
    ) -> (String, PendingComputeJob) {
        let job_id = crate::jobs::build_job_key(shared_build.id);
        let substitute = kind == BuildSpecKind::Substitute;
        let anywhere = kind != BuildSpecKind::Build;
        let requirement = if anywhere {
            BuildRequirement {
                architecture: gradient_types::BUILTIN_ARCH.to_string(),
                required_features: Vec::new(),
            }
        } else {
            BuildRequirement {
                architecture: derivation.architecture.clone(),
                required_features: self.required_features(shared_build.derivation),
            }
        };
        let build_job = ComputeJob {
            build: BuildSpec {
                build_id: shared_build.id.to_string(),
                drv_path: derivation.store_path(),
                kind,
                is_fixed_output: derivation.is_fixed_output,
                outputs: self.outputs_to_produce(shared_build, substitute),
                timeout_secs: resolve_limit(
                    derivation.timeout_secs,
                    self.config.default_timeout_secs,
                    self.config.max_timeout_secs,
                ),
                max_silent_secs: resolve_limit(
                    derivation.max_silent_secs,
                    self.config.default_max_silent_secs,
                    self.config.max_silent_secs,
                ),
                build_cores: None,
                input_realisations: self
                    .input_realisations
                    .get(&shared_build.derivation)
                    .cloned()
                    .unwrap_or_default(),
                compile_cache: self.compile_cache_settings(shared_build, derivation, eval_id, kind),
                ..Default::default()
            },
            requirement,
            steps: ComputeStep::BUILD_JOB.into(),
        };

        let verifying_keys = if substitute {
            self.verifying_keys(shared_build.derivation, &build_job.build.outputs)
        } else {
            Vec::new()
        };
        let mapper = self.project_store_path_mappers.get(&project_id);
        let input_nodes = self
            .direct_input_nodes_by_project
            .get(&project_id)
            .filter(|_| !anywhere);
        let inputs = self
            .direct_input_hashes
            .get(&shared_build.derivation)
            .into_iter()
            .flatten()
            .filter_map(|hash| input_nodes?.get(hash).cloned())
            .collect();
        let outputs = build_job
            .build
            .outputs
            .iter()
            .filter(|output| !output.path.is_empty())
            .map(|output| stored_store_path_to_bloom_filter_probe_words(mapper, &output.path))
            .collect();

        let estimate = self.estimate_of(shared_build.derivation, project_id);
        let (critical_path_seconds, chain) = critical_path_and_rank(
            &self.critical_path_cache,
            shared_build.derivation,
            estimated_build_seconds(&estimate),
        );
        let prioritized =
            shared_build.prioritized || self.prioritized_by_eval.contains(&shared_build.id);
        let pending = PendingComputeJob {
            derivation_build: Some(shared_build.id),
            derivation: shared_build.derivation,
            evaluation_id: eval_id,
            project_id,
            job: build_job,
            build_ram: None,
            shared_direct_input_store_paths_with_probe_words_and_nar_sizes: inputs,
            output_path_bloom_filter_probe_words_after_store_path_mapping: outputs,
            dependency_count: self
                .dep_counts
                .get(&shared_build.derivation)
                .copied()
                .unwrap_or(0),
            critical_path_seconds,
            chain,
            closure_size: self
                .closure_sizes
                .get(&shared_build.derivation)
                .copied()
                .flatten(),
            closure_size_already_stored: derivation.closure_size.is_some(),
            prefer_local_build: derivation.prefer_local_build,
            is_fixed_output: derivation.is_fixed_output,
            estimate,
            history_key: self
                .estimates
                .get(&(shared_build.derivation, project_id))
                .map(|(key, _)| key.clone()),
            queued_at: shared_build.updated_at,
            ready_at: now(),
            rescore_count: 0,
            prioritized,
            build_request: self.build_request_by_eval.contains(&shared_build.id),
            ifd: self.ifd_lifted.contains(&shared_build.id),
            pname: derivation.pname.clone(),
            substitute,
            verifying_keys,
        };

        (job_id, pending)
    }
}

enum AssignOutcome {
    Assign(String, Box<PendingComputeJob>),
    Skip(&'static str),
}

fn uncached_output_compression_ratio(
    outputs: &[&MDerivationOutput],
    is_uploaded: impl Fn(&MDerivationOutput) -> bool,
) -> Option<f64> {
    let size = |bytes: Option<i64>| bytes.filter(|bytes| *bytes > 0).map(|bytes| bytes as f64);
    let mut output_bytes = 0.0;
    let mut upload_bytes = 0.0;
    for output in outputs {
        let nar_size = size(output.nar_size)?;
        output_bytes += nar_size;
        if is_uploaded(output) {
            upload_bytes += size(output.file_size).filter(|compressed| *compressed < nar_size)?;
        }
    }
    (output_bytes > 0.0).then_some(upload_bytes / output_bytes)
}

async fn load_entry_points(
    db: &WorkerDb,
    evaluations: &HashMap<EvaluationId, MEvaluation>,
    tasks: &HashMap<TaskId, MTask>,
    derivations: &[DerivationId],
) -> anyhow::Result<HashMap<DerivationId, Vec<MEntryPoint>>> {
    let evaluation_ids: Vec<EvaluationId> = evaluations
        .values()
        .filter(|evaluation| !evaluation.status.is_terminal())
        .filter(|evaluation| {
            evaluation
                .task
                .and_then(|task| tasks.get(&task))
                .is_some_and(|task| task.enable_compile_cache)
        })
        .map(|evaluation| evaluation.id)
        .collect();
    let mut by_derivation: HashMap<DerivationId, Vec<MEntryPoint>> = HashMap::new();
    if evaluation_ids.is_empty() {
        return Ok(by_derivation);
    }
    let entry_points = gradient_db::fetch_in_chunks(derivations, |chunk| {
        EEntryPoint::find()
            .filter(CEntryPoint::Evaluation.is_in(evaluation_ids.iter().copied()))
            .filter(CEntryPoint::Derivation.is_in(chunk))
            .all(db)
    })
    .await?;
    for entry_point in entry_points {
        by_derivation
            .entry(entry_point.derivation)
            .or_default()
            .push(entry_point);
    }
    Ok(by_derivation)
}

async fn verifying_keys_of_missing_outputs(
    db: &WorkerDb,
    outputs: &[&MDerivationOutput],
) -> anyhow::Result<HashMap<DerivationId, HashMap<String, Option<String>>>> {
    let wanted: Vec<(DerivationId, String)> = outputs
        .iter()
        .filter_map(|o| Some((o.derivation, o.hash.clone()?)))
        .collect();
    let stored = gradient_db::store_path_content_variant_reader_choice::highest_ranked_trusted_content_variant_by_derivation_id_and_store_path_hash_for_shared_build_own_outputs(db, &wanted).await?;
    let upstream_ids: Vec<CacheUpstreamId> = outputs
        .iter()
        .filter_map(|o| o.verified_by_upstream)
        .collect();
    let upstreams = by_ids::<ECacheUpstream, _>(db, &upstream_ids).await?;

    let mut keys: HashMap<DerivationId, HashMap<String, Option<String>>> = HashMap::new();
    for o in outputs.iter().filter(|o| {
        !o.hash
            .as_ref()
            .is_some_and(|h| stored.contains_key(&(o.derivation, h.clone())))
    }) {
        let key = o
            .verified_by_upstream
            .and_then(|id| upstreams.get(&id))
            .and_then(|u| u.public_key.clone());
        keys.entry(o.derivation)
            .or_default()
            .insert(o.name.clone(), key);
    }
    Ok(keys)
}

async fn input_realisations(
    db: &WorkerDb,
    deps_by_drv: &HashMap<DerivationId, Vec<DerivationId>>,
    dep_drv_ids: &[DerivationId],
) -> anyhow::Result<HashMap<DerivationId, Vec<Realisation>>> {
    let realised = crate::realisations::realisations_by_derivation(db, dep_drv_ids).await?;
    Ok(deps_by_drv
        .iter()
        .map(|(drv, deps)| {
            let realisations: Vec<Realisation> = deps
                .iter()
                .filter_map(|dep| realised.get(dep))
                .flatten()
                .cloned()
                .collect();
            (*drv, realisations)
        })
        .filter(|(_, realisations)| !realisations.is_empty())
        .collect())
}

async fn load_input_source_hashes(
    db: &WorkerDb,
    derivations: &[DerivationId],
) -> Result<Vec<(DerivationId, String)>, sea_orm::DbErr> {
    gradient_db::fetch_in_chunks(derivations, |chunk| async move {
        EDerivationInputSource::find()
            .select_only()
            .columns([
                CDerivationInputSource::Derivation,
                CDerivationInputSource::Hash,
            ])
            .filter(CDerivationInputSource::Derivation.is_in(chunk))
            .into_tuple()
            .all(db)
            .await
    })
    .await
}

async fn compute_closure_sizes(
    db: &WorkerDb,
    graph: &DependencyGraph,
    derivations: &[DerivationId],
) -> HashMap<DerivationId, i64> {
    gradient_db::graph::closure::transitive_closure_sizes(db, graph, derivations)
        .await
        .unwrap_or_else(|e| {
            error!(error = %e, "failed to compute closure sizes");
            HashMap::new()
        })
}

async fn load_closure_sizes(
    db: &WorkerDb,
    graph: &DependencyGraph,
    derivations: &HashMap<DerivationId, MDerivation>,
    compute_missing: bool,
) -> (
    HashMap<DerivationId, Option<i64>>,
    HashMap<DerivationId, i64>,
) {
    let need: Vec<DerivationId> = derivations
        .iter()
        .filter(|(_, d)| compute_missing && d.closure_size.is_none())
        .map(|(id, _)| *id)
        .collect();
    let computed = compute_closure_sizes(db, graph, &need).await;
    let closure_sizes = derivations
        .iter()
        .map(|(id, d)| (*id, d.closure_size.or_else(|| computed.get(id).copied())))
        .collect();

    (closure_sizes, computed)
}

async fn estimates_for(
    db: &WorkerDb,
    scoring: &Scoring,
    derivations: &HashMap<DerivationId, MDerivation>,
    traits_by_derivation: &HashMap<DerivationId, DerivationTraits>,
    driving_project_by_derivation: &HashMap<DerivationId, ProjectId>,
    deps_by_drv: &HashMap<DerivationId, Vec<DerivationId>>,
    dep_drv_ids: &[DerivationId],
) -> anyhow::Result<HashMap<(DerivationId, ProjectId), (GroupKey, BuildEstimate)>> {
    if let Err(e) = scoring.refresh_build_history(db).await {
        warn!(error = %e, "build history refresh failed; estimating from the samples read before");
    }
    let inputs = gradient_db::graph::reachability::derivations_by_id(db, dep_drv_ids).await?;

    Ok(derivations
        .iter()
        .filter_map(|(id, drv)| Some((id, drv, *driving_project_by_derivation.get(id)?)))
        .map(|(id, drv, project)| {
            let mut input_pnames: Vec<String> = deps_by_drv
                .get(id)
                .into_iter()
                .flatten()
                .filter_map(|dep| inputs.get(dep))
                .map(|dep| dep.history_name().to_owned())
                .collect();
            input_pnames.sort_unstable();
            input_pnames.dedup();
            let key = GroupKey {
                architecture: drv.architecture.clone(),
                pname: drv.history_name().to_owned(),
                input_pnames,
                traits: traits_by_derivation.get(id).cloned().unwrap_or_default(),
            };
            let estimate = scoring.build_history.estimate(&key, *id, project);
            ((*id, project), (key, estimate))
        })
        .collect())
}

fn lifted_by_live_eval(
    jobs_by_shared_build: &HashMap<DerivationBuildId, Vec<EvaluationId>>,
    evaluations: &HashMap<EvaluationId, MEvaluation>,
    lifts: impl Fn(&MEvaluation) -> bool,
) -> HashSet<DerivationBuildId> {
    jobs_by_shared_build
        .iter()
        .filter(|(_, evals)| {
            evals.iter().any(|e| {
                evaluations
                    .get(e)
                    .is_some_and(|ev| lifts(ev) && !ev.status.is_terminal())
            })
        })
        .map(|(shared_build, _)| *shared_build)
        .collect()
}

pub(crate) async fn admit_startable_moves(scheduler: &Scheduler) -> anyhow::Result<()> {
    if scheduler.draining.is_draining().await {
        return Ok(());
    }

    let StartableMoves { entered, left } = scheduler.db.memory.startable_set.take();
    admit_startable_derivations(scheduler, entered, left).await
}

async fn admit_startable_derivations(
    scheduler: &Scheduler,
    entered: HashSet<DerivationId>,
    left: HashSet<DerivationId>,
) -> anyhow::Result<()> {
    if entered.is_empty() && left.is_empty() {
        return Ok(());
    }

    let derivations: Vec<DerivationId> = entered.iter().copied().collect();
    let started = Instant::now();
    scheduler
        .remove_pending_builds_for_derivations(left.into_iter().chain(entered).collect())
        .await;
    record_pass_duration(scheduler.minute_stats, "kick.prune", started);
    let started = Instant::now();
    let shared_builds = gradient_db::graph::promotion::find_startable_shared_builds_among(
        &scheduler.db.worker_db,
        &derivations,
    )
    .await?;
    record_pass_duration(scheduler.minute_stats, "kick.find_startable", started);

    enqueue_startable_shared_builds(scheduler, shared_builds).await
}

pub(crate) async fn resync_startable_set(scheduler: &Scheduler) -> anyhow::Result<()> {
    if scheduler.draining.is_draining().await {
        return Ok(());
    }

    let shared_builds =
        gradient_db::graph::promotion::find_startable_shared_builds(&scheduler.db.worker_db)
            .await?;
    let startable: HashSet<DerivationBuildId> = shared_builds.iter().map(|a| a.id).collect();
    let unfinished_evaluation_ids = unfinished_evaluation_ids(&scheduler.db.worker_db).await?;
    let pruned = scheduler
        .prune_pending_builds(move |b| {
            b.derivation_build
                .is_none_or(|shared_build| !startable.contains(&shared_build))
                || !unfinished_evaluation_ids.contains(&b.evaluation_id)
        })
        .await;
    if pruned > 0 {
        debug!(
            pruned,
            "resync dropped pending builds no longer startable here"
        );
    }

    admit_untracked_startable_builds(scheduler, shared_builds).await
}

const EARLY_ASSIGNMENTS_PER_QUERY: usize = 256;

pub(crate) async fn withdraw_early_assignments(scheduler: &Scheduler) -> anyhow::Result<()> {
    let waiting = scheduler.builds_with_pending_inputs().await;
    for waiting in waiting.chunks(EARLY_ASSIGNMENTS_PER_QUERY) {
        let builds = waiting.iter().map(|(build, _)| *build);
        let inputs = waiting
            .iter()
            .flat_map(|(_, inputs)| inputs.iter().copied());
        let rows = EDerivationBuild::find()
            .filter(
                Condition::any()
                    .add(CDerivationBuild::Id.is_in(builds))
                    .add(CDerivationBuild::Derivation.is_in(inputs)),
            )
            .all(&scheduler.db.worker_db)
            .await?;
        let build_status: HashMap<_, _> = rows.iter().map(|row| (row.id, row.status)).collect();
        let input_status: HashMap<_, _> = rows
            .iter()
            .map(|row| (row.derivation, row.status))
            .collect();
        for (build, inputs) in waiting {
            let can_still_start = match build_status.get(build) {
                Some(BuildStatus::Queued) => true,
                Some(BuildStatus::Created) => inputs.iter().all(|input| {
                    input_status.get(input).is_some_and(|status| {
                        matches!(
                            status,
                            BuildStatus::Created | BuildStatus::Queued | BuildStatus::Building
                        ) || status.is_terminal_success()
                    })
                }),
                _ => false,
            };
            if !can_still_start {
                scheduler
                    .abort_waiting_assignment(
                        &crate::jobs::build_job_key(*build),
                        WAITING_ASSIGNMENT_ABORT_REASON,
                    )
                    .await;
            }
        }
    }
    Ok(())
}

pub(crate) async fn admit_untracked_startable_builds(
    scheduler: &Scheduler,
    shared_builds: Vec<MDerivationBuild>,
) -> anyhow::Result<()> {
    let keys = shared_builds
        .iter()
        .map(|a| crate::jobs::build_job_key(a.id))
        .collect();
    let untracked: HashSet<String> = scheduler.untracked(keys).await.into_iter().collect();
    let entered = shared_builds
        .iter()
        .filter(|a| untracked.contains(&crate::jobs::build_job_key(a.id)))
        .map(|a| a.derivation)
        .collect();
    admit_startable_derivations(scheduler, entered, HashSet::new()).await
}

async fn enqueue_startable_shared_builds(
    scheduler: &Scheduler,
    shared_builds: Vec<MDerivationBuild>,
) -> anyhow::Result<()> {
    if shared_builds.is_empty() {
        return Ok(());
    }

    let started = std::time::Instant::now();
    let ids: Vec<String> = shared_builds
        .iter()
        .map(|a| crate::jobs::build_job_key(a.id))
        .collect();
    let untracked: HashSet<String> = scheduler.untracked(ids).await.into_iter().collect();
    let new_shared_builds: Vec<MDerivationBuild> = shared_builds
        .into_iter()
        .filter(|a| untracked.contains(&crate::jobs::build_job_key(a.id)))
        .collect();
    if new_shared_builds.is_empty() {
        return Ok(());
    }

    let enqueued_ids: Vec<_> = new_shared_builds.iter().map(|a| a.id).collect();
    let membership = Membership::load(&scheduler.db.worker_db, &[], &enqueued_ids, &[]).await?;
    let started_builds = start_loaded_waiting_builds(scheduler, &membership, &enqueued_ids).await;
    let new_shared_builds: Vec<MDerivationBuild> = new_shared_builds
        .into_iter()
        .filter(|build| !started_builds.contains(&build.id))
        .collect();
    if new_shared_builds.is_empty() {
        return Ok(());
    }

    let assign_maps_started = Instant::now();
    let maps = assign_maps(scheduler, &new_shared_builds).await?;
    record_pass_duration(
        scheduler.minute_stats,
        "kick.assign_maps",
        assign_maps_started,
    );

    let enqueue_started = Instant::now();
    let mut enqueued = 0usize;
    for slice in new_shared_builds.chunks(STARTABLE_ENQUEUE_BUDGET) {
        enqueued += enqueue_build_slice(scheduler, &maps, &membership, slice).await;
    }
    record_pass_duration(scheduler.minute_stats, "kick.enqueue", enqueue_started);
    scheduler
        .minute_stats
        .record(metric::ADMITTED_BUILDS, "enqueued", enqueued as f64);

    debug!(
        enqueued,
        elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "startable shared builds enqueued"
    );

    Ok(())
}

async fn start_loaded_waiting_builds(
    scheduler: &Scheduler,
    membership: &Membership,
    shared_builds: &[DerivationBuildId],
) -> HashSet<DerivationBuildId> {
    let single_jobs = shared_builds
        .iter()
        .map(|build| crate::jobs::build_job_key(*build))
        .filter(|job_id| matches!(membership.route(job_id), Route::Single))
        .collect();
    let started = scheduler.start_loaded_waiting_jobs(single_jobs).await;
    if started.is_empty() {
        return HashSet::new();
    }
    let sizes_to_store: Vec<DerivationId> = started
        .iter()
        .filter(|build| !build.closure_size_already_stored)
        .map(|build| build.derivation)
        .collect();
    let closure_sizes = compute_closure_sizes(
        &scheduler.db.worker_db,
        &scheduler.db.memory.derivation_dependencies,
        &sizes_to_store,
    )
    .await
    .into_iter()
    .collect();
    let started: Vec<DerivationBuildId> = started
        .iter()
        .filter_map(|build| build.derivation_build)
        .collect();
    scheduler
        .graph
        .queue_ready_stamp(started.clone(), closure_sizes);
    started.into_iter().collect()
}

async fn enqueue_build_slice(
    scheduler: &Scheduler,
    maps: &BuildAssignMaps,
    membership: &Membership,
    slice: &[MDerivationBuild],
) -> usize {
    let mut routed = Vec::with_capacity(slice.len());
    let mut ready = Vec::with_capacity(slice.len());
    for shared_build in slice {
        match maps.classify_assignment(shared_build) {
            AssignOutcome::Assign(job_id, pending) => {
                let route = membership.route(&job_id);
                if !matches!(route, Route::Held | Route::Dead) {
                    ready.push(shared_build.id);
                }
                routed.push((route, job_id, crate::jobs::PendingJob::Compute(*pending)));
            }
            AssignOutcome::Skip(reason) => {
                error!(derivation_build = %shared_build.id, reason, "dispatch skipped");
            }
        }
    }
    let closure_sizes = slice
        .iter()
        .filter_map(|b| Some((b.derivation, *maps.computed_sizes.get(&b.derivation)?)))
        .collect();

    scheduler.graph.queue_ready_stamp(ready, closure_sizes);
    let enqueued = routed.len();
    match scheduler.enqueue_many_routed(routed).await {
        Ok(()) => enqueued,
        Err(error) => {
            warn!(%error, "The scheduler failed to enqueue startable builds.");
            0
        }
    }
}

async fn assign_maps(
    scheduler: &Scheduler,
    shared_builds: &[MDerivationBuild],
) -> anyhow::Result<BuildAssignMaps> {
    let waited_imports = scheduler.import_waits.waited_builds().await;
    let mut maps = BuildAssignMaps::load(
        &scheduler.db,
        shared_builds,
        scheduler
            .scoring
            .policy
            .uses_history()
            .then_some(&scheduler.scoring),
        &waited_imports,
        Arc::clone(&scheduler.critical_path_cache),
        scheduler.minute_stats,
    )
    .await?;
    let projects: HashSet<ProjectId> = maps.tasks.values().map(|task| task.project).collect();
    maps.project_store_path_mappers = scheduler
        .resolve_store_path_mappers_for_projects(projects)
        .await;
    maps.load_build_input_store_paths(
        &scheduler.db.worker_db,
        shared_builds,
        &scheduler.pending_build_nodes,
    )
    .await?;
    scheduler
        .admitted_evaluations
        .lock()
        .extend(maps.live_evaluations());
    Ok(maps)
}

async fn recompute_critical_paths(
    scheduler: &Scheduler,
    evaluations: &HashMap<EvaluationId, ProjectId>,
    rule: CriticalPathRecomputeRule,
) {
    #[cfg(test)]
    scheduler
        .critical_path_recompute_count
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Refresh operations wait for an in-progress load or sweep of the in-memory dependency graph,
    // then read the loaded graph.
    drop(scheduler.maintenance_state.lock().await);
    let db = &scheduler.db.worker_db;
    let scoring = scheduler
        .scoring
        .policy
        .uses_history()
        .then_some(&scheduler.scoring);
    let refreshed = refresh_critical_paths(
        db,
        &scheduler.db.memory.derivation_dependencies,
        &scheduler.critical_path_cache,
        evaluations,
        rule,
        |derivations, project| own_build_seconds(db, scoring, derivations, project),
    )
    .await;
    match refreshed {
        Ok(evaluations_to_retry) => scheduler
            .admitted_evaluations
            .lock()
            .extend(evaluations_to_retry),
        Err(e) => {
            warn!(error = %e, "Failed to refresh critical path seconds. Pending builds keep their previous rank.");
        }
    }
}

pub(crate) async fn update_pending_ranks(
    scheduler: &Scheduler,
    evaluations: &HashSet<EvaluationId>,
) {
    if evaluations.is_empty() {
        return;
    }
    let ranks = derivation_rank_map(&scheduler.critical_path_cache, evaluations);
    scheduler
        .rerank_pending_builds(move |build| update_pending_build_rank(build, &ranks))
        .await;
}

async fn own_build_seconds(
    db: &WorkerDb,
    scoring: Option<&Scoring>,
    derivations: Vec<DerivationId>,
    project: ProjectId,
) -> anyhow::Result<HashMap<DerivationId, f64>> {
    let estimates = match scoring {
        Some(scoring) => estimates_of_derivations(db, scoring, &derivations, project).await?,
        None => HashMap::new(),
    };
    Ok(derivations
        .iter()
        .map(|derivation| {
            let estimate = estimates
                .get(&(*derivation, project))
                .map_or(&gradient_pool::estimate::NO_ESTIMATE, |(_, estimate)| {
                    estimate
                });
            (*derivation, estimated_build_seconds(estimate))
        })
        .collect())
}

async fn estimates_of_derivations(
    db: &WorkerDb,
    scoring: &Scoring,
    drv_ids: &[DerivationId],
    project: ProjectId,
) -> anyhow::Result<HashMap<(DerivationId, ProjectId), (GroupKey, BuildEstimate)>> {
    let derivations = gradient_db::graph::reachability::derivations_by_id(db, drv_ids).await?;
    let (features_by_drv, feature_names) = required_feature_ids_and_names(db, drv_ids).await?;
    let mut deps_by_drv: HashMap<DerivationId, Vec<DerivationId>> = HashMap::new();
    for edge in build_dependency_edges(db, drv_ids).await? {
        deps_by_drv
            .entry(edge.derivation)
            .or_default()
            .push(edge.dependency);
    }
    let dep_drv_ids: Vec<DerivationId> = deps_by_drv
        .values()
        .flatten()
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let output_counts = output_counts(db, drv_ids).await?;
    let traits = traits_by_derivation(
        &derivations,
        &features_by_drv,
        &feature_names,
        &output_counts,
    );
    let projects: HashMap<DerivationId, ProjectId> =
        drv_ids.iter().map(|id| (*id, project)).collect();

    estimates_for(
        db,
        scoring,
        &derivations,
        &traits,
        &projects,
        &deps_by_drv,
        &dep_drv_ids,
    )
    .await
}

async fn output_counts(
    db: &WorkerDb,
    drv_ids: &[DerivationId],
) -> anyhow::Result<HashMap<DerivationId, usize>> {
    let outputs = gradient_db::fetch_in_chunks(drv_ids, |chunk| async move {
        EDerivationOutput::find()
            .filter(CDerivationOutput::Derivation.is_in(chunk))
            .all(db)
            .await
    })
    .await?;
    let mut counts: HashMap<DerivationId, usize> = HashMap::new();
    for output in outputs {
        *counts.entry(output.derivation).or_insert(0) += 1;
    }
    Ok(counts)
}

async fn required_feature_ids_and_names(
    db: &WorkerDb,
    drv_ids: &[DerivationId],
) -> anyhow::Result<(
    HashMap<DerivationId, Vec<FeatureId>>,
    HashMap<FeatureId, String>,
)> {
    let feature_edges = gradient_db::fetch_in_chunks(drv_ids, |chunk| async move {
        EDerivationFeature::find()
            .filter(CDerivationFeature::Derivation.is_in(chunk))
            .all(db)
            .await
    })
    .await?;
    let mut features_by_drv: HashMap<DerivationId, Vec<FeatureId>> = HashMap::new();
    for e in &feature_edges {
        features_by_drv
            .entry(e.derivation)
            .or_default()
            .push(e.feature);
    }
    if feature_edges.is_empty() {
        return Ok((features_by_drv, HashMap::new()));
    }

    let feature_ids: Vec<FeatureId> = feature_edges.iter().map(|e| e.feature).collect();
    let feature_names = gradient_db::fetch_in_chunks(&feature_ids, |chunk| async move {
        EFeature::find()
            .filter(CFeature::Id.is_in(chunk))
            .filter(CFeature::Kind.eq(gradient_entity::feature::FeatureKind::Feature))
            .all(db)
            .await
    })
    .await?
    .into_iter()
    .map(|f| (f.id, f.name))
    .collect();
    Ok((features_by_drv, feature_names))
}

async fn build_dependency_edges(
    db: &WorkerDb,
    drv_ids: &[DerivationId],
) -> anyhow::Result<Vec<MDerivationDependency>> {
    Ok(gradient_db::fetch_in_chunks(drv_ids, |chunk| async move {
        EDerivationDependency::find()
            .filter(CDerivationDependency::Derivation.is_in(chunk))
            .all(db)
            .await
    })
    .await?)
}

fn traits_by_derivation(
    derivations: &HashMap<DerivationId, MDerivation>,
    features_by_drv: &HashMap<DerivationId, Vec<FeatureId>>,
    feature_names: &HashMap<FeatureId, String>,
    output_counts: &HashMap<DerivationId, usize>,
) -> HashMap<DerivationId, DerivationTraits> {
    derivations
        .iter()
        .map(|(id, drv)| {
            let mut required_features: Vec<String> = features_by_drv
                .get(id)
                .into_iter()
                .flatten()
                .filter_map(|feature| feature_names.get(feature).cloned())
                .collect();
            required_features.sort_unstable();
            let traits = DerivationTraits {
                required_features,
                prefer_local_build: drv.prefer_local_build,
                outputs: clamp_to_u32(output_counts.get(id).copied().unwrap_or(0)),
            };
            (*id, traits)
        })
        .collect()
}

pub(crate) async fn pending_build_jobs(
    scheduler: &Scheduler,
    shared_builds: Vec<MDerivationBuild>,
) -> anyhow::Result<Vec<(String, PendingComputeJob)>> {
    if shared_builds.is_empty() {
        return Ok(Vec::new());
    }

    let maps = assign_maps(scheduler, &shared_builds).await?;
    Ok(shared_builds
        .iter()
        .filter_map(
            |shared_build| match maps.classify_assignment(shared_build) {
                AssignOutcome::Assign(job_id, pending) => Some((job_id, *pending)),
                AssignOutcome::Skip(_) => None,
            },
        )
        .collect())
}

pub(super) fn nonzero(v: u64) -> Option<u64> {
    (v != 0).then_some(v)
}

pub(super) fn resolve_limit(
    stored: Option<i64>,
    default: Option<u64>,
    max: Option<u64>,
) -> Option<u64> {
    let limit = match stored {
        Some(0) => None,
        Some(v) if v > 0 => Some(v as u64),
        _ => default,
    };
    match (limit, max) {
        (Some(limit), Some(max)) => Some(limit.min(max)),
        (limit, max) => limit.or(max),
    }
}

#[cfg(test)]
mod limit_tests {
    use super::{nonzero, resolve_limit};

    #[test]
    fn per_drv_overrides_default() {
        assert_eq!(resolve_limit(Some(120), Some(3600), None), Some(120));
    }

    #[test]
    fn zero_means_no_limit() {
        assert_eq!(resolve_limit(Some(0), Some(3600), None), None);
        assert_eq!(nonzero(0), None);
    }

    #[test]
    fn falls_back_to_default_when_absent() {
        assert_eq!(resolve_limit(None, Some(3600), None), Some(3600));
        assert_eq!(resolve_limit(None, None, None), None);
    }

    #[test]
    fn instance_limit_caps_every_derivation() {
        assert_eq!(
            resolve_limit(Some(i64::MAX), Some(3600), Some(7200)),
            Some(7200)
        );
        assert_eq!(resolve_limit(Some(0), Some(3600), Some(7200)), Some(7200));
        assert_eq!(resolve_limit(Some(120), Some(3600), Some(7200)), Some(120));
        assert_eq!(resolve_limit(None, Some(9000), Some(7200)), Some(7200));
    }
}

#[cfg(test)]
mod priority_tests {
    use super::*;
    use gradient_entity::evaluation::EvaluationStatus;

    fn eval(status: EvaluationStatus, prioritized: bool) -> MEvaluation {
        MEvaluation {
            id: EvaluationId::now_v7(),
            status,
            prioritized,
            ..Default::default()
        }
    }

    #[test]
    fn only_a_live_prioritized_evaluation_lifts_the_shared_builds_it_names() {
        let live = eval(EvaluationStatus::Building, true);
        let finished = eval(EvaluationStatus::Completed, true);
        let plain = eval(EvaluationStatus::Building, false);
        let (shared, stale, unflagged) = (
            DerivationBuildId::now_v7(),
            DerivationBuildId::now_v7(),
            DerivationBuildId::now_v7(),
        );
        let jobs_by_shared_build = HashMap::from([
            (shared, vec![plain.id, live.id]),
            (stale, vec![finished.id]),
            (unflagged, vec![plain.id]),
        ]);
        let evaluations =
            HashMap::from([(live.id, live), (finished.id, finished), (plain.id, plain)]);

        assert_eq!(
            lifted_by_live_eval(&jobs_by_shared_build, &evaluations, |ev| ev.prioritized),
            HashSet::from([shared])
        );
    }
}

#[cfg(test)]
mod remote_event_tests {
    use super::*;
    use gradient_types::events::access_recheck::MissedEventsNotice;
    use gradient_types::events::graph::StartableSetChanged;
    use gradient_types::events::{Envelope, EventBus, cache};
    use std::time::Duration;

    struct Receiver {
        bus: EventBus,
        build_kick: BuildKick,
        startable_set: StartableSet,
        shutdown: Shutdown,
    }

    impl Receiver {
        fn start() -> Self {
            let receiver = Self {
                bus: EventBus::default(),
                build_kick: BuildKick::default(),
                startable_set: StartableSet::default(),
                shutdown: Shutdown::new(),
            };
            receiver.shutdown.spawn(apply_remote_build_events(
                receiver.bus.subscribe(),
                receiver.build_kick.clone(),
                receiver.startable_set.clone(),
                receiver.shutdown.clone(),
            ));
            receiver
        }

        async fn deliver(&self, event: Event, publisher: Option<ServerInstanceId>) {
            self.bus.publish_envelope(Arc::new(Envelope {
                publisher_instance_id: publisher,
                ..Envelope::now(event)
            }));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        fn take_reload_request(&self) -> bool {
            self.build_kick
                .builds_changed
                .swap(false, Ordering::Relaxed)
        }
    }

    fn moved(entered: DerivationId, left: DerivationId) -> Event {
        StartableSetChanged {
            entered: vec![entered],
            left: vec![left],
        }
        .into()
    }

    #[tokio::test]
    async fn moves_of_another_instance_reach_the_set_and_only_a_missed_event_reloads_it_whole() {
        let receiver = Receiver::start();
        let remote = Some(ServerInstanceId::now_v7());
        let (entered, left) = (DerivationId::now_v7(), DerivationId::now_v7());

        receiver
            .deliver(moved(DerivationId::now_v7(), left), None)
            .await;
        receiver.deliver(cache::Changed {}.into(), remote).await;
        let local_or_unrelated = (
            receiver.startable_set.take(),
            receiver.take_reload_request(),
        );
        receiver.deliver(moved(entered, left), remote).await;
        let remote_moves = (
            receiver.startable_set.take(),
            receiver.take_reload_request(),
        );
        receiver.deliver(MissedEventsNotice {}.into(), None).await;
        let missed = receiver.take_reload_request();
        receiver.shutdown.cancel();

        assert_eq!(local_or_unrelated, (StartableMoves::default(), false));
        assert_eq!(
            remote_moves,
            (
                StartableMoves {
                    entered: HashSet::from([entered]),
                    left: HashSet::from([left]),
                },
                false
            )
        );
        assert!(missed);
    }
}

#[cfg(test)]
mod batch_closure_size_tests {
    use super::*;
    use gradient_db::scheduling::dependency_graph::EvaluationDerivation;

    fn next_random_state(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn build_seeded_random_dag() -> (DependencyGraph, Vec<DerivationId>) {
        let mut state = 0x5eed_0073_u64;
        let ids: Vec<DerivationId> = (0..5_000_u128)
            .map(|index| DerivationId::new(uuid::Uuid::from_u128(index + 1)))
            .collect();
        let mut derivations = Vec::with_capacity(ids.len());
        let mut sizes = Vec::with_capacity(ids.len());
        for (index, &id) in ids.iter().enumerate() {
            let mut build_dependency_ids = Vec::new();
            if index > 0 {
                let dep_count = usize::try_from(1 + (next_random_state(&mut state) % 4))
                    .expect("small dependency count");
                let index_u64 = u64::try_from(index).expect("small node index");
                for _ in 0..dep_count {
                    let dep_index = usize::try_from(next_random_state(&mut state) % index_u64)
                        .expect("dependency index fits usize");
                    build_dependency_ids.push(ids[dep_index]);
                }
            }
            derivations.push(EvaluationDerivation {
                id,
                hash: format!("hash{index:05}"),
                name: format!("d{index}"),
                drv_file_reported: true,
                build_dependency_ids,
            });
            let nar_bytes = i64::try_from(100 + (next_random_state(&mut state) % 10_000))
                .expect("small nar byte size");
            sizes.push((id, nar_bytes));
        }

        let graph = DependencyGraph::default();
        graph.add_derivations(None, &derivations);
        graph.store_output_sizes(&sizes);
        let batch = ids[4_900..5_000].to_vec();
        (graph, batch)
    }

    #[test]
    fn closure_sizes_of_a_batch_equal_the_sizes_of_single_walks() {
        let (graph, batch) = build_seeded_random_dag();
        let walk = graph.collect_closure_batch(&batch);
        assert!(walk.unloaded_roots.is_empty());

        let batch_byte_sizes = walk.closure_byte_sizes(|_, _, cached| cached.unwrap_or(0));
        let batch_node_counts = walk.closure_byte_sizes(|_, _, _| 1);

        let mut expected_byte_sizes = HashMap::with_capacity(batch.len());
        let mut expected_node_counts = HashMap::with_capacity(batch.len());
        for &root in &batch {
            let members = graph
                .closure_member_ids(root)
                .expect("the root is loaded in the graph");
            let total_bytes: i64 = members
                .iter()
                .filter_map(|&member| graph.cached_output_bytes(member))
                .sum();
            expected_byte_sizes.insert(root, total_bytes);
            expected_node_counts.insert(
                root,
                i64::try_from(members.len()).expect("closure size fits i64"),
            );
        }

        assert_eq!(batch_byte_sizes, expected_byte_sizes);
        assert_eq!(batch_node_counts, expected_node_counts);
    }

    #[test]
    fn closure_sizes_of_a_batch_visit_each_node_once() {
        let (graph, batch) = build_seeded_random_dag();
        let mut union = HashSet::new();
        let mut single_walk_visits = 0_usize;
        for &root in &batch {
            let members = graph
                .closure_member_ids(root)
                .expect("the root is loaded in the graph");
            single_walk_visits += members.len();
            union.extend(members);
        }

        let walk = graph.collect_closure_batch(&batch);

        assert!(
            walk.visited_node_count <= union.len() + batch.len(),
            "batch walk visited {} nodes for a union of {} and batch of {}",
            walk.visited_node_count,
            union.len(),
            batch.len()
        );
        assert_eq!(walk.visited_node_count, union.len());
        assert!(
            walk.visited_node_count < single_walk_visits,
            "expected overlapping closures in the test DAG"
        );
    }
}

#[cfg(test)]
mod compression_ratio_tests {
    use super::*;

    fn output(name: &str, nar_size: Option<i64>, file_size: Option<i64>) -> MDerivationOutput {
        MDerivationOutput {
            name: name.into(),
            file_size,
            ..gradient_fixtures::rows::derivation_output(DerivationId::now_v7(), name, nar_size)
        }
    }

    #[test]
    fn only_compressed_sizes_of_uploaded_outputs_count_into_the_ratio() {
        let ratio = |outputs: &[MDerivationOutput]| {
            let outputs: Vec<&MDerivationOutput> = outputs.iter().collect();
            uncached_output_compression_ratio(&outputs, |output| output.name != "stored")
        };
        let out = output("out", Some(600), Some(200));

        assert_eq!(
            ratio(&[out.clone(), output("stored", Some(200), None)]),
            Some(0.25)
        );
        assert_eq!(ratio(&[output("stored", Some(200), None)]), Some(0.0));
        assert_eq!(ratio(&[out.clone(), output("dev", Some(200), None)]), None);
        assert_eq!(ratio(&[output("uncompressed", Some(200), Some(200))]), None);
        assert_eq!(ratio(&[out, output("dev", None, Some(10))]), None);
        assert_eq!(ratio(&[]), None);
    }
}
