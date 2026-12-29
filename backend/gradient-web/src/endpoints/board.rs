/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::board_subjects::{
    BoardEvaluation, BoardExecJob, BoardProject, JobEvaluationView, JobSubject, JobSubjects,
    WorkerNames, board_evaluations, board_projects, job_evaluation,
};
use super::exec_jobs::query::{ExecJobAttemptView, attempt_view};
use super::exec_jobs::timeline::with_reported_phases;
use crate::access::{Caller, ProjectItemAccessRequirement};
use crate::access::{can_view_project, key_limited_project_mask};
use crate::authorization::{
    ApiKeyContext, MaybeApiKey, MaybeUser, WebSocketAuthorizationRecheck,
    WebSocketUpgradeCredentialRecheckRequestExtractor,
};
use crate::endpoints::board_metrics::{
    MAX_BOARD_STATISTICS_LOOKBACK_DAYS, bounded_window_hours_from_requested,
};
use crate::endpoints::evals::EvalAccessContext;
use crate::error::{WebError, WebResult, require_superuser};
use crate::extractors::{Path, Query};
use crate::helpers::ok_json;
use crate::lookup::require;
use crate::metrics_scope::{CallerProjectAccess, MetricsScope};
use crate::permissions::{Permission, mask_to_vec};
use crate::resource::Resource;
use crate::store_paths::original_text;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket};
use axum::http::Method;
use axum::response::Response;
use axum::{Extension, Json};
use chrono::NaiveDateTime;
pub use gradient_api_types::{FlakeGraphNode, JobPhaseView};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_db::lookup::by_id;
use gradient_db::metrics::build_times::{self, ExpensiveBuild, TopProjectBuildTime};
use gradient_db::metrics::resource_usage::{
    self, ExpensiveEval, ExpensiveResource, ResourceMetric,
};
use gradient_db::scheduling::assignment_record::find_next_dispatched_job_id_for_job_key_after;
use gradient_db::scheduling::cluster::clusters_of_assignments;
use gradient_entity::dispatched_job::DispatchedJobKind;
use gradient_entity::{build_attempt, dispatched_job, dispatched_job_phase};
use gradient_scheduler::Scheduler;
use gradient_scheduler::jobs::PendingJobInfo;
use gradient_types::events::{Envelope, Event, EventRx, names, worker};
use gradient_types::ids::{ClusterJobId, DispatchedJobId};
use gradient_types::*;
use gradient_util::shutdown::CancellationToken;
use sea_orm::ConnectionTrait;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Serialize, utoipa::ToSchema)]
pub struct DispatchedJobSummary {
    pub id: Uuid,
    pub kind: i16,
    pub project: Uuid,
    pub worker_id: String,
    pub worker_name: Option<String>,
    pub score: Option<f64>,
    pub dispatched_at: String,
    pub build_id: Option<Uuid>,
    pub evaluation_id: Uuid,
    pub subject: Option<String>,
    pub exec_job: Option<BoardExecJob>,
    pub cluster_job: Option<Uuid>,
    #[serde(flatten)]
    pub evaluation_names: JobEvaluationNames,
}

#[derive(Serialize, Default, utoipa::ToSchema)]
pub struct JobEvaluationNames {
    pub project_name: Option<String>,
    pub project_display_name: Option<String>,
    pub task: Option<String>,
    pub task_display_name: Option<String>,
}

impl JobEvaluationNames {
    fn new(project: Option<&BoardProject>, evaluation: Option<&BoardEvaluation>) -> Self {
        Self {
            project_name: project.map(|p| p.name.clone()),
            project_display_name: project.map(|p| p.display_name.clone()),
            task: evaluation.and_then(|e| e.task.clone()),
            task_display_name: evaluation.and_then(|e| e.task_display_name.clone()),
        }
    }
}

impl DispatchedJobSummary {
    fn new(
        job: dispatched_job::Model,
        worker_name: Option<String>,
        subjects: &JobSubjects,
        clusters: &HashMap<DispatchedJobId, ClusterJobId>,
        show_score: bool,
        evaluation_names: JobEvaluationNames,
    ) -> Self {
        let subject = subject_of(&job);
        Self {
            evaluation_names,
            cluster_job: clusters.get(&job.id).copied().map(Into::into),
            id: job.id.into(),
            kind: i16::from(job.kind),
            project: job.project.into(),
            worker_id: job.worker_id,
            worker_name,
            score: show_score.then_some(job.score),
            dispatched_at: job.dispatched_at.and_utc().to_rfc3339(),
            build_id: subject.and_then(JobSubject::shared_build).map(Into::into),
            evaluation_id: job.evaluation_id.into(),
            subject: subjects.subject(subject),
            exec_job: subjects.exec_job(subject),
        }
    }
}

fn subject_of(job: &dispatched_job::Model) -> Option<JobSubject> {
    JobSubject::of_key(job.kind, job.job_id.as_deref(), job.evaluation_id)
}

fn pending_subject(job: &PendingJobInfo) -> JobSubject {
    match (job.derivation_build, job.exec_job) {
        (Some(shared_build), _) => JobSubject::Build(shared_build),
        (None, Some(exec_job)) => JobSubject::Exec(exec_job),
        (None, None) => JobSubject::Evaluation(job.evaluation_id),
    }
}

fn candidate_subject(kind: i16, job_key: &str, evaluation: EvaluationId) -> Option<JobSubject> {
    let kind = DispatchedJobKind::try_from(kind).ok()?;
    JobSubject::of_key(kind, Some(job_key), evaluation)
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct DispatchedJobsResponse {
    pub jobs: Vec<DispatchedJobSummary>,
    pub other_running: u64,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct PendingJobSummary {
    pub kind: i16,
    pub project: Uuid,
    pub evaluation_id: Uuid,
    pub build_id: Option<Uuid>,
    pub queued_at: String,
    pub dependency_count: u32,
    pub subject: Option<String>,
    pub exec_job: Option<BoardExecJob>,
    pub cluster_job: Option<Uuid>,
    #[serde(flatten)]
    pub evaluation_names: JobEvaluationNames,
    pub commit: Option<String>,
    pub commit_message: Option<String>,
    pub waiting_reason: Option<WaitingReason>,
    pub permissions: Vec<Permission>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct PendingJobsResponse {
    pub jobs: Vec<PendingJobSummary>,
    pub other_pending: u64,
}

#[utoipa::path(
    get,
    path = "/board/jobs/pending",
    operation_id = "getBoardPendingJobs",
    tag = "board",
    summary = "Pending (unassigned) jobs",
    description = "Callers see queued jobs without a worker assignment yet, plus waiting evaluations not yet in the scheduler queue. Jobs outside the range go into one aggregate count, `other_pending`. The value is always 0 for callers without a login. Subjobs carry the cluster job name in `cluster_job`. The values of `project_name` and `task` and their display names come from the job evaluation. The values of `commit` (full hash) and `commit_message` (first line) also come from the job evaluation. The sources for `waiting_reason` are the exec job for an exec job and the evaluation otherwise. Permissions in the caller's project appear in `permissions`.",
    responses((status = OK, description = "Pending jobs plus other_pending count", body = PendingJobsResponse), WebError)
)]
pub async fn get_pending_jobs(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(MaybeApiKey(api_key)): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<PendingJobsResponse>>> {
    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await?;
    let (visible, hidden): (Vec<_>, Vec<_>) = pending_jobs(&state.web_db, &scheduler)
        .await?
        .into_iter()
        .partition(|j| scope.allows(&Uuid::from(j.project)));
    let jobs = build_pending_job_summaries(
        &state.web_db,
        &scope,
        visible,
        maybe_user.as_ref(),
        api_key.as_ref(),
    )
    .await?;

    Ok(ok_json(PendingJobsResponse {
        jobs,
        other_pending: if scope.can_see_all_project_counts() {
            hidden.len() as u64
        } else {
            0
        },
    }))
}

async fn pending_jobs(db: &WebDb, scheduler: &Scheduler) -> Result<Vec<PendingJobInfo>, WebError> {
    let mut tracked = scheduler.pending_jobs_snapshot().await;
    let tracked_evaluations: HashSet<EvaluationId> =
        tracked.iter().map(|j| j.evaluation_id).collect();
    let waiting = gradient_db::evaluations::list_waiting_evaluations_with_a_task(db)
        .await?
        .into_iter()
        .filter(|e| !tracked_evaluations.contains(&e.id))
        .map(|e| PendingJobInfo {
            kind: DispatchedJobKind::Eval,
            evaluation_id: e.id,
            derivation_build: None,
            exec_job: None,
            cluster_job: None,
            project: e.project,
            queued_at: e.created_at,
            dependency_count: 0,
            pname: None,
        });
    tracked.extend(waiting);
    Ok(tracked)
}

async fn build_pending_job_summaries(
    db: &WebDb,
    scope: &MetricsScope,
    pending: Vec<PendingJobInfo>,
    user: Option<&MUser>,
    api_key: Option<&ApiKeyContext>,
) -> Result<Vec<PendingJobSummary>, WebError> {
    let subjects = JobSubjects::load(db, pending.iter().map(pending_subject)).await?;
    let evaluation_ids: Vec<EvaluationId> = pending.iter().map(|j| j.evaluation_id).collect();
    let evaluations = board_evaluations(db, &evaluation_ids).await?;
    let project_ids: Vec<ProjectId> = pending.iter().map(|j| j.project).collect();
    let projects = board_projects(
        db,
        &project_ids
            .iter()
            .copied()
            .map(Uuid::from)
            .collect::<Vec<_>>(),
    )
    .await?;
    let grants = match user {
        Some(user) if !project_ids.is_empty() => {
            gradient_db::access::project_grants(db, user.id, project_ids).await?
        }
        _ => HashMap::new(),
    };

    let members = scope.restrict_to_member_projects();
    Ok(pending
        .into_iter()
        .map(|j| {
            let pending = pending_subject(&j);
            let subject = Some(pending);
            let evaluation = evaluations
                .get(&j.evaluation_id)
                .cloned()
                .unwrap_or_default();
            let permissions = grants.get(&j.project).map_or(0, |grant| {
                key_limited_project_mask(grant.permissions, j.project, api_key)
            });
            let project = projects.get(&Uuid::from(j.project));
            PendingJobSummary {
                evaluation_names: JobEvaluationNames::new(project, Some(&evaluation)),
                commit: evaluation.commit,
                commit_message: evaluation.commit_message,
                waiting_reason: subjects
                    .waiting_reason_for_pending_job(pending, evaluation.waiting_reason)
                    .map(|reason| {
                        if members.allows(&Uuid::from(j.project)) {
                            reason
                        } else {
                            reason.without_secret_names()
                        }
                    }),
                permissions: mask_to_vec(permissions),
                kind: i16::from(j.kind),
                project: j.project.into(),
                evaluation_id: j.evaluation_id.into(),
                build_id: j.derivation_build.map(Into::into),
                queued_at: j.queued_at.and_utc().to_rfc3339(),
                dependency_count: j.dependency_count,
                subject: subjects.subject(subject),
                exec_job: subjects.exec_job(subject),
                cluster_job: j.cluster_job.map(Into::into),
            }
        })
        .collect())
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct JobCountsResponse {
    pub pending: u64,
    pub other_pending: u64,
    pub running: u64,
    pub other_running: u64,
}

#[utoipa::path(
    get,
    path = "/board/jobs/counts",
    operation_id = "getBoardJobCounts",
    tag = "board",
    summary = "Number of pending and running jobs",
    description = "Counts of jobs with no worker (`pending`) and jobs that currently have a worker (`running`) for projects that the caller can view. Fields `other_pending` and `other_running` count the same jobs in all other projects. Both are always 0 for callers without a login.",
    responses((status = OK, description = "Job counts", body = JobCountsResponse), WebError)
)]
pub async fn get_job_counts(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<JobCountsResponse>>> {
    use gradient_db::worker_registrations::{
        count_running_dispatched_jobs_not_in_project_ids, count_running_jobs_in_projects,
    };

    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await?;
    let projects: Option<Vec<ProjectId>> = scope
        .project_ids()
        .map(|ids| ids.into_iter().map(ProjectId::from).collect());
    let all_pending = pending_jobs(&state.web_db, &scheduler).await?;
    let pending = all_pending
        .iter()
        .filter(|j| scope.allows(&Uuid::from(j.project)))
        .count();
    let other_running = match &projects {
        Some(projects) if scope.can_see_all_project_counts() => {
            count_running_dispatched_jobs_not_in_project_ids(&state.web_db, projects).await?
        }
        _ => 0,
    };

    Ok(ok_json(JobCountsResponse {
        pending: pending as u64,
        other_pending: if scope.can_see_all_project_counts() {
            (all_pending.len() - pending) as u64
        } else {
            0
        },
        running: count_running_jobs_in_projects(&state.web_db, projects.as_deref()).await?,
        other_running,
    }))
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct PendingJobDetail {
    pub pending_job: Option<PendingJobSummary>,
    pub dispatched_job_id: Option<Uuid>,
    pub evaluation_id: Uuid,
    pub project_name: String,
}

#[utoipa::path(
    get,
    path = "/board/jobs/pending/{id}",
    operation_id = "getBoardPendingJobAssignment",
    tag = "board",
    summary = "Pending job or its latest assignment",
    description = "Look up a job by the ID from the pending jobs page. The job is either an exec job, a shared build, or an evaluation. The `pending_job` field holds the job only while no worker has it and is null otherwise. Read `dispatched_job_id` for the latest assignment of that job. The field is null if the job never had an assignment. The `evaluation_id` and `project_name` fields identify that evaluation. Return `404` for jobs in projects the caller can't view.",
    params(("id" = Uuid, Path)),
    responses((status = OK, description = "Pending job or latest assignment", body = PendingJobDetail), WebError)
)]
pub async fn get_latest_dispatched_job_for_pending_job_page(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(MaybeApiKey(api_key)): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(id): Path<Uuid>,
) -> WebResult<Json<BaseResponse<PendingJobDetail>>> {
    use gradient_db::scheduling::assignment_record::{
        BUILD_KEY_PREFIX, EVAL_KEY_PREFIX, EXEC_KEY_PREFIX,
        find_newest_dispatched_job_assignment_for_job_keys,
    };

    let scope = MetricsScope::resolve(&state.web_db, &maybe_user).await?;
    let pending = pending_jobs(&state.web_db, &scheduler)
        .await?
        .into_iter()
        .find(|j| pending_subject(j).id() == id);
    if let Some(job) = pending {
        if !scope.allows(&Uuid::from(job.project)) {
            return Err(WebError::not_found(Resource::Job));
        }
        let evaluation_id = job.evaluation_id.into();
        let pending_job = build_pending_job_summaries(
            &state.web_db,
            &scope,
            vec![job],
            maybe_user.as_ref(),
            api_key.as_ref(),
        )
        .await?
        .pop();
        return Ok(ok_json(PendingJobDetail {
            dispatched_job_id: None,
            evaluation_id,
            project_name: pending_job
                .as_ref()
                .and_then(|j| j.evaluation_names.project_name.clone())
                .unwrap_or_default(),
            pending_job,
        }));
    }

    let job_keys = [EVAL_KEY_PREFIX, BUILD_KEY_PREFIX, EXEC_KEY_PREFIX]
        .map(|prefix| format!("{prefix}{id}"))
        .to_vec();
    let latest =
        find_newest_dispatched_job_assignment_for_job_keys(&state.web_db, job_keys).await?;
    let evaluation = match latest {
        Some((_, evaluation, _)) => evaluation,
        None => by_id::<gradient_entity::exec_job::Entity, _>(&state.web_db, ExecJobId::from(id))
            .await?
            .map_or(EvaluationId::from(id), |exec| exec.evaluation),
    };
    let context = EvalAccessContext::load_unguarded(&state.web_db, evaluation)
        .await
        .map_err(|_| WebError::not_found(Resource::Job))?;
    if !scope.allows(&Uuid::from(context.project_id)) {
        return Err(WebError::not_found(Resource::Job));
    }

    Ok(ok_json(PendingJobDetail {
        pending_job: None,
        dispatched_job_id: latest.map(|(job, _, _)| job.into()),
        evaluation_id: evaluation.into(),
        project_name: context.project_name,
    }))
}

#[utoipa::path(
    get,
    path = "/board/jobs/dispatched",
    operation_id = "getBoardDispatchedJobs",
    tag = "board",
    summary = "Live assigned jobs",
    description = "In-flight assigned jobs visible to the caller; out-of-scope jobs collapse to an aggregate `other_running` count. `cluster_job` names the cluster job of a sub job.",
    responses((status = OK, description = "Assigned jobs plus other_running count", body = DispatchedJobsResponse), WebError)
)]
pub async fn get_dispatched_jobs(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
) -> WebResult<Json<BaseResponse<DispatchedJobsResponse>>> {
    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await?;
    let projects: Option<Vec<ProjectId>> = scope
        .project_ids()
        .map(|ids| ids.into_iter().map(ProjectId::from).collect());
    let mut visible = gradient_db::worker_registrations::open_dispatched_jobs(
        &state.web_db,
        projects.as_deref(),
        500,
    )
    .await?;
    let other_running = match &projects {
        Some(projects) if scope.can_see_all_project_counts() => {
            gradient_db::worker_registrations::count_running_dispatched_jobs_not_in_project_ids(
                &state.web_db,
                projects,
            )
            .await?
        }
        _ => 0,
    };

    let subjects = JobSubjects::load(&state.web_db, visible.iter().filter_map(subject_of)).await?;
    let ids: Vec<DispatchedJobId> = visible.iter().map(|j| j.id).collect();
    let clusters = clusters_of_assignments(&state.web_db, &ids).await?;
    let members = scope.restrict_to_member_projects();
    for job in &mut visible {
        if !members.allows(&Uuid::from(job.project)) {
            job.worker_id.clear();
        }
    }
    let worker_names = WorkerNames::load(
        &state.web_db,
        &members,
        visible.iter().map(|j| j.worker_id.clone()),
    )
    .await?;
    let evaluation_ids: Vec<EvaluationId> = visible.iter().map(|j| j.evaluation_id).collect();
    let evaluations = board_evaluations(&state.web_db, &evaluation_ids).await?;
    let project_ids: Vec<Uuid> = visible.iter().map(|j| Uuid::from(j.project)).collect();
    let projects = board_projects(&state.web_db, &project_ids).await?;

    let jobs = visible
        .into_iter()
        .map(|j| {
            let worker_name = worker_names.name(&j.worker_id);
            let evaluation_names = JobEvaluationNames::new(
                projects.get(&Uuid::from(j.project)),
                evaluations.get(&j.evaluation_id),
            );
            DispatchedJobSummary::new(
                j,
                worker_name,
                &subjects,
                &clusters,
                scope.is_all(),
                evaluation_names,
            )
        })
        .collect();

    Ok(ok_json(DispatchedJobsResponse {
        jobs,
        other_running,
    }))
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct DecisionCandidateView {
    pub id: Uuid,
    pub job_id: String,
    pub kind: i16,
    pub project: Uuid,
    #[serde(flatten)]
    pub evaluation_names: JobEvaluationNames,
    pub build_id: Option<Uuid>,
    pub evaluation_id: Uuid,
    pub subject: Option<String>,
    pub exec_job: Option<BoardExecJob>,
    pub score: f64,
    pub won: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct AssignDecisionView {
    pub at: String,
    pub worker_id: String,
    pub worker_name: Option<String>,
    pub kind: i16,
    pub winner: Option<String>,
    pub candidates: Vec<DecisionCandidateView>,
}

#[utoipa::path(
    get,
    path = "/board/jobs/decisions",
    operation_id = "getBoardDispatchDecisions",
    tag = "board",
    summary = "Recent assignment decisions (all candidate scores)",
    description = "A bounded ring can hold the most recent assignment decisions. All scored candidates appear in each decision. Rejected or negative candidates that the scheduler excluded also appear. Use the ring for tuning scoring rules. Candidates span all projects, so only a superuser can call the endpoint. Candidate entries show the project and task (`project_name`, `task` and their display names).",
    responses((status = OK, description = "Recent assignment decisions, most recent first", body = Vec<AssignDecisionView>), WebError)
)]
pub async fn get_assign_decisions(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<Vec<AssignDecisionView>>>> {
    require_superuser(&user, Permission::ReadSuperuser)?;

    let decisions = scheduler.recent_decisions().await;
    let candidates = || decisions.iter().flat_map(|d| &d.candidates);
    let subjects = JobSubjects::load(
        &state.web_db,
        candidates().filter_map(|c| candidate_subject(c.kind, &c.job_id, c.evaluation_id)),
    )
    .await?;
    let worker_names = WorkerNames::load(
        &state.web_db,
        &MetricsScope::All,
        decisions.iter().map(|d| d.worker_id.clone()),
    )
    .await?;
    let evaluation_ids: Vec<EvaluationId> = candidates().map(|c| c.evaluation_id).collect();
    let evaluations = board_evaluations(&state.web_db, &evaluation_ids).await?;
    let project_ids: Vec<Uuid> = candidates().map(|c| Uuid::from(c.project)).collect();
    let projects = board_projects(&state.web_db, &project_ids).await?;

    let views = decisions
        .into_iter()
        .map(|d| AssignDecisionView {
            at: d.at.and_utc().to_rfc3339(),
            worker_name: worker_names.name(&d.worker_id),
            worker_id: d.worker_id,
            kind: d.kind,
            winner: d.winner,
            candidates: d
                .candidates
                .into_iter()
                .map(|c| {
                    let subject = candidate_subject(c.kind, &c.job_id, c.evaluation_id);
                    DecisionCandidateView {
                        evaluation_names: JobEvaluationNames::new(
                            projects.get(&Uuid::from(c.project)),
                            evaluations.get(&c.evaluation_id),
                        ),
                        id: c.id.into(),
                        job_id: c.job_id,
                        kind: c.kind,
                        project: c.project.into(),
                        build_id: c.derivation_build.map(Into::into),
                        evaluation_id: c.evaluation_id.into(),
                        subject: subjects.subject(subject),
                        exec_job: subjects.exec_job(subject),
                        score: c.score,
                        won: c.won,
                    }
                })
                .collect(),
        })
        .collect();

    Ok(ok_json(views))
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct AttemptSummary {
    pub dispatched_job_id: Option<Uuid>,
    pub substitute: bool,
    pub outcome: i32,
    pub reason: Option<i32>,
    pub failure_message: Option<String>,
    pub created_at: String,
}

impl AttemptSummary {
    fn new(attempt: build_attempt::Model, project_visible: bool) -> Self {
        Self {
            dispatched_job_id: attempt
                .dispatched_job
                .filter(|_| project_visible)
                .map(Into::into),
            substitute: attempt.substitute,
            outcome: i32::from(attempt.outcome),
            reason: attempt.reason.map(i32::from),
            failure_message: attempt.failure_message.filter(|_| project_visible),
            created_at: attempt.created_at.and_utc().to_rfc3339(),
        }
    }
}

fn job_phase_view_from_dispatched_job_phase_row(
    phase: dispatched_job_phase::Model,
) -> JobPhaseView {
    JobPhaseView {
        seq: phase.seq,
        parent_seq: phase.parent_seq,
        phase: gradient_wire::types::JobPhase::name_of(phase.phase).into_owned(),
        start_ms: phase.start_ms,
        end_ms: phase.end_ms,
        paths: phase.paths,
        bytes: phase.bytes,
    }
}

pub(crate) async fn job_phases<C: ConnectionTrait>(
    db: &C,
    job: DispatchedJobId,
) -> Result<Vec<JobPhaseView>, sea_orm::DbErr> {
    Ok(
        gradient_db::worker_registrations::phases_of_dispatched_job(db, job)
            .await?
            .into_iter()
            .map(job_phase_view_from_dispatched_job_phase_row)
            .collect(),
    )
}

#[derive(Serialize, Debug, Default, PartialEq, Eq, utoipa::ToSchema)]
pub struct ReportGap {
    pub worker_elapsed_ms: Option<i64>,
    pub worker_tail_ms: Option<i64>,
    pub transit_ms: Option<i64>,
}

fn report_gap(
    worker_elapsed_ms: Option<i64>,
    phases: &[JobPhaseView],
    dispatched_at: NaiveDateTime,
    finished_at: Option<NaiveDateTime>,
) -> ReportGap {
    let Some(elapsed) = worker_elapsed_ms else {
        return ReportGap::default();
    };

    let last_end = phases.iter().map(|p| p.end_ms).max().unwrap_or(0);
    ReportGap {
        worker_elapsed_ms: Some(elapsed),
        worker_tail_ms: Some(elapsed - last_end),
        transit_ms: finished_at.map(|f| (f - dispatched_at).num_milliseconds() - elapsed),
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct JobDerivationView {
    pub build: Option<Uuid>,
    pub derivation_build: Uuid,
    pub drv_path: String,
    pub pname: Option<String>,
}

fn snapshot_derivations(
    job_context: &serde_json::Value,
) -> Vec<(DerivationBuildId, String, Option<String>)> {
    job_context
        .get("derivations")
        .and_then(|d| d.as_array())
        .map(|entries| {
            entries
                .iter()
                .filter_map(|d| {
                    Some((
                        DerivationBuildId::from(d.get("build_id")?.as_str()?.parse::<Uuid>().ok()?),
                        d.get("drv_path")?.as_str()?.to_string(),
                        d.get("pname").and_then(|p| p.as_str()).map(str::to_string),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The scheduler is scoring and dispatching shared builds (`derivation_build`). The API is
/// navigating builds by their per-eval `build_job` id. Every shared build leaving this endpoint is
/// resolved against the job's evaluation first.
async fn resolve_build_jobs<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    shared_builds: &[DerivationBuildId],
) -> Result<HashMap<DerivationBuildId, BuildJobId>, sea_orm::DbErr> {
    if shared_builds.is_empty() {
        return Ok(HashMap::new());
    }

    Ok(gradient_db::build_jobs::of_derivation_builds_in_evaluation(
        db,
        evaluation,
        shared_builds.to_vec(),
    )
    .await?
    .into_iter()
    .map(|j| (j.derivation_build, j.id))
    .collect())
}

async fn job_derivations<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    job_context: &serde_json::Value,
) -> Result<Vec<JobDerivationView>, sea_orm::DbErr> {
    let entries = snapshot_derivations(job_context);
    let shared_builds: Vec<DerivationBuildId> = entries.iter().map(|(a, _, _)| *a).collect();
    let builds = resolve_build_jobs(db, evaluation, &shared_builds).await?;

    Ok(entries
        .into_iter()
        .map(|(shared_build, drv_path, pname)| JobDerivationView {
            build: builds.get(&shared_build).copied().map(Into::into),
            derivation_build: shared_build.into(),
            drv_path,
            pname,
        })
        .collect())
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct DispatchedJobDetail {
    pub id: Uuid,
    pub kind: i16,
    pub project: Uuid,
    pub project_name: String,
    pub project_display_name: String,
    pub worker_id: String,
    pub worker_name: Option<String>,
    pub can_open_worker_metrics_page: bool,
    pub can_view_project: bool,
    pub queued_at: String,
    pub dispatched_at: String,
    pub finished_at: Option<String>,
    pub ready_at: Option<String>,
    pub outcome: Option<String>,
    pub phases: Vec<JobPhaseView>,
    #[serde(flatten)]
    pub report_gap: ReportGap,
    pub build_id: Option<Uuid>,
    pub derivation_build_id: Option<Uuid>,
    pub derivations: Vec<JobDerivationView>,
    pub evaluation_id: Uuid,
    pub evaluation: Option<JobEvaluationView>,
    pub exec_job: Option<BoardExecJob>,
    pub exec_attempt: Option<ExecJobAttemptView>,
    pub cluster_job: Option<Uuid>,
    pub pname: Option<String>,
    pub assigned_scheduler_reasoning: Option<AssignedJobSchedulerReasoning>,
    pub previous_attempts: Vec<AttemptSummary>,
    pub retried_by: Option<Uuid>,
    pub passed_over: bool,
    pub cpu_ram_phases: Vec<PhaseMeasurement>,
}

/// One measured segment of a build: how long it lasted, the average CPU use in millicores (1000 =
/// one core) and the peak RAM in MB.
#[derive(Serialize, utoipa::ToSchema)]
pub struct PhaseMeasurement {
    pub duration_ms: u64,
    pub avg_millicores: u32,
    pub peak_ram_mb: u64,
}

impl From<gradient_wire::types::ResourceUsageSegment> for PhaseMeasurement {
    fn from(segment: gradient_wire::types::ResourceUsageSegment) -> Self {
        Self {
            duration_ms: segment.duration_ms,
            avg_millicores: segment.avg_millicores,
            peak_ram_mb: segment.peak_ram_mb,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct AssignedJobSchedulerReasoning {
    pub score: f64,
    pub score_breakdown: serde_json::Value,
    pub worker_context: serde_json::Value,
    pub job_context: serde_json::Value,
    pub instance_context: serde_json::Value,
    #[schema(value_type = Option<Vec<gradient_entity::dispatched_job::JobRefusal>>)]
    pub candidates: Option<serde_json::Value>,
    pub running_build_packages: HashMap<Uuid, String>,
}

async fn load_running_build_package_names<C: ConnectionTrait>(
    db: &C,
    score_breakdown: &serde_json::Value,
) -> Result<HashMap<Uuid, String>, sea_orm::DbErr> {
    let ids: Vec<DispatchedJobId> = score_breakdown
        .pointer("/overlap_check/running_builds")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|build| serde_json::from_value(build.get("dispatched_job")?.clone()).ok())
        .collect();

    Ok(
        gradient_db::scheduling::assignment_record::load_package_names(db, &ids)
            .await?
            .into_iter()
            .map(|(id, pname)| (id.into_inner(), pname))
            .collect(),
    )
}

#[utoipa::path(
    get,
    path = "/board/jobs/{id}",
    operation_id = "getBoardJob",
    tag = "board",
    summary = "Assigned job detail",
    description = "Assignment records describe a single job and its timeline. The `phases` of an exec job can also store the reported phases as spans. Only superusers can read `assigned_scheduler_reasoning` (score, per-rule breakdown, worker, job, instance context). The value is null for other users. `candidates` entries show the reasons why a worker refused a waiting job. One entry per reason. The reason is either the rejecting `rule` or `kept_for_worker_id`, the better-suited worker that the scheduler kept the job for. Each entry also shows the first and last refusal, the last worker and the count of distinct workers (up to 64). No entries exist for a wait under one second or for a wait on a free slot. ``can_open_worker_metrics_page`` is true when the caller is a member of the job's project or a superuser. Only they can open the statistics page for a worker. `can_view_project` is true when the caller can open the project page for that job (the project is public or the caller can view that project). Superusers can view the jobs and project pages of every project. `retried_by`: the next assignment after this one on the same job (if any). `evaluation.status`: the current status of the whole evaluation. `outcome`: the result of this job. `cpu_ram_phases`: CPU and RAM usage that workers measure for the build of this job. The segments follow build order, one per phase. The list is empty when no measurements exist. `running_build_packages` can map each dispatched job ID to the package name of a build that ran on the worker when the scheduler scored this job.",
    params(("id" = Uuid, Path)),
    responses((status = OK, description = "Job detail", body = DispatchedJobDetail), WebError)
)]
pub async fn get_dispatched_job(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(MaybeApiKey(api_key)): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(id): Path<Uuid>,
) -> WebResult<Json<BaseResponse<DispatchedJobDetail>>> {
    use gradient_entity::dispatched_job::DispatchedJobOutcome;

    let scope = MetricsScope::resolve(&state.web_db, &maybe_user).await?;

    let members = scope.restrict_to_member_projects();

    if let Some(mut c) = scheduler.candidate_detail(DispatchedJobId::from(id)).await {
        if !scope.allows(&Uuid::from(c.project)) {
            return Err(WebError::not_found(Resource::Job));
        }
        if !members.allows(&Uuid::from(c.project)) {
            c.worker_id.clear();
        }

        state
            .project_mapper(c.project)
            .await?
            .rewrite_stored_drv_paths_in_json_to_outbound(&mut c.job_context);

        let (project, worker_name) =
            job_names(&state.web_db, &members, c.project, &c.worker_id).await?;

        let derivations = job_derivations(&state.web_db, c.evaluation_id, &c.job_context).await?;
        let build_id = match c.derivation_build {
            Some(shared_build) => {
                resolve_build_jobs(&state.web_db, c.evaluation_id, &[shared_build])
                    .await?
                    .get(&shared_build)
                    .copied()
                    .map(Into::into)
            }
            None => None,
        };
        let exec_job = exec_job_of(
            &state.web_db,
            candidate_subject(c.kind, &c.job_id, c.evaluation_id),
        )
        .await?;
        let running_build_packages = if scope.is_all() {
            load_running_build_package_names(&state.web_db, &c.score_breakdown).await?
        } else {
            HashMap::new()
        };

        return Ok(ok_json(DispatchedJobDetail {
            id: c.id.into(),
            kind: c.kind,
            project: c.project.into(),
            project_name: project.name,
            project_display_name: project.display_name,
            worker_id: c.worker_id,
            worker_name,
            can_open_worker_metrics_page: can_open_worker_metrics_page(
                &state.web_db,
                &maybe_user,
                c.project,
            )
            .await?,
            can_view_project: can_open_project_page(
                &state.web_db,
                &maybe_user,
                api_key.as_ref(),
                c.project,
                project.public,
            )
            .await?,
            queued_at: c.queued_at.and_utc().to_rfc3339(),
            dispatched_at: c.scored_at.and_utc().to_rfc3339(),
            finished_at: None,
            ready_at: None,
            outcome: None,
            phases: Vec::new(),
            report_gap: ReportGap::default(),
            build_id,
            derivation_build_id: c.derivation_build.map(Into::into),
            derivations,
            evaluation_id: c.evaluation_id.into(),
            evaluation: load_evaluation_context_for_board_job(
                &state.web_db,
                &state.project_mapper(c.project).await?,
                c.evaluation_id,
            )
            .await?,
            exec_job,
            exec_attempt: None,
            cluster_job: None,
            pname: c.pname,
            assigned_scheduler_reasoning: scope.is_all().then_some(AssignedJobSchedulerReasoning {
                score: c.score,
                score_breakdown: c.score_breakdown,
                worker_context: c.worker_context,
                job_context: c.job_context,
                instance_context: c.instance_context,
                candidates: None,
                running_build_packages,
            }),
            previous_attempts: Vec::new(),
            retried_by: None,
            passed_over: !c.won,
            cpu_ram_phases: Vec::new(),
        }));
    }

    let mut j = require::<gradient_entity::dispatched_job::Entity>(
        &state.web_db,
        DispatchedJobId::from(id),
    )
    .await?;

    if !scope.allows(&Uuid::from(j.project)) {
        return Err(WebError::not_found(Resource::Job));
    }
    let is_member = members.allows(&Uuid::from(j.project));
    if !is_member {
        j.worker_id.clear();
    }

    let mapper = state.project_mapper(j.project).await?;
    mapper.rewrite_stored_drv_paths_in_json_to_outbound(&mut j.job_context);

    let (project, worker_name) =
        job_names(&state.web_db, &members, j.project, &j.worker_id).await?;

    let shared_build_id = shared_build_of(&j);
    let build_id: Option<Uuid> = match shared_build_id {
        Some(shared_build) => resolve_build_jobs(&state.web_db, j.evaluation_id, &[shared_build])
            .await?
            .get(&shared_build)
            .copied()
            .map(Into::into),
        None => None,
    };
    let derivations = job_derivations(&state.web_db, j.evaluation_id, &j.job_context).await?;
    let worker_spans = job_phases(&state.web_db, j.id).await?;
    let gap = report_gap(
        j.worker_elapsed_ms,
        &worker_spans,
        j.dispatched_at,
        j.finished_at,
    );
    let exec_job = exec_job_of(&state.web_db, subject_of(&j)).await?;
    let attempt = match exec_job {
        Some(_) => {
            gradient_db::exec_jobs::labels::attempt_of_assignment(&state.web_db, j.id).await?
        }
        None => None,
    };
    let phases = match &attempt {
        Some(attempt) => {
            let reported =
                gradient_db::exec_jobs::phases::of_attempt(&state.web_db, attempt.id).await?;
            with_reported_phases(worker_spans, attempt, &reported)
        }
        None => worker_spans,
    };
    let exec_attempt = attempt
        .as_ref()
        .map(|attempt| attempt_view(attempt, is_member));

    let pname = match shared_build_id {
        Some(aid) => {
            let shared_build = by_id::<EDerivationBuild, _>(&state.web_db, aid).await?;
            match shared_build {
                Some(shared_build) => by_id::<gradient_entity::derivation::Entity, _>(
                    &state.web_db,
                    shared_build.derivation,
                )
                .await?
                .and_then(|d| d.pname),
                None => None,
            }
        }
        None => None,
    };

    let previous_attempts = match shared_build_id {
        Some(aid) => gradient_db::scheduling::build_attempt::load_build_attempts_with_jobs(
            &state.web_db,
            aid,
        )
        .await?
        .into_iter()
        .map(|(attempt, job)| {
            let visible = !state.config.trust.isolate_projects
                || job.map_or(scope.is_all(), |job| scope.allows(&job.project.into()));
            AttemptSummary::new(attempt, visible)
        })
        .collect(),
        None => Vec::new(),
    };
    let retried_by = match &j.job_id {
        Some(key) => {
            find_next_dispatched_job_id_for_job_key_after(&state.web_db, key, j.dispatched_at)
                .await?
                .map(Into::into)
        }
        None => None,
    };
    let cpu_ram_phases = gradient_db::scheduling::assignment_record::dispatched_job_metric_phases(
        &state.web_db,
        j.id,
    )
    .await?
    .into_iter()
    .map(PhaseMeasurement::from)
    .collect();
    let running_build_packages = if scope.is_all() {
        load_running_build_package_names(&state.web_db, &j.score_breakdown).await?
    } else {
        HashMap::new()
    };

    Ok(ok_json(DispatchedJobDetail {
        id: j.id.into(),
        kind: i16::from(j.kind),
        project: j.project.into(),
        project_name: project.name,
        project_display_name: project.display_name,
        worker_id: j.worker_id,
        worker_name,
        can_open_worker_metrics_page: can_open_worker_metrics_page(
            &state.web_db,
            &maybe_user,
            j.project,
        )
        .await?,
        can_view_project: can_open_project_page(
            &state.web_db,
            &maybe_user,
            api_key.as_ref(),
            j.project,
            project.public,
        )
        .await?,
        queued_at: j.queued_at.and_utc().to_rfc3339(),
        dispatched_at: j.dispatched_at.and_utc().to_rfc3339(),
        finished_at: j.finished_at.map(|t| t.and_utc().to_rfc3339()),
        ready_at: j.ready_at.map(|t| t.and_utc().to_rfc3339()),
        outcome: j.outcome.map(|o| match o {
            DispatchedJobOutcome::Completed => "completed".to_string(),
            DispatchedJobOutcome::Failed => "failed".to_string(),
            DispatchedJobOutcome::Abandoned => "abandoned".to_string(),
        }),
        report_gap: gap,
        phases,
        build_id,
        derivation_build_id: shared_build_id.map(Into::into),
        derivations,
        evaluation_id: j.evaluation_id.into(),
        evaluation: load_evaluation_context_for_board_job(&state.web_db, &mapper, j.evaluation_id)
            .await?,
        exec_job,
        exec_attempt,
        cluster_job: clusters_of_assignments(&state.web_db, &[j.id])
            .await?
            .get(&j.id)
            .copied()
            .map(Into::into),
        pname,
        assigned_scheduler_reasoning: scope.is_all().then(|| AssignedJobSchedulerReasoning {
            score: j.score,
            score_breakdown: j.score_breakdown,
            worker_context: j.worker_context,
            job_context: j.job_context,
            instance_context: j.instance_context.unwrap_or(serde_json::Value::Null),
            candidates: j.candidates,
            running_build_packages,
        }),
        previous_attempts,
        retried_by,
        passed_over: false,
        cpu_ram_phases,
    }))
}

fn shared_build_of(job: &dispatched_job::Model) -> Option<DerivationBuildId> {
    job.job_id
        .as_deref()
        .and_then(gradient_db::scheduling::assignment_record::shared_build_of_key)
}

async fn exec_job_of<C: ConnectionTrait>(
    db: &C,
    subject: Option<JobSubject>,
) -> Result<Option<BoardExecJob>, sea_orm::DbErr> {
    let exec = subject.filter(|s| matches!(s, JobSubject::Exec(_)));
    Ok(JobSubjects::load(db, exec).await?.exec_job(exec))
}

async fn job_names<C: ConnectionTrait>(
    db: &C,
    scope: &MetricsScope,
    project: ProjectId,
    worker: &str,
) -> Result<(gradient_entity::project::Model, Option<String>), sea_orm::DbErr> {
    let project = by_id::<gradient_entity::project::Entity, _>(db, project)
        .await?
        .unwrap_or_default();
    let worker_name = WorkerNames::load(db, scope, [worker.to_string()])
        .await?
        .name(worker);

    Ok((project, worker_name))
}

async fn can_open_worker_metrics_page<C: ConnectionTrait>(
    db: &C,
    viewer: &Option<MUser>,
    project: ProjectId,
) -> Result<bool, sea_orm::DbErr> {
    match viewer {
        Some(user) => Ok(
            user.superuser || gradient_db::access::reaches_project(db, project, user.id).await?
        ),
        None => Ok(false),
    }
}

async fn can_open_project_page(
    db: &WebDb,
    viewer: &Option<MUser>,
    api_key: Option<&ApiKeyContext>,
    project: ProjectId,
    public: bool,
) -> WebResult<bool> {
    match viewer {
        Some(user) if !public => can_view_project(db, user, project, api_key).await,
        _ => Ok(public),
    }
}

async fn load_evaluation_context_for_board_job<C: ConnectionTrait>(
    db: &C,
    mapper: &StorePathMapper,
    evaluation: EvaluationId,
) -> Result<Option<JobEvaluationView>, sea_orm::DbErr> {
    Ok(job_evaluation(db, evaluation).await?.map(|mut view| {
        view.repository = mapper.outbound_if_store_path(&view.repository);
        view
    }))
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct BoardWorker {
    pub id: Option<String>,
    pub name: Option<String>,
    pub projects: Vec<BoardProject>,
    pub draining: bool,
    pub assigned_jobs: i64,
    pub max_concurrent_builds: i64,
    pub eval: bool,
    pub network: bool,
    pub build: bool,
    pub architectures: Vec<String>,
    pub cpu_usage_pct: Option<f32>,
    pub ram_free_mb: Option<i64>,
    pub ram_total_mb: Option<i64>,
    pub nix_store_free_mb: Option<u64>,
    pub base_dir_free_mb: Option<u64>,
    pub disk_almost_full: bool,
    pub exec: Option<gradient_pool::ExecOffer>,
    pub via: Option<gradient_api_types::ProxyWorker>,
}

#[utoipa::path(
    get,
    path = "/board/workers",
    operation_id = "getBoardWorkers",
    tag = "board",
    summary = "Connected workers",
    description = "Connected workers with capability and live load. `projects` lists the served projects visible to the caller; a worker serving none of them has its identity and metrics masked for non-superusers. Each project is `{ id, name, display_name }`. The worker's `name` is its display name from a registration in a project the caller can see. On a worker added by a proxy, `via` names the proxy. `via` is null whenever `name` is null.",
    responses((status = OK, description = "Connected workers", body = Vec<BoardWorker>), WebError)
)]
pub async fn get_board_workers(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<Vec<BoardWorker>>>> {
    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await?;
    let members = scope.restrict_to_member_projects();
    let workers: Vec<_> = scheduler
        .all_connected_workers()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|w| (scope.worker_projects(&w.project_access), w))
        .filter(|(projects, _)| projects.is_some() || scope.can_see_all_project_counts())
        .collect();

    let visible_projects: Vec<Uuid> = workers
        .iter()
        .flat_map(|(projects, _)| projects.iter().flatten().copied())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let projects_by_id = board_projects(&state.web_db, &visible_projects).await?;
    let worker_ids: Vec<String> = workers
        .iter()
        .filter(|(_, w)| members.worker_projects(&w.project_access).is_some())
        .flat_map(|(_, w)| [Some(w.id.clone()), w.proxy_worker_id.clone()])
        .flatten()
        .collect();
    let worker_names = WorkerNames::load(&state.web_db, &members, worker_ids).await?;

    let out = workers
        .into_iter()
        .map(|(projects, w)| {
            let accessible = members.worker_projects(&w.project_access).is_some();
            let disk_space = w.disk_space.filter(|_| accessible);
            let name = accessible.then(|| worker_names.name(&w.id)).flatten();

            BoardWorker {
                id: accessible.then(|| w.id.clone()),
                via: w
                    .proxy_worker_id
                    .filter(|_| name.is_some())
                    .map(|proxy| worker_names.proxy_worker_for_id(proxy)),
                name,
                projects: projects
                    .iter()
                    .flatten()
                    .filter_map(|p| projects_by_id.get(p).cloned())
                    .collect(),
                draining: w.draining,
                assigned_jobs: w.assigned_job_count as i64,
                max_concurrent_builds: w.max_concurrent_builds as i64,
                eval: w.capabilities.eval,
                network: w.capabilities.network,
                build: w.capabilities.build,
                architectures: if projects.is_some() {
                    w.architectures
                } else {
                    vec![]
                },
                cpu_usage_pct: accessible.then_some(w.cpu_usage_pct).flatten(),
                ram_free_mb: accessible
                    .then_some(w.ram_free_mb.map(|v| v as i64))
                    .flatten(),
                ram_total_mb: accessible.then_some(w.ram_total_mb as i64),
                nix_store_free_mb: disk_space.map(|disk| disk.nix_store_free_mb),
                base_dir_free_mb: disk_space.map(|disk| disk.base_dir_free_mb),
                disk_almost_full: disk_space.is_some_and(|disk| disk.nearly_full),
                exec: w.exec.filter(|_| accessible).map(Into::into),
            }
        })
        .collect();

    Ok(ok_json(out))
}

#[derive(Serialize, Debug, PartialEq, utoipa::ToSchema)]
pub struct LoadBucket {
    pub key: String,
    pub in_flight: u32,
    pub capacity: u32,
    pub workers: u32,
}

impl From<(String, (u32, u32, u32))> for LoadBucket {
    fn from((key, (in_flight, capacity, workers)): (String, (u32, u32, u32))) -> Self {
        Self {
            key,
            in_flight,
            capacity,
            workers,
        }
    }
}

#[derive(Serialize, Debug, PartialEq, utoipa::ToSchema)]
pub struct WorkerLoad {
    pub by_capability: Vec<LoadBucket>,
    pub by_architecture: Vec<LoadBucket>,
    pub by_feature: Vec<LoadBucket>,
}

type LoadAcc = std::collections::HashMap<String, (u32, u32, u32)>;

fn bump_capacity(acc: &mut LoadAcc, key: &str, slots: u32) {
    let e = acc.entry(key.to_owned()).or_default();
    e.1 += slots;
    e.2 += 1;
}

fn bump_in_flight(acc: &mut LoadAcc, key: &str) {
    acc.entry(key.to_owned()).or_default().0 += 1;
}

fn buckets_sorted(acc: LoadAcc) -> Vec<LoadBucket> {
    let mut out: Vec<LoadBucket> = acc.into_iter().map(LoadBucket::from).collect();
    out.sort_by(|a, b| a.key.cmp(&b.key));
    out
}

fn aggregate_worker_load(
    workers: &[&gradient_pool::WorkerInfo],
    jobs: &[&gradient_scheduler::BoardActiveJob],
) -> WorkerLoad {
    use gradient_entity::dispatched_job::DispatchedJobKind;

    let mut cap: LoadAcc = LoadAcc::new();
    let mut arch: LoadAcc = LoadAcc::new();
    let mut feat: LoadAcc = LoadAcc::new();

    for w in workers {
        let slots = w.max_concurrent_builds;
        if w.capabilities.eval {
            bump_capacity(&mut cap, "eval", slots);
        }
        if w.capabilities.network {
            bump_capacity(&mut cap, "network", slots);
        }
        if w.capabilities.build {
            bump_capacity(&mut cap, "build", slots);
        }
        if w.capabilities.exec {
            bump_capacity(&mut cap, "exec", slots);
        }
        for a in &w.architectures {
            bump_capacity(&mut arch, a, slots);
        }
        for f in &w.system_features {
            bump_capacity(&mut feat, f, slots);
        }
    }

    for j in jobs {
        match j.kind {
            DispatchedJobKind::Compute => bump_in_flight(&mut cap, "build"),
            DispatchedJobKind::Exec => bump_in_flight(&mut cap, "exec"),
            DispatchedJobKind::Eval => {
                if j.eval_step {
                    bump_in_flight(&mut cap, "eval");
                }
                if j.fetch_step {
                    bump_in_flight(&mut cap, "network");
                }
            }
        }
        if let Some(a) = &j.architecture
            && a != BUILTIN_ARCH
        {
            bump_in_flight(&mut arch, a);
        }
        for f in &j.required_features {
            bump_in_flight(&mut feat, f);
        }
    }

    let by_capability = ["eval", "network", "build", "exec"]
        .into_iter()
        .map(|k| LoadBucket::from((k.to_owned(), cap.get(k).copied().unwrap_or_default())))
        .collect();

    WorkerLoad {
        by_capability,
        by_architecture: buckets_sorted(arch),
        by_feature: buckets_sorted(feat),
    }
}

#[utoipa::path(
    get,
    path = "/board/workers/load",
    operation_id = "getBoardWorkerLoad",
    tag = "board",
    summary = "Fleet load by capability, architecture, and feature",
    description = "Real fleet load by dimension. These dimensions cover each capability (eval/network/build/exec), architecture, and system feature. Entries report the number of running jobs against the total slot capacity of workers that can handle the load. They show which of eval, build, or architecture is the fleet constraint, not one blended busy rate. The scope is the caller's project (superusers see the whole fleet). Buckets carry `{ key, in_flight, capacity, workers }`. Busy rate = in_flight / capacity.",
    responses((status = OK, description = "Fleet load breakdowns", body = WorkerLoad), WebError)
)]
pub async fn get_board_worker_load(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<WorkerLoad>>> {
    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await?;
    let (workers, jobs) = scheduler
        .all_instances_workers_and_active_jobs()
        .await
        .unwrap_or_default();

    let visible_workers: Vec<&gradient_pool::WorkerInfo> = workers
        .iter()
        .filter(|w| scope.worker_projects(&w.project_access).is_some())
        .collect();
    let visible_jobs: Vec<&gradient_scheduler::BoardActiveJob> = jobs
        .iter()
        .filter(|j| scope.allows(&Uuid::from(j.project)))
        .collect();

    Ok(ok_json(aggregate_worker_load(
        &visible_workers,
        &visible_jobs,
    )))
}

fn bounded_board_window_days(requested: Option<i64>) -> i64 {
    requested
        .unwrap_or(30)
        .clamp(1, MAX_BOARD_STATISTICS_LOOKBACK_DAYS)
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ExpensiveParams {
    pub window_days: Option<i64>,
}

#[utoipa::path(
    get,
    path = "/board/jobs/expensive",
    operation_id = "getBoardExpensiveJobs",
    tag = "board",
    summary = "Most expensive builds",
    description = "Top 20 completed derivation builds by build time, one row per derivation build. The time is the worker-measured `derivation_metric.build_time_ms`, falling back to the latest attempt's start and finish stamps when no metric exists. Project-scoped; `worker_name` is shown only when the worker is registered by a project the caller can see.",
    params(ExpensiveParams),
    responses((status = OK, description = "Top builds by build time", body = Vec<ExpensiveBuild>), WebError)
)]
pub async fn get_expensive_jobs(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Query(params): Query<ExpensiveParams>,
) -> WebResult<Json<BaseResponse<Vec<ExpensiveBuild>>>> {
    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await?;

    let project_filter = scope.project_in_list();
    if let Some(list) = &project_filter
        && list.is_empty()
    {
        return Ok(ok_json(vec![]));
    }

    let window = bounded_board_window_days(params.window_days);

    let mut out =
        build_times::expensive_builds(&state.web_db, window, project_filter.as_deref()).await?;
    let members = scope.restrict_to_member_projects();
    for build in &mut out {
        if !members.allows(&build.project) {
            build.worker = None;
            build.worker_name = None;
        }
    }

    Ok(ok_json(out))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ScoringParams {
    pub window_hours: Option<i64>,
    pub limit: Option<u64>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct ScoreBucket {
    pub lo: f64,
    pub hi: f64,
    pub count: i64,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct RuleContribution {
    pub rule: String,
    pub avg: f64,
    pub min: f64,
    pub max: f64,
}

#[derive(Serialize, Default, utoipa::ToSchema)]
pub struct ScoringSummary {
    pub sample_size: i64,
    pub score_min: f64,
    pub score_max: f64,
    pub score_avg: f64,
    pub histogram: Vec<ScoreBucket>,
    pub rules: Vec<RuleContribution>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct RuleDescription {
    pub rule: String,
    pub description: String,
}

#[utoipa::path(
    get,
    path = "/board/scoring/rules",
    operation_id = "getBoardScoringRules",
    tag = "board",
    summary = "Scoring rule catalog",
    description = "Static name and human-readable description for every scheduler scoring rule, used by the board UI to explain rule names.",
    responses((status = OK, description = "Rule catalog", body = Vec<RuleDescription>), WebError)
)]
pub async fn get_scoring_rules() -> WebResult<Json<BaseResponse<Vec<RuleDescription>>>> {
    let rules = gradient_pool::score::rule_catalog()
        .into_iter()
        .map(|(rule, description)| RuleDescription {
            rule: rule.to_string(),
            description: description.to_string(),
        })
        .collect();

    Ok(ok_json(rules))
}

#[utoipa::path(
    get,
    path = "/board/scoring/summary",
    operation_id = "getBoardScoringSummary",
    tag = "board",
    summary = "Aggregate scoring summary",
    description = "Score histogram and average contribution per rule for jobs that were assigned recently. Superuser only.",
    params(ScoringParams),
    responses((status = OK, description = "Scoring summary", body = ScoringSummary), WebError)
)]
pub async fn get_scoring_summary(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Query(params): Query<ScoringParams>,
) -> WebResult<Json<BaseResponse<ScoringSummary>>> {
    require_superuser(&user, Permission::ReadSuperuser)?;
    let window = bounded_window_hours_from_requested(params.window_hours, 24);
    let limit = params.limit.unwrap_or(2000).min(10_000);

    let rows =
        gradient_db::worker_registrations::recent_scores(&state.web_db, window, limit).await?;

    let mut scores: Vec<f64> = Vec::with_capacity(rows.len());
    let mut rule_acc: std::collections::BTreeMap<String, (f64, i64, f64, f64)> =
        std::collections::BTreeMap::new();

    for r in &rows {
        scores.push(r.score);
        if let Some(bd) = &r.score_breakdown
            && let Some(obj) = bd.get("rules").and_then(|v| v.as_object())
        {
            for (rule, val) in obj {
                if let Some(v) = val.as_f64() {
                    let e = rule_acc
                        .entry(rule.clone())
                        .or_insert((0.0, 0, f64::MAX, f64::MIN));
                    e.0 += v;
                    e.1 += 1;
                    e.2 = e.2.min(v);
                    e.3 = e.3.max(v);
                }
            }
        }
    }

    if scores.is_empty() {
        return Ok(ok_json(ScoringSummary::default()));
    }

    let n = scores.len() as f64;
    let lo = scores.iter().cloned().fold(f64::MAX, f64::min);
    let hi = scores.iter().cloned().fold(f64::MIN, f64::max);
    let avg = scores.iter().sum::<f64>() / n;

    const BINS: usize = 12;
    let span = (hi - lo).max(f64::EPSILON);
    let mut counts = vec![0i64; BINS];
    for s in &scores {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "bin index is rounded down and nonnegative"
        )]
        let idx = (((s - lo) / span) * BINS as f64).floor() as usize;
        counts[idx.min(BINS - 1)] += 1;
    }

    let histogram = counts
        .into_iter()
        .enumerate()
        .map(|(i, count)| ScoreBucket {
            lo: lo + span * (i as f64) / BINS as f64,
            hi: lo + span * (i as f64 + 1.0) / BINS as f64,
            count,
        })
        .collect();

    let mut rules: Vec<RuleContribution> = rule_acc
        .into_iter()
        .map(|(rule, (sum, count, min, max))| RuleContribution {
            rule,
            avg: if count > 0 { sum / count as f64 } else { 0.0 },
            min,
            max,
        })
        .collect();

    rules.sort_by(|a, b| {
        b.avg
            .abs()
            .partial_cmp(&a.avg.abs())
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    Ok(ok_json(ScoringSummary {
        sample_size: scores.len() as i64,
        score_min: lo,
        score_max: hi,
        score_avg: avg,
        histogram,
        rules,
    }))
}

#[utoipa::path(
    get,
    path = "/board/expensive/top-projects",
    operation_id = "getBoardTopProjects",
    tag = "board",
    summary = "Top projects by build time (superuser)",
    description = "Projects ranked by cumulative completed-build time in a window. Each derivation build counts once per project that built it, timed like `/board/jobs/expensive`; `build_count` counts derivation builds. Superuser only.",
    params(ExpensiveParams),
    responses((status = OK, description = "Top projects", body = Vec<TopProjectBuildTime>), WebError)
)]
pub async fn get_top_projects_by_buildtime(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Query(params): Query<ExpensiveParams>,
) -> WebResult<Json<BaseResponse<Vec<TopProjectBuildTime>>>> {
    require_superuser(&user, Permission::ReadSuperuser)?;
    let window = bounded_board_window_days(params.window_days);

    let out = build_times::top_projects(&state.web_db, window).await?;

    Ok(ok_json(out))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ResourceParams {
    pub metric: String,
    pub window_days: Option<i64>,
}

#[utoipa::path(
    get,
    path = "/board/jobs/expensive-by-resource",
    operation_id = "getBoardExpensiveByResource",
    tag = "board",
    summary = "Most expensive builds by resource",
    description = "Top 20 derivations by a captured per-build resource (peak RAM, CPU time or total disk bytes) from each derivation's latest `derivation_metric` row in the window, skipping zero values. Project-scoped; `worker_name` is shown only when the worker is registered by a project the caller can see.",
    params(ResourceParams),
    responses((status = OK, description = "Top builds by resource", body = Vec<ExpensiveResource>), WebError)
)]
pub async fn get_expensive_by_resource(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Query(params): Query<ResourceParams>,
) -> WebResult<Json<BaseResponse<Vec<ExpensiveResource>>>> {
    let metric = ResourceMetric::of_build(&params.metric)
        .ok_or_else(|| WebError::not_found(Resource::Metric))?;
    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await?;

    let project_filter = scope.project_in_list();
    if let Some(list) = &project_filter
        && list.is_empty()
    {
        return Ok(ok_json(vec![]));
    }

    let window = bounded_board_window_days(params.window_days);

    let mut out = resource_usage::expensive_derivations(
        &state.web_db,
        metric,
        window,
        project_filter.as_deref(),
    )
    .await?;
    let members = scope.restrict_to_member_projects();
    for row in &mut out {
        if !members.allows(&row.project) {
            row.worker.clear();
            row.worker_name = None;
        }
    }

    Ok(ok_json(out))
}

#[utoipa::path(
    get,
    path = "/board/live",
    operation_id = "boardLive",
    tag = "board",
    summary = "Job Board live events (WebSocket)",
    description = "Upgrades to a WebSocket streaming JSON board events (`queue_depth`,\n`job_dispatched`, `worker_connected`, `worker_disconnected`). Per-project\nevents are masked to the caller's scope; `worker_connected` reaches members\nof any project the worker serves and names none of them.",
    responses((status = SWITCHING_PROTOCOLS, description = "Switching Protocols - WebSocket upgrade successful"), WebError)
)]
pub async fn board_live_ws(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    credentials: WebSocketUpgradeCredentialRecheckRequestExtractor,
) -> Response {
    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await
    .unwrap_or(MetricsScope::Projects(CallerProjectAccess::default()));
    let db = state.web_db.clone();
    let admitted = scope.clone();
    let guard = credentials.watch_caller_access_with_recheck(Method::GET, move |user, _| {
        let (db, admitted) = (db.clone(), admitted.clone());
        async move {
            admitted
                .recheck_metrics_scope_still_visible(&db, &user)
                .await
        }
    });

    let rx = state.events.subscribe();
    let (workers, pending, active) = scheduler.metrics_snapshot().await.unwrap_or_default();
    let initial = Envelope::now(
        worker::QueueDepth {
            workers,
            pending,
            active,
        }
        .into(),
    );
    let cancel = state.shutdown.token();
    let shutdown = state.shutdown.clone();
    guard.on_upgrade(move |socket, guard| async move {
        let _ = shutdown
            .spawn(board_live_loop(socket, rx, scope, initial, guard, cancel))
            .await;
    })
}

async fn board_live_loop(
    mut socket: WebSocket,
    rx: EventRx,
    scope: MetricsScope,
    initial: Envelope,
    guard: WebSocketAuthorizationRecheck,
    cancel: CancellationToken,
) {
    if let Some(text) = mask_event(&initial, &scope)
        && socket.send(Message::Text(text.into())).await.is_err()
    {
        return;
    }

    super::live::live_stream(
        socket,
        rx,
        move |env| mask_event(env, &scope),
        super::live::skip_lag,
        guard.wait_until_access_lost(),
        cancel,
    )
    .await;
}

fn mask_event(env: &Envelope, scope: &MetricsScope) -> Option<String> {
    if scope.is_all() {
        return Some(env.to_line());
    }
    let members = scope.restrict_to_member_projects();
    match &env.event {
        Event::WorkerQueueDepth(_) if scope.can_see_all_project_counts() => Some(env.to_line()),
        Event::WorkerJobDispatched(j) if scope.allows(&j.project.into_inner()) => {
            let mut content = serde_json::to_value(j).unwrap_or_default();
            content["score"] = serde_json::Value::Null;
            if !members.allows(&j.project.into_inner()) {
                content["worker_id"] = "".into();
            }
            Some(
                serde_json::json!({
                    "event": names::WORKER_JOB_DISPATCHED,
                    "at": env.at,
                    "content": content,
                })
                .to_string(),
            )
        }
        Event::WorkerConnected(w) if w.projects.iter().any(|p| members.allows(&p.into_inner())) => {
            Some(
                serde_json::json!({
                    "event": names::WORKER_CONNECTED,
                    "at": env.at,
                    "content": { "worker_id": w.worker_id },
                })
                .to_string(),
            )
        }
        _ => None,
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct EvalResourceParams {
    pub metric: String,
    pub window_days: Option<i64>,
}

#[utoipa::path(
    get,
    path = "/board/evals/expensive-by-resource",
    operation_id = "getBoardExpensiveEvalsByResource",
    tag = "board",
    summary = "Most expensive evaluations by resource",
    description = "Top evaluations by a captured per-eval resource (peak RSS/heap, thunks, fn calls, allocated bytes, or total eval time) from `evaluation_metric`. Project-scoped through the evaluation's task.",
    params(EvalResourceParams),
    responses((status = OK, description = "Top evaluations by resource", body = Vec<ExpensiveEval>), WebError)
)]
pub async fn get_expensive_evals_by_resource(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Query(params): Query<EvalResourceParams>,
) -> WebResult<Json<BaseResponse<Vec<ExpensiveEval>>>> {
    let metric = ResourceMetric::of_evaluation(&params.metric)
        .ok_or_else(|| WebError::not_found(Resource::Metric))?;
    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await?;

    let project_filter = scope.project_in_list();
    if let Some(list) = &project_filter
        && list.is_empty()
    {
        return Ok(ok_json(vec![]));
    }

    let window = bounded_board_window_days(params.window_days);

    let mut out = resource_usage::expensive_evaluations(
        &state.web_db,
        metric,
        window,
        project_filter.as_deref(),
    )
    .await?;
    let members = scope.restrict_to_member_projects();
    for row in &mut out {
        if !members.allows(&row.project) {
            row.worker.clear();
            row.worker_name = None;
        }
    }

    Ok(ok_json(out))
}

#[utoipa::path(
    get,
    path = "/evals/{evaluation}/flake-graph",
    operation_id = "getEvalFlakeGraph",
    tag = "evals",
    summary = "Get the walked flake output graph for an evaluation",
    description = "Returns the flake output nodes walked during evaluation, each with its\nattribute path, parent, name, kind, and (for derivations) the `.drv` path.",
    params(("evaluation" = EvaluationId, Path)),
    responses((status = OK, description = "Flake output graph", body = Vec<FlakeGraphNode>), WebError)
)]
pub async fn get_eval_flake_graph(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(evaluation_id): Path<EvaluationId>,
) -> WebResult<Json<BaseResponse<Vec<FlakeGraphNode>>>> {
    let ctx = EvalAccessContext::load(
        &state.web_db,
        evaluation_id,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let rows = gradient_db::flake_output_nodes::of_evaluation(&state.web_db, evaluation_id).await?;

    let mapper = state.project_mapper(ctx.project_id).await?;
    let out = rows
        .into_iter()
        .map(FlakeGraphNode::from)
        .map(|node| FlakeGraphNode {
            drv_path: node.drv_path.map(|p| original_text(&mapper, p)),
            ..node
        })
        .collect();
    Ok(ok_json(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::dispatched_job::DispatchedJobKind;
    use gradient_entity::flake_output_node;
    use gradient_pool::WorkerInfo;
    use gradient_scheduler::BoardActiveJob;
    use gradient_types::ids::ProjectId;
    use gradient_wire::types::GradientCapabilities;

    fn worker(
        eval: bool,
        network: bool,
        build: bool,
        arch: &[&str],
        features: &[&str],
        slots: u32,
    ) -> WorkerInfo {
        WorkerInfo {
            id: "w".into(),
            capabilities: GradientCapabilities {
                eval,
                network,
                build,
                ..Default::default()
            },
            architectures: arch.iter().map(|s| s.to_string()).collect(),
            system_features: features.iter().map(|s| s.to_string()).collect(),
            max_concurrent_builds: slots,
            assigned_job_count: 0,
            assigned_build_count: 0,
            protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
            draining: false,
            project_access: gradient_pool::ProjectAccess::AllProjects,
            cpu_usage_pct: None,
            ram_free_mb: None,
            ram_without_jobs_mb: None,
            ram_without_jobs_mb_with_only_builds: None,
            disk_space: None,
            ram_total_mb: 0,
            disk_speed_mbps: None,
            upload_speed_mbps: None,
            download_speed_mbps: None,
            zone: None,
            exec: None,
            proxy_worker_id: None,
            manages_workers: false,
            vm_kinds: Vec::new(),
        }
    }

    fn member_of(projects: Vec<String>) -> MetricsScope {
        MetricsScope::Projects(CallerProjectAccess::member_of(projects))
    }

    #[test]
    fn visitors_get_job_starts_of_public_projects_without_worker_and_score() {
        let project = ProjectId::now_v7();
        let ids = vec![uuid::Uuid::from(project).to_string()];
        let visitor = MetricsScope::Projects(CallerProjectAccess::visitor_of(ids.clone()));
        let started = Envelope::now(
            worker::JobDispatched {
                job_key: "build:1".into(),
                project,
                worker_id: "rack-7".into(),
                kind: 1,
                score: 0.5,
                build_id: None,
                evaluation_id: EvaluationId::now_v7(),
            }
            .into(),
        );
        let content = |scope: &MetricsScope| -> serde_json::Value {
            let line = mask_event(&started, scope).expect("the job start is sent");
            serde_json::from_str::<serde_json::Value>(&line).expect("json")["content"].clone()
        };

        assert_eq!(content(&visitor)["worker_id"], "");
        assert_eq!(content(&visitor)["score"], serde_json::Value::Null);
        assert_eq!(content(&member_of(ids))["worker_id"], "rack-7");
        assert_eq!(content(&MetricsScope::All)["score"], 0.5);

        let depth = Envelope::now(
            worker::QueueDepth {
                workers: 1,
                pending: 2,
                active: 3,
            }
            .into(),
        );
        assert!(mask_event(&depth, &visitor).is_none());
        assert!(mask_event(&depth, &member_of(vec![])).is_some());
    }

    #[test]
    fn a_worker_connection_reaches_each_served_project_without_naming_the_others() {
        let mine = uuid::Uuid::now_v7();
        let other = uuid::Uuid::now_v7();
        let ev = Envelope::now(
            worker::Connected {
                projects: vec![ProjectId::new(other), ProjectId::new(mine)],
                worker_id: "w".into(),
            }
            .into(),
        );

        let text = mask_event(&ev, &member_of(vec![mine.to_string()]))
            .expect("a member of a served project sees the connection");
        assert!(!text.contains(&other.to_string()), "{text}");
        assert!(mask_event(&ev, &member_of(vec![uuid::Uuid::now_v7().to_string()])).is_none());
    }

    fn phase(seq: i32, start_ms: i64, end_ms: i64) -> JobPhaseView {
        JobPhaseView {
            seq,
            parent_seq: None,
            phase: "build".into(),
            start_ms,
            end_ms,
            paths: 0,
            bytes: 0,
        }
    }

    #[test]
    fn the_report_gap_splits_into_worker_tail_and_transit() {
        let dispatched_at = now();
        let finished_at = dispatched_at + chrono::Duration::milliseconds(10_000);
        let phases = [phase(0, 0, 6_000), phase(1, 100, 8_500)];

        let gap = report_gap(Some(9_000), &phases, dispatched_at, Some(finished_at));

        assert_eq!(gap.worker_elapsed_ms, Some(9_000));
        assert_eq!(gap.worker_tail_ms, Some(500));
        assert_eq!(gap.transit_ms, Some(1_000));
    }

    #[test]
    fn a_row_without_a_worker_clock_has_no_gap() {
        let dispatched_at = now();

        let gap = report_gap(None, &[phase(0, 0, 10)], dispatched_at, Some(dispatched_at));

        assert_eq!(gap, ReportGap::default());
    }

    fn build_job(arch: &str, features: &[&str]) -> BoardActiveJob {
        BoardActiveJob {
            worker_id: "w".into(),
            project: ProjectId::now_v7(),
            kind: DispatchedJobKind::Compute,
            architecture: Some(arch.into()),
            required_features: features.iter().map(|s| s.to_string()).collect(),
            fetch_step: false,
            eval_step: false,
        }
    }

    fn flake_job(eval_step: bool, fetch_step: bool) -> BoardActiveJob {
        BoardActiveJob {
            worker_id: "w".into(),
            project: ProjectId::now_v7(),
            kind: DispatchedJobKind::Eval,
            architecture: None,
            required_features: vec![],
            fetch_step,
            eval_step,
        }
    }

    fn bucket<'a>(load: &'a [LoadBucket], key: &str) -> &'a LoadBucket {
        load.iter().find(|b| b.key == key).expect("bucket present")
    }

    #[test]
    fn worker_load_diverges_per_capability_and_architecture() {
        let all_round = worker(true, true, true, &["x86_64-linux"], &["kvm"], 8);
        let build_only = worker(false, false, true, &["aarch64-linux"], &[], 4);
        let workers: Vec<&WorkerInfo> = vec![&all_round, &build_only];

        let mut jobs = Vec::new();
        for i in 0..6 {
            jobs.push(build_job(
                "x86_64-linux",
                if i < 3 { &["kvm"] } else { &[] },
            ));
        }
        jobs.push(build_job("aarch64-linux", &[]));
        jobs.push(build_job("aarch64-linux", &[]));
        jobs.push(flake_job(true, false));
        jobs.push(flake_job(false, true));
        let job_refs: Vec<&BoardActiveJob> = jobs.iter().collect();

        let load = aggregate_worker_load(&workers, &job_refs);

        let cap = &load.by_capability;
        assert_eq!(
            cap.iter().map(|b| b.key.as_str()).collect::<Vec<_>>(),
            ["eval", "network", "build", "exec"]
        );
        assert_eq!(
            *bucket(cap, "eval"),
            LoadBucket {
                key: "eval".into(),
                in_flight: 1,
                capacity: 8,
                workers: 1
            }
        );
        assert_eq!(
            *bucket(cap, "network"),
            LoadBucket {
                key: "network".into(),
                in_flight: 1,
                capacity: 8,
                workers: 1
            }
        );
        assert_eq!(
            *bucket(cap, "build"),
            LoadBucket {
                key: "build".into(),
                in_flight: 8,
                capacity: 12,
                workers: 2
            }
        );

        let arch = &load.by_architecture;
        assert_eq!(
            *bucket(arch, "x86_64-linux"),
            LoadBucket {
                key: "x86_64-linux".into(),
                in_flight: 6,
                capacity: 8,
                workers: 1
            }
        );
        assert_eq!(
            *bucket(arch, "aarch64-linux"),
            LoadBucket {
                key: "aarch64-linux".into(),
                in_flight: 2,
                capacity: 4,
                workers: 1
            }
        );

        let feat = &load.by_feature;
        assert_eq!(
            *bucket(feat, "kvm"),
            LoadBucket {
                key: "kvm".into(),
                in_flight: 3,
                capacity: 8,
                workers: 1
            }
        );
    }

    #[test]
    fn worker_load_ignores_builtin_arch_and_shows_empty_capacity() {
        let w = worker(true, false, true, &["x86_64-linux"], &[], 2);
        let workers: Vec<&WorkerInfo> = vec![&w];
        let jobs = [build_job(BUILTIN_ARCH, &[])];
        let job_refs: Vec<&BoardActiveJob> = jobs.iter().collect();

        let load = aggregate_worker_load(&workers, &job_refs);
        assert!(load.by_architecture.iter().all(|b| b.key != BUILTIN_ARCH));
        assert_eq!(
            *bucket(&load.by_capability, "network"),
            LoadBucket {
                key: "network".into(),
                in_flight: 0,
                capacity: 0,
                workers: 0
            }
        );
    }

    #[test]
    fn live_worker_load_counts_running_exec_jobs_against_exec_worker_slots() {
        let mut vm_host = worker(false, false, true, &["x86_64-linux"], &[], 3);
        vm_host.capabilities.exec = true;
        let builder = worker(false, false, true, &["x86_64-linux"], &[], 5);
        let workers: Vec<&WorkerInfo> = vec![&vm_host, &builder];
        let jobs = [BoardActiveJob {
            kind: DispatchedJobKind::Exec,
            architecture: None,
            ..build_job("x86_64-linux", &[])
        }];
        let job_refs: Vec<&BoardActiveJob> = jobs.iter().collect();

        let load = aggregate_worker_load(&workers, &job_refs);
        assert_eq!(
            *bucket(&load.by_capability, "exec"),
            LoadBucket {
                key: "exec".into(),
                in_flight: 1,
                capacity: 3,
                workers: 1
            }
        );
    }

    #[test]
    fn snapshot_derivations_reads_the_scheduler_shared_build_ids() {
        let shared_build = DerivationBuildId::now_v7();
        let ctx = serde_json::json!({
            "derivations": [
                { "build_id": shared_build.to_string(), "drv_path": "aaa-curl.drv", "pname": "curl" },
                { "build_id": "not-a-uuid", "drv_path": "bbb-nope.drv", "pname": null },
            ]
        });

        assert_eq!(
            snapshot_derivations(&ctx),
            vec![(
                shared_build,
                "aaa-curl.drv".to_string(),
                Some("curl".to_string())
            )]
        );
    }

    #[test]
    fn pending_jobs_are_named_by_their_build_exec_job_or_evaluation() {
        let pending = |derivation_build, exec_job| PendingJobInfo {
            kind: DispatchedJobKind::Exec,
            evaluation_id: EvaluationId::nil(),
            derivation_build,
            exec_job,
            cluster_job: None,
            project: ProjectId::now_v7(),
            queued_at: now(),
            dependency_count: 0,
            pname: None,
        };
        let (shared_build, exec_job) = (DerivationBuildId::now_v7(), ExecJobId::now_v7());

        assert_eq!(
            pending_subject(&pending(Some(shared_build), None)),
            JobSubject::Build(shared_build)
        );
        assert_eq!(
            pending_subject(&pending(None, Some(exec_job))),
            JobSubject::Exec(exec_job)
        );
        assert_eq!(
            pending_subject(&pending(None, None)),
            JobSubject::Evaluation(EvaluationId::nil())
        );
    }

    #[test]
    fn a_decision_candidate_of_an_exec_job_is_named_by_its_key() {
        let exec_job = ExecJobId::now_v7();

        assert_eq!(
            candidate_subject(
                i16::from(DispatchedJobKind::Exec),
                &format!("exec:{exec_job}"),
                EvaluationId::nil()
            ),
            Some(JobSubject::Exec(exec_job))
        );
        assert_eq!(candidate_subject(99, "exec:x", EvaluationId::nil()), None);
    }

    #[test]
    fn snapshot_derivations_of_an_eval_job_is_empty() {
        assert!(snapshot_derivations(&serde_json::json!({ "kind": "Eval" })).is_empty());
    }

    #[test]
    fn flake_output_node_maps_to_graph_node() {
        let model = flake_output_node::Model {
            id: FlakeOutputNodeId::now_v7(),
            evaluation: EvaluationId::now_v7(),
            path: "packages.x86_64-linux.hello".into(),
            parent: Some("packages.x86_64-linux".into()),
            name: "hello".into(),
            kind: "derivation".into(),
            is_derivation: true,
            drv_path: Some(format!(
                "/nix/store/{}-hello.drv",
                gradient_entity::EXAMPLE_STORED_HASH
            )),
        };
        let node = FlakeGraphNode::from(model);
        assert_eq!(node.path, "packages.x86_64-linux.hello");
        assert_eq!(node.parent.as_deref(), Some("packages.x86_64-linux"));
        assert_eq!(node.name, "hello");
        assert_eq!(node.kind, "derivation");
        assert!(node.is_derivation);
        assert_eq!(
            node.drv_path,
            Some(format!(
                "{}-hello.drv",
                gradient_entity::EXAMPLE_STORED_HASH
            ))
        );
    }

    #[test]
    fn board_windows_stay_within_the_lookback_limit() {
        assert_eq!(bounded_board_window_days(None), 30);
        assert_eq!(bounded_board_window_days(Some(-5)), 1);
        assert_eq!(bounded_board_window_days(Some(i64::MAX - 1)), 90);
        assert_eq!(bounded_window_hours_from_requested(None, 6), 6);
        assert_eq!(bounded_window_hours_from_requested(Some(0), 24), 1);
        assert_eq!(
            bounded_window_hours_from_requested(Some(i64::MAX - 1), 24),
            24 * 90
        );
    }
}
