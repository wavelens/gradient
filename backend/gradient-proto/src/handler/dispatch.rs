/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use gradient_scheduler::Scheduler;
use gradient_scheduler::jobs::Assignment;
use gradient_wire::messages::{BuildFailureKind, ClusterMembership, ServerMessage};
use ractor::ActorRef;
use tokio::sync::mpsc;
use tracing::{Instrument as _, debug_span, warn};

use super::SessionHandles;
use super::inbound::{ActiveJob, ActiveJobs, NODE_JOB_TAKEOVER_WAIT_ENDED_REFUSAL};
use super::refusal::refuse_waiting_requests;
use super::session_actor::SessionMsg;
use super::socket::{ProtoWriter, send_job_with_credentials};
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
    mut picked: mpsc::UnboundedReceiver<Assignment>,
    session: DispatchSession,
) {
    while let Some(first) = picked.recv().await {
        let mut batch = vec![first];
        while let Ok(next) = picked.try_recv() {
            batch.push(next);
        }
        let claimed = session
            .scheduler
            .claim_assignments_for_worker(&session.peer_id, batch)
            .await;
        for assignment in claimed {
            let job_id = assignment.job_id().to_owned();
            match send_assign_job(&session, assignment, None).await {
                Ok(true) => {}
                Ok(false) => {
                    session.session_actor.stop(Some("write failed".into()));
                    return;
                }
                Err(message) => {
                    let _ = session
                        .session_actor
                        .send_message(SessionMsg::WithdrawAssignment { job_id, message });
                }
            }
        }
    }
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
                uncommitted_input_paths: Vec::new(),
            };
            outbound_message(assign, &mapper)
        },
    )
    .instrument(debug_span!("assign_job", %job_id))
    .await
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
