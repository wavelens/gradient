// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    CreateWebhookRequest, CreateWebhookResponse, DeletedResponse, DeliveryDetail, DeliveryListItem,
    RotatedSecret, UpdateWebhookRequest, WebhookDeliveryId, WebhookResponse,
};
use crate::{Client, ConnectorError, http};
use reqwest::{Method, RequestBuilder};
use serde::de::DeserializeOwned;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebhookResource {
    Project(String),
    Team(String),
    Cache(String),
    Instance,
}

impl WebhookResource {
    fn webhooks_path_prefix(&self) -> Vec<&str> {
        match self {
            Self::Project(project) => {
                vec!["projects", project, "webhooks"]
            }
            Self::Team(team) => vec!["teams", team, "webhooks"],
            Self::Cache(cache) => vec!["caches", cache, "webhooks"],
            Self::Instance => vec!["admin", "webhooks"],
        }
    }
}

pub struct WebhooksApi<'a>(pub(crate) &'a Client);

impl WebhooksApi<'_> {
    fn request(
        &self,
        method: Method,
        owner: &WebhookResource,
        path_segments: &[&str],
    ) -> Result<RequestBuilder, ConnectorError> {
        self.0.request(
            method,
            &[&owner.webhooks_path_prefix(), path_segments].concat(),
        )
    }

    async fn send<T: DeserializeOwned>(req: RequestBuilder) -> Result<T, ConnectorError> {
        http::decode(req.send().await?).await
    }

    pub async fn list(
        &self,
        owner: &WebhookResource,
    ) -> Result<Vec<WebhookResponse>, ConnectorError> {
        Self::send(self.request(Method::GET, owner, &[])?).await
    }

    pub async fn create(
        &self,
        owner: &WebhookResource,
        body: CreateWebhookRequest,
    ) -> Result<CreateWebhookResponse, ConnectorError> {
        Self::send(self.request(Method::POST, owner, &[])?.json(&body)).await
    }

    pub async fn get(
        &self,
        owner: &WebhookResource,
        id: &str,
    ) -> Result<WebhookResponse, ConnectorError> {
        Self::send(self.request(Method::GET, owner, &[id])?).await
    }

    pub async fn update(
        &self,
        owner: &WebhookResource,
        id: &str,
        body: UpdateWebhookRequest,
    ) -> Result<WebhookResponse, ConnectorError> {
        Self::send(self.request(Method::PATCH, owner, &[id])?.json(&body)).await
    }

    pub async fn delete(
        &self,
        owner: &WebhookResource,
        id: &str,
    ) -> Result<DeletedResponse, ConnectorError> {
        Self::send(self.request(Method::DELETE, owner, &[id])?).await
    }

    pub async fn list_webhook_delivery_attempts(
        &self,
        owner: &WebhookResource,
        id: &str,
        limit: Option<u64>,
        offset: Option<u64>,
    ) -> Result<Vec<DeliveryListItem<WebhookDeliveryId>>, ConnectorError> {
        let mut req = self.request(Method::GET, owner, &[id, "deliveries"])?;
        if let Some(limit) = limit {
            req = req.query(&[("limit", limit)]);
        }
        if let Some(offset) = offset {
            req = req.query(&[("offset", offset)]);
        }
        Self::send(req).await
    }

    pub async fn get_webhook_delivery_attempt(
        &self,
        owner: &WebhookResource,
        id: &str,
        delivery_id: &str,
    ) -> Result<DeliveryDetail<WebhookDeliveryId>, ConnectorError> {
        Self::send(self.request(Method::GET, owner, &[id, "deliveries", delivery_id])?).await
    }

    pub async fn rotate_webhook_signing_secret(
        &self,
        owner: &WebhookResource,
        id: &str,
    ) -> Result<RotatedSecret, ConnectorError> {
        Self::send(self.request(Method::POST, owner, &[id, "rotate-secret"])?).await
    }

    pub async fn send_webhook_test_ping(
        &self,
        owner: &WebhookResource,
        id: &str,
    ) -> Result<DeliveryListItem<WebhookDeliveryId>, ConnectorError> {
        Self::send(self.request(Method::POST, owner, &[id, "test"])?).await
    }
}
