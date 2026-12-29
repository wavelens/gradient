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
    last_target_build_passed_recently, load_learning_rows_with_paths, load_target_learning,
    pull_requests_may_skip_attributes, repository_key_with_flake_dir,
};
use gradient_types::wildcard::Wildcard;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DbErr};
use std::time::Duration;
use tracing::warn;

pub async fn skipped_attributes_for_pull_request<C: ConnectionTrait>(
    db: &C,
    sources: &DbContext,
    task: &MTask,
    base_branch_name: &str,
    head: &[u8],
    head_repository: Option<&str>,
    budget: Duration,
) -> Vec<String> {
    let skipped = async {
        let learnings = load_skippable_attribute_results(db, task, base_branch_name).await?;
        if learnings.is_empty() {
            return Ok(Vec::new());
        }
        let comparison = PathFilterCommitComparison {
            base: &PathFilterBaseCommit::TargetBranchTip(base_branch_name.to_owned()),
            head,
            head_repository,
        };
        let Some(changed) = changed_paths_with_timeout(db, sources, task, comparison, budget).await
        else {
            return Ok(Vec::new());
        };
        let learned = load_learning_rows_with_paths(db, learnings).await?;
        Ok::<_, DbErr>(
            learned
                .into_iter()
                .filter(|attribute| {
                    attribute
                        .paths
                        .all_changed_files_have_enough_builds_or_ignore_rule(&changed)
                })
                .map(|attribute| attribute.learning.attribute)
                .collect(),
        )
    };
    skipped.await.unwrap_or_else(|error| {
        warn!(%error, task_id = %task.id, "Failed to load the learned build results. Evaluations build every attribute.");
        Vec::new()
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
    let (Ok(may_skip), Ok(evaluated), Some(repository_key)) = (
        task.may_skip_attributes.join(",").parse::<Wildcard>(),
        task.wildcard.parse::<Wildcard>(),
        repository_key_with_flake_dir(&task.repository),
    ) else {
        return Ok(Vec::new());
    };
    let branch = branch_key::branch(base_branch_name);
    let mut learnings =
        load_target_learning(db, task.project, &repository_key, Some(&branch)).await?;
    learnings.retain(|learning| {
        may_skip.matches(&learning.attribute)
            && evaluated.matches(&learning.attribute)
            && last_target_build_passed_recently(learning, now())
    });
    Ok(learnings)
}
