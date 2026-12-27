/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::sync::Arc;

use gradient_util::sync::Mutex;
use tokio::sync::Notify;

#[derive(Default)]
pub struct RequestedWorkerDials {
    worker_ids: Mutex<HashSet<String>>,
    dial_notify: Arc<Notify>,
}

impl RequestedWorkerDials {
    pub fn add_workers(&self, worker_ids: impl IntoIterator<Item = String>) {
        self.worker_ids.lock().extend(worker_ids);
        self.dial_notify.notify_one();
    }

    pub fn put_worker_id_back(&self, worker_id: String) {
        self.worker_ids.lock().insert(worker_id);
    }

    pub fn remove_worker_id(&self, worker_id: &str) {
        self.worker_ids.lock().remove(worker_id);
    }

    pub fn take_ids_to_dial(&self) -> HashSet<String> {
        std::mem::take(&mut self.worker_ids.lock())
    }

    pub fn worker_dial_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.dial_notify)
    }
}
