/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::{AttributeBuildLearningId, MAttributePathResult, PathChangeRule};
use chrono::NaiveDateTime;
use std::collections::{BTreeMap, BTreeSet};

const REQUIRED_SUCCESSFUL_PATH_CHANGE_BUILDS: i32 = 30;
const MAX_REQUIRED_SUCCESSFUL_BUILDS: i32 = 240;
const MAX_PATHS_WITH_FAILURE_COUNTS: usize = 20;
pub const MAX_PATH_ROWS_PER_ATTRIBUTE: usize = 10_000;
const ALWAYS_BUILD_FILES: [&str; 2] = ["flake.nix", "flake.lock"];

pub fn successful_builds_before_skip(path: &str, path_build_break_count: i32) -> Option<i32> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if ALWAYS_BUILD_FILES.contains(&name) {
        return None;
    }
    let builds = 2_i32
        .checked_pow(path_build_break_count.max(0).unsigned_abs())
        .and_then(|factor| factor.checked_mul(REQUIRED_SUCCESSFUL_PATH_CHANGE_BUILDS))
        .map_or(MAX_REQUIRED_SUCCESSFUL_BUILDS, |builds| {
            builds.min(MAX_REQUIRED_SUCCESSFUL_BUILDS)
        });
    Some(builds)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AttributePathResults {
    attribute_build_learning: AttributeBuildLearningId,
    rows: BTreeMap<String, MAttributePathResult>,
}

impl AttributePathResults {
    pub fn new(
        attribute_build_learning: AttributeBuildLearningId,
        rows: impl IntoIterator<Item = MAttributePathResult>,
    ) -> Self {
        Self {
            attribute_build_learning,
            rows: rows
                .into_iter()
                .map(|row| (row.path.clone(), row))
                .collect(),
        }
    }

    pub fn rows(&self) -> impl Iterator<Item = &MAttributePathResult> {
        self.rows.values()
    }

    pub fn keep_person_set_rules(&self) -> Self {
        Self::new(
            self.attribute_build_learning,
            self.rows()
                .filter(|row| row.rule != PathChangeRule::DecideFromLearnedResults)
                .cloned(),
        )
    }

    pub fn row_count_path_for_file<'a>(&self, file: &'a str) -> &'a str {
        ancestor_dirs(file)
            .find(|directory| {
                !self
                    .rows
                    .get(*directory)
                    .is_some_and(|row| row.count_children_separately)
            })
            .unwrap_or(file)
    }

    pub fn all_changed_files_have_enough_builds_or_ignore_rule(
        &self,
        changed_files: &[String],
    ) -> bool {
        !changed_files.is_empty()
            && changed_files
                .iter()
                .all(|file| self.changed_file_allows_skip(file))
    }

    pub fn new_and_changed_rows(&self, changed_files: &[String]) -> Vec<MAttributePathResult> {
        let mut free_rows = self.remaining_path_rows();
        self.group_files_by_count_path(changed_files)
            .into_keys()
            .filter_map(|path| {
                let mut row = match self.rows.get(path) {
                    Some(row) => row.clone(),
                    None => {
                        free_rows = free_rows.checked_sub(1)?;
                        self.new_row(path)
                    }
                };
                row.successful_changes_since_failure =
                    row.successful_changes_since_failure.saturating_add(1);
                Some(row)
            })
            .collect()
    }

    pub fn changed_rows_after_build_failure(
        &self,
        changed_files: &[String],
        now: NaiveDateTime,
    ) -> Vec<MAttributePathResult> {
        let mut files_by_path = self.group_files_by_count_path(changed_files);
        if !self.all_changed_files_have_enough_builds_or_ignore_rule(changed_files) {
            files_by_path
                .retain(|_, files| !files.iter().all(|file| self.changed_file_allows_skip(file)));
        }
        let cause_is_vague = files_by_path.len() > MAX_PATHS_WITH_FAILURE_COUNTS;
        let mut free_rows = self.remaining_path_rows();
        let mut changed = Vec::new();

        for (path, files) in files_by_path {
            let Some(row) = self
                .rows
                .get(path)
                .filter(|row| row.successful_changes_since_failure > 0)
            else {
                continue;
            };
            let mut row = MAttributePathResult {
                successful_changes_since_failure: 0,
                ..row.clone()
            };
            if cause_is_vague {
                changed.push(row);
                continue;
            }

            row.path_build_break_count = row.path_build_break_count.saturating_add(1);
            row.last_build_failure_time = Some(now);
            let children: BTreeSet<&str> = files
                .iter()
                .filter_map(|file| direct_child_path(path, file))
                .collect();
            if !children.is_empty() && children.len() <= free_rows {
                free_rows -= children.len();
                row.count_children_separately = true;
                changed.extend(children.into_iter().map(|child| {
                    MAttributePathResult {
                        successful_changes_since_failure: 0,
                        path_build_break_count: row.path_build_break_count,
                        last_build_failure_time: Some(now),
                        ..self
                            .rows
                            .get(child)
                            .cloned()
                            .unwrap_or_else(|| self.new_row(child))
                    }
                }));
            }
            changed.push(row);
        }

        changed
    }

    pub fn all_rows_with_successful_builds_cleared(&self) -> Vec<MAttributePathResult> {
        self.rows()
            .filter(|row| row.successful_changes_since_failure > 0)
            .map(|row| MAttributePathResult {
                successful_changes_since_failure: 0,
                ..row.clone()
            })
            .collect()
    }

    pub fn changed_file_allows_skip(&self, file: &str) -> bool {
        match self.find_deepest_rule(file) {
            PathChangeRule::IgnorePathChanges => true,
            PathChangeRule::AlwaysBuildAttributeOnPathChange => false,
            PathChangeRule::DecideFromLearnedResults => self
                .rows
                .get(self.row_count_path_for_file(file))
                .is_some_and(|row| {
                    successful_builds_before_skip(file, row.path_build_break_count)
                        .is_some_and(|builds| row.successful_changes_since_failure >= builds)
                }),
        }
    }

    fn find_deepest_rule(&self, file: &str) -> PathChangeRule {
        std::iter::once(file)
            .chain(ancestor_dirs(file).collect::<Vec<_>>().into_iter().rev())
            .filter_map(|path| self.rows.get(path))
            .map(|row| row.rule)
            .find(|rule| *rule != PathChangeRule::DecideFromLearnedResults)
            .unwrap_or_default()
    }

    fn group_files_by_count_path<'a>(
        &self,
        changed_files: &'a [String],
    ) -> BTreeMap<&'a str, Vec<&'a str>> {
        let mut files_by_path: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for file in changed_files {
            files_by_path
                .entry(self.row_count_path_for_file(file))
                .or_default()
                .push(file);
        }
        files_by_path
    }

    fn remaining_path_rows(&self) -> usize {
        MAX_PATH_ROWS_PER_ATTRIBUTE.saturating_sub(self.rows.len())
    }

    fn new_row(&self, path: &str) -> MAttributePathResult {
        MAttributePathResult {
            attribute_build_learning: self.attribute_build_learning,
            path: path.to_owned(),
            ..Default::default()
        }
    }
}

fn ancestor_dirs(file: &str) -> impl Iterator<Item = &str> {
    file.match_indices('/').map(|(end, _)| &file[..end])
}

fn direct_child_path<'a>(directory: &str, file: &'a str) -> Option<&'a str> {
    let below = file.strip_prefix(directory)?.strip_prefix('/')?;
    let child_length = below.find('/').unwrap_or(below.len());
    Some(&file[..directory.len() + 1 + child_length])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    fn row(path: &str, successes: i32, failures: i32) -> MAttributePathResult {
        MAttributePathResult {
            path: path.to_owned(),
            successful_changes_since_failure: successes,
            path_build_break_count: failures,
            ..Default::default()
        }
    }

    fn separate_children(path: &str) -> MAttributePathResult {
        MAttributePathResult {
            count_children_separately: true,
            ..row(path, 0, 1)
        }
    }

    fn with_rule(path: &str, rule: PathChangeRule) -> MAttributePathResult {
        MAttributePathResult {
            rule,
            ..row(path, 0, 0)
        }
    }

    fn results(rows: Vec<MAttributePathResult>) -> AttributePathResults {
        AttributePathResults::new(AttributeBuildLearningId::nil(), rows)
    }

    fn after(
        results: &AttributePathResults,
        changed: Vec<MAttributePathResult>,
    ) -> AttributePathResults {
        AttributePathResults::new(
            AttributeBuildLearningId::nil(),
            results.rows().cloned().chain(changed),
        )
    }

    fn may_skip(results: &AttributePathResults, changed: &[&str]) -> bool {
        results.all_changed_files_have_enough_builds_or_ignore_rule(&files(changed))
    }

    #[test]
    fn required_builds_double_per_failure_up_to_a_limit() {
        assert_eq!(
            [0, 1, 2, 3, 4, 40, i32::MAX]
                .map(|failures| successful_builds_before_skip("docs", failures)),
            [30, 60, 120, 240, 240, 240, 240].map(Some)
        );
        assert_eq!(successful_builds_before_skip("nix/flake.lock", 0), None);
    }

    #[test]
    fn a_file_counts_for_the_first_directory_without_separate_children() {
        let results = results(vec![
            separate_children("backend"),
            separate_children("backend/web"),
        ]);
        assert_eq!(results.row_count_path_for_file("docs/src/a.md"), "docs");
        assert_eq!(
            results.row_count_path_for_file("backend/ci/a.rs"),
            "backend/ci"
        );
        assert_eq!(
            results.row_count_path_for_file("backend/web/a.rs"),
            "backend/web/a.rs"
        );
        assert_eq!(results.row_count_path_for_file("README.md"), "README.md");
    }

    #[test]
    fn a_skip_needs_enough_builds_for_every_changed_file() {
        let results = results(vec![row("docs", 30, 0), row("frontend", 30, 1)]);
        assert!(may_skip(&results, &["docs/a.md", "docs/b/c.md"]));
        assert!(!may_skip(&results, &["docs/a.md", "frontend/a.ts"]));
        assert!(!may_skip(&results, &["docs/a.md", "unknown/a"]));
        assert!(!may_skip(&results, &[]));
    }

    #[test]
    fn flake_files_build_unless_a_user_ignores_them() {
        let learned = results(vec![row("flake.lock", 500, 0), row("nix", 500, 0)]);
        assert!(!may_skip(&learned, &["flake.lock"]));
        assert!(!may_skip(&learned, &["nix/flake.nix"]));

        let ignored = results(vec![with_rule(
            "flake.lock",
            PathChangeRule::IgnorePathChanges,
        )]);
        assert!(may_skip(&ignored, &["flake.lock"]));
    }

    #[test]
    fn the_deepest_user_rule_wins_over_learned_results() {
        let results = results(vec![
            row("docs", 500, 0),
            with_rule(
                "docs/examples",
                PathChangeRule::AlwaysBuildAttributeOnPathChange,
            ),
            with_rule("docs/examples/images", PathChangeRule::IgnorePathChanges),
        ]);
        assert!(may_skip(&results, &["docs/a.md"]));
        assert!(!may_skip(&results, &["docs/examples/a.nix"]));
        assert!(may_skip(&results, &["docs/examples/images/a.png"]));
    }

    #[test]
    fn only_rules_set_by_a_person_can_allow_a_skip_without_learned_results() {
        let results = results(vec![
            row("docs", 500, 0),
            with_rule("frontend", PathChangeRule::IgnorePathChanges),
            with_rule(
                "frontend/src",
                PathChangeRule::AlwaysBuildAttributeOnPathChange,
            ),
        ])
        .keep_person_set_rules();
        assert!(may_skip(&results, &["frontend/a.ts"]));
        assert!(!may_skip(&results, &["docs/a.md"]));
        assert!(!may_skip(&results, &["frontend/a.ts", "docs/a.md"]));
        assert!(!may_skip(&results, &["frontend/src/a.ts"]));
    }

    #[test]
    fn a_successful_build_counts_once_per_path() {
        let results = results(vec![row("docs", 3, 1)]);
        let changed = results.new_and_changed_rows(&files(&["docs/a", "docs/b", "web/a"]));
        assert_eq!(changed, vec![row("docs", 4, 1), row("web", 1, 0)]);
    }

    #[test]
    fn a_failure_narrows_the_directory_down_to_its_changed_children() {
        let now = NaiveDateTime::default();
        let results = results(vec![row("backend", 12, 0), row("docs", 5, 0)]);
        let changed = files(&["backend/ci/a.rs", "backend/ci/b.rs", "backend/Cargo.toml"]);
        let failed = after(
            &results,
            results.changed_rows_after_build_failure(&changed, now),
        );

        let summary: Vec<_> = failed
            .rows()
            .map(|row| {
                (
                    row.path.as_str(),
                    row.successful_changes_since_failure,
                    row.path_build_break_count,
                    row.count_children_separately,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("backend", 0, 1, true),
                ("backend/Cargo.toml", 0, 1, false),
                ("backend/ci", 0, 1, false),
                ("docs", 5, 0, false),
            ]
        );
        assert_eq!(
            failed.changed_rows_after_build_failure(&changed, now),
            vec![]
        );
    }

    #[test]
    fn a_failure_after_many_changed_paths_only_resets_the_successes() {
        let paths: Vec<String> = (0..=MAX_PATHS_WITH_FAILURE_COUNTS)
            .map(|number| format!("dir{number}"))
            .collect();
        let results = results(paths.iter().map(|path| row(path, 9, 0)).collect());
        let changed: Vec<String> = paths.iter().map(|path| format!("{path}/a")).collect();

        let failed = results.changed_rows_after_build_failure(&changed, NaiveDateTime::default());
        assert_eq!(failed.len(), paths.len());
        assert!(
            failed
                .iter()
                .all(|changed| *changed == row(&changed.path, 0, 0))
        );
    }

    #[test]
    fn a_failure_counts_against_trusted_paths_only_without_another_suspect() {
        let results = results(vec![
            row("docs", 30, 0),
            row("web", 30, 0),
            row("backend", 4, 0),
        ]);
        let failed_paths = |changed: &[&str]| -> Vec<String> {
            results
                .changed_rows_after_build_failure(&files(changed), NaiveDateTime::default())
                .into_iter()
                .filter(|row| row.count_children_separately)
                .map(|row| row.path)
                .collect()
        };
        assert_eq!(failed_paths(&["docs/a", "backend/a"]), ["backend"]);
        assert_eq!(failed_paths(&["docs/a", "unknown/a"]), Vec::<String>::new());
        assert_eq!(failed_paths(&["docs/a", "web/a"]), ["docs", "web"]);
    }

    #[test]
    fn a_failure_with_unknown_changed_files_resets_the_successes_of_all_paths() {
        let results = results(vec![
            row("docs", 40, 1),
            separate_children("web"),
            MAttributePathResult {
                successful_changes_since_failure: 5,
                ..with_rule("web/a", PathChangeRule::IgnorePathChanges)
            },
        ]);

        assert_eq!(
            results.all_rows_with_successful_builds_cleared(),
            [
                row("docs", 0, 1),
                with_rule("web/a", PathChangeRule::IgnorePathChanges)
            ]
        );
    }

    #[test]
    fn a_failure_keeps_the_user_rule() {
        let rule = PathChangeRule::AlwaysBuildAttributeOnPathChange;
        let results = results(vec![row("web", 1, 0), with_rule("web/a", rule)]);
        let changed =
            results.changed_rows_after_build_failure(&files(&["web/a"]), NaiveDateTime::default());
        let child = changed.iter().find(|row| row.path == "web/a").unwrap();
        assert_eq!(child.rule, rule);
        assert_eq!(child.path_build_break_count, 1);
    }

    #[test]
    fn the_row_limit_leaves_additional_paths_without_results() {
        let rows = (0..MAX_PATH_ROWS_PER_ATTRIBUTE).map(|number| row(&format!("{number}"), 1, 0));
        let results = results(rows.collect());
        assert_eq!(results.new_and_changed_rows(&files(&["docs/a"])), vec![]);

        let failed =
            results.changed_rows_after_build_failure(&files(&["1/a"]), NaiveDateTime::default());
        assert_eq!(failed.len(), 1);
        assert!(!failed[0].count_children_separately);
    }
}
