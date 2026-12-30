/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::changed_paths::{
    PathFilterBaseCommit, PathFilterCommitComparison, changed_paths_with_timeout,
};
use gradient_db::DbContext;
use gradient_db::attribute_build_learning::{
    AttributeLearningWithPaths, last_target_build_passed_recently, load_learning_rows_with_paths,
    load_target_learning, pull_requests_may_skip_attributes, repository_key_with_flake_dir,
};
use gradient_db::evaluations::newest_attribute_results::newest_attribute_results;
use gradient_types::path_tracking::skipped_attribute_wildcards;
use gradient_types::wildcard::Wildcard;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DbErr};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};
use tracing::warn;

pub struct PullRequestBranches<'a> {
    pub base_branch_name: &'a str,
    pub pull_request_branch_key: &'a str,
}

pub async fn skipped_attributes_for_pull_request<C: ConnectionTrait>(
    db: &C,
    sources: &DbContext,
    task: &MTask,
    branches: PullRequestBranches<'_>,
    head: &[u8],
    head_repository: Option<&str>,
    budget: Duration,
) -> Vec<String> {
    let deadline = Instant::now() + budget;
    let changed_since = async |base: PathFilterBaseCommit| {
        let comparison = PathFilterCommitComparison {
            base: &base,
            head,
            head_repository,
        };
        let budget = deadline.saturating_duration_since(Instant::now());
        changed_paths_with_timeout(db, sources, task, comparison, budget).await
    };
    let skipped = async {
        let learnings =
            load_skippable_attribute_results(db, task, branches.base_branch_name).await?;
        if learnings.is_empty() {
            return Ok(Vec::new());
        }
        let mut learned = load_learning_rows_with_paths(db, learnings).await?;
        let auto_learned = task.auto_learn_wildcards.join(",").parse::<Wildcard>().ok();
        for AttributeLearningWithPaths { learning, paths } in &mut learned {
            let learned_paths = std::mem::take(paths);
            let uses_learned_paths = auto_learned
                .as_ref()
                .is_some_and(|wildcard| wildcard.matches(&learning.attribute));
            *paths = if uses_learned_paths {
                learned_paths
            } else {
                learned_paths.keep_always_build_rules()
            }
            .apply_config_rules_to_attribute(&learning.attribute, &task.skip_path_rules.0);
        }
        let attributes = learned
            .iter()
            .map(|attribute| attribute.learning.attribute.clone())
            .collect();
        let pull_request_results =
            newest_attribute_results(db, task, branches.pull_request_branch_key, attributes)
                .await?;
        let mut passed_attributes_by_commit: BTreeMap<&[u8], Vec<&AttributeLearningWithPaths>> =
            BTreeMap::new();
        for attribute in &learned {
            let pull_request_commit = match pull_request_results.get(&attribute.learning.attribute)
            {
                Some(None) => continue,
                Some(commit) => commit.as_ref(),
                None => None,
            };
            let target_commit = attribute.learning.latest_build_commit_hash.as_ref();
            for commit in target_commit.into_iter().chain(pull_request_commit) {
                passed_attributes_by_commit
                    .entry(commit)
                    .or_default()
                    .push(attribute);
            }
        }
        let mut passed_attributes: Vec<_> = passed_attributes_by_commit.into_iter().collect();
        passed_attributes.sort_by_key(|(_, attributes)| Reverse(attributes.len()));

        let mut skipped = BTreeSet::new();
        for (commit, mut attributes) in passed_attributes {
            attributes.retain(|attribute| !skipped.contains(&attribute.learning.attribute));
            if attributes.is_empty() {
                continue;
            }
            let changed =
                changed_since(PathFilterBaseCommit::CommitHashBytes(commit.to_vec())).await;
            skipped.extend(
                attributes
                    .into_iter()
                    .filter(|attribute| can_skip_attribute(attribute, changed.as_deref()))
                    .map(|attribute| attribute.learning.attribute.clone()),
            );
        }
        Ok::<_, DbErr>(skipped.into_iter().collect())
    };
    skipped.await.unwrap_or_else(|error| {
        warn!(%error, task_id = %task.id, "Failed to load the learned build results. Evaluations build every attribute.");
        Vec::new()
    })
}

fn can_skip_attribute(
    attribute: &AttributeLearningWithPaths,
    changed_files: Option<&[String]>,
) -> bool {
    changed_files.is_some_and(|changed| {
        changed.is_empty()
            || attribute
                .paths
                .all_changed_files_have_enough_builds_or_ignore_rule(changed)
    })
}

async fn load_skippable_attribute_results<C: ConnectionTrait>(
    db: &C,
    task: &MTask,
    base_branch_name: &str,
) -> Result<Vec<MAttributeBuildLearning>, DbErr> {
    if !pull_requests_may_skip_attributes(db, task).await? {
        return Ok(Vec::new());
    }
    let (Ok(evaluated), Some(repository_key)) = (
        task.wildcard.parse::<Wildcard>(),
        repository_key_with_flake_dir(&task.repository),
    ) else {
        return Ok(Vec::new());
    };
    let may_skip = skipped_attribute_wildcards(&task.auto_learn_wildcards, &task.skip_path_rules.0);
    let branch = branch_key::branch(base_branch_name);
    let mut learnings =
        load_target_learning(db, task.project, &repository_key, Some(&branch)).await?;
    learnings.retain(|learning| {
        may_skip
            .iter()
            .any(|wildcard| wildcard.matches(&learning.attribute))
            && evaluated.matches(&learning.attribute)
            && last_target_build_passed_recently(learning, now())
    });
    Ok(learnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unchanged_source_tree_can_skip_an_attribute_and_an_unknown_one_cannot() {
        let attribute = AttributeLearningWithPaths {
            learning: MAttributeBuildLearning::default(),
            paths: gradient_types::path_tracking::AttributePathResults::new(
                AttributeBuildLearningId::now_v7(),
                [],
            ),
        };
        assert!(can_skip_attribute(&attribute, Some(&[])));
        assert!(!can_skip_attribute(&attribute, None));
        assert!(!can_skip_attribute(
            &attribute,
            Some(&["src/main.rs".into()])
        ));
    }
}
