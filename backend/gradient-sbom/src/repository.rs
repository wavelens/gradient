/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

const SHORT_FILE_HASH_BYTES: usize = 8;

pub fn source_matches_repository(source: &[u8], repository: &[u8]) -> bool {
    let repository: HashSet<_> = repository
        .as_chunks::<SHORT_FILE_HASH_BYTES>()
        .0
        .iter()
        .collect();
    let (files, incomplete) = source.as_chunks::<SHORT_FILE_HASH_BYTES>();
    !files.is_empty() && incomplete.is_empty() && files.iter().all(|file| repository.contains(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn short_hashes(files: &[&str]) -> Vec<u8> {
        files
            .iter()
            .flat_map(|name| {
                let mut hash = [0; SHORT_FILE_HASH_BYTES];
                hash[..name.len()].copy_from_slice(name.as_bytes());
                hash
            })
            .collect()
    }

    #[test]
    fn a_source_whose_files_are_all_in_the_repository_is_built_from_it() {
        let repository = short_hashes(&["flake", "lock", "main", "cli"]);
        for (name, files) in [
            ("every file", &["cli", "flake", "lock", "main"][..]),
            ("one file", &["cli"]),
            ("two of four files", &["lock", "main"]),
        ] {
            assert!(
                source_matches_repository(&short_hashes(files), &repository),
                "{name}"
            );
        }
    }

    #[test]
    fn another_source_is_not_built_from_the_repository() {
        let repository = short_hashes(&["flake", "lock", "main", "cli"]);
        for (name, files) in [
            ("no common file", &["openssl", "license"][..]),
            ("one common and one other file", &["flake", "patched"]),
            ("one other file", &["openssl"]),
            ("one changed file", &["flake", "lock", "main2"]),
            ("no file", &[]),
        ] {
            assert!(
                !source_matches_repository(&short_hashes(files), &repository),
                "{name}"
            );
        }
        assert!(!source_matches_repository(b"flake", &repository));
        assert!(!source_matches_repository(&short_hashes(&["flake"]), &[]));
    }
}
