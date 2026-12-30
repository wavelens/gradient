/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use gradient_sbom::{
    LicenseFile, LockFilePackage, LockFileReadResult, PackageFile, UnreadLockFileReason,
};
use gradient_types::LockFileParserId;

use super::byte_lru_cache::ByteLruCache;
use super::release_read_limits::LockFileTotals;

const MAX_CACHE_BYTES: usize = 256 * 1024 * 1024;
const BYTES_PER_ENTRY: usize = 256;

type LockFileCache = ByteLruCache<LockFileKey, Arc<ParsedLockFile>>;

static PARSED_LOCK_FILE_CACHE: LazyLock<Mutex<LockFileCache>> =
    LazyLock::new(|| Mutex::new(ByteLruCache::new(MAX_CACHE_BYTES)));

pub(super) type LockFileReaderIdAndRevision = Option<(LockFileParserId, i32)>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct LockFileKey {
    pub(super) sha256: Vec<u8>,
    pub(super) file_name: String,
    pub(super) reader: LockFileReaderIdAndRevision,
    pub(super) vendored_files: Vec<u8>,
}

pub(super) struct ParsedLockFile {
    pub(super) read: Result<LockFileReadResult, UnreadLockFileReason>,
    pub(super) unread_lines_text: String,
    pub(super) totals: LockFileTotals,
}

impl ParsedLockFile {
    pub(super) fn new(
        read: Result<LockFileReadResult, UnreadLockFileReason>,
        unread_lines_text: String,
    ) -> Arc<Self> {
        let totals = LockFileTotals {
            packages: read.as_ref().map_or(0, |read| read.packages.len()),
            bytes: unread_lines_text.capacity() + estimate_parsed_lock_memory_bytes(&read),
        };
        Arc::new(Self {
            read,
            unread_lines_text,
            totals,
        })
    }

    pub(super) fn without_packages(reason: UnreadLockFileReason) -> Arc<Self> {
        Self::new(Err(reason), String::new())
    }
}

pub(super) struct ParsedLockFileCache;

impl ParsedLockFileCache {
    fn shared() -> MutexGuard<'static, LockFileCache> {
        PARSED_LOCK_FILE_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn get(key: &LockFileKey) -> Option<Arc<ParsedLockFile>> {
        Self::shared().get(key)
    }

    pub(super) fn read_timeout_error(key: &LockFileKey) -> Option<String> {
        match &Self::shared().get_ignoring_expiry(key)?.read {
            Err(UnreadLockFileReason::ReaderTimedOut(error)) => Some(error.clone()),
            _ => None,
        }
    }

    pub(super) fn insert(key: LockFileKey, file: Arc<ParsedLockFile>, expires: Option<Instant>) {
        let bytes = estimate_lock_memory_bytes(&key, &file);
        Self::shared().insert(key, file, bytes, expires);
    }

    pub(super) fn remove(key: &LockFileKey) {
        Self::shared().remove(key);
    }
}

fn estimate_lock_memory_bytes(key: &LockFileKey, file: &ParsedLockFile) -> usize {
    let key_copy = size_of::<LockFileKey>()
        + key.sha256.capacity()
        + key.file_name.capacity()
        + key.vendored_files.capacity();
    BYTES_PER_ENTRY + 2 * key_copy + file.totals.bytes
}

fn estimate_parsed_lock_memory_bytes(
    read: &Result<LockFileReadResult, UnreadLockFileReason>,
) -> usize {
    match read {
        Ok(read) => {
            size_of_val(read.unread_lines.as_slice())
                + read
                    .packages
                    .iter()
                    .map(package_memory_bytes)
                    .sum::<usize>()
        }
        Err(UnreadLockFileReason::ReaderTimedOut(error) | UnreadLockFileReason::Failed(error)) => {
            error.capacity()
        }
        Err(_) => 0,
    }
}

fn package_memory_bytes(package: &LockFilePackage) -> usize {
    let texts = [
        &package.ecosystem,
        &package.license,
        &package.author,
        &package.repository,
        &package.source,
        &package.checksum,
        &package.purl,
        &package.cpe,
        &package.declared_license,
    ];
    let dependencies = package
        .dependencies
        .iter()
        .chain(&package.optional_dependencies);
    let license_files = package.license_files.iter();
    let files = package.files.iter();
    size_of::<LockFilePackage>()
        + package.name.capacity()
        + package.version.capacity()
        + present_strings_capacity_bytes(texts)
        + dependencies
            .map(|name| size_of::<String>() + name.capacity())
            .sum::<usize>()
        + license_files
            .map(|file| size_of::<LicenseFile>() + file.path.capacity() + file.sha256.capacity())
            .sum::<usize>()
        + files.map(estimate_package_file_memory_bytes).sum::<usize>()
}

fn estimate_package_file_memory_bytes(file: &PackageFile) -> usize {
    size_of::<PackageFile>()
        + file.path.capacity()
        + present_strings_capacity_bytes([&file.compiler, &file.interpreter, &file.sha512])
}

fn present_strings_capacity_bytes<const N: usize>(texts: [&Option<String>; N]) -> usize {
    texts.into_iter().flatten().map(String::capacity).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> LockFileKey {
        LockFileKey {
            sha256: name.as_bytes().to_vec(),
            file_name: String::new(),
            reader: None,
            vendored_files: Vec::new(),
        }
    }

    fn failed(reason: String, unread_text: String) -> Arc<ParsedLockFile> {
        ParsedLockFile::new(Err(UnreadLockFileReason::Failed(reason)), unread_text)
    }

    fn read(change: impl FnOnce(&mut LockFileReadResult)) -> Arc<ParsedLockFile> {
        let mut read = LockFileReadResult {
            packages: vec![LockFilePackage::default()],
            ..Default::default()
        };
        change(&mut read);
        ParsedLockFile::new(Ok(read), String::new())
    }

    #[test]
    fn every_part_of_an_entry_counts_for_the_limit() {
        const LENGTH: usize = 10_000;
        let long = || "x".repeat(LENGTH);
        let with_file = |file: PackageFile| read(|read| read.packages[0].files.push(file));
        let text = || Some(long());
        let empty = estimate_lock_memory_bytes(&key(""), &read(|_| {}));
        for (part, value, expected) in [
            ("reason", failed(long(), String::new()), LENGTH),
            ("unread text", failed(String::new(), long()), LENGTH),
            (
                "unread lines",
                read(|read| read.unread_lines = vec![1; LENGTH]),
                4 * LENGTH,
            ),
            (
                "packages",
                read(|read| read.packages.resize(LENGTH, LockFilePackage::default())),
                LENGTH * size_of::<LockFilePackage>(),
            ),
            (
                "file path",
                with_file(PackageFile {
                    path: long(),
                    ..Default::default()
                }),
                LENGTH,
            ),
            (
                "file texts",
                with_file(PackageFile {
                    compiler: text(),
                    interpreter: text(),
                    sha512: text(),
                    ..Default::default()
                }),
                3 * LENGTH,
            ),
            (
                "files",
                read(|read| read.packages[0].files = vec![PackageFile::default(); LENGTH]),
                LENGTH * size_of::<PackageFile>(),
            ),
        ] {
            let bytes = estimate_lock_memory_bytes(&key(""), &value);
            assert!(
                bytes >= empty.min(BYTES_PER_ENTRY) + expected,
                "{part}: {bytes}"
            );
        }

        let long_key = LockFileKey {
            file_name: long(),
            ..key("")
        };
        let bytes = estimate_lock_memory_bytes(&long_key, &read(|_| {}));
        assert!(
            bytes >= empty + 2 * LENGTH,
            "both copies of the key: {bytes}"
        );
    }
}
