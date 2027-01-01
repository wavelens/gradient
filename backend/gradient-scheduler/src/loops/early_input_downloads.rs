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
const MAX_WAITING_BUILDS_WITH_EARLY_INPUTS_PER_RUNNING_BUILD: usize = 4;
const MAX_FAILED_SEARCHES_PER_PASS: usize = 10;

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
                "Failed to search for waiting builds that can download inputs early. Running builds from this pass get another search after about 60 seconds."
            );
        }
    });
}

pub(crate) async fn stop_and_request_downloads(
    scheduler: &Scheduler,
    searched: &mut SearchedRunningBuilds,
    min_build_age: Duration,
) -> anyhow::Result<()> {
    let mut local = scheduler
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
    let mut result = Ok(());
    let mut lists = BuildSearchLists::new(&origins);
    while let Some(list) = lists.next() {
        if let Err(error) = sync_early_downloads(scheduler, list, &running, &mut local).await {
            lists.requeue_failed_list(list);
            result = Err(error);
        }
    }
    let now = Instant::now();
    let connections = running
        .into_iter()
        .map(|(derivation, build)| (derivation, (build.connection, now)));
    searched.0.extend(connections);
    result
}

struct BuildSearchLists<'a> {
    lists: Vec<&'a [DerivationId]>,
    failed_searches: usize,
}

impl<'a> BuildSearchLists<'a> {
    fn new(builds: &'a [DerivationId]) -> Self {
        Self {
            lists: vec![builds],
            failed_searches: 0,
        }
    }

    fn requeue_failed_list(&mut self, list: &'a [DerivationId]) {
        const ONLY_SENT_DOWNLOADS: &[DerivationId] = &[];
        self.failed_searches += 1;
        if list.is_empty() || self.failed_searches >= MAX_FAILED_SEARCHES_PER_PASS {
            self.lists.clear();
            return;
        }
        if list.len() > 1 {
            let (first, second) = list.split_at(list.len() / 2);
            self.lists.extend([second, first]);
        }
        if self.failed_searches == 1 {
            self.lists.push(ONLY_SENT_DOWNLOADS);
        }
    }
}

impl<'a> Iterator for BuildSearchLists<'a> {
    type Item = &'a [DerivationId];

    fn next(&mut self) -> Option<Self::Item> {
        self.lists.pop()
    }
}

async fn sync_early_downloads(
    scheduler: &Scheduler,
    origins: &[DerivationId],
    running: &HashMap<DerivationId, RunningBuildConnection>,
    local: &mut LocalWorkerStatusReply,
) -> anyhow::Result<()> {
    let sent: Vec<DerivationBuildId> = local.sent_downloads.keys().copied().collect();
    let db = &scheduler.waiting_refresh_database_pool.worker_db;
    let (later, status) = find_later_builds_with_status(db, origins, &sent).await?;
    if !sent.is_empty() {
        scheduler
            .cast(SchedulerMsg::SyncWaitingDownloads { status })
            .await?;
    }
    if later.is_empty() {
        return Ok(());
    }
    request_waiting_build_downloads(scheduler, &later, running, local).await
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
    let mut to_search = Vec::new();
    for build in &local.running {
        let Some(connection) = scheduler.current_worker_connection_id(&build.worker) else {
            continue;
        };
        let searched_at = searched
            .0
            .get(&build.derivation)
            .and_then(|(on, at)| (*on == connection).then_some(*at));
        let searched_lately =
            searched_at.is_some_and(|at| at.elapsed() < DEPENDENT_BUILDS_RECHECK_INTERVAL);
        let downloads = downloads_by_worker.get(build.worker.as_str());
        if searched_lately || downloads.is_some_and(|n| *n >= MAX_WAITING_BUILDS_PER_WORKER) {
            continue;
        }
        let build_connection = RunningBuildConnection {
            worker: build.worker.clone(),
            connection,
        };
        to_search.push((searched_at, build.derivation, build_connection));
    }
    to_search.sort_by_key(|(searched_at, _, _)| *searched_at);
    to_search
        .into_iter()
        .take(MAX_RUNNING_BUILDS_PER_QUERY)
        .map(|(_, derivation, connection)| (derivation, connection))
        .collect()
}

fn count_early_downloads_by_build(
    later: &[WaitingBuildWithInputs],
    local: &LocalWorkerStatusReply,
) -> HashMap<DerivationId, usize> {
    let mut downloads = HashMap::new();
    for build in later {
        if local.sent_downloads.contains_key(&build.derivation_build) {
            *downloads.entry(build.running_derivation).or_default() += 1;
        }
    }
    downloads
}

async fn request_waiting_build_downloads(
    scheduler: &Scheduler,
    later: &[WaitingBuildWithInputs],
    running: &HashMap<DerivationId, RunningBuildConnection>,
    local: &mut LocalWorkerStatusReply,
) -> anyhow::Result<()> {
    let downloads_by_build = count_early_downloads_by_build(later, local);
    let new_builds: HashSet<DerivationBuildId> = later
        .iter()
        .filter(|build| {
            let downloads = downloads_by_build.get(&build.running_derivation);
            downloads.is_none_or(|n| *n < MAX_WAITING_BUILDS_WITH_EARLY_INPUTS_PER_RUNNING_BUILD)
        })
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
    let requestable =
        requestable_builds_with_worker(later, running, local, &jobs, downloads_by_build);
    for (worker, builds) in requestable {
        if builds.is_empty() {
            continue;
        }
        let Some(mut rows) = scheduler
            .read_missing_worker_build_inputs(worker, &builds, &jobs)
            .await
        else {
            continue;
        };
        for build in builds {
            let Some(pending) = jobs.remove(&build.derivation_build) else {
                continue;
            };
            local.sent_downloads.insert(
                build.derivation_build,
                (build.derivation, worker.to_owned()),
            );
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
    mut downloads_by_build: HashMap<DerivationId, usize>,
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
        let downloads_of_build = downloads_by_build
            .entry(build.running_derivation)
            .or_default();
        if worker_can_build
            && inputs_known
            && !other_server_takes_it
            && downloads + builds.len() < MAX_WAITING_BUILDS_PER_WORKER
            && *downloads_of_build < MAX_WAITING_BUILDS_WITH_EARLY_INPUTS_PER_RUNNING_BUILD
            && requested.insert(build.derivation)
        {
            *downloads_of_build += 1;
            builds.push(build);
        }
    }
    builds_by_worker
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search_all(
        builds: &[DerivationId],
        fails: impl Fn(&[DerivationId]) -> bool,
    ) -> (HashSet<DerivationId>, Vec<usize>) {
        let (mut found, mut list_sizes) = (HashSet::new(), Vec::new());
        let mut lists = BuildSearchLists::new(builds);
        while let Some(list) = lists.next() {
            list_sizes.push(list.len());
            if fails(list) {
                lists.requeue_failed_list(list);
            } else {
                found.extend(list);
            }
        }
        (found, list_sizes)
    }

    fn new_builds(count: usize) -> Vec<DerivationId> {
        (0..count).map(|_| DerivationId::now_v7()).collect()
    }

    #[tokio::test]
    async fn builds_without_an_earlier_search_come_first() {
        use crate::actor::RunningBuild;
        use crate::cases::{SchedulerCase, w_all};

        let case = SchedulerCase::start(gradient_fixtures::shape::shape()).await;
        case.connect("w1", w_all().slots(1)).await;
        let connection = case.scheduler.current_worker_connection_id("w1").unwrap();
        let searched_before = new_builds(MAX_RUNNING_BUILDS_PER_QUERY);
        let never_searched = new_builds(10);
        let mut searched = SearchedRunningBuilds::default();
        let now = Instant::now();
        for (age, build) in (0..).zip(&searched_before) {
            let searched_at = now - DEPENDENT_BUILDS_RECHECK_INTERVAL - Duration::from_secs(age);
            searched.0.insert(*build, (connection, searched_at));
        }
        let all = searched_before.iter().chain(&never_searched).copied();
        let local = LocalWorkerStatusReply {
            running: all
                .clone()
                .map(|derivation| RunningBuild {
                    derivation,
                    worker: "w1".to_owned(),
                })
                .collect(),
            running_derivation_ids: all.collect(),
            ..Default::default()
        };

        let chosen = running_builds_to_search(&case.scheduler, &mut searched, &local);

        let expected: HashSet<DerivationId> = never_searched
            .iter()
            .chain(&searched_before[10..])
            .copied()
            .collect();
        assert_eq!(chosen.into_keys().collect::<HashSet<_>>(), expected);
        case.finish().await;
    }

    #[test]
    fn a_failing_build_does_not_block_the_others() {
        let builds = new_builds(MAX_RUNNING_BUILDS_PER_QUERY);
        for failing in [0, 100, MAX_RUNNING_BUILDS_PER_QUERY - 1] {
            let failing = builds[failing];

            let (found, list_sizes) = search_all(&builds, |list| list.contains(&failing));

            assert_eq!(found.len(), builds.len() - 1);
            assert!(!found.contains(&failing));
            assert_eq!(list_sizes[..2], [builds.len(), 0]);
        }
    }

    #[test]
    fn the_number_of_failed_searches_is_limited() {
        let builds = new_builds(MAX_RUNNING_BUILDS_PER_QUERY);

        let (found, list_sizes) = search_all(&builds, |list| !list.is_empty());

        assert!(found.is_empty());
        let failed = list_sizes.iter().filter(|size| **size > 0).count();
        assert_eq!(failed, MAX_FAILED_SEARCHES_PER_PASS);
    }

    #[test]
    fn a_failure_without_builds_ends_the_search() {
        let (found, list_sizes) = search_all(&new_builds(8), |_| true);

        assert!(found.is_empty());
        assert_eq!(list_sizes, [8, 0]);
    }
}
