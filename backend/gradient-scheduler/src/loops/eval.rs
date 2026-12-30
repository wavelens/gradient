/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Context as _;
use gradient_db::lookup::{by_id, by_ids};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gradient_db::WorkerDb;
use gradient_db::evaluations::dependency_descriptions::load_dependency_description_query;
use gradient_db::evaluations::sbom::{not_sbom, sbom_evaluation_ids_with_stored_source};
use gradient_db::scheduling::assignment_record::{
    evaluations_with_completed_job, exec_job_of_continuation_key,
};
use gradient_entity::dispatched_job::{
    Column as CDispatchedJob, DispatchedJobKind, Entity as EDispatchedJob, Model as MDispatchedJob,
};
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_types::fetch_source_allowlist_and_request_validation::{
    ALLOWED_URI_SCHEMES_FOR_ALL_REMOTE_SOURCES, check_allowed_uri_prefix_has_remote_nix_scheme,
};
use gradient_types::https_git_url_host::https_host_from_repository_url;
use gradient_types::input::{check_repository_url_is_ssh, vec_to_hex};
use gradient_types::wildcard::Wildcard;
use gradient_types::*;
use gradient_util::supervision::{Pass, PassError};
use sea_orm::sea_query::{Expr, ExprTrait, Query, SelectStatement};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

use tokio::sync::Notify;
use tracing::{debug, error, warn};

use crate::Scheduler;
use crate::cluster::{Membership, Route};
use crate::full_caches::park_on_full_caches;
use crate::instance::EvalHistory;
use crate::job_handlers::input::{
    evaluation_fetch_needs_secrets_capability, fetch_needs_secrets_capability,
};
use crate::jobs::{PendingEvalJob, PendingJob, continuation_job_key, parse_eval_job_key};
use crate::missing_download_paths::{
    StorePathNode,
    build_pending_job_shared_inputs_from_stored_path_and_cache_info_pairs_with_optional_project_store_path_mapping,
};
use gradient_db::exec_jobs::continuations::{self, ContinuationRow};
use gradient_entity::store_path_mapping::StorePathMapper;
use gradient_wire::types::{
    DependencyDescriptionQuery, FlakeJob, FlakeStep, JobKind, NixChannelInput, NixChannelPin,
    NixEvaluationFetchUrlAccess, RequiredPath,
};

pub(super) const DEPENDENCY_PACKAGE_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct EvalDispatch {
    pub(crate) scheduler: Arc<Scheduler>,
}

impl Pass for EvalDispatch {
    const NAME: &'static str = "eval-dispatch";
    const BUDGET: Duration = super::ASSIGN_BUDGET;

    fn period(&self) -> Duration {
        super::ASSIGN_TICK
    }

    fn wake(&self) -> Option<Arc<Notify>> {
        Some(Arc::clone(&self.scheduler.db.wake.eval_assign))
    }

    async fn run(&self) -> Result<(), PassError> {
        assign_queued_evals(&self.scheduler)
            .await
            .map_err(Into::into)
    }
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn assign_queued_evals(scheduler: &Scheduler) -> anyhow::Result<()> {
    scheduler.remove_unassigned_dropped_results().await?;
    if scheduler.draining.is_draining().await {
        return Ok(());
    }

    assign_queued_evaluations(scheduler).await?;
    assign_continuations(scheduler).await
}

async fn assign_queued_evaluations(scheduler: &Scheduler) -> anyhow::Result<()> {
    // The open `dispatched_job` row is the durable proof a job is out. The tracker is only the
    // in-memory fast path and is empty after a respawn.
    let evals = EEvaluation::find()
        .filter(CEvaluation::Status.eq(EvaluationStatus::Queued))
        .filter(not_sbom())
        .filter(Expr::exists(open_eval_dispatch()).not())
        .all(&scheduler.db.worker_db)
        .await?;
    let queued: HashSet<EvaluationId> = evals.iter().map(|e| e.id).collect();
    scheduler
        .remove_matching_pending_jobs(JobKind::Flake, move |job| {
            matches!(job, PendingJob::Eval(eval)
                if eval.evaluation_kind != EvaluationKind::Sbom
                    && eval.continuation.is_none()
                    && !queued.contains(&eval.evaluation_id))
        })
        .await;
    let evals = park_on_full_caches(scheduler, evals).await?;
    if evals.is_empty() {
        return Ok(());
    }

    let fetched = evaluations_with_stored_source(&scheduler.db.worker_db, &evals).await?;
    let membership = membership_after_splits(scheduler, &evals, &fetched).await?;
    let routes: HashMap<EvaluationId, Vec<(u16, String, Route)>> = evals
        .iter()
        .map(|e| (e.id, membership.eval_routes(e.id)))
        .collect();
    let keys: Vec<String> = routes
        .values()
        .flatten()
        .map(|(_, key, _)| key.clone())
        .collect();
    let untracked: HashSet<String> = scheduler.untracked(keys).await.into_iter().collect();
    let mut routes = routes;
    for routes in routes.values_mut() {
        routes.retain(|(index, key, route)| {
            untracked.contains(key) && (*index == 0 || !matches!(route, Route::Single))
        });
    }

    let evals: Vec<MEvaluation> = evals
        .into_iter()
        .filter(|e| routes.get(&e.id).is_some_and(|r| !r.is_empty()))
        .collect();
    if evals.is_empty() {
        return Ok(());
    }

    let maps = assign_evaluation_maps(scheduler, &evals).await?;
    let gaps = WorkerCapabilityGaps::load(scheduler).await;
    let eval_history = scheduler.scoring.eval_history.load();
    let mut member_job_queued = false;

    for eval in evals {
        let Some(members) = routes.remove(&eval.id) else {
            continue;
        };
        let single = matches!(members.as_slice(), [(0, _, Route::Single)]);
        let Some(pending) = build_pending_eval_job(
            &eval,
            &maps,
            None,
            single && fetched.contains(&eval.id),
            if single { gaps } else { Default::default() },
            &eval_history,
        ) else {
            continue;
        };

        for (eval_index, job_id, route) in members {
            let is_cluster_member_job = matches!(route, Route::Member(_));
            let pending = PendingEvalJob {
                eval_index,
                job: member_job(&pending.job, eval_index),
                ..pending.clone()
            };
            if let Err(e) = scheduler
                .enqueue_routed(route, job_id.clone(), PendingJob::Eval(pending))
                .await
            {
                error!(error = %e, %job_id, "enqueue_eval_job failed");
                continue;
            }

            member_job_queued |= is_cluster_member_job;
            debug!(evaluation_id = %eval.id, %job_id, "eval job enqueued");
        }
    }
    if member_job_queued {
        scheduler.cluster.wake.notify_one();
    }

    Ok(())
}

#[derive(Clone, Copy, Default)]
pub(super) struct WorkerCapabilityGaps {
    has_idle_worker_without_network: bool,
    has_idle_worker_without_secrets: bool,
}

impl WorkerCapabilityGaps {
    pub(super) async fn load(scheduler: &Scheduler) -> Self {
        Self {
            has_idle_worker_without_network: scheduler.has_idle_eval_only_worker(false).await,
            has_idle_worker_without_secrets: scheduler.has_idle_eval_only_worker(true).await,
        }
    }
}

pub(super) fn build_pending_eval_job(
    eval: &MEvaluation,
    maps: &EvalAssignMaps,
    descriptions: Option<&DependencyDescriptionQuery>,
    has_stored_source: bool,
    gaps: WorkerCapabilityGaps,
    eval_history: &EvalHistory,
) -> Option<PendingEvalJob> {
    let stored_source = eval.flake_source.as_deref().filter(|_| has_stored_source);
    if let Some(source) = stored_source {
        let pending = assemble_eval_job(eval, maps, descriptions, false, eval_history)?;
        return Some(job_for_stored_source(
            eval,
            pending,
            source,
            maps,
            eval_history,
        ));
    }

    let fetch_needs_secrets = eval
        .task
        .and_then(|task| maps.projects.get(&task))
        .is_some_and(|project| {
            evaluation_fetch_needs_secrets_capability(
                *project,
                eval,
                &maps.project_ids_and_repository_hosts_with_https_git_credential,
            )
        });
    let split_fetch = if fetch_needs_secrets {
        gaps.has_idle_worker_without_secrets
    } else {
        gaps.has_idle_worker_without_network
    };
    assemble_eval_job(eval, maps, descriptions, split_fetch, eval_history)
}

pub(crate) async fn assign_continuations(scheduler: &Scheduler) -> anyhow::Result<()> {
    let queued = continuations::queued_untracked(&scheduler.db.worker_db).await?;
    let queued_jobs: HashSet<ExecJobId> = queued.iter().map(|c| c.job).collect();
    scheduler
        .remove_matching_pending_jobs(JobKind::Flake, move |job| {
            matches!(job, PendingJob::Eval(eval)
                if eval.continuation.is_some_and(|job| !queued_jobs.contains(&job)))
        })
        .await;
    if queued.is_empty() {
        return Ok(());
    }

    let keys = queued.iter().map(|c| continuation_job_key(c.job)).collect();
    let untracked: HashSet<String> = scheduler.untracked(keys).await.into_iter().collect();
    let queued: Vec<ContinuationRow> = queued
        .into_iter()
        .filter(|c| untracked.contains(&continuation_job_key(c.job)))
        .collect();
    let evals: Vec<MEvaluation> = queued.iter().map(|c| c.evaluation.clone()).collect();
    let maps = assign_evaluation_maps(scheduler, &evals).await?;
    let eval_history = scheduler.scoring.eval_history.load();

    for continuation in queued {
        let Some(pending) = continuation_eval_job(&continuation, &maps, &eval_history) else {
            continue;
        };
        let job_id = continuation_job_key(continuation.job);
        if let Err(e) = scheduler
            .enqueue_routed(Route::Single, job_id.clone(), PendingJob::Eval(pending))
            .await
        {
            error!(error = %e, %job_id, "enqueue of a continuation eval job failed");
            continue;
        }

        debug!(evaluation_id = %continuation.evaluation.id, %job_id, "continuation eval job enqueued");
    }

    Ok(())
}

fn continuation_eval_job(
    continuation: &ContinuationRow,
    maps: &EvalAssignMaps,
    eval_history: &EvalHistory,
) -> Option<PendingEvalJob> {
    let eval = &continuation.evaluation;
    let pending = assemble_eval_job(eval, maps, None, false, eval_history)?;
    let source = eval.flake_source.as_deref().unwrap_or(&eval.repository);
    let (mut job, required_paths) = flake_job_for_eval_source(
        source,
        continuation.commit_sha.clone(),
        continuation.attributes.clone(),
        false,
        pending.job.input_overrides.clone(),
        None,
    );
    job.run_overrides = pending.job.run_overrides.clone();
    job.nix_evaluation_fetch_url_access = pending.job.nix_evaluation_fetch_url_access.clone();
    job.nix_channels = pending.job.nix_channels.clone();
    job.flake_dir = pending.job.flake_dir.clone();
    job.hide_other_evaluations = pending.job.hide_other_evaluations;
    job.project_id = pending.job.project_id.clone();
    Some(PendingEvalJob {
        job,
        shared_direct_input_store_paths_with_probe_words_and_nar_sizes: maps
            .required_store_paths_to_pending_job_input_store_paths(
                pending.project_id,
                &required_paths,
            ),
        continuation: Some(continuation.job),
        ..pending
    })
}

pub(crate) async fn evaluations_with_stored_source(
    db: &WorkerDb,
    evals: &[MEvaluation],
) -> Result<HashSet<EvaluationId>, sea_orm::DbErr> {
    let ids: Vec<EvaluationId> = evals
        .iter()
        .filter(|e| {
            e.flake_source.is_some()
                && matches!(
                    e.status,
                    EvaluationStatus::Queued | EvaluationStatus::Waiting
                )
        })
        .map(|e| e.id)
        .collect();

    let mut stored = evaluations_with_completed_job(db, &ids).await?;
    stored.extend(sbom_evaluation_ids_with_stored_source(db, &ids).await?);
    Ok(stored)
}

fn job_for_stored_source(
    eval: &MEvaluation,
    pending: PendingEvalJob,
    source: &str,
    maps: &EvalAssignMaps,
    eval_history: &EvalHistory,
) -> PendingEvalJob {
    let mapper = maps.project_store_path_mappers.get(&pending.project_id);
    let mut follow = pending.cached_followup(source.to_owned(), mapper);
    if let Some(task) = follow.task_id {
        follow.estimate = eval_history.for_job(task, &follow.job.steps);
    }
    if let Some(started) = eval.fetch_started_at {
        follow.queued_at = started;
        follow.ready_at = started;
    }
    follow
}

fn member_job(job: &FlakeJob, eval_index: u16) -> FlakeJob {
    let mut job = job.clone();
    if eval_index > 0 {
        job.steps.retain(|step| *step != FlakeStep::FetchFlake);
    }

    job
}

pub(super) fn open_eval_dispatch() -> SelectStatement {
    Query::select()
        .expr(Expr::val(1))
        .from(EDispatchedJob)
        .and_where(
            Expr::col((EDispatchedJob, CDispatchedJob::EvaluationId))
                .equals((gradient_entity::evaluation::Entity, CEvaluation::Id)),
        )
        .and_where(Expr::col((EDispatchedJob, CDispatchedJob::Kind)).eq(DispatchedJobKind::Eval))
        .and_where(Expr::col((EDispatchedJob, CDispatchedJob::FinishedAt)).is_null())
        .to_owned()
}

async fn membership_after_splits(
    scheduler: &Scheduler,
    evals: &[MEvaluation],
    fetched: &HashSet<EvaluationId>,
) -> anyhow::Result<Membership> {
    let db = &scheduler.db.worker_db;
    let ids: Vec<EvaluationId> = evals.iter().map(|e| e.id).collect();
    let membership = Membership::load(db, &ids, &[], &[]).await?;
    scheduler
        .split_decisions
        .keep_only(&ids.iter().copied().collect());
    let mut created = false;
    for eval in evals
        .iter()
        .filter(|e| !membership.has_cluster(e.id) && !fetched.contains(&e.id))
    {
        match scheduler.decide_split(eval).await {
            Ok(split) => created |= split.is_some(),
            Err(e) => warn!(evaluation_id = %eval.id, error = %e, "split decision failed"),
        }
    }

    if !created {
        return Ok(membership);
    }

    Ok(Membership::load(db, &ids, &[], &[]).await?)
}

fn assemble_eval_job(
    eval: &MEvaluation,
    maps: &EvalAssignMaps,
    descriptions: Option<&DependencyDescriptionQuery>,
    split_fetch: bool,
    eval_history: &EvalHistory,
) -> Option<PendingEvalJob> {
    let Some(commit) = maps.commits.get(&eval.commit) else {
        error!(evaluation_id = %eval.id, "commit not found for evaluation");
        return None;
    };

    // An `input_update` evaluation's own commit is blank until the PR is pushed. The fetch is
    // using the base recorded in the sidecar instead.
    let sidecar = maps.sidecars.get(&eval.id);
    let commit_sha = match sidecar {
        Some(s) => s.base_commit.clone(),
        None => vec_to_hex(&commit.hash),
    };

    let input_overrides = maps.overrides.get(&eval.id).cloned().unwrap_or_default();
    let input_update = sidecar.map(|s| gradient_wire::types::InputUpdateSpec {
        generator: s.generator.clone(),
        discover_only: s.discover_only,
        inputs: s
            .target_inputs
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
    });

    let mut wildcards = eval
        .wildcard
        .parse::<Wildcard>()
        .map(|w| w.patterns().to_vec())
        .unwrap_or_else(|_| vec![eval.wildcard.clone()]);
    wildcards.extend(
        eval.skipped_attributes
            .iter()
            .map(|attr| format!("!{attr}")),
    );
    let (mut flake_job, required_paths) = flake_job_for_eval_source(
        &eval.repository,
        commit_sha,
        wildcards,
        split_fetch,
        input_overrides,
        input_update,
    );
    if let Some(query) = descriptions {
        flake_job
            .steps
            .retain(|step| *step == FlakeStep::FetchFlake);
        if !split_fetch {
            flake_job
                .steps
                .push(FlakeStep::EvaluateDependencyDescriptions(query.clone()));
        }
    }
    flake_job.run_overrides = eval
        .run_options
        .as_ref()
        .map(|options| options.exec_block().to_string());

    let Some(task_id) = eval.task else {
        error!(evaluation_id = %eval.id, "evaluation has no task");
        return None;
    };
    let Some(project_id) = maps.projects.get(&task_id).copied() else {
        error!(evaluation_id = %eval.id, %task_id, "could not determine project for evaluation");
        return None;
    };

    flake_job.nix_evaluation_fetch_url_access = maps
        .fetch_url_access_by_task_id
        .get(&task_id)
        .cloned()
        .unwrap_or_default();
    flake_job.nix_channels = maps.nix_channels_for_flake_job(eval.id, project_id);
    flake_job.hide_other_evaluations = !eval.allows_project_credentials_and_privileged_actions;
    flake_job.project_id = Some(project_id.to_string());

    let estimate = eval_history.for_job(task_id, &flake_job.steps);
    let flake_fetch_needs_secrets = fetch_needs_secrets_capability(
        project_id,
        check_repository_url_is_ssh(&eval.repository),
        https_host_from_repository_url(&eval.repository).as_deref(),
        &maps.project_ids_and_repository_hosts_with_https_git_credential,
    );

    Some(PendingEvalJob {
        evaluation_id: eval.id,
        evaluation_kind: eval.kind,
        task_id: eval.task,
        project_id,
        commit_id: eval.commit,
        repository: eval.repository.clone(),
        job: flake_job,
        shared_direct_input_store_paths_with_probe_words_and_nar_sizes: maps
            .required_store_paths_to_pending_job_input_store_paths(project_id, &required_paths),
        queued_at: eval.updated_at,
        ready_at: eval.updated_at,
        rescore_count: 0,
        prioritized: eval.prioritized,
        build_request: maps.build_request_tasks.contains(&task_id),
        estimate,
        walk_mode: eval.walk_mode,
        eval_index: 0,
        continuation: None,
        flake_fetch_needs_secrets,
        derivation_batch_save_failure_message: None,
        allows_project_credentials_and_privileged_actions: eval
            .allows_project_credentials_and_privileged_actions,
    })
}

pub(crate) async fn pending_eval_jobs(
    scheduler: &Scheduler,
    evaluations: Vec<MEvaluation>,
) -> anyhow::Result<Vec<(String, PendingEvalJob)>> {
    if evaluations.is_empty() {
        return Ok(Vec::new());
    }

    let maps = assign_evaluation_maps(scheduler, &evaluations).await?;
    let eval_history = scheduler.scoring.eval_history.load();
    let mut jobs = Vec::with_capacity(evaluations.len());
    for eval in &evaluations {
        let descriptions = match eval.kind {
            EvaluationKind::Sbom => {
                match load_dependency_description_query(
                    &scheduler.db.worker_db,
                    eval.id,
                    DEPENDENCY_PACKAGE_QUERY_TIMEOUT,
                )
                .await
                {
                    Ok(query) => Some(query),
                    Err(e) => {
                        warn!(evaluation_id = %eval.id, error = %e, "Failed to read the packages of the SBOM evaluation. The worker's job went back into the queue.");
                        continue;
                    }
                }
            }
            _ => None,
        };
        let pending = assemble_eval_job(eval, &maps, descriptions.as_ref(), false, &eval_history);
        jobs.extend(pending.map(|job| (crate::jobs::eval_job_key(eval.id, 0), job)));
    }
    Ok(jobs)
}

pub(crate) async fn rebuild_eval_job(
    scheduler: &Scheduler,
    assignment: &MDispatchedJob,
) -> anyhow::Result<PendingEvalJob> {
    let job_id = assignment.job_id.as_deref().unwrap_or_default();
    anyhow::ensure!(
        assignment.kind == DispatchedJobKind::Eval,
        "job {job_id} is not an eval job"
    );
    let evaluation = by_id::<EEvaluation, _>(&scheduler.db.worker_db, assignment.evaluation_id)
        .await?
        .with_context(|| {
            format!(
                "evaluation {} does not exist in the database",
                assignment.evaluation_id
            )
        })?;
    let (_, pending) = pending_eval_jobs(scheduler, vec![evaluation])
        .await?
        .pop()
        .with_context(|| {
            format!(
                "Failed to rebuild the job for evaluation {}",
                assignment.evaluation_id
            )
        })?;
    let eval_index = parse_eval_job_key(job_id).map_or(0, |(_, index)| index);
    Ok(PendingEvalJob {
        eval_index,
        job: member_job(&pending.job, eval_index),
        continuation: exec_job_of_continuation_key(job_id),
        ..pending
    })
}

pub(super) async fn assign_evaluation_maps(
    scheduler: &Scheduler,
    evals: &[MEvaluation],
) -> anyhow::Result<EvalAssignMaps> {
    let mut maps = EvalAssignMaps::load(
        &scheduler.db.worker_db,
        evals,
        &scheduler.allowed_uri_prefixes,
    )
    .await?;
    maps.project_store_path_mappers = scheduler
        .resolve_store_path_mappers_for_projects(maps.projects.values().copied())
        .await;
    Ok(maps)
}

pub(super) struct EvalAssignMaps {
    commits: HashMap<CommitId, MCommit>,
    sidecars: HashMap<EvaluationId, gradient_entity::evaluation_input_update::Model>,
    overrides: HashMap<EvaluationId, Vec<gradient_wire::types::FlakeInputOverride>>,
    projects: HashMap<TaskId, ProjectId>,
    nix_channels: HashMap<ProjectId, Vec<NixChannelInput>>,
    locked_channel_pins: HashMap<EvaluationId, Vec<NixChannelInput>>,
    fetch_url_access_by_task_id: HashMap<TaskId, NixEvaluationFetchUrlAccess>,
    build_request_tasks: HashSet<TaskId>,
    project_ids_and_repository_hosts_with_https_git_credential: HashSet<(ProjectId, String)>,
    project_store_path_mappers: HashMap<ProjectId, StorePathMapper>,
}

impl EvalAssignMaps {
    async fn load(
        db: &WorkerDb,
        evals: &[MEvaluation],
        allowed_uri_prefixes: &[String],
    ) -> Result<Self, sea_orm::DbErr> {
        use sea_orm::QueryOrder;

        let commit_ids: Vec<CommitId> = evals
            .iter()
            .map(|e| e.commit)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let commits = by_ids::<ECommit, _>(db, &commit_ids).await?;

        let update_ids: Vec<EvaluationId> = evals
            .iter()
            .filter(|e| e.kind == EvaluationKind::InputUpdate)
            .map(|e| e.id)
            .collect();
        use gradient_entity::evaluation_input_update as eiu;
        let sidecars = gradient_db::fetch_in_chunks(&update_ids, |chunk| async move {
            eiu::Entity::find()
                .filter(eiu::Column::Evaluation.is_in(chunk))
                .all(db)
                .await
        })
        .await?
        .into_iter()
        .map(|s| (s.evaluation, s))
        .collect();

        let eval_ids: Vec<EvaluationId> = evals.iter().map(|e| e.id).collect();
        use gradient_entity::evaluation_flake_input_override as efio;
        let mut overrides: HashMap<EvaluationId, Vec<gradient_wire::types::FlakeInputOverride>> =
            HashMap::new();
        for r in gradient_db::fetch_in_chunks(&eval_ids, |chunk| async move {
            efio::Entity::find()
                .filter(efio::Column::Evaluation.is_in(chunk))
                .order_by_asc(efio::Column::InputName)
                .all(db)
                .await
        })
        .await?
        {
            overrides.entry(r.evaluation).or_default().push(
                gradient_wire::types::FlakeInputOverride {
                    input_name: r.input_name,
                    url: r.url,
                },
            );
        }

        let task_ids: Vec<TaskId> = evals
            .iter()
            .filter_map(|e| e.task)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let tasks = gradient_db::fetch_in_chunks(&task_ids, |chunk| async move {
            ETask::find().filter(CTask::Id.is_in(chunk)).all(db).await
        })
        .await?;
        let projects: HashMap<TaskId, ProjectId> =
            tasks.iter().map(|t| (t.id, t.project)).collect();
        let fetch_url_access_by_task_id = tasks
            .iter()
            .map(|task| {
                (
                    task.id,
                    build_nix_evaluation_fetch_url_access(task, allowed_uri_prefixes),
                )
            })
            .collect();
        let build_request_tasks = tasks
            .iter()
            .filter(|t| gradient_db::build_request_task::is_build_request_task(t))
            .map(|t| t.id)
            .collect();
        let project_ids: Vec<ProjectId> = projects
            .values()
            .copied()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let project_ids_and_repository_hosts_with_https_git_credential =
            gradient_db::project_git_https_credentials::list_project_host_pairs_with_https_git_credential_for_project_ids(
                db,
                &project_ids,
            )
            .await?;

        let enabled_project_ids: Vec<ProjectId> =
            gradient_db::fetch_in_chunks(&project_ids, |chunk| async move {
                EProject::find()
                    .filter(CProject::Id.is_in(chunk))
                    .filter(CProject::EnableNixChannels.eq(true))
                    .all(db)
                    .await
            })
            .await?
            .into_iter()
            .map(|project| project.id)
            .collect();
        let mut nix_channels: HashMap<ProjectId, Vec<NixChannelInput>> = enabled_project_ids
            .iter()
            .map(|project| (*project, Vec::new()))
            .collect();
        for channel in gradient_db::fetch_in_chunks(&enabled_project_ids, |chunk| async move {
            EProjectNixChannel::find()
                .filter(CProjectNixChannel::Project.is_in(chunk))
                .order_by_asc(CProjectNixChannel::Name)
                .all(db)
                .await
        })
        .await?
        {
            nix_channels
                .entry(channel.project)
                .or_default()
                .push(NixChannelInput {
                    url: gradient_types::nix_channel::nix_channel_tarball_url(&channel.url),
                    name: channel.name,
                    pin: None,
                });
        }

        let mut locked_channel_pins: HashMap<EvaluationId, Vec<NixChannelInput>> = HashMap::new();
        for pin in gradient_db::fetch_in_chunks(&eval_ids, |chunk| async move {
            EEvaluationChannelPin::find()
                .filter(CEvaluationChannelPin::Evaluation.is_in(chunk))
                .order_by_asc(CEvaluationChannelPin::Name)
                .all(db)
                .await
        })
        .await?
        {
            locked_channel_pins
                .entry(pin.evaluation)
                .or_default()
                .push(NixChannelInput {
                    name: pin.name,
                    url: pin.url,
                    pin: Some(NixChannelPin {
                        locked_url: pin.locked_url,
                        nar_hash: pin.nar_hash,
                        last_modified: pin.last_modified,
                    }),
                });
        }

        let fork_pr_pin_evaluations: Vec<(EvaluationId, ProjectId)> = evals
            .iter()
            .filter(|eval| {
                !eval.allows_project_credentials_and_privileged_actions
                    && !locked_channel_pins.contains_key(&eval.id)
            })
            .filter_map(|eval| Some((eval.id, *projects.get(&eval.task?)?)))
            .filter(|(_, project)| nix_channels.contains_key(project))
            .collect();
        let pin_project_ids: Vec<ProjectId> = fork_pr_pin_evaluations
            .iter()
            .map(|(_, project)| *project)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let newest_pins = gradient_db::evaluation_channel_pins::list_newest_pins_for_projects(
            db,
            &pin_project_ids,
        )
        .await?;
        for (evaluation, project) in fork_pr_pin_evaluations {
            let mut channels = nix_channels[&project].clone();
            for channel in &mut channels {
                channel.pin = newest_pins
                    .iter()
                    .find(|pin| {
                        pin.project == project && pin.name == channel.name && pin.url == channel.url
                    })
                    .map(|pin| NixChannelPin {
                        locked_url: pin.locked_url.clone(),
                        nar_hash: pin.nar_hash.clone(),
                        last_modified: pin.last_modified,
                    });
            }
            locked_channel_pins.insert(evaluation, channels);
        }

        Ok(Self {
            commits,
            sidecars,
            overrides,
            projects,
            nix_channels,
            locked_channel_pins,
            fetch_url_access_by_task_id,
            build_request_tasks,
            project_ids_and_repository_hosts_with_https_git_credential,
            project_store_path_mappers: HashMap::new(),
        })
    }

    fn nix_channels_for_flake_job(
        &self,
        evaluation: EvaluationId,
        project: ProjectId,
    ) -> Option<Vec<NixChannelInput>> {
        self.locked_channel_pins
            .get(&evaluation)
            .or_else(|| self.nix_channels.get(&project))
            .cloned()
    }

    fn required_store_paths_to_pending_job_input_store_paths(
        &self,
        project: ProjectId,
        required: &[RequiredPath],
    ) -> Arc<[Arc<StorePathNode>]> {
        build_pending_job_shared_inputs_from_stored_path_and_cache_info_pairs_with_optional_project_store_path_mapping(
            self.project_store_path_mappers.get(&project),
            required.iter().map(|path| {
                (
                    path.path.as_str(),
                    path.cache_info.as_ref(),
                )
            }),
        )
    }
}

fn build_nix_evaluation_fetch_url_access(
    task: &MTask,
    allowed_uri_prefixes: &[String],
) -> NixEvaluationFetchUrlAccess {
    if !task.restrict_evaluation_fetches
        || gradient_db::build_request_task::is_build_request_task(task)
    {
        return NixEvaluationFetchUrlAccess::LockedInputsPlusExtraUrlPrefixes {
            extra_allowed_uri_prefixes: ALLOWED_URI_SCHEMES_FOR_ALL_REMOTE_SOURCES
                .iter()
                .map(|scheme| (*scheme).to_owned())
                .collect(),
        };
    }

    NixEvaluationFetchUrlAccess::LockedInputsPlusExtraUrlPrefixes {
        extra_allowed_uri_prefixes: allowed_uri_prefixes
            .iter()
            .chain(&task.extra_allowed_uri_prefixes)
            .filter_map(|prefix| {
                check_allowed_uri_prefix_has_remote_nix_scheme(prefix)
                    .inspect_err(|error| {
                        warn!(task_id = %task.id, %prefix, %error, "The scheduler dropped the extra allowed URL prefix for the task. The prefix did not start with an allowed remote source scheme.");
                    })
                    .ok()
            })
            .collect(),
    }
}

pub(crate) fn flake_job_for_eval_source(
    repository: &str,
    commit_sha: String,
    wildcards: Vec<String>,
    split_fetch: bool,
    input_overrides: Vec<gradient_wire::types::FlakeInputOverride>,
    input_update: Option<gradient_wire::types::InputUpdateSpec>,
) -> (FlakeJob, Vec<RequiredPath>) {
    use gradient_wire::types::FlakeSource;

    if repository.starts_with("/nix/store/") {
        let steps = if split_fetch {
            vec![FlakeStep::FetchFlake]
        } else {
            vec![
                FlakeStep::FetchFlake,
                FlakeStep::EvaluateFlake,
                FlakeStep::EvaluateDerivations,
            ]
        };
        let job = FlakeJob {
            steps,
            source: FlakeSource::Cached {
                store_path: repository.to_owned(),
                commit: (!commit_sha.bytes().all(|b| b == b'0')).then_some(commit_sha),
            },
            wildcards,
            timeout_secs: None,
            input_overrides,
            input_update,
            flake_dir: None,
            run_overrides: None,
            nix_evaluation_fetch_url_access: Default::default(),
            nix_channels: None,
            hide_other_evaluations: false,
            project_id: None,
        };
        let required = vec![RequiredPath {
            path: repository.to_owned(),
            cache_info: None,
        }];

        return (job, required);
    }

    let steps = if split_fetch {
        vec![FlakeStep::FetchFlake]
    } else {
        vec![
            FlakeStep::FetchFlake,
            FlakeStep::EvaluateFlake,
            FlakeStep::EvaluateDerivations,
        ]
    };
    let location = gradient_types::RepositoryLocation::of(repository);
    let job = FlakeJob {
        steps,
        source: FlakeSource::Repository {
            url: location.clone_url.to_owned(),
            commit: commit_sha,
            fetch_submodules: location.fetch_submodules,
        },
        wildcards,
        timeout_secs: None,
        input_overrides,
        input_update,
        flake_dir: location.flake_dir.map(str::to_owned),
        run_overrides: None,
        nix_evaluation_fetch_url_access: Default::default(),
        nix_channels: None,
        hide_other_evaluations: false,
        project_id: None,
    };

    (job, Vec::new())
}

pub(crate) async fn project_id_for_eval(db: &WorkerDb, eval: &MEvaluation) -> Option<ProjectId> {
    let task_id = eval.task.or_else(|| {
        error!(evaluation_id = %eval.id, "evaluation has no task");
        None
    })?;
    match by_id::<ETask, _>(db, task_id).await {
        Ok(Some(p)) => Some(p.project),
        Ok(None) => None,
        Err(e) => {
            error!(error = %e, %task_id, "failed to load task for eval");
            None
        }
    }
}

#[cfg(test)]
mod eval_source_tests {
    use super::{
        EvalAssignMaps, build_nix_evaluation_fetch_url_access, flake_job_for_eval_source,
        member_job,
    };
    use gradient_types::fetch_source_allowlist_and_request_validation::ALLOWED_URI_SCHEMES_FOR_ALL_REMOTE_SOURCES;
    use gradient_types::{EvaluationId, ProjectId};
    use gradient_wire::types::{FlakeSource, FlakeStep, NixEvaluationFetchUrlAccess};
    use gradient_wire::types::{NixChannelInput, NixChannelPin};
    use std::collections::{HashMap, HashSet};

    #[test]
    fn task_with_unrestricted_fetches_gets_all_allowed_remote_source_uri_schemes() {
        let task = gradient_entity::task::Model {
            restrict_evaluation_fetches: false,
            extra_allowed_uri_prefixes: vec!["https://task.example".into()],
            ..Default::default()
        };

        assert_eq!(
            build_nix_evaluation_fetch_url_access(&task, &["github:".into()]),
            NixEvaluationFetchUrlAccess::LockedInputsPlusExtraUrlPrefixes {
                extra_allowed_uri_prefixes: ALLOWED_URI_SCHEMES_FOR_ALL_REMOTE_SOURCES
                    .iter()
                    .map(|scheme| (*scheme).to_owned())
                    .collect(),
            }
        );
    }

    #[test]
    fn managed_build_request_task_gets_locked_inputs_plus_extra_url_prefixes_with_allowed_remote_source_uri_schemes_when_evaluation_fetches_are_restricted()
     {
        let task = gradient_entity::task::Model {
            name: gradient_db::build_request_task::BUILD_REQUEST_TASK_NAME.into(),
            managed: true,
            restrict_evaluation_fetches: true,
            ..Default::default()
        };

        assert_eq!(
            build_nix_evaluation_fetch_url_access(&task, &["github:".into()]),
            NixEvaluationFetchUrlAccess::LockedInputsPlusExtraUrlPrefixes {
                extra_allowed_uri_prefixes: ALLOWED_URI_SCHEMES_FOR_ALL_REMOTE_SOURCES
                    .iter()
                    .map(|scheme| (*scheme).to_owned())
                    .collect(),
            }
        );
    }

    #[test]
    fn task_with_restrict_evaluation_fetches_gets_server_allowed_url_prefixes_then_its_extra_allowed_url_prefixes()
     {
        let task = gradient_entity::task::Model {
            restrict_evaluation_fetches: true,
            extra_allowed_uri_prefixes: vec!["https://task.example".into()],
            ..Default::default()
        };

        assert_eq!(
            build_nix_evaluation_fetch_url_access(&task, &["github:".into()]),
            NixEvaluationFetchUrlAccess::LockedInputsPlusExtraUrlPrefixes {
                extra_allowed_uri_prefixes: vec!["github:".into(), "https://task.example".into()],
            }
        );
    }

    #[test]
    fn task_with_local_extra_allowed_url_prefixes_gets_only_remote_prefixes_in_evaluation_fetch_url_access()
     {
        let task = gradient_entity::task::Model {
            restrict_evaluation_fetches: true,
            extra_allowed_uri_prefixes: vec![
                "path:/".into(),
                "file:///etc".into(),
                "git+file:///srv".into(),
                "https://task.example".into(),
            ],
            ..Default::default()
        };

        assert_eq!(
            build_nix_evaluation_fetch_url_access(&task, &["github:".into()]),
            NixEvaluationFetchUrlAccess::LockedInputsPlusExtraUrlPrefixes {
                extra_allowed_uri_prefixes: vec!["github:".into(), "https://task.example".into()],
            }
        );
    }

    #[test]
    fn cached_source_assigns_with_fetch() {
        let (job, required) = flake_job_for_eval_source(
            "/nix/store/qgzxagd5bql1iqx0w8qzljwdlb06sn6n-source",
            "0".repeat(40),
            vec!["*".into()],
            false,
            vec![],
            None,
        );
        assert!(matches!(job.source, FlakeSource::Cached { .. }));
        assert_eq!(
            job.steps,
            vec![
                FlakeStep::FetchFlake,
                FlakeStep::EvaluateFlake,
                FlakeStep::EvaluateDerivations
            ]
        );
        assert_eq!(required.len(), 1);
        assert_eq!(
            required[0].path,
            "/nix/store/qgzxagd5bql1iqx0w8qzljwdlb06sn6n-source"
        );
    }

    #[test]
    fn cached_source_split_fetch_assigns_fetch_only() {
        let (job, required) = flake_job_for_eval_source(
            "/nix/store/qgzxagd5bql1iqx0w8qzljwdlb06sn6n-source",
            "0".repeat(40),
            vec!["*".into()],
            true,
            vec![],
            None,
        );
        assert!(matches!(job.source, FlakeSource::Cached { .. }));
        assert_eq!(job.steps, vec![FlakeStep::FetchFlake]);
        assert_eq!(required.len(), 1);
    }

    #[test]
    fn a_cached_source_carries_its_commit_unless_it_was_uploaded() {
        let commit = |sha: String| {
            let (job, _) = flake_job_for_eval_source(
                "/nix/store/qgzxagd5bql1iqx0w8qzljwdlb06sn6n-source",
                sha,
                vec![],
                false,
                vec![],
                None,
            );
            job.source.commit().map(str::to_owned)
        };
        let sha = "04169d1865f26d83cfb94497616ad3ca04d83b13".to_owned();
        assert_eq!(commit(sha.clone()), Some(sha));
        assert_eq!(commit("0".repeat(40)), None);
    }

    #[test]
    fn repository_source_keeps_fetch() {
        let (job, required) = flake_job_for_eval_source(
            "git@github.com:org/repo.git",
            "abc".into(),
            vec!["*".into()],
            false,
            vec![],
            None,
        );
        assert!(matches!(job.source, FlakeSource::Repository { .. }));
        assert!(job.steps.contains(&FlakeStep::FetchFlake));
        assert!(required.is_empty());
    }

    #[test]
    fn a_repository_with_a_dir_query_splits_into_url_and_flake_directory() {
        let sha = "0".repeat(40);
        let (job, _) = flake_job_for_eval_source(
            "https://h/o/r?dir=nix",
            sha.clone(),
            vec!["*".into()],
            false,
            vec![],
            None,
        );
        assert_eq!(
            job.source,
            FlakeSource::Repository {
                url: "https://h/o/r".into(),
                commit: sha,
                fetch_submodules: false,
            }
        );
        assert_eq!(job.flake_dir.as_deref(), Some("nix"));
    }

    #[test]
    fn a_repository_with_a_submodules_query_asks_the_worker_to_fetch_submodules() {
        let sha = "0".repeat(40);
        let (job, _) = flake_job_for_eval_source(
            "https://h/o/r?submodules=1",
            sha.clone(),
            vec!["*".into()],
            false,
            vec![],
            None,
        );
        assert_eq!(
            job.source,
            FlakeSource::Repository {
                url: "https://h/o/r".into(),
                commit: sha,
                fetch_submodules: true,
            }
        );
    }

    #[test]
    fn only_the_primary_of_a_split_fetches() {
        let (job, _) = flake_job_for_eval_source(
            "git@github.com:org/repo.git",
            "abc".into(),
            vec!["*".into()],
            false,
            vec![],
            None,
        );
        assert_eq!(member_job(&job, 0).steps, job.steps);
        assert_eq!(
            member_job(&job, 1).steps,
            vec![FlakeStep::EvaluateFlake, FlakeStep::EvaluateDerivations]
        );
    }

    #[test]
    fn flake_job_uses_channel_pins() {
        let (pinned_evaluation, new_evaluation) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let (enabled_project, disabled_project) = (ProjectId::now_v7(), ProjectId::now_v7());
        let channel = |pin: Option<NixChannelPin>| NixChannelInput {
            name: "nixpkgs".into(),
            url: "https://example.com/nixexprs.tar.xz".into(),
            pin,
        };
        let pinned = channel(Some(NixChannelPin {
            locked_url: "https://example.com/nixexprs.tar.xz".into(),
            nar_hash: "sha256-a".into(),
            last_modified: 1,
        }));
        let maps = EvalAssignMaps {
            commits: HashMap::new(),
            sidecars: HashMap::new(),
            overrides: HashMap::new(),
            projects: HashMap::new(),
            nix_channels: HashMap::from([(enabled_project, vec![channel(None)])]),
            locked_channel_pins: HashMap::from([(pinned_evaluation, vec![pinned.clone()])]),
            fetch_url_access_by_task_id: HashMap::new(),
            build_request_tasks: HashSet::new(),
            project_ids_and_repository_hosts_with_https_git_credential: HashSet::new(),
            project_store_path_mappers: HashMap::new(),
        };

        assert_eq!(
            maps.nix_channels_for_flake_job(pinned_evaluation, enabled_project),
            Some(vec![pinned])
        );
        assert_eq!(
            maps.nix_channels_for_flake_job(new_evaluation, enabled_project),
            Some(vec![channel(None)])
        );
        assert_eq!(
            maps.nix_channels_for_flake_job(new_evaluation, disabled_project),
            None
        );
    }

    #[tokio::test]
    async fn load_reads_the_channels_of_enabled_projects_and_the_pins_of_each_evaluation() {
        use gradient_entity::{evaluation, evaluation_channel_pin, project, project_nix_channel};
        use sea_orm::{ActiveModelTrait, Set};

        let (enabled, disabled) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let unapproved = EvaluationId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(enabled)
            .evaluation(disabled)
            .evaluation(unapproved)
            .same_task_as(enabled)
            .evaluation_option(|e| {
                e.concurrent = true;
                e.allows_project_credentials_and_privileged_actions = false;
            })
            .into_database()
            .await;
        let conn = db.connection();
        let (enabled_project, disabled_project) =
            (db.project_of(enabled).await, db.project_of(disabled).await);
        project::ActiveModel {
            id: Set(enabled_project),
            enable_nix_channels: Set(true),
            ..Default::default()
        }
        .update(&conn)
        .await
        .expect("the project enables nix channels");
        for project in [enabled_project, disabled_project] {
            gradient_db::rows::insert::<project_nix_channel::Entity, _>(
                &conn,
                project_nix_channel::Model {
                    id: gradient_entity::ids::ProjectNixChannelId::now_v7(),
                    project,
                    name: "nixpkgs".into(),
                    url: "https://channels.example.invalid/nixos-24.11".into(),
                    managed: false,
                    created_by: None,
                    created_at: gradient_types::now(),
                },
            )
            .await
            .expect("the nix channel is written");
        }
        let pin = NixChannelPin {
            locked_url: "https://releases.example.invalid/nixos-24.11.1/nixexprs.tar.xz".into(),
            nar_hash: "sha256-a".into(),
            last_modified: 1,
        };
        gradient_db::rows::insert::<evaluation_channel_pin::Entity, _>(
            &conn,
            evaluation_channel_pin::Model {
                evaluation: enabled,
                name: "nixpkgs".into(),
                url: "https://channels.example.invalid/nixos-24.11/nixexprs.tar.xz".into(),
                locked_url: pin.locked_url.clone(),
                nar_hash: pin.nar_hash.clone(),
                last_modified: pin.last_modified,
            },
        )
        .await
        .expect("the channel pin is written");
        let mut evaluations = Vec::new();
        for id in [enabled, disabled, unapproved] {
            evaluations.push(
                db.find::<evaluation::Entity>(id)
                    .await
                    .expect("the evaluation"),
            );
        }

        let maps = EvalAssignMaps::load(&gradient_db::WorkerDb::new(conn), &evaluations, &[])
            .await
            .expect("the maps load");

        let channel = |pin: Option<NixChannelPin>| NixChannelInput {
            name: "nixpkgs".into(),
            url: "https://channels.example.invalid/nixos-24.11/nixexprs.tar.xz".into(),
            pin,
        };
        assert_eq!(
            maps.nix_channels,
            HashMap::from([(enabled_project, vec![channel(None)])])
        );
        assert_eq!(
            maps.locked_channel_pins,
            HashMap::from([
                (enabled, vec![channel(Some(pin.clone()))]),
                (unapproved, vec![channel(Some(pin))]),
            ])
        );
        db.finish().await;
    }
}
