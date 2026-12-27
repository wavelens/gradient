/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Arc;

use gradient_pool::{AllowedJobs, WorkerInfo, WorkerJob, WorkerJobPolicy};

use crate::input_waits::{UnassignedFetch, input_fetch_key};
use crate::job_handlers::input::{can_ever_fetch, fetch_workers};
use crate::vm_kinds_to_workers::runnable_workers;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnassignedFetchWithProxyWorkers {
    pub job_id: String,
    pub proxy_worker_ids: Vec<String>,
}

pub(crate) fn proxy_startable_fetches(
    fetches: &[UnassignedFetch],
    sessions: Vec<WorkerInfo>,
    job_policy: &Arc<dyn WorkerJobPolicy>,
) -> Vec<UnassignedFetchWithProxyWorkers> {
    let (proxies, workers): (Vec<WorkerInfo>, Vec<WorkerInfo>) = sessions
        .into_iter()
        .filter(|session| {
            AllowedJobs::of(&session.id, session.proxy_worker_id.as_deref(), job_policy)
                .contains(WorkerJob::InputFetch)
        })
        .partition(|session| session.manages_workers);
    let session_workers = runnable_workers(&proxies);
    fetches
        .iter()
        .filter(|fetch| fetch_workers(&workers, &HashMap::new(), fetch).is_empty())
        .map(|fetch| {
            let mut proxy_worker_ids: Vec<String> = session_workers
                .iter()
                .filter(|vm| can_ever_fetch(vm, fetch))
                .map(|vm| vm.id.clone())
                .collect();
            proxy_worker_ids.dedup();
            UnassignedFetchWithProxyWorkers {
                job_id: input_fetch_key(&fetch.fetch_key),
                proxy_worker_ids,
            }
        })
        .filter(|fetch| !fetch.proxy_worker_ids.is_empty())
        .collect()
}
