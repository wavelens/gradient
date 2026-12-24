/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;
use tokio::time::Instant;

pub const UPLOAD_PLACE_WAIT: Duration = Duration::from_secs(30);
pub const UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MIN_UPLOAD_SPEED_AFTER_FIRST_MINUTE: u64 = 16 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct UploadProgress {
    started: Instant,
    received: u64,
}

impl UploadProgress {
    pub fn start() -> Self {
        Self {
            started: Instant::now(),
            received: 0,
        }
    }

    pub fn add_received(&mut self, bytes: usize) {
        self.received += bytes as u64;
    }

    pub fn deadline_of_next_read(&self) -> Instant {
        let allowed = Duration::from_secs(self.received / MIN_UPLOAD_SPEED_AFTER_FIRST_MINUTE);
        let slowest = self.started + UPLOAD_IDLE_TIMEOUT + allowed;
        slowest.min(Instant::now() + UPLOAD_IDLE_TIMEOUT)
    }
}
