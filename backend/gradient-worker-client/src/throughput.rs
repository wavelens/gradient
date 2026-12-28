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

/// The time that all unfinished uploads spend waiting for bytes of a download. This time doesn't
/// count toward upload time.
#[derive(Debug, Default)]
pub struct AllWaitingTimer {
    unfinished: usize,
    waiting: usize,
    all_waiting_since: Option<Instant>,
    ended_waits: Duration,
}

impl AllWaitingTimer {
    pub const fn new() -> Self {
        Self {
            unfinished: 0,
            waiting: 0,
            all_waiting_since: None,
            ended_waits: Duration::ZERO,
        }
    }

    pub fn start_transfer(&mut self, now: Instant) {
        self.unfinished += 1;
        self.update(now);
    }

    pub fn finish_transfer(&mut self, was_waiting: bool, now: Instant) {
        self.unfinished -= 1;
        self.waiting -= usize::from(was_waiting);
        self.update(now);
    }

    pub fn set_waiting_for_download(&mut self, was_waiting: bool, waiting: bool, now: Instant) {
        self.waiting = self.waiting + usize::from(waiting) - usize::from(was_waiting);
        self.update(now);
    }

    pub fn total_at(&self, now: Instant) -> Duration {
        self.ended_waits
            + self
                .all_waiting_since
                .map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }

    fn update(&mut self, now: Instant) {
        self.ended_waits = self.total_at(now);
        self.all_waiting_since =
            (self.unfinished > 0 && self.unfinished == self.waiting).then_some(now);
    }
}

#[derive(Debug)]
struct SpeedState {
    transfers: AllWaitingTimer,
    waited_until_counted: Duration,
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
                transfers: AllWaitingTimer::new(),
                waited_until_counted: Duration::ZERO,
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
        if state.transfers.unfinished == 0 {
            state.counted_until = Some(now);
            state.waited_until_counted = state.transfers.total_at(now);
            state.uncounted_bytes = 0;
        }
        state.transfers.start_transfer(now);
        ActiveTransfer {
            speed: self,
            waiting: false,
        }
    }

    fn add_bytes_at(&self, bytes: u64, now: Instant) {
        let mut state = self.state.lock();
        state.uncounted_bytes += bytes;
        if state.uncounted_bytes < MIN_TRANSFER_BYTES {
            return;
        }

        if let Some(counted_until) = state.counted_until.replace(now) {
            let bytes = std::mem::take(&mut state.uncounted_bytes);
            let waited = state.transfers.total_at(now);
            let new_waits = waited - std::mem::replace(&mut state.waited_until_counted, waited);
            let elapsed = now.saturating_duration_since(counted_until);
            state.average.add(bytes, elapsed.saturating_sub(new_waits));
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
    waiting: bool,
}

impl ActiveTransfer<'_> {
    pub fn set_waiting_for_download(&mut self, waiting: bool) {
        self.set_waiting_for_download_at(waiting, Instant::now());
    }

    fn set_waiting_for_download_at(&mut self, waiting: bool, now: Instant) {
        let was_waiting = std::mem::replace(&mut self.waiting, waiting);
        self.speed
            .state
            .lock()
            .transfers
            .set_waiting_for_download(was_waiting, waiting, now);
    }

    pub fn finish(self, transferred_bytes: u64) {
        self.speed.add_bytes_at(transferred_bytes, Instant::now());
    }
}

impl Drop for ActiveTransfer<'_> {
    fn drop(&mut self) {
        self.speed
            .state
            .lock()
            .transfers
            .finish_transfer(self.waiting, Instant::now());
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
    fn only_time_in_which_every_transfer_waits_is_left_out() {
        let speed = HostSpeed::new();
        let start = Instant::now();
        let mut first = speed.start_transfer_at(start);
        let mut second = speed.start_transfer_at(start);
        first.set_waiting_for_download_at(true, after(start, 1));
        second.set_waiting_for_download_at(true, after(start, 2));
        first.set_waiting_for_download_at(false, after(start, 100));
        second.set_waiting_for_download_at(false, after(start, 101));
        speed.add_bytes_at(40 * MEGABYTE, after(start, 102));
        assert_eq!(speed.megabits_per_sec(), Some(80.0));
        drop((first, second));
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
