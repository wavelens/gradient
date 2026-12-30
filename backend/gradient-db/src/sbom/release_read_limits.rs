/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap};
use std::ops::Add;
use std::time::Duration;

use gradient_sbom::UnreadLockFileReason;
use sea_orm::DbErr;
use tokio::sync::{Semaphore, SemaphorePermit};

use super::parsed_lock_file_cache::LockFileReaderIdAndRevision;

const RELEASE_READ_TIME_LIMIT: Duration = Duration::from_secs(60);
const MAX_PACKAGES_PER_RELEASE: usize = 500_000;
const MAX_PACKAGE_BYTES_PER_RELEASE: usize = 256 * 1024 * 1024;
const READER_FILE_TEXT_MIB: u32 = 256;

static LOCK_FILE_READ_MEMORY_MIB: Semaphore = Semaphore::const_new(READER_FILE_TEXT_MIB as usize);

pub(super) async fn reserve_file_text_memory(
    bytes: u64,
) -> Result<SemaphorePermit<'static>, DbErr> {
    let mib = u32::try_from(bytes.div_ceil(1024 * 1024)).unwrap_or(u32::MAX);
    let mib = mib.clamp(1, READER_FILE_TEXT_MIB);
    let reserved = LOCK_FILE_READ_MEMORY_MIB.acquire_many(mib).await;
    reserved.map_err(|error| DbErr::Custom(error.to_string()))
}

#[derive(Debug, Clone, Copy)]
pub struct ReleaseReadLimits {
    pub max_read_time: Duration,
    pub max_packages: usize,
    pub max_bytes: usize,
}

impl Default for ReleaseReadLimits {
    fn default() -> Self {
        Self {
            max_read_time: RELEASE_READ_TIME_LIMIT,
            max_packages: MAX_PACKAGES_PER_RELEASE,
            max_bytes: MAX_PACKAGE_BYTES_PER_RELEASE,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct LockFileTotals {
    pub(super) packages: usize,
    pub(super) bytes: usize,
}

impl Add for LockFileTotals {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            packages: self.packages.saturating_add(other.packages),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }
}

impl LockFileTotals {
    fn is_within_limits(self, limits: &ReleaseReadLimits) -> bool {
        self.packages <= limits.max_packages && self.bytes <= limits.max_bytes
    }
}

pub(super) struct ReleaseReadUsage {
    limits: ReleaseReadLimits,
    read_times: HashMap<LockFileReaderIdAndRevision, Duration>,
    pub(super) skip_remaining_program_files: bool,
    accepted: LockFileTotals,
    limit_exceeded: bool,
    known: LockFileTotals,
    sizes_by_position: BTreeMap<usize, LockFileTotals>,
}

impl ReleaseReadUsage {
    pub(super) fn new(limits: ReleaseReadLimits) -> Self {
        Self {
            limits,
            read_times: HashMap::new(),
            skip_remaining_program_files: false,
            accepted: LockFileTotals::default(),
            limit_exceeded: false,
            known: LockFileTotals::default(),
            sizes_by_position: BTreeMap::new(),
        }
    }

    pub(super) fn start_file_list(&mut self) {
        self.known = self.accepted;
        self.sizes_by_position.clear();
    }

    pub(super) fn add_file_read_time(
        &mut self,
        reader: LockFileReaderIdAndRevision,
        elapsed: Duration,
    ) {
        *self.read_times.entry(reader).or_default() += elapsed;
    }

    pub(super) fn store_file_size_at_position(&mut self, position: usize, size: LockFileTotals) {
        self.known = self.known.add(size);
        self.sizes_by_position.insert(position, size);
    }

    pub(super) fn unread_file_reason(
        &self,
        position: usize,
        reader: LockFileReaderIdAndRevision,
    ) -> Option<UnreadLockFileReason> {
        let is_within_limits = || {
            let before = self.sizes_by_position.range(..position);
            let before = before.fold(self.accepted, |sum, (_, size)| sum.add(*size));
            before.is_within_limits(&self.limits)
        };
        if self.limit_exceeded || !self.known.is_within_limits(&self.limits) && !is_within_limits()
        {
            return Some(UnreadLockFileReason::TooManyPackages);
        }
        let read_time = self.read_times.get(&reader).copied().unwrap_or_default();
        (read_time >= self.limits.max_read_time).then_some(UnreadLockFileReason::ReleaseTimeUsedUp)
    }

    pub(super) fn add_file_size_if_fits(&mut self, position: usize) -> bool {
        let size = self.sizes_by_position.get(&position).copied();
        let total = self.accepted.add(size.unwrap_or_default());
        self.limit_exceeded |= !total.is_within_limits(&self.limits);
        if !self.limit_exceeded {
            self.accepted = total;
        }
        !self.limit_exceeded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOO_MANY: Option<UnreadLockFileReason> = Some(UnreadLockFileReason::TooManyPackages);

    fn usage() -> ReleaseReadUsage {
        ReleaseReadUsage::new(ReleaseReadLimits {
            max_read_time: Duration::from_secs(5),
            max_packages: 10,
            max_bytes: 100,
        })
    }

    fn size(packages: usize, bytes: usize) -> LockFileTotals {
        LockFileTotals { packages, bytes }
    }

    #[test]
    fn only_files_in_front_of_a_file_decide_whether_it_is_read() {
        let mut usage = usage();
        usage.store_file_size_at_position(3, size(11, 1));
        assert_eq!(usage.unread_file_reason(2, None), None);
        assert_eq!(usage.unread_file_reason(4, None), TOO_MANY);

        usage.store_file_size_at_position(0, size(1, 101));
        assert_eq!(usage.unread_file_reason(2, None), TOO_MANY);
    }

    #[test]
    fn nothing_is_kept_after_the_first_file_that_does_not_fit() {
        let mut usage = usage();
        for (position, packages) in [6, 5, 1].into_iter().enumerate() {
            usage.store_file_size_at_position(position, size(packages, 1));
        }
        let kept = [0, 1, 2].map(|position| usage.add_file_size_if_fits(position));
        assert_eq!(kept, [true, false, false]);

        usage.start_file_list();
        assert_eq!(usage.unread_file_reason(0, None), TOO_MANY);
    }

    #[test]
    fn the_next_list_starts_with_the_total_of_the_first() {
        let mut usage = usage();
        usage.store_file_size_at_position(0, size(6, 60));
        assert!(usage.add_file_size_if_fits(0));

        usage.start_file_list();
        assert_eq!(usage.unread_file_reason(0, None), None);
        usage.store_file_size_at_position(0, size(1, 41));
        assert_eq!(usage.unread_file_reason(1, None), TOO_MANY);
        assert!(!usage.add_file_size_if_fits(0));
    }

    #[test]
    fn every_reader_has_its_own_time() {
        let mut usage = usage();
        let uploaded = Some((gradient_types::LockFileParserId::nil(), 1));
        usage.add_file_read_time(uploaded, Duration::from_secs(4));
        assert_eq!(usage.unread_file_reason(0, uploaded), None);
        usage.add_file_read_time(uploaded, Duration::from_secs(1));
        assert_eq!(
            usage.unread_file_reason(0, uploaded),
            Some(UnreadLockFileReason::ReleaseTimeUsedUp)
        );
        assert_eq!(usage.unread_file_reason(0, None), None);
    }
}
