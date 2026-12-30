/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use gradient_db::evaluations::dependency_descriptions::load_dependency_description_query;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_types::*;
use gradient_util::supervision::{Pass, PassError};
use gradient_wire::types::JobKind;
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use tracing::{debug, warn};

use super::eval::{
    DEPENDENCY_PACKAGE_QUERY_TIMEOUT, EvalAssignMaps, WorkerCapabilityGaps, assign_evaluation_maps,
    build_pending_eval_job, evaluations_with_stored_source, open_eval_dispatch,
};
use crate::Scheduler;
use crate::cluster::Route;
use crate::full_caches::{park_on_full_caches, task_projects};
use crate::instance::EvalHistory;
use crate::jobs::{PendingJob, eval_job_key};

const MAX_QUEUED_FLAKE_JOBS_PER_PROJECT: usize = 2;
const MAX_SBOM_EVALUATIONS_PER_PASS: usize = 4;

/// One SBOM evaluation query can read the entire dependency graph of that build. This pass can run separately from `EvalDispatch`, so other evaluations don't wait on that query.
pub(crate) struct SbomEvalDispatchLoop {
    pub(crate) scheduler: Arc<Scheduler>,
}

impl Pass for SbomEvalDispatchLoop {
    const NAME: &'static str = "sbom-eval-dispatch";
    const BUDGET: Duration = super::ASSIGN_BUDGET;

    fn period(&self) -> Duration {
        super::ASSIGN_TICK
    }

    async fn run(&self) -> Result<(), PassError> {
        assign_sbom_eval_flake_jobs(&self.scheduler)
            .await
            .map_err(Into::into)
    }
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn assign_sbom_eval_flake_jobs(scheduler: &Scheduler) -> anyhow::Result<()> {
    if scheduler.draining.is_draining().await {
        return Ok(());
    }

    let db = &scheduler.db.worker_db;
    let queued = EEvaluation::find()
        .filter(CEvaluation::Status.eq(EvaluationStatus::Queued))
        .filter(CEvaluation::Kind.eq(EvaluationKind::Sbom))
        .filter(Expr::exists(open_eval_dispatch()).not())
        .order_by_asc(CEvaluation::Id)
        .all(db)
        .await?;
    let queued_ids: HashSet<EvaluationId> = queued.iter().map(|eval| eval.id).collect();
    scheduler
        .remove_matching_pending_jobs(JobKind::Flake, move |job| {
            matches!(job, PendingJob::Eval(eval)
                if eval.evaluation_kind == EvaluationKind::Sbom
                    && !queued_ids.contains(&eval.evaluation_id))
        })
        .await;
    let queued = park_on_full_caches(scheduler, queued).await?;
    if queued.is_empty() {
        *scheduler.waiting_eval_order.lock() = WaitingEvalOrder::default();
        return Ok(());
    }

    let projects = task_projects(db, &queued).await?;
    let keys = queued.iter().map(|e| eval_job_key(e.id, 0)).collect();
    let untracked: HashSet<String> = scheduler.untracked(keys).await.into_iter().collect();
    let selected = select_run_evaluations(
        &mut scheduler.waiting_eval_order.lock(),
        queued,
        &untracked,
        &projects,
    );
    if selected.is_empty() {
        return Ok(());
    }

    let fetched = evaluations_with_stored_source(db, &selected).await?;
    let maps = assign_evaluation_maps(scheduler, &selected).await?;
    let gaps = WorkerCapabilityGaps::load(scheduler).await;
    let eval_history = scheduler.scoring.eval_history.load();
    futures::stream::iter(&selected)
        .for_each_concurrent(None, |eval| {
            let has_stored_source = fetched.contains(&eval.id);
            let (maps, eval_history) = (&maps, &eval_history);
            async move {
                if let Err(e) =
                    enqueue_flake_job(scheduler, eval, maps, has_stored_source, gaps, eval_history)
                        .await
                {
                    warn!(evaluation_id = %eval.id, error = %format!("{e:#}"), "Failed to create the first job of the SBOM evaluation. Retry in the next pass.");
                }
            }
        })
        .await;
    Ok(())
}

/// Both lists start with the entry that was tried least recently. A project with many evaluations can come before every other project for a long time if the project list is absent.
#[derive(Default)]
pub(crate) struct WaitingEvalOrder {
    projects: Vec<Option<ProjectId>>,
    evaluations: Vec<EvaluationId>,
}

fn select_run_evaluations(
    order: &mut WaitingEvalOrder,
    queued: Vec<MEvaluation>,
    untracked: &HashSet<String>,
    projects: &HashMap<TaskId, ProjectId>,
) -> Vec<MEvaluation> {
    let project = |eval: &MEvaluation| eval.task.and_then(|task| projects.get(&task)).copied();
    let (waiting, with_job): (Vec<_>, Vec<_>) = queued
        .into_iter()
        .partition(|eval| untracked.contains(&eval_job_key(eval.id, 0)));
    let mut jobs_of_project: HashMap<Option<ProjectId>, usize> = HashMap::new();
    for eval in &with_job {
        *jobs_of_project.entry(project(eval)).or_default() += 1;
    }
    let mut waiting: BTreeMap<EvaluationId, MEvaluation> =
        waiting.into_iter().map(|eval| (eval.id, eval)).collect();
    sync_waiting_ids(&mut order.projects, waiting.values().map(project));
    sync_waiting_ids(&mut order.evaluations, waiting.keys().copied());

    let mut selected: Vec<EvaluationId> = Vec::new();
    let mut selected_projects = HashSet::new();
    for &candidate in &order.projects {
        let jobs = jobs_of_project.get(&candidate).copied().unwrap_or_default();
        let room = MAX_QUEUED_FLAKE_JOBS_PER_PROJECT
            .saturating_sub(jobs)
            .min(MAX_SBOM_EVALUATIONS_PER_PASS - selected.len());
        if room == 0 {
            continue;
        }
        selected_projects.insert(candidate);
        selected.extend(
            order
                .evaluations
                .iter()
                .filter(|id| waiting.get(id).map(project) == Some(candidate))
                .take(room),
        );
    }
    order
        .projects
        .sort_by_key(|id| selected_projects.contains(id));
    order.evaluations.sort_by_key(|id| selected.contains(id));
    selected
        .iter()
        .filter_map(|id| waiting.remove(id))
        .collect()
}

fn sync_waiting_ids<T: Copy + Eq + Hash>(ids: &mut Vec<T>, waiting: impl Iterator<Item = T>) {
    let waiting: Vec<T> = waiting.collect();
    let still_waiting: HashSet<T> = waiting.iter().copied().collect();
    ids.retain(|id| still_waiting.contains(id));
    let mut known: HashSet<T> = ids.iter().copied().collect();
    ids.extend(waiting.into_iter().filter(|id| known.insert(*id)));
}

async fn enqueue_flake_job(
    scheduler: &Scheduler,
    eval: &MEvaluation,
    maps: &EvalAssignMaps,
    has_stored_source: bool,
    gaps: WorkerCapabilityGaps,
    eval_history: &EvalHistory,
) -> anyhow::Result<()> {
    let descriptions = load_dependency_description_query(
        &scheduler.db.worker_db,
        eval.id,
        DEPENDENCY_PACKAGE_QUERY_TIMEOUT,
    )
    .await?;
    let Some(mut pending) = build_pending_eval_job(
        eval,
        maps,
        Some(&descriptions),
        has_stored_source,
        gaps,
        eval_history,
    ) else {
        return Ok(());
    };
    pending.ready_at = gradient_types::now();
    let job_id = eval_job_key(eval.id, 0);
    scheduler
        .enqueue_routed(Route::Single, job_id.clone(), PendingJob::Eval(pending))
        .await?;
    debug!(evaluation_id = %eval.id, %job_id, "sbom eval job enqueued");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued(projects: &[(ProjectId, usize)]) -> (Vec<MEvaluation>, HashMap<TaskId, ProjectId>) {
        let mut evaluations = Vec::new();
        let mut project_of_task = HashMap::new();
        for &(project, count) in projects {
            let task = TaskId::now_v7();
            project_of_task.insert(task, project);
            evaluations.extend((0..count).map(|_| MEvaluation {
                id: EvaluationId::now_v7(),
                task: Some(task),
                ..Default::default()
            }));
        }
        (evaluations, project_of_task)
    }

    fn select_evaluations_over_passes(
        passes: usize,
        mut queued: Vec<MEvaluation>,
        projects: &HashMap<TaskId, ProjectId>,
        failing: &HashSet<EvaluationId>,
    ) -> Vec<Vec<EvaluationId>> {
        let mut order = WaitingEvalOrder::default();
        (0..passes)
            .map(|_| {
                let untracked = queued.iter().map(|e| eval_job_key(e.id, 0)).collect();
                let selected: Vec<EvaluationId> =
                    select_run_evaluations(&mut order, queued.clone(), &untracked, projects)
                        .iter()
                        .map(|e| e.id)
                        .collect();
                queued.retain(|e| failing.contains(&e.id) || !selected.contains(&e.id));
                selected
            })
            .collect()
    }

    #[test]
    fn failing_evaluations_of_two_projects_leave_no_evaluation_out() {
        let (queued, projects) = queued(&[(ProjectId::now_v7(), 10), (ProjectId::now_v7(), 1)]);
        let ids: Vec<EvaluationId> = queued.iter().map(|e| e.id).collect();
        let failing = HashSet::from([ids[0], ids[1], ids[10]]);

        let passes = select_evaluations_over_passes(5, queued, &projects, &failing);

        assert_eq!(
            passes,
            [
                [ids[0], ids[1], ids[10]],
                [ids[2], ids[3], ids[10]],
                [ids[4], ids[5], ids[10]],
                [ids[6], ids[7], ids[10]],
                [ids[8], ids[9], ids[10]],
            ]
        );
    }

    #[test]
    fn every_evaluation_of_many_failing_projects_gets_its_turn() {
        let counts = [1, 40, 3, 17, 1, 2, 9, 40, 1];
        let (queued, projects) = queued(&counts.map(|count| (ProjectId::now_v7(), count)));
        let failing: HashSet<EvaluationId> = queued.iter().map(|e| e.id).collect();

        let passes = select_evaluations_over_passes(200, queued, &projects, &failing);

        assert!(passes.iter().all(|pass| pass.len() == 4), "{passes:?}");
        let tried: HashSet<EvaluationId> = passes.iter().flatten().copied().collect();
        assert_eq!(tried, failing);
    }

    #[test]
    fn a_project_waits_only_for_the_other_projects_and_not_for_all_their_evaluations() {
        let counts = [500, 500, 500, 500, 1];
        let (queued, projects) = queued(&counts.map(|count| (ProjectId::now_v7(), count)));
        let failing: HashSet<EvaluationId> = queued.iter().map(|e| e.id).collect();
        let last_project = queued.last().map(|e| e.id).expect("an evaluation");

        let passes = select_evaluations_over_passes(3, queued, &projects, &failing);

        assert!(passes.iter().flatten().any(|id| *id == last_project));
    }

    #[test]
    fn projects_and_evaluations_that_no_longer_wait_are_forgotten() {
        let (queued, projects) = queued(&[(ProjectId::now_v7(), 3), (ProjectId::now_v7(), 1)]);
        let untracked = queued.iter().map(|e| eval_job_key(e.id, 0)).collect();
        let mut order = WaitingEvalOrder::default();

        select_run_evaluations(&mut order, queued.clone(), &untracked, &projects);
        assert_eq!((order.projects.len(), order.evaluations.len()), (2, 4));

        select_run_evaluations(&mut order, queued[..1].to_vec(), &untracked, &projects);
        assert_eq!((order.projects.len(), order.evaluations.len()), (1, 1));
    }
}
