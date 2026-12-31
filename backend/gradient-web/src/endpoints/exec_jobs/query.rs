/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{Caller, ProjectItemAccessRequirement, can_view_project_people};
use crate::authorization::{MaybeApiKey, MaybeUser};
use crate::error::{WebError, WebResult};
use crate::extractors::Path;
use crate::helpers::ok_json;
use axum::extract::State;
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_db::exec_jobs::reads::{
    self, ExecJobDetail, ExecJobRow, ExecNodeDetail, StartedEvaluation,
};
use gradient_db::exec_jobs::tokens::JobTokenRow;
use gradient_db::exec_jobs::{exec_job_waiting_reason, outputs};
use gradient_db::lookup::by_id;
use gradient_db::scheduling::cluster::clusters_of_assignments;
use gradient_entity::exec_job::ExecJobStatus;
use gradient_types::exec::{ExecRequirement, ExecSpec};
use gradient_types::*;
use std::collections::HashMap;
use std::sync::Arc;

use super::ExecJobAccessContext;
use super::terminal::{ssh_commands, ssh_host};
use super::timeline::worker_timeline;
use crate::endpoints::board::JobPhaseView;
use crate::endpoints::board_subjects::WorkerNames;
use crate::endpoints::evals::EvalAccessContext;
use crate::metrics_scope::MetricsScope;
pub use gradient_api_types::{
    ExecJobAttemptView, ExecJobNode, ExecJobPhaseView, ExecJobResponse, ExecJobSummary,
    ExecJobTokenView, StartedEvaluationView,
};

pub(super) fn spec_of(job: &MExecJob) -> ExecSpec {
    serde_json::from_value(job.spec.clone()).unwrap_or_default()
}

fn ssh_access(
    config: &RuntimeConfig,
    project: &str,
    job: &MExecJob,
    spec: &ExecSpec,
) -> (Option<String>, Vec<String>) {
    let usable =
        config.ssh.enable && spec.ssh != Some(false) && job.status == ExecJobStatus::Running;
    match ssh_host(&config.server.serve_url).filter(|_| usable) {
        Some(host) => {
            let (shell, forwards) =
                ssh_commands(&host, config.ssh.port, project, job.id, &spec.ports);
            (Some(shell), forwards)
        }
        None => (None, Vec::new()),
    }
}

pub(crate) fn attempt_view(attempt: &MExecJobAttempt, show_worker: bool) -> ExecJobAttemptView {
    ExecJobAttemptView {
        number: attempt.number,
        worker: if show_worker {
            attempt.worker.clone()
        } else {
            String::new()
        },
        started_at: attempt.started_at,
        program_started_at: attempt.program_started_at,
        ended_at: attempt.ended_at,
        end_reason: attempt.end_reason,
        message: attempt.message.clone(),
    }
}

fn placed_attempt(job: &MExecJob, attempts: &[MExecJobAttempt]) -> Option<MExecJobAttempt> {
    attempts
        .last()
        .filter(|_| !matches!(job.status, ExecJobStatus::Created | ExecJobStatus::Queued))
        .cloned()
}

fn node_view(node: &ExecNodeDetail, names_for_members: Option<&WorkerNames>) -> ExecJobNode {
    let show_worker = names_for_members.is_some();
    let placed = placed_attempt(&node.job, &node.attempts).filter(|_| show_worker);
    ExecJobNode {
        node: u32::try_from(node.job.node_index).unwrap_or_default(),
        id: node.job.id,
        status: node.job.status,
        worker: placed.as_ref().map(|a| a.worker.clone()),
        worker_name: placed
            .as_ref()
            .and_then(|a| names_for_members?.name(&a.worker)),
        guest_address: placed.as_ref().and_then(|a| a.guest_address.clone()),
        master_port: placed
            .as_ref()
            .and_then(|a| a.master_port)
            .and_then(|port| u16::try_from(port).ok()),
        attempts: node
            .attempts
            .iter()
            .map(|attempt| attempt_view(attempt, show_worker))
            .collect(),
    }
}

fn token_view(row: JobTokenRow) -> ExecJobTokenView {
    ExecJobTokenView {
        attempt: row.attempt_number,
        created_at: row.created_at,
        expires_at: row.expires_at,
        revoked: row.revoked,
    }
}

fn started_evaluation_view(row: StartedEvaluation) -> StartedEvaluationView {
    StartedEvaluationView {
        evaluation: row.evaluation,
        task: row.task,
        status: row.status,
        created_at: row.created_at,
    }
}

fn attempt_workers(detail: &ExecJobDetail) -> impl Iterator<Item = String> + '_ {
    detail
        .attempts
        .iter()
        .chain(detail.nodes.iter().flat_map(|node| &node.attempts))
        .map(|attempt| attempt.worker.clone())
}

fn response(
    ctx: ExecJobAccessContext,
    timeline: Vec<JobPhaseView>,
    cluster_job: Option<ClusterJobId>,
    outputs_size: i64,
    names_for_members: Option<&WorkerNames>,
    config: &RuntimeConfig,
    mapper: &StorePathMapper,
) -> ExecJobResponse {
    let is_member = names_for_members.is_some();
    let ExecJobDetail {
        job,
        status,
        entry_point,
        attempts,
        phases,
        tokens,
        started_evaluations,
        nodes,
        ..
    } = ctx.detail;
    let spec = spec_of(&job);
    let requirement: ExecRequirement =
        serde_json::from_value(job.requirement.clone()).unwrap_or_default();
    let (ssh_command, forward_commands) = if is_member {
        ssh_access(config, &ctx.project.name, &job, &spec)
    } else {
        (None, Vec::new())
    };
    let worker = placed_attempt(&job, &attempts)
        .filter(|_| is_member)
        .map(|a| a.worker);
    let number_of = |attempt: ExecJobAttemptId| {
        attempts
            .iter()
            .find(|a| a.id == attempt)
            .map_or(0, |a| a.number)
    };
    let phases = phases
        .into_iter()
        .map(|phase| ExecJobPhaseView {
            attempt: number_of(phase.attempt),
            name: phase.name,
            finish_on_abort: phase.finish_on_abort,
            created_at: phase.created_at,
        })
        .collect();
    ExecJobResponse {
        id: job.id,
        status,
        entry_point,
        evaluation: job.evaluation,
        task: ctx.task.name,
        project: ctx.project.name,
        nodes: spec.nodes,
        labels: spec.labels,
        devices: spec.devices,
        guest: spec.guest,
        architecture: requirement.architecture,
        mounts: requirement.mounts,
        secrets: if is_member { spec.secrets } else { Vec::new() },
        network: requirement.network,
        ssh: requirement.ssh,
        ports: spec.ports,
        image: spec
            .image
            .map(|image| mapper.outbound_if_store_path(&image)),
        timeout_secs: spec.timeout_secs,
        max_silent_secs: spec.max_silent_secs,
        retries: spec.retries,
        waiting_reason: waiting_reason_for_caller(&job, is_member),
        message: job.message,
        retries_left: job.retries_left,
        depends_on: (!spec.manual_start).then_some(spec.depends_on),
        keep_vm_running: job.keep_vm_running,
        abort_requested_at: job.abort_requested_at,
        program_exit_code: job.program_exit_code,
        created_at: job.created_at,
        started_at: job.started_at,
        finished_at: job.finished_at,
        worker_name: worker
            .as_deref()
            .and_then(|worker| names_for_members?.name(worker)),
        worker,
        dispatched_job: attempts.last().map(|a| a.assignment_id),
        cluster_job,
        attempts: attempts
            .iter()
            .map(|attempt| attempt_view(attempt, is_member))
            .collect(),
        node_jobs: nodes
            .iter()
            .map(|node| node_view(node, names_for_members))
            .collect(),
        phases,
        timeline,
        tokens: tokens
            .into_iter()
            .filter(|_| is_member)
            .map(token_view)
            .collect(),
        started_evaluations: started_evaluations
            .into_iter()
            .map(started_evaluation_view)
            .collect(),
        outputs_size,
        latest_comment: None,
        ssh_command,
        forward_commands,
    }
}

fn waiting_reason_for_caller(job: &MExecJob, is_member: bool) -> Option<WaitingReason> {
    let reason = exec_job_waiting_reason(job)?;
    Some(if is_member {
        reason
    } else {
        reason.without_secret_names()
    })
}

fn summary(
    row: ExecJobRow,
    clusters: &HashMap<DispatchedJobId, ClusterJobId>,
    is_member: bool,
) -> ExecJobSummary {
    let spec = spec_of(&row.job);
    ExecJobSummary {
        cluster_job: row
            .last_dispatched_job
            .and_then(|job| clusters.get(&job))
            .copied(),
        id: row.job.id,
        entry_point: row.entry_point,
        status: row.status,
        waiting_reason: waiting_reason_for_caller(&row.job, is_member),
        message: row.job.message,
        nodes: spec.nodes,
        labels: spec.labels,
        devices: spec.devices,
        depends_on: (!spec.manual_start).then_some(spec.depends_on),
        keep_vm_running: row.job.keep_vm_running,
        abort_requested_at: row.job.abort_requested_at,
        program_exit_code: row.job.program_exit_code,
        started_at: row.job.started_at,
        last_phase: row.last_phase,
        end_reason: row.last_end_reason,
        dispatched_job: row.last_dispatched_job,
    }
}

#[utoipa::path(
    get,
    path = "/exec/{job}",
    operation_id = "getExecJob",
    tag = "exec-jobs",
    summary = "Get exec job",
    description = "Returns an exec job with its status, wait reason, the requested architecture, labels, devices, guest size, mounts, secret names, network, SSH, ports, image, timeouts and retries, attempts, phases, job tokens (never their value), the evaluations it started and the total size of its outputs. Any node id of a multi-node job answers the job: `id`, the attempts, phases, tokens and outputs are node 0's, `status` follows every node and `node_jobs` lists each node with its status, worker, guest address, master port and attempts. `worker` is the worker of the latest attempt and empty while the job waits to start and `worker_name` its display name when the caller can see the worker. `dispatched_job` is the job board assignment of the latest attempt and `cluster_job` the cluster job of a multi-node job. `timeline` holds the worker timeline of the latest attempt, each reported phase as a span lasting until the next phase or the end of the attempt. `ssh_command` and `forward_commands` hold the `ssh` login and one `ssh -N -L` command per declared port while the job is `running`, the SSH server is enabled and the job does not set `ssh = false`. `keep_vm_running` is true when the guest did not exit with the program. `program_exit_code` is the exit code at the time of program exit. The same can apply to a retained guest that did not exit.\n\n**Access:** Public projects, or members of the project.",
    params(("job" = ExecJobId, Path)),
    responses((status = OK, description = "Exec job", body = ExecJobResponse), WebError)
)]
pub async fn get_exec_job(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(job): Path<ExecJobId>,
) -> WebResult<Json<BaseResponse<ExecJobResponse>>> {
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key.as_ref());
    let ctx = ExecJobAccessContext::load(
        &state.web_db,
        job,
        caller,
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let outputs_size = outputs::of_job(&state.web_db, ctx.detail.job.id)
        .await?
        .iter()
        .map(|output| output.size)
        .sum();
    let latest_comment = by_id::<EExecJobComment, _>(&state.web_db, ctx.detail.job.id)
        .await?
        .map(|comment| comment.text);
    let names_for_members = if can_view_project_people(
        &state.web_db,
        caller,
        api_key.as_ref(),
        ctx.project.id,
    )
    .await?
    {
        let scope = MetricsScope::resolve(&state.web_db, &maybe_user).await?;
        Some(WorkerNames::load(&state.web_db, &scope, attempt_workers(&ctx.detail)).await?)
    } else {
        None
    };
    let mapper = state.project_mapper(ctx.project.id).await?;
    let latest = ctx.detail.attempts.last();
    let timeline = match latest {
        Some(attempt) => worker_timeline(&state.web_db, attempt, &ctx.detail.phases).await?,
        None => Vec::new(),
    };
    let cluster_job = match latest {
        Some(attempt) => clusters_of_assignments(&state.web_db, &[attempt.assignment_id])
            .await?
            .into_values()
            .next(),
        None => None,
    };
    Ok(ok_json(ExecJobResponse {
        latest_comment,
        ..response(
            ctx,
            timeline,
            cluster_job,
            outputs_size,
            names_for_members.as_ref(),
            &state.config,
            &mapper,
        )
    }))
}

#[utoipa::path(
    get,
    path = "/evals/{evaluation}/exec",
    operation_id = "listEvaluationExecJobs",
    tag = "exec-jobs",
    summary = "List exec jobs of an evaluation",
    description = "Return all execution jobs of an evaluation in entrypoint order. Job entries hold status, wait reason, last phase, and the latest attempt's end reason and job board assignment. Multi-node jobs also include the cluster job. List multi-node jobs once under the ID of node 0, with the status of all nodes.\n\n**Access:** Public projects, or members of the project.",
    params(("evaluation" = EvaluationId, Path)),
    responses((status = OK, description = "Exec jobs", body = Vec<ExecJobSummary>), WebError)
)]
pub async fn list_evaluation_exec_jobs(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(evaluation): Path<EvaluationId>,
) -> WebResult<Json<BaseResponse<Vec<ExecJobSummary>>>> {
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key.as_ref());
    let ctx = EvalAccessContext::load(
        &state.web_db,
        evaluation,
        caller,
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let is_member =
        can_view_project_people(&state.web_db, caller, api_key.as_ref(), ctx.project_id).await?;
    let rows = reads::of_evaluation(&state.web_db, ctx.evaluation.id).await?;
    let jobs: Vec<DispatchedJobId> = rows.iter().filter_map(|r| r.last_dispatched_job).collect();
    let clusters = clusters_of_assignments(&state.web_db, &jobs).await?;
    Ok(ok_json(
        rows.into_iter()
            .map(|row| summary(row, &clusters, is_member))
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_test_support::state::TestState;

    fn login_of(status: ExecJobStatus, ssh: Option<bool>) -> Option<String> {
        let state = TestState::new().cli(|cli| cli.ssh.enable = true).build();
        let job = MExecJob {
            status,
            ..Default::default()
        };
        let spec = ExecSpec {
            ssh,
            ..Default::default()
        };
        ssh_access(&state.config, "infra", &job, &spec).0
    }

    #[test]
    fn the_ssh_login_shows_only_while_the_guest_runs_with_ssh() {
        assert!(login_of(ExecJobStatus::Running, None).is_some());
        assert_eq!(login_of(ExecJobStatus::Running, Some(false)), None);
        for status in [
            ExecJobStatus::Created,
            ExecJobStatus::Queued,
            ExecJobStatus::Starting,
            ExecJobStatus::Completed,
        ] {
            assert_eq!(login_of(status, None), None, "{status:?}");
        }
    }

    #[test]
    fn the_exec_job_response_shows_the_image_store_path_in_its_original_form() {
        use gradient_entity::{
            EXAMPLE_ORIGINAL_HASH as O, EXAMPLE_STORED_HASH as S, RotatedHashMapping,
        };

        let state = TestState::new().build();
        let spec = ExecSpec {
            image: Some(format!("/nix/store/{S}-img")),
            ..Default::default()
        };
        let ctx = ExecJobAccessContext {
            detail: ExecJobDetail {
                job: MExecJob {
                    spec: serde_json::to_value(spec).expect("spec"),
                    ..Default::default()
                },
                status: ExecJobStatus::Created,
                entry_point: String::new(),
                task: None,
                project: None,
                attempts: vec![],
                phases: vec![],
                tokens: vec![],
                started_evaluations: vec![],
                nodes: vec![],
            },
            task: MTask::default(),
            project: MProject::default(),
        };
        let mapper = StorePathMapper::for_cache(Arc::new(RotatedHashMapping), CacheId::nil());

        let response = response(
            ctx,
            vec![],
            None,
            0,
            Some(&WorkerNames::default()),
            &state.config,
            &mapper,
        );

        assert_eq!(response.image, Some(format!("/nix/store/{O}-img")));
    }
}
