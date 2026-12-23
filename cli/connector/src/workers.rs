// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    PatchWorkerRequest, ProjectWorkerEntry, RegisterWorkerRequest, WorkerMetricsResponse,
    WorkerRegistrationResponse, WorkerTestResponse,
};
use crate::{Client, ConnectorError, http};
use reqwest::Method;

pub struct WorkersApi<'a>(pub(crate) &'a Client);

impl WorkersApi<'_> {
    pub async fn list(&self, project: &str) -> Result<Vec<ProjectWorkerEntry>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "workers"])?;
        http::decode(req.send().await?).await
    }

    pub async fn create(
        &self,
        project: &str,
        body: RegisterWorkerRequest,
    ) -> Result<WorkerRegistrationResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["projects", project, "workers"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn update(
        &self,
        project: &str,
        worker_id: &str,
        body: PatchWorkerRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::PATCH, &["projects", project, "workers", worker_id])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn get_worker_metrics(
        &self,
        project: &str,
        worker_id: &str,
    ) -> Result<WorkerMetricsResponse, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::GET,
                &["projects", project, "workers", worker_id, "metrics"],
                None::<&()>,
            )
            .await
    }

    pub async fn test_worker_connection_and_authorization(
        &self,
        project: &str,
        worker_id: &str,
    ) -> Result<WorkerTestResponse, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::POST,
                &["projects", project, "workers", worker_id, "test"],
                None::<&()>,
            )
            .await
    }

    pub async fn delete(&self, project: &str, worker_id: &str) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["projects", project, "workers", worker_id])?;
        http::decode(req.send().await?).await
    }
}
