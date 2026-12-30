// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    CreateTriggerRequest, CreatedEntityResponse, DeletedResponse, DuplicateTaskRequest,
    EvaluationSummary, FireOutcome, MakeTaskRequest, Paginated, PaginatedEntryPoints,
    PatchTaskRequest, TaskChannelResponse, TaskDetailsResponse, TaskResponse,
    TransferOwnershipRequest, TransferSkipped, TriggerConfig, TriggerOut, UpdateTriggerRequest,
};
use crate::{Client, ConnectorError, http};
use reqwest::Method;

pub struct TasksApi<'a>(pub(crate) &'a Client);

impl TasksApi<'_> {
    pub async fn list(&self, project: &str) -> Result<Paginated<TaskResponse>, ConnectorError> {
        let (items, total) = self
            .0
            .fetch_all_pages_and_total_count(&["tasks", project])
            .await?;
        Ok(Paginated {
            per_page: u64::try_from(items.len()).unwrap_or(u64::MAX),
            page: 1,
            total,
            items,
        })
    }

    pub async fn get(&self, project: &str, proj: &str) -> Result<TaskResponse, ConnectorError> {
        let req = self.0.request(Method::GET, &["tasks", project, proj])?;
        http::decode(req.send().await?).await
    }

    pub async fn create(
        &self,
        project: &str,
        body: MakeTaskRequest,
    ) -> Result<CreatedEntityResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::PUT, &["tasks", project])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn duplicate_task(
        &self,
        project: &str,
        task: &str,
        body: &DuplicateTaskRequest,
    ) -> Result<CreatedEntityResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["tasks", project, task, "duplicate"])?
            .json(body);
        http::decode(req.send().await?).await
    }

    pub async fn get_webhook_trigger_suggestions_for_repository(
        &self,
        project: &str,
        repository: &str,
    ) -> Result<Vec<TriggerConfig>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "trigger-suggestions"])?
            .query(&[("repository", repository)]);
        http::decode(req.send().await?).await
    }

    pub async fn update(
        &self,
        project: &str,
        proj: &str,
        body: PatchTaskRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::PATCH, &["tasks", project, proj])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn delete(
        &self,
        project: &str,
        proj: &str,
        delete_published_sboms: Option<u64>,
    ) -> Result<String, ConnectorError> {
        let mut req = self.0.request(Method::DELETE, &["tasks", project, proj])?;
        if let Some(count) = delete_published_sboms {
            req = req.query(&[("delete_published_sboms", count)]);
        }
        http::decode(req.send().await?).await
    }

    pub async fn details(
        &self,
        project: &str,
        proj: &str,
    ) -> Result<TaskDetailsResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["tasks", project, proj, "details"])?;
        http::decode(req.send().await?).await
    }

    pub async fn channel(
        &self,
        project: &str,
        task: &str,
    ) -> Result<TaskChannelResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["tasks", project, task, "channel"])?;
        http::decode(req.send().await?).await
    }

    pub async fn entry_points(
        &self,
        project: &str,
        proj: &str,
        evaluation_id: Option<&str>,
        limit: Option<u64>,
        offset: Option<u64>,
    ) -> Result<PaginatedEntryPoints, ConnectorError> {
        let query: Vec<(&str, String)> = [
            ("evaluation_id", evaluation_id.map(str::to_owned)),
            ("limit", limit.map(|limit| limit.to_string())),
            ("offset", offset.map(|offset| offset.to_string())),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some((name, value?)))
        .collect();
        let req = self
            .0
            .request(Method::GET, &["tasks", project, proj, "entry-points"])?
            .query(&query);
        http::decode(req.send().await?).await
    }

    pub async fn evaluate(
        &self,
        project: &str,
        proj: &str,
        commit: Option<&str>,
    ) -> Result<CreatedEntityResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["tasks", project, proj, "evaluate"])?;
        let req = match commit {
            Some(commit) => req.json(&serde_json::json!({ "commit": commit })),
            None => req,
        };
        http::decode(req.send().await?).await
    }

    pub async fn evaluations(
        &self,
        project: &str,
        proj: &str,
    ) -> Result<Vec<EvaluationSummary>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["tasks", project, proj, "evaluations"])?;
        http::decode(req.send().await?).await
    }

    pub async fn list_task_evaluations_at_commit(
        &self,
        project: &str,
        task: &str,
        commit: &str,
    ) -> Result<Vec<EvaluationSummary>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["tasks", project, task, "evaluations"])?
            .query(&[("commit", commit)]);
        http::decode(req.send().await?).await
    }

    pub async fn list_release_ready_task_evaluations_at_commit(
        &self,
        project: &str,
        task: &str,
        commit: &str,
    ) -> Result<Vec<EvaluationSummary>, ConnectorError> {
        const MAX_COMMIT_EVALUATIONS: &str = "100";

        let req = self
            .0
            .request(Method::GET, &["tasks", project, task, "evaluations"])?
            .query(&[
                ("commit", commit),
                ("release_ready", "true"),
                ("limit", MAX_COMMIT_EVALUATIONS),
            ]);
        http::decode(req.send().await?).await
    }

    pub async fn triggers(
        &self,
        project: &str,
        proj: &str,
    ) -> Result<Vec<TriggerOut>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["tasks", project, proj, "triggers"])?;
        http::decode(req.send().await?).await
    }

    pub async fn create_trigger(
        &self,
        project: &str,
        proj: &str,
        body: CreateTriggerRequest,
    ) -> Result<TriggerOut, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["tasks", project, proj, "triggers"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn get_trigger(
        &self,
        project: &str,
        proj: &str,
        id: &str,
    ) -> Result<TriggerOut, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["tasks", project, proj, "triggers", id])?;
        http::decode(req.send().await?).await
    }

    pub async fn update_trigger(
        &self,
        project: &str,
        proj: &str,
        id: &str,
        body: UpdateTriggerRequest,
    ) -> Result<TriggerOut, ConnectorError> {
        let req = self
            .0
            .request(Method::PATCH, &["tasks", project, proj, "triggers", id])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn delete_trigger(
        &self,
        project: &str,
        proj: &str,
        id: &str,
    ) -> Result<DeletedResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["tasks", project, proj, "triggers", id])?;
        http::decode(req.send().await?).await
    }

    pub async fn move_task_to_project(
        &self,
        project: &str,
        proj: &str,
        target_project: &str,
    ) -> Result<TransferSkipped, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["tasks", project, proj, "transfer"])?
            .json(&TransferOwnershipRequest {
                project: target_project.to_owned(),
            });
        http::decode(req.send().await?).await
    }

    pub async fn set_default_trigger(
        &self,
        project: &str,
        proj: &str,
        id: &str,
    ) -> Result<TriggerOut, ConnectorError> {
        let req = self.0.request(
            Method::POST,
            &["tasks", project, proj, "triggers", id, "default"],
        )?;
        http::decode(req.send().await?).await
    }

    pub async fn replace_trigger_secret(
        &self,
        project: &str,
        proj: &str,
        id: &str,
    ) -> Result<TriggerOut, ConnectorError> {
        let req = self.0.request(
            Method::POST,
            &["tasks", project, proj, "triggers", id, "secret"],
        )?;
        http::decode(req.send().await?).await
    }

    pub async fn test_trigger(
        &self,
        project: &str,
        proj: &str,
        id: &str,
    ) -> Result<FireOutcome, ConnectorError> {
        let req = self.0.request(
            Method::POST,
            &["tasks", project, proj, "triggers", id, "test"],
        )?;
        http::decode(req.send().await?).await
    }
}
