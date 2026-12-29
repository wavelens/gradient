/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::context::{TaskGitContext, save_observed_project_ssh_host_keys};
use super::git_blocking_thread::run_limited_git_network;
use super::git_credentials::GitOperationCredentials;
use super::remote::{BranchHead, fetch_branch_head, fetch_tag_commit};
use crate::SourceError;
use gradient_db::evaluations::branch::newest_on_branch;
use gradient_types::input::vec_to_hex;
use gradient_types::*;
use sea_orm::EntityTrait;
use tracing::{debug, info, instrument};

fn database_error(e: sea_orm::DbErr) -> SourceError {
    SourceError::Database {
        reason: e.to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchCheckOutcome {
    RemoteBranchHeadIsNewestEvaluation,
    RemoteHeadCommitDiffersFromLatestEvaluation,
    AdminForcedEvaluationDue,
}

#[derive(Debug, Clone)]
pub struct TaskUpdateCheck {
    pub outcome: BranchCheckOutcome,
    pub head: BranchHead,
    pub newest_evaluation_commit_hash: Option<Vec<u8>>,
}

impl TaskGitContext<'_> {
    #[instrument(skip_all, fields(task_id = %self.task.id, task_name = %self.task.name))]
    pub(super) async fn check_for_updates(
        &self,
        branch: Option<&str>,
    ) -> Result<TaskUpdateCheck, SourceError> {
        debug!("Checking for updates on task");

        let head = self.remote_head(branch).await?;
        debug!(remote_hash = %vec_to_hex(&head.commit), branch = %head.branch, "Retrieved remote hash");

        let newest = newest_on_branch(&self.ctx.worker_db, self.task.id, &head.branch)
            .await
            .map_err(database_error)?;
        let newest_evaluation_commit_hash = match &newest {
            Some(evaluation) => self.commit_hash(evaluation).await?,
            None => None,
        };
        let head_evaluated = newest_evaluation_commit_hash.as_ref() == Some(&head.commit);

        let outcome = if self.task.force_evaluation {
            info!("Force evaluation enabled, updating task");
            BranchCheckOutcome::AdminForcedEvaluationDue
        } else if head_evaluated {
            debug!("Remote hash matches the newest evaluation of the branch, no update needed");
            BranchCheckOutcome::RemoteBranchHeadIsNewestEvaluation
        } else {
            info!("Remote hash differs from the newest evaluation of the branch, update needed");
            BranchCheckOutcome::RemoteHeadCommitDiffersFromLatestEvaluation
        };

        Ok(TaskUpdateCheck {
            outcome,
            head,
            newest_evaluation_commit_hash,
        })
    }

    pub(super) async fn remote_head(
        &self,
        branch: Option<&str>,
    ) -> Result<BranchHead, SourceError> {
        let branch = branch.map(str::to_owned);
        self.query_remote_and_save_host_keys(move |url, credentials| {
            fetch_branch_head(url, credentials, branch.as_deref())
        })
        .await
    }

    pub(super) async fn remote_tag_commit(&self, tag: &str) -> Result<Vec<u8>, SourceError> {
        let tag = tag.to_owned();
        self.query_remote_and_save_host_keys(move |url, credentials| {
            fetch_tag_commit(url, credentials, &tag)
        })
        .await
    }

    async fn query_remote_and_save_host_keys<T, F>(&self, ask: F) -> Result<T, SourceError>
    where
        T: Send + 'static,
        F: FnOnce(&RepositoryUrl, &GitOperationCredentials) -> Result<T, SourceError>
            + Send
            + 'static,
    {
        let url = self.repository.clone();
        let credentials = self.credentials.clone();

        let answer =
            run_limited_git_network(self.task.project, move || ask(&url, &credentials)).await;
        save_observed_project_ssh_host_keys(
            &self.ctx.worker_db,
            self.task.project,
            self.credentials
                .ssh_git_private_key_and_known_hosts
                .as_ref(),
        )
        .await;
        answer
    }

    async fn commit_hash(&self, evaluation: &MEvaluation) -> Result<Option<Vec<u8>>, SourceError> {
        Ok(ECommit::find_by_id(evaluation.commit)
            .one(&self.ctx.worker_db)
            .await
            .map_err(database_error)?
            .map(|commit| commit.hash))
    }
}
