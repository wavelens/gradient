/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;

const NAR_HASH: &str = "sha256-YWX0RjFUUEPLpV0YAtHc9YNWkcR8Y7RDJ97E5Dmo5gE=";
const STORE_PATH: &str = "/nix/store/i9xppsmz0m46c63yl7i2rhnq3xxkix9i-source";
const COMMIT: &str = "5b11710bb76ad7a97764dc630775a89d34d8c019";

fn address_of(locked: &str) -> Option<String> {
    let lock = format!(
        r#"{{"version": 7, "root": "root", "nodes": {{
            "root": {{"inputs": {{"one": "one"}}}},
            "one": {{"locked": {{"narHash": "{NAR_HASH}", {locked}}}}}
        }}}}"#
    );
    let addresses = read_locked_input_sources(lock.as_bytes());
    assert!(
        addresses.keys().all(|path| path == STORE_PATH),
        "{addresses:?}"
    );
    addresses.into_values().next()
}

#[test]
fn locked_inputs_lead_from_store_path_to_address() {
    for (locked, expected) in [
        (
            format!(r#""type": "github", "owner": "ipetkov", "repo": "crane", "rev": "{COMMIT}""#),
            Some(format!("git+https://github.com/ipetkov/crane@{COMMIT}")),
        ),
        (
            format!(
                r#""type": "github", "host": "git.example.org", "owner": "a", "repo": "b", "rev": "{COMMIT}""#
            ),
            Some(format!("git+https://git.example.org/a/b@{COMMIT}")),
        ),
        (
            format!(r#""type": "gitlab", "owner": "group%2Fteam", "repo": "b", "rev": "{COMMIT}""#),
            Some(format!("git+https://gitlab.com/group/team/b@{COMMIT}")),
        ),
        (
            format!(r#""type": "sourcehut", "owner": "~a", "repo": "b", "rev": "{COMMIT}""#),
            Some(format!("git+https://git.sr.ht/~a/b@{COMMIT}")),
        ),
        (
            format!(
                r#""type": "git", "url": "https://user:secret@example.org/a.git", "rev": "{COMMIT}""#
            ),
            Some(format!("git+https://example.org/a.git@{COMMIT}")),
        ),
        (
            r#""type": "tarball", "url": "https://example.org/a.tar.gz?token=secret""#.to_owned(),
            Some("https://example.org/a.tar.gz".to_owned()),
        ),
        (
            r#""type": "path", "path": "/home/dev/crane""#.to_owned(),
            None,
        ),
        (
            format!(r#""type": "git", "url": "file:///home/dev/crane", "rev": "{COMMIT}""#),
            None,
        ),
        (
            r#""type": "github", "owner": "ipetkov", "repo": "crane""#.to_owned(),
            None,
        ),
        (
            r#""type": "unknown", "url": "https://example.org""#.to_owned(),
            None,
        ),
    ] {
        assert_eq!(address_of(&locked), expected, "{locked}");
    }
}

#[test]
fn a_broken_flake_lock_has_no_addresses() {
    for lock in [
        "",
        "{",
        "[]",
        r#"{"nodes": {"a": {"locked": {"type": "tarball", "url": "https://example.org/a.tar.gz", "narHash": "sha256-x"}}}}"#,
        r#"{"nodes": {"a": {"locked": {"type": "tarball", "url": "https://example.org/a.tar.gz"}}}}"#,
    ] {
        assert!(
            read_locked_input_sources(lock.as_bytes()).is_empty(),
            "{lock}"
        );
    }
}

#[test]
fn the_flake_lock_of_this_repository_has_an_address_for_each_input() {
    let addresses =
        read_locked_input_sources(include_str!("../../../fixtures/flake.lock").as_bytes());
    assert!(addresses.len() >= 4, "{addresses:?}");
    for (path, address) in addresses {
        assert!(path.starts_with("/nix/store/"), "{path}");
        assert!(address.starts_with("git+https://github.com/"), "{address}");
    }
}
