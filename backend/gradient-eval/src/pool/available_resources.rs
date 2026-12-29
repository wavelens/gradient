/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::fs;
use std::path::{Path, PathBuf};

use sysinfo::{MemoryRefreshKind, RefreshKind, System};

#[derive(Debug)]
pub struct AvailableMemoryReader {
    system: System,
    cgroup_dirs: Vec<PathBuf>,
}

impl AvailableMemoryReader {
    pub fn new() -> Result<Self, sysinfo::Error> {
        Ok(Self {
            system: System::new_with_specifics(
                RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram()),
            )?,
            cgroup_dirs: process_cgroup_dirs(&proc_self_cgroup()),
        })
    }

    pub fn read_available_bytes(&mut self) -> u64 {
        self.system.refresh_memory();
        self.cgroup_dirs
            .iter()
            .filter_map(|dir| available_memory_bytes(dir))
            .fold(self.system.available_memory(), u64::min)
    }

    pub fn process_memory_limit(&self) -> u64 {
        self.cgroup_dirs
            .iter()
            .filter_map(|dir| read_cgroup_memory_limit_bytes(dir))
            .fold(self.system.total_memory(), u64::min)
    }
}

pub fn own_cgroup_cpu_time_micros() -> Option<u64> {
    let own_cgroup_dir = process_cgroup_dirs(&proc_self_cgroup())
        .into_iter()
        .next()?;
    let cpu_stat = fs::read_to_string(own_cgroup_dir.join("cpu.stat")).ok()?;
    stat_value(&cpu_stat, "usage_usec")
}

fn proc_self_cgroup() -> String {
    fs::read_to_string("/proc/self/cgroup").unwrap_or_default()
}

fn process_cgroup_dirs(proc_self_cgroup: &str) -> Vec<PathBuf> {
    let root = Path::new("/sys/fs/cgroup");
    proc_self_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .map(|own_cgroup| {
            root.join(own_cgroup)
                .ancestors()
                .take_while(|dir| dir.starts_with(root))
                .map(Path::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The kernel can drop file cache before the cgroup limit. That cache is available. Otherwise,
/// services with heavy file access always look full.
fn available_memory_bytes(cgroup_dir: &Path) -> Option<u64> {
    let limit = read_cgroup_memory_limit_bytes(cgroup_dir)?;
    let current = fs::read_to_string(cgroup_dir.join("memory.current")).ok()?;
    let used: u64 = current.trim().parse().ok()?;
    let memory_stat = fs::read_to_string(cgroup_dir.join("memory.stat")).unwrap_or_default();
    let reclaimable: u64 = ["active_file", "inactive_file", "slab_reclaimable"]
        .iter()
        .filter_map(|name| stat_value(&memory_stat, name))
        .sum();
    Some(limit.saturating_sub(used.saturating_sub(reclaimable)))
}

fn read_cgroup_memory_limit_bytes(cgroup_dir: &Path) -> Option<u64> {
    let limit = fs::read_to_string(cgroup_dir.join("memory.max")).ok()?;
    limit.trim().parse().ok()
}

fn stat_value(stat: &str, name: &str) -> Option<u64> {
    stat.lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(key, _)| *key == name)
        .and_then(|(_, value)| value.trim().parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn write_cgroup(dir: &Path, limit: &str, used: u64, memory_stat: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("memory.max"), format!("{limit}\n")).unwrap();
        fs::write(dir.join("memory.current"), format!("{used}\n")).unwrap();
        fs::write(dir.join("memory.stat"), memory_stat).unwrap();
    }

    fn reader(cgroup_dirs: Vec<PathBuf>) -> AvailableMemoryReader {
        AvailableMemoryReader {
            cgroup_dirs,
            ..AvailableMemoryReader::new().unwrap()
        }
    }

    #[test]
    fn the_lowest_limit_of_the_own_cgroup_and_its_parents_counts() {
        let slice = tempfile::tempdir().unwrap();
        let service = slice.path().join("worker.service");
        write_cgroup(slice.path(), "3000", 2500, "");
        write_cgroup(&service, "2000", 100, "");
        let dirs = vec![service.clone(), slice.path().to_owned()];

        assert_eq!(reader(dirs.clone()).read_available_bytes(), 500);
        assert_eq!(reader(dirs.clone()).process_memory_limit(), 2000);

        write_cgroup(&service, "2000", 1900, "");
        assert_eq!(reader(dirs).read_available_bytes(), 100);
    }

    #[test]
    fn file_cache_the_kernel_can_drop_counts_as_available() {
        let cgroup = tempfile::tempdir().unwrap();
        write_cgroup(
            cgroup.path(),
            "2000",
            1900,
            "anon 700\nfile 1100\nkernel 100\nshmem 100\nactive_file 300\ninactive_file 700\nslab_reclaimable 50\n",
        );

        assert_eq!(available_memory_bytes(cgroup.path()), Some(1150));
    }

    #[test]
    fn a_cgroup_without_a_limit_leaves_the_host_value() {
        let unlimited = tempfile::tempdir().unwrap();
        write_cgroup(unlimited.path(), "max", 1900, "");
        let missing = unlimited.path().join("missing");
        let mut reader = reader(vec![unlimited.path().to_owned(), missing]);

        assert!(reader.read_available_bytes() > 0);
        assert_eq!(reader.process_memory_limit(), reader.system.total_memory());
        assert_eq!(available_memory_bytes(unlimited.path()), None);
    }

    #[test]
    fn a_cgroup_over_its_limit_has_nothing_available() {
        let cgroup = tempfile::tempdir().unwrap();
        write_cgroup(cgroup.path(), &GIB.to_string(), 2 * GIB, "");

        assert_eq!(
            reader(vec![cgroup.path().to_owned()]).read_available_bytes(),
            0
        );
    }

    #[test]
    fn the_own_cgroup_comes_before_its_parents() {
        let dirs = process_cgroup_dirs("1:net_cls:/\n0::/system.slice/worker.service\n");

        assert_eq!(
            dirs,
            [
                "/sys/fs/cgroup/system.slice/worker.service",
                "/sys/fs/cgroup/system.slice",
                "/sys/fs/cgroup",
            ]
            .map(PathBuf::from)
        );
        assert_eq!(
            process_cgroup_dirs("0::/\n"),
            [PathBuf::from("/sys/fs/cgroup/")]
        );
        assert!(process_cgroup_dirs("4:memory:/worker\n").is_empty());
    }
}
