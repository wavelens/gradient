/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_sbom::is_license_or_manifest;
use gradient_wildcard::matches_pattern_with_only_star_wildcard;
use gradient_wire::constants::read_patterns_to_record;

const FLAKE_LOCK: &str = "flake.lock";

const LICENSE_OR_MANIFEST_PATTERNS: &[&str] = &[
    "cargo.toml",
    "package.json",
    "pyproject.toml",
    "meta.json",
    "license*",
    "licence*",
    "copying*",
    "notice*",
    "unlicense*",
    "licenses/*",
];

const PNPM_FILE_NAME_LENGTH: usize = 126;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TextFileKeepOrder {
    LockFile,
    LicenseOrManifest,
}

pub(super) struct FileNamePatterns {
    requested: Vec<String>,
    lowercase: Vec<String>,
}

impl FileNamePatterns {
    pub(super) fn new(requested: &[String]) -> Self {
        Self {
            requested: requested.to_vec(),
            lowercase: requested
                .iter()
                .map(|pattern| pattern.to_lowercase())
                .collect(),
        }
    }

    pub(super) fn keep_order_for_path(&self, path: &str) -> Option<TextFileKeepOrder> {
        let folder_and_name = match path.rmatch_indices('/').nth(1) {
            Some((end, _)) => &path[end + 1..],
            None => path,
        };
        let folder_and_name = folder_and_name.to_lowercase();
        let name = folder_and_name.rsplit('/').next().unwrap_or_default();
        if name == FLAKE_LOCK && !self.lowercase.iter().any(|pattern| pattern == FLAKE_LOCK) {
            return None;
        }
        let mut is_requested = false;
        for pattern in &self.lowercase {
            let candidate = match pattern.contains('/') {
                true => &folder_and_name,
                false => name,
            };
            if !matches_pattern_with_only_star_wildcard(pattern, candidate) {
                continue;
            }
            if !LICENSE_OR_MANIFEST_PATTERNS.contains(&pattern.as_str()) {
                return Some(TextFileKeepOrder::LockFile);
            }
            is_requested = true;
        }
        (is_requested && is_license_or_manifest(path))
            .then_some(TextFileKeepOrder::LicenseOrManifest)
    }

    pub(super) fn complete_patterns(&self) -> Vec<String> {
        read_patterns_to_record(&self.requested)
    }
}

pub(super) fn is_pnpm_file_path(path: &str) -> bool {
    let is_hex = |text: &str, length| {
        text.len() == length && text.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    let mut from_end = path.rsplit('/');
    let name = from_end.next().unwrap_or_default();
    let name = name.strip_suffix("-exec").unwrap_or(name);
    is_hex(name, PNPM_FILE_NAME_LENGTH)
        && from_end.next().is_some_and(|folder| is_hex(folder, 2))
        && from_end.next() == Some("files")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::constants::{BUILT_IN_PATTERNS, BUILT_IN_PATTERNS_MARKER};

    fn patterns(requested: &[&str]) -> FileNamePatterns {
        let requested: Vec<String> = requested.iter().map(|p| (*p).to_owned()).collect();
        FileNamePatterns::new(&requested)
    }

    #[test]
    fn built_in_names_match_without_case() {
        use TextFileKeepOrder::{LicenseOrManifest, LockFile};
        let built_in = patterns(BUILT_IN_PATTERNS);
        for (path, order) in [
            ("Cargo.lock", Some(LockFile)),
            ("a/package-lock.json", Some(LockFile)),
            ("pnpm-lock.yaml", Some(LockFile)),
            ("deps.lock.json", Some(LockFile)),
            ("go.sum", Some(LockFile)),
            ("vendor/modules.txt", Some(LockFile)),
            ("requirements-dev.txt", Some(LockFile)),
            ("license.lock", Some(LockFile)),
            ("Cargo.toml", Some(LicenseOrManifest)),
            ("package.json", Some(LicenseOrManifest)),
            ("pyproject.toml", Some(LicenseOrManifest)),
            ("META.json", Some(LicenseOrManifest)),
            ("share/licence", Some(LicenseOrManifest)),
            ("License-MIT", Some(LicenseOrManifest)),
            ("COPYING.LESSER", Some(LicenseOrManifest)),
            ("NOTICE", Some(LicenseOrManifest)),
            ("UNLICENSE", Some(LicenseOrManifest)),
            ("src/license.rs", None),
            ("app-1.0/LICENSES/GPL-3.0-only.txt", Some(LicenseOrManifest)),
            ("LICENSES/MIT.txt", Some(LicenseOrManifest)),
            ("LICENSES/table.rs", None),
            ("LICENSES/deprecated/MIT.txt", None),
            ("licenses/main.txt", None),
            ("Cargo.lock/readme", None),
            ("flake.lock", None),
        ] {
            assert_eq!(built_in.keep_order_for_path(path), order, "{path}");
        }
    }

    #[test]
    fn the_flake_lock_needs_its_exact_name() {
        let mut with_flake_lock = BUILT_IN_PATTERNS.to_vec();
        with_flake_lock.push("flake.lock");
        let with_flake_lock = patterns(&with_flake_lock);

        assert_eq!(
            with_flake_lock.keep_order_for_path("flake.lock"),
            Some(TextFileKeepOrder::LockFile)
        );
        assert_eq!(
            with_flake_lock.complete_patterns(),
            [BUILT_IN_PATTERNS_MARKER, "flake.lock"]
        );
    }

    #[test]
    fn a_part_of_the_built_in_patterns_gets_no_marker() {
        assert_eq!(
            patterns(&["*.lock", "go.sum"]).complete_patterns(),
            ["*.lock", "go.sum"]
        );
    }
}
