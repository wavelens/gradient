/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::{Duration, Instant};

use gradient_util::sync::Mutex;

const SPEED_WINDOW_SECONDS: f64 = 60.0;
const MIN_TRANSFER_BYTES: u64 = 1024 * 1024;
const BITS_PER_MEGABIT: f64 = 1_000_000.0;

pub static UPLOAD: HostSpeed = HostSpeed::new();
pub static DOWNLOAD: HostSpeed = HostSpeed::new();

#[derive(Debug, Default)]
pub struct RecentAverageSpeed {
    bytes: f64,
    seconds: f64,
}

impl RecentAverageSpeed {
    pub const fn new() -> Self {
        Self {
            bytes: 0.0,
            seconds: 0.0,
        }
    }

    pub fn add(&mut self, bytes: u64, elapsed: Duration) {
        self.bytes += bytes as f64;
        self.seconds += elapsed.as_secs_f64();
        if self.seconds > SPEED_WINDOW_SECONDS {
            self.bytes *= SPEED_WINDOW_SECONDS / self.seconds;
            self.seconds = SPEED_WINDOW_SECONDS;
        }
    }

    pub fn bytes_per_sec(&self) -> Option<f64> {
        (self.bytes > 0.0 && self.seconds > 0.0).then(|| self.bytes / self.seconds)
    }
}

#[derive(Debug)]
struct SpeedState {
    active_transfers: usize,
    counted_until: Option<Instant>,
    uncounted_bytes: u64,
    average: RecentAverageSpeed,
}

/// Measure the network speed of the whole host in one direction. Parallel transfers share the network, so divide the byte count of all transfers by the time when at least one transfer stayed active.
#[derive(Debug)]
pub struct HostSpeed {
    state: Mutex<SpeedState>,
}

impl HostSpeed {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(SpeedState {
                active_transfers: 0,
                counted_until: None,
                uncounted_bytes: 0,
                average: RecentAverageSpeed::new(),
            }),
        }
    }

    pub fn start_transfer(&self) -> ActiveTransfer<'_> {
        self.start_transfer_at(Instant::now())
    }

    fn start_transfer_at(&self, now: Instant) -> ActiveTransfer<'_> {
        let mut state = self.state.lock();
        if state.active_transfers == 0 {
            state.counted_until = Some(now);
            state.uncounted_bytes = 0;
        }
        state.active_transfers += 1;
        ActiveTransfer { speed: self }
    }

    fn add_bytes_at(&self, bytes: u64, now: Instant) {
        let mut state = self.state.lock();
        state.uncounted_bytes += bytes;
        if state.uncounted_bytes < MIN_TRANSFER_BYTES {
            return;
        }

        if let Some(counted_until) = state.counted_until.replace(now) {
            let bytes = std::mem::take(&mut state.uncounted_bytes);
            state
                .average
                .add(bytes, now.saturating_duration_since(counted_until));
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "wire speeds are single precision"
    )]
    pub fn megabits_per_sec(&self) -> Option<f32> {
        let bytes_per_sec = self.state.lock().average.bytes_per_sec()?;
        Some((bytes_per_sec * 8.0 / BITS_PER_MEGABIT) as f32)
    }
}

impl Default for HostSpeed {
    fn default() -> Self {
        Self::new()
    }
}

#[must_use]
#[derive(Debug)]
pub struct ActiveTransfer<'a> {
    speed: &'a HostSpeed,
}

impl ActiveTransfer<'_> {
    pub fn finish(self, transferred_bytes: u64) {
        self.speed.add_bytes_at(transferred_bytes, Instant::now());
    }
}

impl Drop for ActiveTransfer<'_> {
    fn drop(&mut self) {
        self.speed.state.lock().active_transfers -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEGABYTE: u64 = 1_000_000;

    fn after(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    #[test]
    fn a_host_without_transfers_has_no_speed() {
        let speed = HostSpeed::new();
        drop(speed.start_transfer());
        assert_eq!(speed.megabits_per_sec(), None);
    }

    #[test]
    fn parallel_transfers_add_up_to_the_speed_of_the_host() {
        let speed = HostSpeed::new();
        let start = Instant::now();
        let first = speed.start_transfer_at(start);
        let second = speed.start_transfer_at(start);
        speed.add_bytes_at(10 * MEGABYTE, after(start, 2));
        drop(first);
        speed.add_bytes_at(10 * MEGABYTE, after(start, 2));
        drop(second);
        assert_eq!(speed.megabits_per_sec(), Some(80.0));
    }

    #[test]
    fn time_between_transfers_is_not_counted() {
        let speed = HostSpeed::new();
        let start = Instant::now();
        for begin in [0, 1_000] {
            let transfer = speed.start_transfer_at(after(start, begin));
            speed.add_bytes_at(10 * MEGABYTE, after(start, begin + 1));
            drop(transfer);
        }
        assert_eq!(speed.megabits_per_sec(), Some(80.0));
    }

    #[test]
    fn a_small_transfer_is_ignored() {
        let speed = HostSpeed::new();
        let start = Instant::now();
        let transfer = speed.start_transfer_at(start);
        speed.add_bytes_at(MIN_TRANSFER_BYTES - 1, after(start, 5));
        drop(transfer);
        assert_eq!(speed.megabits_per_sec(), None);
    }

    #[test]
    fn a_new_speed_replaces_the_old_one_within_minutes() {
        let mut average = RecentAverageSpeed::new();
        average.add(600 * MEGABYTE, Duration::from_mins(1));
        for _ in 0..30 {
            average.add(200 * MEGABYTE, Duration::from_secs(10));
        }
        let megabytes_per_sec = average.bytes_per_sec().unwrap() / MEGABYTE as f64;
        assert!(
            (19.5..=20.0).contains(&megabytes_per_sec),
            "{megabytes_per_sec}"
        );
    }
}
