// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{ApiKeyInfo, CreateApiKeyRequest, PatchApiKeyRequest};
use crate::{Client, ConnectorError, http};
use reqwest::{Method, RequestBuilder};
use serde::de::DeserializeOwned;

#[derive(Debug, Clone)]
pub enum ProjectOrCacheOwner {
    Project(String),
    Cache(String),
}

impl ProjectOrCacheOwner {
    fn api_keys_path_prefix(&self) -> Vec<&str> {
        match self {
            Self::Project(project) => {
                vec!["projects", project, "api-keys"]
            }
            Self::Cache(cache) => vec!["caches", cache, "api-keys"],
        }
    }
}

pub struct OwnedApiKeysApi<'a>(pub(crate) &'a Client);

impl OwnedApiKeysApi<'_> {
    fn request(
        &self,
        method: Method,
        owner: &ProjectOrCacheOwner,
        path_segments: &[&str],
    ) -> Result<RequestBuilder, ConnectorError> {
        self.0.request(
            method,
            &[&owner.api_keys_path_prefix(), path_segments].concat(),
        )
    }

    async fn send<T: DeserializeOwned>(req: RequestBuilder) -> Result<T, ConnectorError> {
        http::decode(req.send().await?).await
    }

    pub async fn list(
        &self,
        owner: &ProjectOrCacheOwner,
    ) -> Result<Vec<ApiKeyInfo>, ConnectorError> {
        Self::send(self.request(Method::GET, owner, &[])?).await
    }

    pub async fn create(
        &self,
        owner: &ProjectOrCacheOwner,
        body: CreateApiKeyRequest,
    ) -> Result<String, ConnectorError> {
        Self::send(self.request(Method::POST, owner, &[])?.json(&body)).await
    }

    pub async fn edit(
        &self,
        owner: &ProjectOrCacheOwner,
        api_id: &str,
        body: PatchApiKeyRequest,
    ) -> Result<ApiKeyInfo, ConnectorError> {
        Self::send(self.request(Method::PATCH, owner, &[api_id])?.json(&body)).await
    }

    pub async fn revoke(
        &self,
        owner: &ProjectOrCacheOwner,
        api_id: &str,
    ) -> Result<String, ConnectorError> {
        Self::send(self.request(Method::POST, owner, &[api_id, "revoke"])?).await
    }

    pub async fn regenerate(
        &self,
        owner: &ProjectOrCacheOwner,
        api_id: &str,
    ) -> Result<String, ConnectorError> {
        Self::send(self.request(Method::POST, owner, &[api_id, "regenerate"])?).await
    }

    pub async fn delete(
        &self,
        owner: &ProjectOrCacheOwner,
        api_id: &str,
    ) -> Result<String, ConnectorError> {
        Self::send(self.request(Method::DELETE, owner, &[api_id])?).await
    }
}
