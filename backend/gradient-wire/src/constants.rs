/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

/// Worker push and server-side source materialisation must agree on this level. Every `nars/`
/// object is then encoded uniformly.
pub const NAR_ZSTD_LEVEL: i32 = 6;
pub const BULK_CHUNK_SIZE: usize = 512 * 1024;
pub const PRESIGN_TTL: Duration = Duration::from_secs(3600);
pub const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(120);

pub const MAX_REPORTED_FILE_SIZE: u64 = 7 * 1024 * 1024;

pub const BUILT_IN_PATTERNS: &[&str] = &[
    "*.lock",
    "*-lock.json",
    "*-lock.yaml",
    "*.lock.json",
    "npm-shrinkwrap.json",
    "go.sum",
    "modules.txt",
    "requirements*.txt",
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "META.json",
    "LICENSE*",
    "LICENCE*",
    "COPYING*",
    "NOTICE*",
    "UNLICENSE*",
    "LICENSES/*",
];
/// Increment this number every time the items that workers report for an output change
/// (BUILT_IN_PATTERNS, ARCHIVE_ENDINGS, and so on).
pub const BUILT_IN_PATTERNS_MARKER: &str = "built-in:8";
pub const RESERVED_PATTERN_PREFIX: &str = "built-in:";

pub fn is_old_built_in_marker(pattern: &str) -> bool {
    pattern.starts_with(RESERVED_PATTERN_PREFIX) && pattern != BUILT_IN_PATTERNS_MARKER
}

pub fn read_patterns_to_record(requested: &[String]) -> Vec<String> {
    let is_requested = |pattern: &&str| requested.iter().any(|asked| asked == pattern);
    if !BUILT_IN_PATTERNS.iter().all(is_requested) {
        return requested.to_vec();
    }
    std::iter::once(BUILT_IN_PATTERNS_MARKER.to_owned())
        .chain(
            requested
                .iter()
                .filter(|pattern| !BUILT_IN_PATTERNS.contains(&pattern.as_str()))
                .cloned(),
        )
        .collect()
}
