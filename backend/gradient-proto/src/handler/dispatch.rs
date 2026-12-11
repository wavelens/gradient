/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use gradient_scheduler::Scheduler;
use gradient_scheduler::jobs::{Assignment, AssignmentMessage, DispatchAction, PendingJob};
use gradient_wire::messages::{BuildFailureKind, ClusterMembership, ServerMessage};
use gradient_wire::types::Job;
use ractor::ActorRef;
use tokio::sync::mpsc;
use tracing::{Instrument as _, debug_span, warn};

use super::SessionHandles;
use super::build_job_inputs::{BuildJobToFill, fill_build_jobs_from_closures};
use super::cache::{SharedBuildRequest, query_local_cache_entries_for_builds};
use super::inbound::{ActiveJob, ActiveJobs, NODE_JOB_TAKEOVER_WAIT_ENDED_REFUSAL};
use super::refusal::refuse_waiting_requests;
use super::session_actor::SessionMsg;
use super::socket::{ProtoWriter, send_job_with_credentials, send_server_msg};
use super::store_paths::{outbound_message, project_mapper};

#[derive(Clone)]
pub(super) struct DispatchSession {
    pub scheduler: Arc<Scheduler>,
    pub writer: ProtoWriter,
    pub handles: SessionHandles,
    pub peer_id: String,
    pub active: ActiveJobs,
    pub session_actor: ActorRef<SessionMsg>,
}

pub(super) async fn claim_and_assign_jobs(
    mut messages: mpsc::UnboundedReceiver<AssignmentMessage>,
    session: DispatchSession,
) {
    while let Some(first) = messages.recv().await {
        let batch: Vec<AssignmentMessage> = std::iter::once(first)
            .chain(std::iter::from_fn(|| messages.try_recv().ok()))
            .collect();
        let mut picked = Vec::new();
        for message in batch {
            match message {
                AssignmentMessage::JobAssignment(assignment) => picked.push(assignment),
                AssignmentMessage::CancelAssignmentAwaitingUpload { job_id, reason } => {
                    if !claim_and_send_assignments(&session, std::mem::take(&mut picked)).await {
                        return;
                    }
                    if !abort_and_remove_job(&session.writer, &session.active, job_id, reason).await
                    {
                        session.session_actor.stop(Some("write failed".into()));
                        return;
                    }
                }
            }
        }
        if !claim_and_send_assignments(&session, picked).await {
            return;
        }
    }
}

async fn claim_and_send_assignments(session: &DispatchSession, picked: Vec<Assignment>) -> bool {
    if picked.is_empty() {
        return true;
    }
    let mut claimed = session
        .scheduler
        .claim_assignments_for_worker(&session.peer_id, picked)
        .await;
    if let Err(error) = cache_present_closures(&session.handles, &mut claimed).await {
        warn!(peer_id = %session.peer_id, error = format!("{error:#}"), "The server failed to add the input closure to the requested jobs. The jobs go out without the input closure. The worker can fetch its inputs on its own.");
    }
    for assignment in claimed {
        let job_id = assignment.job_id().to_owned();
        if matches!(
            assignment.assignment_kind,
            DispatchAction::EarlyAssignmentInputsCommitted { .. }
        ) {
            if !send_inputs_committed(session, assignment).await {
                session.session_actor.stop(Some("write failed".into()));
                return false;
            }
            continue;
        }
        match send_assign_job(session, assignment, None).await {
            Ok(true) => {}
            Ok(false) => {
                session.session_actor.stop(Some("write failed".into()));
                return false;
            }
            Err(message) => {
                let _ = session
                    .session_actor
                    .send_message(SessionMsg::WithdrawAssignment { job_id, message });
            }
        }
    }
    true
}

async fn cache_present_closures(
    handles: &SessionHandles,
    claimed: &mut [Assignment],
) -> anyhow::Result<()> {
    let jobs = claimed.iter_mut().filter_map(build_job_to_fill).collect();
    fill_build_jobs_from_closures(handles, jobs).await
}

fn build_job_to_fill(assignment: &mut Assignment) -> Option<BuildJobToFill<'_>> {
    let rows = std::mem::take(&mut assignment.input_closure_rows);
    let PendingJob::Build(pending) = &assignment.pending else {
        return None;
    };
    if pending.substitute
        || matches!(
            assignment.assignment_kind,
            DispatchAction::EarlyAssignmentInputsCommitted { .. }
        )
    {
        return None;
    }
    let derivation_build = pending.derivation_build;
    let Job::Build(job) = &mut assignment.job else {
        return None;
    };
    Some(BuildJobToFill {
        project: assignment.project_id,
        derivation_build,
        job,
        rows,
    })
}

pub(super) async fn send_assign_job(
    session: &DispatchSession,
    assignment: Assignment,
    cluster: Option<ClusterMembership>,
) -> Result<bool, String> {
    let job_id = assignment.job_id().to_owned();
    if let Some(wait) = session.active.stop_takeover_wait(&job_id) {
        refuse_waiting_requests(
            &session.writer,
            &wait.messages,
            NODE_JOB_TAKEOVER_WAIT_ENDED_REFUSAL,
        )
        .await;
    }
    let Some(mapper) = project_mapper(&session.handles.db, assignment.project_id).await else {
        fail_unmappable(session, &job_id).await;
        return Ok(true);
    };
    session.active.insert(
        job_id.clone(),
        ActiveJob {
            assignment_id: assignment.assignment_id(),
            pending: assignment.pending.clone(),
            cluster: cluster.as_ref().and_then(|m| m.attempt.parse().ok()),
            input_closure_set: Default::default(),
        },
    );
    let assignment_id = assignment.assignment_id().to_string();
    let uncommitted_input_paths = assignment.uncommitted_input_paths().to_vec();
    send_job_with_credentials(
        &session.writer,
        &session.handles.db,
        &session.scheduler,
        &session.peer_id,
        assignment,
        |job, ssh_key, ssh_host_keys, https_git_credentials| {
            let assign = ServerMessage::AssignJob {
                job_id: job_id.clone(),
                assignment_id,
                job,
                cluster: cluster.map(Box::new),
                ssh_key,
                ssh_host_keys,
                https_git_credentials,
                uncommitted_input_paths,
            };
            outbound_message(assign, &mapper)
        },
    )
    .instrument(debug_span!("assign_job", %job_id))
    .await
}

async fn send_inputs_committed(session: &DispatchSession, assignment: Assignment) -> bool {
    let job_id = assignment.job_id().to_owned();
    let (
        DispatchAction::EarlyAssignmentInputsCommitted {
            committed_input_paths,
        },
        PendingJob::Build(build),
    ) = (assignment.assignment_kind, &assignment.pending)
    else {
        return true;
    };
    let Some(mapper) = project_mapper(&session.handles.db, assignment.project_id).await else {
        fail_unmappable(session, &job_id).await;
        return true;
    };
    let request = SharedBuildRequest {
        derivation_build: build.derivation_build,
        project: assignment.project_id,
        paths: committed_input_paths,
    };
    let paths = match query_local_cache_entries_for_builds(
        &session.handles,
        std::slice::from_ref(&request),
    )
    .await
    {
        Ok(mut found) => found.remove(&request.derivation_build).unwrap_or_default(),
        Err(error) => {
            warn!(peer_id = %session.peer_id, %job_id, %error, "The server failed to look up the cache entries for the committed inputs. The worker got a commit message without them and fetched the inputs itself.");
            Vec::new()
        }
    };
    let committed = outbound_message(ServerMessage::InputsCommitted { job_id, paths }, &mapper);
    send_server_msg(&session.writer, &committed).await.is_ok()
}

async fn abort_and_remove_job(
    writer: &ProtoWriter,
    active: &ActiveJobs,
    job_id: String,
    reason: String,
) -> bool {
    active.remove(&job_id);
    send_server_msg(writer, &ServerMessage::AbortJob { job_id, reason })
        .await
        .is_ok()
}

async fn fail_unmappable(session: &DispatchSession, job_id: &str) {
    let failed = session
        .scheduler
        .handle_job_failed(
            &session.peer_id,
            job_id,
            "the project's store paths cannot be mapped",
            BuildFailureKind::Transient,
            &[],
            None,
        )
        .await;
    if let Err(e) = failed {
        warn!(peer_id = %session.peer_id, %job_id, error = %e, "releasing an unmappable job failed");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use gradient_types::ids::{DerivationBuildId, DispatchedJobId};

    use super::super::inbound::fixture::{decode, pending_build};
    use super::*;

    #[tokio::test]
    async fn a_withdrawn_waiting_job_leaves_the_session_and_reaches_the_worker_as_abort() {
        let (writer, mut sent) = ProtoWriter::spy(Duration::from_secs(5));
        let active = ActiveJobs::from(HashMap::from([(
            "build:waiting".to_owned(),
            ActiveJob {
                assignment_id: DispatchedJobId::now_v7(),
                pending: pending_build(DerivationBuildId::now_v7()),
                cluster: None,
                input_closure_set: Default::default(),
            },
        )]));

        let written =
            abort_and_remove_job(&writer, &active, "build:waiting".into(), "withdrawn".into())
                .await;

        assert!(written);
        assert!(!active.contains("build:waiting"));
        let frame = sent.recv().await.expect("the AbortJob frame is written");
        assert!(matches!(
            decode(frame),
            ServerMessage::AbortJob { job_id, .. } if job_id == "build:waiting"
        ));
    }
}
