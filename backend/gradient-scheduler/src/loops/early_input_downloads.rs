/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gradient_db::graph::can_start::{
    MAX_LATER_BUILDS_PER_DERIVATION, WaitingBuildWithInputs, find_later_builds_with_status,
};
use gradient_entity::build::BuildStatus;
use gradient_entity::ids::WorkerConnectionId;
use gradient_types::*;
use gradient_util::error_cause_chain_formatting::redact_and_truncate;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use tokio::task::JoinHandle;
use tracing::warn;
use uuid::Uuid;

use super::pending_build_jobs;
use crate::Scheduler;
use crate::actor::{LongRunningBuildsReply, SchedulerMsg};
use crate::jobs::{AssignmentMessage, EarlyBuildInputDownload, PendingJob};

pub(crate) const EARLY_INPUT_DOWNLOAD_MIN_BUILD_AGE: Duration = Duration::from_secs(2);
const MAX_WAITING_BUILDS_PER_WORKER: usize = 16;
const MAX_RUNNING_BUILDS_PER_QUERY: usize = 256;
const BUILD_NO_LONGER_NEEDS_INPUT_REASON: &str =
    "The waiting build no longer needs its inputs on this worker.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EarlyInputDownload {
    pub(crate) download_id: String,
    pub(crate) worker: String,
    connection: WorkerConnectionId,
    derivation: DerivationId,
}

#[derive(Default)]
pub(crate) struct InputDownloadState {
    requested: HashMap<DerivationBuildId, EarlyInputDownload>,
    searched: HashMap<DerivationId, WorkerConnectionId>,
}

pub(crate) async fn stop_and_request_downloads(
    scheduler: &Arc<Scheduler>,
    min_build_age: Duration,
) -> anyhow::Result<Option<JoinHandle<()>>> {
    let mut state = scheduler.early_input_downloads.lock().await;
    state.requested.retain(|_, download| {
        scheduler.current_worker_connection_id(&download.worker) == Some(download.connection)
    });
    let requested = state
        .requested
        .iter()
        .map(|(build, download)| (*build, download.worker.clone()))
        .collect();
    let LongRunningBuildsReply {
        mut running,
        running_derivation_ids,
        build_on_requested_worker,
    } = scheduler
        .call(|reply| SchedulerMsg::LongRunningBuilds {
            min_build_age,
            requested,
            reply,
        })
        .await?;
    state
        .searched
        .retain(|derivation, _| running_derivation_ids.contains(derivation));
    let draining = scheduler.draining.is_draining().await;
    running.retain(|build| {
        let connection = scheduler.current_worker_connection_id(&build.worker);
        !draining && state.searched.get(&build.derivation).copied() != connection
    });
    running.truncate(MAX_RUNNING_BUILDS_PER_QUERY);
    let workers: HashMap<DerivationId, String> = running
        .into_iter()
        .map(|build| (build.derivation, build.worker))
        .collect();
    let origins: Vec<DerivationId> = workers.keys().copied().collect();
    let requested: Vec<DerivationBuildId> = state.requested.keys().copied().collect();

    let (later, status) =
        find_later_builds_with_status(&scheduler.db.worker_db, &origins, &requested).await?;

    let mut stopped = Vec::new();
    state.requested.retain(|build, download| {
        let needed =
            build_on_requested_worker
                .get(build)
                .is_some_and(|started| match status.get(build) {
                    Some(BuildStatus::Created | BuildStatus::Queued) => true,
                    Some(BuildStatus::Building) => *started,
                    _ => false,
                });
        if !needed {
            stopped.push((
                download.worker.clone(),
                AssignmentMessage::CancelAssignmentAwaitingUpload {
                    job_id: download.download_id.clone(),
                    reason: BUILD_NO_LONGER_NEEDS_INPUT_REASON.to_owned(),
                },
            ));
        }
        needed
    });
    if !stopped.is_empty() {
        scheduler
            .cast(SchedulerMsg::EarlyDownloadRequest { messages: stopped })
            .await?;
    }

    let waiting: HashSet<DerivationId> = state
        .requested
        .values()
        .map(|download| download.derivation)
        .collect();
    let mut builds = Vec::new();
    for build in choose_later_builds(&later, &running_derivation_ids, &waiting) {
        let worker = &workers[&build.running_derivation];
        let downloads_of_worker = state
            .requested
            .values()
            .filter(|download| download.worker == *worker)
            .count();
        let Some(connection) = scheduler.current_worker_connection_id(worker) else {
            continue;
        };
        if state.requested.contains_key(&build.derivation_build) {
            state.searched.insert(build.running_derivation, connection);
            continue;
        }
        if downloads_of_worker >= MAX_WAITING_BUILDS_PER_WORKER {
            continue;
        }
        state.searched.insert(build.running_derivation, connection);
        state.requested.insert(
            build.derivation_build,
            EarlyInputDownload {
                download_id: format!("early-inputs-{}", Uuid::now_v7()),
                worker: worker.clone(),
                connection,
                derivation: build.derivation,
            },
        );
        builds.push(build.clone());
    }
    if builds.is_empty() {
        return Ok(None);
    }
    let task_scheduler = Arc::clone(scheduler);
    Ok(Some(scheduler.db.shutdown.spawn(async move {
        if let Err(e) = request_waiting_build_downloads(&task_scheduler, &builds).await {
            warn!(error = redact_and_truncate(&format!("{e:#}")), "The scheduler did not request early input downloads for waiting builds. These builds download their own inputs at start.");
            let mut state = task_scheduler.early_input_downloads.lock().await;
            for build in builds {
                state.requested.remove(&build.derivation_build);
                state.searched.remove(&build.running_derivation);
            }
        }
    })))
}

fn choose_later_builds<'a>(
    later: &'a [WaitingBuildWithInputs],
    running_here: &HashSet<DerivationId>,
    waiting: &HashSet<DerivationId>,
) -> Vec<&'a WaitingBuildWithInputs> {
    let mut chosen = Vec::new();
    for builds in later.chunk_by(|a, b| a.running_derivation == b.running_derivation) {
        let mut ready_later = waiting.clone();
        let mut count = 0;
        for build in builds {
            let inputs_known = build
                .inputs_not_building
                .iter()
                .all(|input| ready_later.contains(input));
            let other_server_takes_it = build.pending_inputs.iter().any(|input| {
                *input < build.running_derivation
                    && !running_here.contains(input)
                    && !build.inputs_not_building.contains(input)
            });
            if inputs_known && !other_server_takes_it && count < MAX_LATER_BUILDS_PER_DERIVATION {
                ready_later.insert(build.derivation);
                count += 1;
                chosen.push(build);
            }
        }
    }
    chosen
}

async fn request_waiting_build_downloads(
    scheduler: &Scheduler,
    builds: &[WaitingBuildWithInputs],
) -> anyhow::Result<()> {
    let rows = EDerivationBuild::find()
        .filter(CDerivationBuild::Id.is_in(builds.iter().map(|build| build.derivation_build)))
        .all(&scheduler.db.worker_db)
        .await?;
    let mut jobs: HashMap<DerivationBuildId, PendingJob> = pending_build_jobs(scheduler, rows)
        .await?
        .into_iter()
        .filter(|(_, job)| !job.substitute)
        .filter_map(|(_, job)| Some((job.derivation_build?, PendingJob::Compute(job))))
        .collect();
    let mut workers: HashMap<DerivationBuildId, (String, String)> = {
        let state = scheduler.early_input_downloads.lock().await;
        builds
            .iter()
            .filter_map(|build| {
                let download = state.requested.get(&build.derivation_build)?;
                let ids = (download.worker.clone(), download.download_id.clone());
                Some((build.derivation_build, ids))
            })
            .collect()
    };
    let mut builds_by_worker: HashMap<&str, Vec<&WaitingBuildWithInputs>> = HashMap::new();
    for build in builds {
        if let Some((worker, _)) = workers.get(&build.derivation_build)
            && jobs.contains_key(&build.derivation_build)
        {
            builds_by_worker.entry(worker).or_default().push(build);
        }
    }

    let mut downloads = Vec::new();
    for (worker, builds) in builds_by_worker {
        let Some(mut rows) = scheduler
            .read_missing_worker_inputs(worker, &builds, &jobs)
            .await
        else {
            continue;
        };
        for build in builds {
            let Some(job) = jobs.remove(&build.derivation_build) else {
                continue;
            };
            downloads.push((
                build.derivation_build,
                EarlyBuildInputDownload {
                    download_id: workers[&build.derivation_build].1.clone(),
                    pending: job,
                    input_closure_rows: rows.remove(&build.derivation).unwrap_or_default(),
                    pending_input_paths: build.pending_input_paths.clone(),
                },
            ));
        }
    }

    let mut state = scheduler.early_input_downloads.lock().await;
    let messages: Vec<(String, AssignmentMessage)> = downloads
        .into_iter()
        .filter_map(|(build, download)| {
            workers.remove(&build);
            let requested = state.requested.get(&build)?;
            (requested.download_id == download.download_id).then(|| {
                (
                    requested.worker.clone(),
                    AssignmentMessage::RequestEarlyInputDownload(Box::new(download)),
                )
            })
        })
        .collect();
    for build in workers.keys() {
        state.requested.remove(build);
    }
    scheduler
        .cast(SchedulerMsg::EarlyDownloadRequest { messages })
        .await
}
