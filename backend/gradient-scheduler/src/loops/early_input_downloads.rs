/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gradient_db::graph::can_start::{WaitingBuildWithInputs, find_later_builds_with_status};
use gradient_entity::ids::WorkerConnectionId;
use gradient_types::*;
use gradient_util::error_cause_chain_formatting::redact_and_truncate;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use tracing::error;
use uuid::Uuid;

use super::pending_build_jobs;
use crate::Scheduler;
use crate::actor::{LocalWorkerStatusReply, SchedulerMsg};
use crate::jobs::{EarlyBuildInputDownload, PendingJob, visible_to};

const EARLY_INPUT_DOWNLOAD_MIN_BUILD_AGE: Duration = Duration::from_secs(2);
pub(crate) const DEPENDENT_BUILDS_RECHECK_INTERVAL: Duration = Duration::from_secs(60);
const MAX_WAITING_BUILDS_PER_WORKER: usize = 16;
const MAX_RUNNING_BUILDS_PER_QUERY: usize = 256;

#[derive(Default)]
pub(crate) struct SearchedRunningBuilds(
    pub(crate) HashMap<DerivationId, (WorkerConnectionId, Instant)>,
);

pub(crate) fn start_early_download_requests(scheduler: &Arc<Scheduler>) {
    let Ok(mut searched) = Arc::clone(&scheduler.searched_running_builds).try_lock_owned() else {
        return;
    };
    let task_scheduler = Arc::clone(scheduler);
    scheduler.db.shutdown.spawn(async move {
        let requested = super::build::measure_pass_part(
            task_scheduler.minute_stats,
            "timer.early_input_downloads",
            stop_and_request_downloads(
                &task_scheduler,
                &mut searched,
                EARLY_INPUT_DOWNLOAD_MIN_BUILD_AGE,
            ),
        )
        .await;
        if let Err(e) = requested {
            error!(
                error = redact_and_truncate(&format!("{e:#}")),
                "The search failed with an error. The search looked for builds that wait for running builds and whose inputs can be pre-downloaded. Retry attempts happen on the next pass in 5 seconds."
            );
        }
    });
}

pub(crate) async fn stop_and_request_downloads(
    scheduler: &Scheduler,
    searched: &mut SearchedRunningBuilds,
    min_build_age: Duration,
) -> anyhow::Result<()> {
    let local = scheduler
        .call(|reply| SchedulerMsg::LocalWorkerStatus {
            min_build_age,
            reply,
        })
        .await?;
    let running = if scheduler.draining.is_draining().await {
        HashMap::new()
    } else {
        running_builds_to_search(scheduler, searched, &local)
    };
    let origins: Vec<DerivationId> = running.keys().copied().collect();
    let sent: Vec<DerivationBuildId> = local.sent_downloads.keys().copied().collect();
    let (later, status) =
        find_later_builds_with_status(&scheduler.db.worker_db, &origins, &sent).await?;
    if !sent.is_empty() {
        scheduler
            .cast(SchedulerMsg::SyncWaitingDownloads { status })
            .await?;
    }
    if !later.is_empty() {
        request_waiting_build_downloads(scheduler, &later, &running, &local).await?;
    }
    let now = Instant::now();
    let connections = running
        .into_iter()
        .map(|(derivation, build)| (derivation, (build.connection, now)));
    searched.0.extend(connections);
    Ok(())
}

impl LocalWorkerStatusReply {
    fn count_downloads_by_worker(&self) -> HashMap<&str, usize> {
        let mut downloads = HashMap::new();
        for (_, worker) in self.sent_downloads.values() {
            *downloads.entry(worker.as_str()).or_default() += 1;
        }
        downloads
    }
}

struct RunningBuildConnection {
    worker: String,
    connection: WorkerConnectionId,
}

fn running_builds_to_search(
    scheduler: &Scheduler,
    searched: &mut SearchedRunningBuilds,
    local: &LocalWorkerStatusReply,
) -> HashMap<DerivationId, RunningBuildConnection> {
    searched
        .0
        .retain(|derivation, _| local.running_derivation_ids.contains(derivation));
    let downloads_by_worker = local.count_downloads_by_worker();
    let mut to_search = HashMap::new();
    for build in &local.running {
        if to_search.len() == MAX_RUNNING_BUILDS_PER_QUERY {
            break;
        }
        let Some(connection) = scheduler.current_worker_connection_id(&build.worker) else {
            continue;
        };
        let searched_lately = searched.0.get(&build.derivation).is_some_and(|(on, at)| {
            *on == connection && at.elapsed() < DEPENDENT_BUILDS_RECHECK_INTERVAL
        });
        let downloads = downloads_by_worker.get(build.worker.as_str());
        if searched_lately || downloads.is_some_and(|n| *n >= MAX_WAITING_BUILDS_PER_WORKER) {
            continue;
        }
        to_search.insert(
            build.derivation,
            RunningBuildConnection {
                worker: build.worker.clone(),
                connection,
            },
        );
    }
    to_search
}

async fn request_waiting_build_downloads(
    scheduler: &Scheduler,
    later: &[WaitingBuildWithInputs],
    running: &HashMap<DerivationId, RunningBuildConnection>,
    local: &LocalWorkerStatusReply,
) -> anyhow::Result<()> {
    let new_builds: HashSet<DerivationBuildId> = later
        .iter()
        .map(|build| build.derivation_build)
        .filter(|build| !local.sent_downloads.contains_key(build))
        .collect();
    if new_builds.is_empty() {
        return Ok(());
    }
    let rows = EDerivationBuild::find()
        .filter(CDerivationBuild::Id.is_in(new_builds))
        .all(&scheduler.db.worker_db)
        .await?;
    let mut jobs: HashMap<DerivationBuildId, PendingJob> = pending_build_jobs(scheduler, rows)
        .await?
        .into_iter()
        .filter(|(_, job)| !job.substitute)
        .filter_map(|(_, job)| Some((job.derivation_build?, PendingJob::Compute(job))))
        .collect();

    let mut downloads = Vec::new();
    for (worker, builds) in requestable_builds_with_worker(later, running, local, &jobs) {
        if builds.is_empty() {
            continue;
        }
        let Some(mut rows) = scheduler
            .read_missing_worker_inputs(worker, &builds, &jobs)
            .await
        else {
            continue;
        };
        for build in builds {
            let Some(pending) = jobs.remove(&build.derivation_build) else {
                continue;
            };
            downloads.push((
                worker.to_owned(),
                EarlyBuildInputDownload {
                    download_id: format!("early-inputs-{}", Uuid::now_v7()),
                    pending,
                    input_closure_rows: rows.remove(&build.derivation).unwrap_or_default(),
                    pending_input_paths: build.pending_input_paths.clone(),
                },
            ));
        }
    }
    scheduler
        .cast(SchedulerMsg::RequestEarlyDownloads { downloads })
        .await
}

fn requestable_builds_with_worker<'a>(
    later: &'a [WaitingBuildWithInputs],
    running: &'a HashMap<DerivationId, RunningBuildConnection>,
    local: &LocalWorkerStatusReply,
    jobs: &HashMap<DerivationBuildId, PendingJob>,
) -> HashMap<&'a str, Vec<&'a WaitingBuildWithInputs>> {
    let mut requested: HashSet<DerivationId> = local
        .sent_downloads
        .values()
        .map(|(derivation, _)| *derivation)
        .collect();
    let downloads_by_worker = local.count_downloads_by_worker();
    let mut builds_by_worker: HashMap<&str, Vec<&WaitingBuildWithInputs>> = HashMap::new();
    for build in later {
        let (Some(running_build), Some(job)) = (
            running.get(&build.running_derivation),
            jobs.get(&build.derivation_build),
        ) else {
            continue;
        };
        let worker = running_build.worker.as_str();
        let worker_can_build = local
            .access_and_caps
            .get(worker)
            .is_some_and(|(access, caps)| visible_to(job, access, caps.as_ref()));
        let inputs_known = build
            .inputs_not_building
            .iter()
            .all(|input| requested.contains(input));
        let other_server_takes_it = build.pending_inputs.iter().any(|input| {
            *input < build.running_derivation
                && !local.running_derivation_ids.contains(input)
                && !build.inputs_not_building.contains(input)
        });
        let builds = builds_by_worker.entry(worker).or_default();
        let downloads = downloads_by_worker.get(worker).copied().unwrap_or_default();
        if worker_can_build
            && inputs_known
            && !other_server_takes_it
            && downloads + builds.len() < MAX_WAITING_BUILDS_PER_WORKER
            && requested.insert(build.derivation)
        {
            builds.push(build);
        }
    }
    builds_by_worker
}
