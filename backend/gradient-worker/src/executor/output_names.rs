/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

pub(super) const MAX_PATH_BYTES: usize = 2000;

pub(super) fn decode_file_name(name: &[u8]) -> String {
    String::from_utf8_lossy(name).replace('\0', "\u{fffd}")
}

pub(super) fn make_paths_unique<'a>(paths: impl IntoIterator<Item = &'a mut String>) {
    let mut paths: Vec<&mut String> = paths.into_iter().collect();
    let mut taken = HashSet::with_capacity(paths.len());
    let mut last_numbers: HashMap<&str, u32> = HashMap::new();
    for path in &paths {
        if !taken.insert(path.as_str()) {
            last_numbers.insert(path, 0);
        }
    }
    let mut suffixes = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let Some(number) = last_numbers.get_mut(path.as_str()) else {
            continue;
        };
        let suffix = loop {
            *number += 1;
            let suffix = format!("~{number}");
            if !taken.contains(format!("{path}{suffix}").as_str()) {
                break suffix;
            }
        };
        suffixes.push((index, suffix));
    }
    for (index, suffix) in suffixes {
        paths[index].reserve_exact(suffix.len());
        paths[index].push_str(&suffix);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique(paths: &[&str]) -> Vec<String> {
        let mut paths: Vec<String> = paths.iter().map(|path| (*path).to_owned()).collect();
        make_paths_unique(paths.iter_mut());
        paths
    }

    #[test]
    fn equal_paths_get_numbers_and_others_stay() {
        assert_eq!(unique(&["a", "b", "a", "a"]), ["a~1", "b", "a~2", "a~3"]);
        assert_eq!(unique(&["a", "b"]), ["a", "b"]);
    }

    #[test]
    fn a_number_that_a_file_already_has_is_not_used_again() {
        assert_eq!(unique(&["a", "a", "a~1"]), ["a~2", "a~3", "a~1"]);
    }

    #[test]
    fn bytes_that_are_not_utf_8_are_replaced() {
        assert_eq!(decode_file_name(b"caf\xe9\0"), "caf\u{fffd}\u{fffd}");
        assert_eq!(decode_file_name("caf\u{e9}".as_bytes()), "caf\u{e9}");
    }
}
