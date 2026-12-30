/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Concurrency policies compare evaluations of a task with the same branch key only. Polls and
//! cron runs of the default branch use the branch name, like pushes to it. Pinned commits, build
//! requests, SSH sessions and input updates get `NO_BRANCH`, which policies skip.

pub const NO_BRANCH: &str = "none";

const BRANCH_REFS: &str = "refs/heads/";
pub const TAG_REFS: &str = "refs/tags/";
pub const MERGE_QUEUE_BRANCH_REFS: &str = "refs/heads/gh-readonly-queue/";

pub fn branch(name: &str) -> String {
    format!("{BRANCH_REFS}{name}")
}

pub fn is_branch(key: &str) -> bool {
    branch_name(key).is_some()
}

pub fn branch_name(key: &str) -> Option<&str> {
    key.strip_prefix(BRANCH_REFS)
}

pub fn tag(name: &str) -> String {
    format!("{TAG_REFS}{name}")
}

pub fn tag_name(key: &str) -> Option<&str> {
    key.strip_prefix(TAG_REFS)
}

pub fn branch_or_tag_name(key: &str) -> Option<&str> {
    branch_name(key).or_else(|| tag_name(key))
}

pub fn pull_request(number: u64) -> String {
    format!("pull/{number}")
}

pub fn pull_request_number(key: &str) -> Option<u64> {
    key.strip_prefix("pull/")?.parse().ok()
}

pub fn is_unmerged_branch(key: &str) -> bool {
    pull_request_number(key).is_some() || key.starts_with(MERGE_QUEUE_BRANCH_REFS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pull_requests_tags_and_branches_of_one_name_get_distinct_keys() {
        let keys = [
            pull_request(1),
            pull_request(2),
            branch("1"),
            tag("1"),
            NO_BRANCH.to_owned(),
        ];
        let distinct: std::collections::HashSet<_> = keys.iter().collect();
        assert_eq!(distinct.len(), keys.len(), "{keys:?}");
    }

    #[test]
    fn only_branches_and_tags_have_a_name() {
        assert_eq!(branch_or_tag_name(&branch("release/2")), Some("release/2"));
        assert_eq!(branch_or_tag_name(&tag("v2")), Some("v2"));
        assert_eq!(branch_or_tag_name(&pull_request(1)), None);
        assert_eq!(branch_or_tag_name(NO_BRANCH), None);
    }

    #[test]
    fn only_a_pull_request_key_names_a_pull_request() {
        assert_eq!(pull_request_number(&pull_request(42)), Some(42));
        assert_eq!(pull_request_number(&branch("pull/42")), None);
        assert_eq!(pull_request_number(NO_BRANCH), None);
    }
}
