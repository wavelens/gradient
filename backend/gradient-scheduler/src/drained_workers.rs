/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

use gradient_util::sync::Mutex;

#[derive(Debug, Default)]
pub struct DrainedWorkerSet {
    workers: Mutex<HashSet<String>>,
    pub(crate) refresh_lock: tokio::sync::Mutex<()>,
}

impl DrainedWorkerSet {
    pub fn contains(&self, worker_id: &str) -> bool {
        self.workers.lock().contains(worker_id)
    }

    pub(crate) fn contains_worker_or_proxy(
        &self,
        worker_id: &str,
        proxy_worker_id: Option<&str>,
    ) -> bool {
        contains_worker_or_proxy(&self.workers.lock(), worker_id, proxy_worker_id)
    }

    pub(crate) fn replace_all(&self, workers: HashSet<String>) {
        *self.workers.lock() = workers;
    }
}

pub(crate) fn contains_worker_or_proxy(
    drained: &HashSet<String>,
    worker_id: &str,
    proxy_worker_id: Option<&str>,
) -> bool {
    drained.contains(worker_id) || proxy_worker_id.is_some_and(|proxy| drained.contains(proxy))
}
