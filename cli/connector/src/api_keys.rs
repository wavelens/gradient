// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{ApiKeyInfo, CreateApiKeyRequest, PatchApiKeyRequest};
use crate::http::encode_url_component;
use crate::{Client, ConnectorError, http};
use reqwest::{Method, RequestBuilder};
use serde::de::DeserializeOwned;

#[derive(Debug, Clone)]
pub enum ProjectOrCacheOwner {
    Project(String),
    Cache(String),
}

impl ProjectOrCacheOwner {
    fn api_keys_path_prefix(&self) -> String {
        match self {
            Self::Project(project) => {
                format!("projects/{}/api-keys", encode_url_component(project))
            }
            Self::Cache(cache) => format!("caches/{}/api-keys", encode_url_component(cache)),
        }
    }
}

pub struct OwnedApiKeysApi<'a>(pub(crate) &'a Client);

impl OwnedApiKeysApi<'_> {
    fn request(
        &self,
        method: Method,
        owner: &ProjectOrCacheOwner,
        suffix: &str,
    ) -> Result<RequestBuilder, ConnectorError> {
        http::request(
            self.0.http(),
            self.0.base_url(),
            self.0.token(),
            method,
            &format!("{}{suffix}", owner.api_keys_path_prefix()),
            true,
        )
    }

    async fn send<T: DeserializeOwned>(req: RequestBuilder) -> Result<T, ConnectorError> {
        http::decode(req.send().await?).await
    }

    fn key_suffix(api_id: &str, action: &str) -> String {
        format!("/{}{action}", encode_url_component(api_id))
    }

    pub async fn list(
        &self,
        owner: &ProjectOrCacheOwner,
    ) -> Result<Vec<ApiKeyInfo>, ConnectorError> {
        Self::send(self.request(Method::GET, owner, "")?).await
    }

    pub async fn create(
        &self,
        owner: &ProjectOrCacheOwner,
        body: CreateApiKeyRequest,
    ) -> Result<String, ConnectorError> {
        Self::send(self.request(Method::POST, owner, "")?.json(&body)).await
    }

    pub async fn edit(
        &self,
        owner: &ProjectOrCacheOwner,
        api_id: &str,
        body: PatchApiKeyRequest,
    ) -> Result<ApiKeyInfo, ConnectorError> {
        Self::send(
            self.request(Method::PATCH, owner, &Self::key_suffix(api_id, ""))?
                .json(&body),
        )
        .await
    }

    pub async fn revoke(
        &self,
        owner: &ProjectOrCacheOwner,
        api_id: &str,
    ) -> Result<String, ConnectorError> {
        Self::send(self.request(Method::POST, owner, &Self::key_suffix(api_id, "/revoke"))?).await
    }

    pub async fn regenerate(
        &self,
        owner: &ProjectOrCacheOwner,
        api_id: &str,
    ) -> Result<String, ConnectorError> {
        Self::send(self.request(
            Method::POST,
            owner,
            &Self::key_suffix(api_id, "/regenerate"),
        )?)
        .await
    }

    pub async fn delete(
        &self,
        owner: &ProjectOrCacheOwner,
        api_id: &str,
    ) -> Result<String, ConnectorError> {
        Self::send(self.request(Method::DELETE, owner, &Self::key_suffix(api_id, ""))?).await
    }
}
