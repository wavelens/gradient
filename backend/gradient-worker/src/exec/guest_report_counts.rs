/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_wire::types::{ExecMetrics, check_phase};
use tokio::time::Instant;

pub const MAX_PHASE_MESSAGES: u32 = 10_000;
const MAX_PHASE_BYTES: u64 = 64 * 1024 * 1024;
const FIRST_USAGE_WINDOWS: u64 = 10;
const MIN_SECONDS_PER_USAGE_WINDOW: u64 = 5;

pub struct GuestReportCounts {
    phase_messages: u32,
    phase_bytes: u64,
    usage_windows: u64,
    started: Instant,
}

impl Default for GuestReportCounts {
    fn default() -> Self {
        Self {
            phase_messages: 0,
            phase_bytes: 0,
            usage_windows: 0,
            started: Instant::now(),
        }
    }
}

impl GuestReportCounts {
    pub fn count_phase_message(
        &mut self,
        name: &str,
        payload: &[u8],
    ) -> Result<(), Option<String>> {
        if self.phase_messages > MAX_PHASE_MESSAGES {
            return Err(None);
        }
        self.phase_messages += 1;
        let refusal = check_phase(name, payload);
        if refusal.is_ok() {
            self.phase_bytes += payload.len() as u64;
        }
        if self.phase_messages > MAX_PHASE_MESSAGES || self.phase_bytes > MAX_PHASE_BYTES {
            self.phase_messages = MAX_PHASE_MESSAGES + 1;
            return Err(Some(format!(
                "the job reported more than {MAX_PHASE_MESSAGES} phases or 64 MiB of phase data, later phases are dropped"
            )));
        }
        refusal.map_err(|reason| Some(format!("phase dropped: {reason}")))
    }

    pub fn count_window_if_allowed(&mut self, window: &ExecMetrics) -> bool {
        let allowed =
            FIRST_USAGE_WINDOWS + self.started.elapsed().as_secs() / MIN_SECONDS_PER_USAGE_WINDOW;
        let accepted = window.cpu_avg.is_finite()
            && window.cpu_max.is_finite()
            && self.usage_windows < allowed;
        self.usage_windows += u64::from(accepted);
        accepted
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn window(cpu_avg: f32) -> ExecMetrics {
        ExecMetrics {
            sequence: 1,
            window_ms: 10_000,
            cpu_avg,
            cpu_max: 2.0,
            ram_avg_bytes: 100,
            ram_max_bytes: 200,
            ram_total_bytes: 400,
            disk_max_bytes: 50,
            disk_total_bytes: 500,
        }
    }

    #[tokio::test]
    async fn phases_above_the_count_limit_are_dropped_with_one_note() {
        let mut counts = GuestReportCounts::default();
        for _ in 0..MAX_PHASE_MESSAGES {
            assert_eq!(counts.count_phase_message("epoch", b""), Ok(()));
        }

        let first = counts.count_phase_message("epoch", b"");
        assert!(matches!(first, Err(Some(_))), "{first:?}");
        assert_eq!(counts.count_phase_message("epoch", b""), Err(None));
    }

    #[tokio::test]
    async fn phases_above_the_size_limit_are_dropped_with_one_note() {
        let mut counts = GuestReportCounts::default();
        let payload = vec![0; 64 * 1024];
        for _ in 0..1024 {
            assert_eq!(counts.count_phase_message("epoch", &payload), Ok(()));
        }

        let first = counts.count_phase_message("epoch", &payload);
        assert!(matches!(first, Err(Some(_))), "{first:?}");
        assert_eq!(counts.count_phase_message("epoch", b""), Err(None));
    }

    #[tokio::test(start_paused = true)]
    async fn usage_windows_need_finite_values_and_time_between_them() {
        let mut counts = GuestReportCounts::default();
        assert!(!counts.count_window_if_allowed(&window(f32::NAN)));
        for _ in 0..FIRST_USAGE_WINDOWS {
            assert!(counts.count_window_if_allowed(&window(1.0)));
        }
        assert!(!counts.count_window_if_allowed(&window(1.0)));

        tokio::time::advance(Duration::from_secs(MIN_SECONDS_PER_USAGE_WINDOW)).await;
        assert!(counts.count_window_if_allowed(&window(1.0)));
    }
}
