/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use gradient_util::sync::Mutex;
use gradient_worker_client::throughput::RecentAverageSpeed;

const BYTES_PER_DISKSTATS_SECTOR: u64 = 512;
const BYTES_PER_MEGABYTE: f64 = 1024.0 * 1024.0;

static DISK_SPEED: Mutex<DiskSpeed> = Mutex::new(DiskSpeed::new());

#[derive(Clone, Copy, Debug, PartialEq)]
struct DiskCounters {
    transferred_bytes: u64,
    busy_ms: u64,
}

#[derive(Debug)]
struct DiskSpeed {
    last_counters: Option<HashMap<String, DiskCounters>>,
    average: RecentAverageSpeed,
}

impl DiskSpeed {
    const fn new() -> Self {
        Self {
            last_counters: None,
            average: RecentAverageSpeed::new(),
        }
    }

    fn update(&mut self, counters: HashMap<String, DiskCounters>) {
        if let Some(last_counters) = &self.last_counters {
            let mut transferred_bytes = 0;
            let mut busy_ms = 0;
            for (disk, now) in &counters {
                let Some(last) = last_counters.get(disk) else {
                    continue;
                };
                transferred_bytes += now.transferred_bytes.saturating_sub(last.transferred_bytes);
                busy_ms = busy_ms.max(now.busy_ms.saturating_sub(last.busy_ms));
            }
            self.average
                .add(transferred_bytes, Duration::from_millis(busy_ms));
        }
        self.last_counters = Some(counters);
    }
}

fn parse_diskstats_line(line: &str) -> Option<(&str, DiskCounters)> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let number = |index: usize| fields.get(index)?.parse::<u64>().ok();
    let sectors = number(5)? + number(9)?;
    let counters = DiskCounters {
        transferred_bytes: sectors * BYTES_PER_DISKSTATS_SECTOR,
        busy_ms: number(12)?,
    };
    Some((fields.get(2)?, counters))
}

fn read_physical_disk_counters() -> std::io::Result<HashMap<String, DiskCounters>> {
    let stats = std::fs::read_to_string("/proc/diskstats")?;
    Ok(stats
        .lines()
        .filter_map(parse_diskstats_line)
        .filter(|(disk, _)| Path::new("/sys/block").join(disk).join("device").exists())
        .map(|(disk, counters)| (disk.to_owned(), counters))
        .collect())
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "wire speeds are single precision"
)]
pub fn read_disk_speed() -> Option<f32> {
    let counters = read_physical_disk_counters().ok()?;
    let mut speed = DISK_SPEED.lock();
    speed.update(counters);
    let bytes_per_sec = speed.average.bytes_per_sec()?;
    Some((bytes_per_sec / BYTES_PER_MEGABYTE) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEBIBYTE: u64 = 1024 * 1024;

    fn disks<const N: usize>(counters: [(&str, u64, u64); N]) -> HashMap<String, DiskCounters> {
        counters
            .into_iter()
            .map(|(disk, mebibytes, busy_ms)| {
                let counters = DiskCounters {
                    transferred_bytes: mebibytes * MEBIBYTE,
                    busy_ms,
                };
                (disk.to_owned(), counters)
            })
            .collect()
    }

    #[test]
    fn a_diskstats_line_holds_transferred_bytes_and_busy_time() {
        let line = " 259 0 nvme0n1 253 15 1000 453 816 146 3000 368 0 9497 4824 0 0 0 0 0 0";
        let counters = DiskCounters {
            transferred_bytes: 4000 * 512,
            busy_ms: 9497,
        };
        assert_eq!(parse_diskstats_line(line), Some(("nvme0n1", counters)));
        assert_eq!(parse_diskstats_line("259 0 nvme0n1 253"), None);
    }

    #[test]
    fn transfers_before_the_first_reading_are_not_counted() {
        let mut speed = DiskSpeed::new();
        speed.update(disks([("sda", 5_000, 1_000)]));
        assert_eq!(speed.average.bytes_per_sec(), None);
    }

    #[test]
    fn disks_that_work_in_parallel_add_up_and_idle_time_is_ignored() {
        let mut speed = DiskSpeed::new();
        speed.update(disks([("sda", 0, 0), ("sdb", 0, 0)]));
        speed.update(disks([("sda", 300, 1_000), ("sdb", 100, 500)]));
        assert_eq!(speed.average.bytes_per_sec(), Some((400 * MEBIBYTE) as f64));
    }
}
