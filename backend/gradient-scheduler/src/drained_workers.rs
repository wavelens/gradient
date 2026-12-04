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

    pub(crate) fn replace_all(&self, workers: HashSet<String>) -> HashSet<String> {
        std::mem::replace(&mut *self.workers.lock(), workers)
    }
}
