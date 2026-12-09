/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use gradient_types::ids::ExecJobId;

#[derive(Clone, Default)]
pub(in crate::handler) struct InFlightOutputBytes(Arc<Mutex<HashMap<ExecJobId, u64>>>);

impl InFlightOutputBytes {
    fn lock(&self) -> MutexGuard<'_, HashMap<ExecJobId, u64>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(in crate::handler) fn reserved_bytes(&self, job: ExecJobId) -> u64 {
        self.lock().get(&job).copied().unwrap_or(0)
    }

    pub(in crate::handler) fn reserve_bytes(
        &self,
        job: ExecJobId,
        bytes: u64,
    ) -> OutputByteReservation {
        let mut reserved = self.lock();
        let total = reserved.entry(job).or_insert(0);
        *total = total.saturating_add(bytes);
        OutputByteReservation {
            in_flight: self.clone(),
            job,
            bytes,
        }
    }
}

pub(in crate::handler) struct OutputByteReservation {
    in_flight: InFlightOutputBytes,
    job: ExecJobId,
    bytes: u64,
}

impl Drop for OutputByteReservation {
    fn drop(&mut self) {
        let mut reserved = self.in_flight.lock();
        if let Some(total) = reserved.get_mut(&self.job) {
            *total = total.saturating_sub(self.bytes);
            if *total == 0 {
                reserved.remove(&self.job);
            }
        }
    }
}
