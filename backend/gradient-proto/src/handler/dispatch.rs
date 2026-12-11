/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use gradient_db::scheduling::build_input_closure::ClosureQueryRow;
use gradient_db::store_path_content_variant_reader_choice::StorePathContentVariantReader;
use gradient_entity::store_path::STORE_DIR;
use gradient_graph::read_derivation_from_trusted_nar::load_verified_trusted_derivation_records;
use gradient_scheduler::Scheduler;
use gradient_scheduler::jobs::{Assignment, PendingJob};
use gradient_types::StorePathMapper;
use gradient_types::ids::ProjectId;
use gradient_wire::codec::{Proto, to_bytes};
use gradient_wire::messages::{
    BuildFailureKind, ClusterMembership, MAX_PROTO_BATCH_BYTES, PROTO_VERSIONS, ServerMessage,
};
use gradient_wire::types::{BuildSpec, InlineDrvFile, Job};
use ractor::ActorRef;
use tokio::sync::mpsc;
use tracing::{Instrument as _, debug_span, warn};

use super::SessionHandles;
use super::cache::{CacheQueryJob, query_local_cache_entries};
use super::inbound::{ActiveJob, ActiveJobs, NODE_JOB_TAKEOVER_WAIT_ENDED_REFUSAL};
use super::refusal::refuse_waiting_requests;
use super::session_actor::SessionMsg;
use super::socket::{ProtoWriter, send_job_with_credentials};
use super::store_paths::{outbound_message, project_mapper};

const DRV_FILES_PER_READ: usize = 64;
const LIST_LENGTH_PREFIX_BYTES: usize = 16;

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
        let mut claimed = session
            .scheduler
            .claim_assignments_for_worker(&session.peer_id, batch)
            .await;
        if let Err(error) = cache_present_closures(&session, &mut claimed).await {
            warn!(peer_id = %session.peer_id, error = format!("{error:#}"), "The server failed to add the input closure to the requested jobs. The jobs go out without the input closure. The worker can fetch its inputs on its own.");
        }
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

pub(super) async fn cache_present_closures(
    session: &DispatchSession,
    claimed: &mut [Assignment],
) -> anyhow::Result<()> {
    let mut batch_bytes_left = MAX_PROTO_BATCH_BYTES;
    for assignment in claimed {
        let rows = std::mem::take(&mut assignment.input_closure_rows);
        let PendingJob::Build(pending) = &assignment.pending else {
            continue;
        };
        if pending.substitute {
            continue;
        }
        let reader = CacheQueryJob {
            project: assignment.project_id,
            content_variant_reader: StorePathContentVariantReader::SharedBuild(
                pending.derivation_build,
                Default::default(),
            ),
        };
        let Job::Build(job) = &mut assignment.job else {
            continue;
        };
        let job_bytes = encoded_size(&*job) + LIST_LENGTH_PREFIX_BYTES;
        let job_limit = batch_bytes_left.min(MAX_PROTO_BATCH_BYTES.saturating_sub(job_bytes));
        let mut budget = MessageBytesRemaining(job_limit);
        fill_job_from_input_closure(session, reader, &mut job.build, rows, &mut budget).await?;
        batch_bytes_left -= job_limit - budget.0;
    }
    Ok(())
}

async fn fill_job_from_input_closure(
    session: &DispatchSession,
    reader: CacheQueryJob,
    spec: &mut BuildSpec,
    rows: Vec<ClosureQueryRow>,
    budget: &mut MessageBytesRemaining,
) -> anyhow::Result<()> {
    let project = reader.project;
    let Some(mapper) = project_mapper(&session.handles.db, project).await else {
        return Ok(());
    };
    let Some(target) = load_verified_inline_derivations(
        session,
        &mapper,
        project,
        std::slice::from_ref(&spec.drv_path),
    )
    .await?
    .pop() else {
        return Ok(());
    };
    if !budget.take_if_fits(&target.drv_bytes) {
        return Ok(());
    }
    spec.drv_bytes = Some(target.drv_bytes);

    let (drv_rows, path_rows): (Vec<_>, Vec<_>) =
        rows.into_iter().partition(|row| row.derivation.is_some());
    let drv_paths: Vec<String> = drv_rows.iter().map(stored_store_path).collect();
    for chunk in drv_paths.chunks(DRV_FILES_PER_READ) {
        let files = load_verified_inline_derivations(session, &mapper, project, chunk).await?;
        let complete = files.len() == chunk.len();
        for file in files {
            if !budget.take_if_fits(&file) {
                return Ok(());
            }
            spec.missing_drv_files.push(file);
        }
        if !complete {
            break;
        }
    }

    let paths: Vec<String> = path_rows.iter().map(stored_store_path).collect();
    for entry in query_local_cache_entries(&session.handles, reader, &paths).await? {
        if !budget.take_if_fits(&entry) {
            break;
        }
        spec.missing_input_paths.push(entry);
    }
    Ok(())
}

async fn load_verified_inline_derivations(
    session: &DispatchSession,
    mapper: &StorePathMapper,
    project: ProjectId,
    drv_paths: &[String],
) -> anyhow::Result<Vec<InlineDrvFile>> {
    let records = load_verified_trusted_derivation_records(
        &session.handles.db.worker_db,
        &session.handles.db.storage.nar_storage,
        mapper,
        project,
        drv_paths,
    )
    .await?;
    Ok(drv_paths
        .iter()
        .zip(records)
        .map_while(|(path, record)| {
            Some(InlineDrvFile {
                path: path.clone(),
                drv_bytes: record.ok()??.verified_derivation_file_bytes().to_vec(),
            })
        })
        .collect())
}

fn stored_store_path(row: &ClosureQueryRow) -> String {
    format!("{STORE_DIR}/{}-{}", row.hash, row.name)
}

fn encoded_size<T: Proto>(value: &T) -> usize {
    to_bytes(value, *PROTO_VERSIONS.end()).map_or(usize::MAX, |bytes| bytes.len())
}

struct MessageBytesRemaining(usize);

impl MessageBytesRemaining {
    fn take_if_fits<T: Proto>(&mut self, item: &T) -> bool {
        match self.0.checked_sub(encoded_size(item)) {
            Some(left) => {
                self.0 = left;
                true
            }
            None => false,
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
