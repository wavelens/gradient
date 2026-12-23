// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    CreateFlakeInputOverrideRequest, DeletedResponse, FlakeInputOverrideOut,
    UpdateFlakeInputOverrideRequest,
};
use crate::{Client, ConnectorError, http};
use reqwest::{Method, RequestBuilder};

pub struct TaskFlakeInputOverridesApi<'a>(pub(crate) &'a Client);

impl TaskFlakeInputOverridesApi<'_> {
    fn request(
        &self,
        method: Method,
        project: &str,
        task: &str,
        path_segments: &[&str],
    ) -> Result<RequestBuilder, ConnectorError> {
        self.0.request(
            method,
            &[&["tasks", project, task, "flake-inputs"], path_segments].concat(),
        )
    }

    pub async fn list(
        &self,
        project: &str,
        task: &str,
    ) -> Result<Vec<FlakeInputOverrideOut>, ConnectorError> {
        let req = self.request(Method::GET, project, task, &[])?;
        http::decode(req.send().await?).await
    }

    pub async fn create(
        &self,
        project: &str,
        task: &str,
        body: &CreateFlakeInputOverrideRequest,
    ) -> Result<FlakeInputOverrideOut, ConnectorError> {
        let req = self.request(Method::POST, project, task, &[])?.json(body);
        http::decode(req.send().await?).await
    }

    pub async fn get(
        &self,
        project: &str,
        task: &str,
        id: &str,
    ) -> Result<FlakeInputOverrideOut, ConnectorError> {
        let req = self.request(Method::GET, project, task, &[id])?;
        http::decode(req.send().await?).await
    }

    pub async fn update(
        &self,
        project: &str,
        task: &str,
        id: &str,
        input_name: Option<&str>,
        url: Option<Option<&str>>,
    ) -> Result<FlakeInputOverrideOut, ConnectorError> {
        let body = UpdateFlakeInputOverrideRequest {
            input_name: input_name.map(str::to_owned),
            url: url.map(|url| url.map(str::to_owned)),
        };
        let req = self
            .request(Method::PATCH, project, task, &[id])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn delete(
        &self,
        project: &str,
        task: &str,
        id: &str,
    ) -> Result<DeletedResponse, ConnectorError> {
        let req = self.request(Method::DELETE, project, task, &[id])?;
        http::decode(req.send().await?).await
    }
}
