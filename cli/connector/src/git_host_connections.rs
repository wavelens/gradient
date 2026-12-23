// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    CreateGitHostConnectionRequest, CreateRepositoryGrantRequest, GitHostConnectionOwner,
    GitHostConnectionRepositoryGrantId, GitHostConnectionResponse, GitHostConnectionSummary,
    GitHostConnectionTaskResponse, GitHostConnectionTestResponse, IncomingWebhookDeliveryResponse,
    PatchGitHostConnectionRequest, RepositoryGrantResponse,
};
use crate::{Client, ConnectorError, http};
use reqwest::{Method, RequestBuilder};
use serde::de::DeserializeOwned;
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitHostConnectionSetOwner {
    Instance,
    Team(String),
    Project(String),
}

impl GitHostConnectionSetOwner {
    fn git_host_connections_path_prefix(&self) -> Vec<&str> {
        match self {
            Self::Instance => vec!["admin", "git-host-connections"],
            Self::Team(team) => {
                vec!["teams", team, "git-host-connections"]
            }
            Self::Project(project) => vec!["projects", project, "git-host-connections"],
        }
    }
}

impl From<&GitHostConnectionOwner> for GitHostConnectionSetOwner {
    fn from(owner: &GitHostConnectionOwner) -> Self {
        match owner {
            GitHostConnectionOwner::Instance => Self::Instance,
            GitHostConnectionOwner::Team { name } => Self::Team(name.clone()),
            GitHostConnectionOwner::Project { name } => Self::Project(name.clone()),
        }
    }
}

impl fmt::Display for GitHostConnectionSetOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Instance => f.write_str("instance"),
            Self::Team(team) => write!(f, "team/{team}"),
            Self::Project(project) => write!(f, "project/{project}"),
        }
    }
}

impl FromStr for GitHostConnectionSetOwner {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.split_once('/') {
            None if value == "instance" => Ok(Self::Instance),
            Some(("team", team)) if !team.is_empty() => Ok(Self::Team(team.to_owned())),
            Some(("project", project)) if !project.is_empty() => {
                Ok(Self::Project(project.to_owned()))
            }
            _ => Err("Use `instance`, `team/<name>` or `project/<name>` for the owner.".to_owned()),
        }
    }
}

pub struct GitHostConnections<'a>(pub(crate) &'a Client);

impl GitHostConnections<'_> {
    fn request(
        &self,
        method: Method,
        owner: &GitHostConnectionSetOwner,
        path_segments: &[&str],
    ) -> Result<RequestBuilder, ConnectorError> {
        self.0.request(
            method,
            &[&owner.git_host_connections_path_prefix(), path_segments].concat(),
        )
    }

    async fn send<T: DeserializeOwned>(req: RequestBuilder) -> Result<T, ConnectorError> {
        http::decode(req.send().await?).await
    }

    pub async fn list(
        &self,
        owner: &GitHostConnectionSetOwner,
    ) -> Result<Vec<GitHostConnectionSummary>, ConnectorError> {
        Self::send(self.request(Method::GET, owner, &[])?).await
    }

    pub async fn create(
        &self,
        owner: &GitHostConnectionSetOwner,
        body: &CreateGitHostConnectionRequest,
    ) -> Result<GitHostConnectionResponse, ConnectorError> {
        Self::send(self.request(Method::PUT, owner, &[])?.json(body)).await
    }

    pub async fn get(
        &self,
        owner: &GitHostConnectionSetOwner,
        id: &str,
    ) -> Result<GitHostConnectionResponse, ConnectorError> {
        Self::send(self.request(Method::GET, owner, &[id])?).await
    }

    pub async fn update(
        &self,
        owner: &GitHostConnectionSetOwner,
        id: &str,
        body: &PatchGitHostConnectionRequest,
    ) -> Result<GitHostConnectionResponse, ConnectorError> {
        Self::send(self.request(Method::PATCH, owner, &[id])?.json(body)).await
    }

    pub async fn delete(
        &self,
        owner: &GitHostConnectionSetOwner,
        id: &str,
    ) -> Result<bool, ConnectorError> {
        Self::send(self.request(Method::DELETE, owner, &[id])?).await
    }

    pub async fn check(
        &self,
        owner: &GitHostConnectionSetOwner,
        id: &str,
    ) -> Result<GitHostConnectionTestResponse, ConnectorError> {
        Self::send(self.request(Method::POST, owner, &[id, "test"])?).await
    }

    pub async fn list_tasks(
        &self,
        owner: &GitHostConnectionSetOwner,
        id: &str,
    ) -> Result<Vec<GitHostConnectionTaskResponse>, ConnectorError> {
        Self::send(self.request(Method::GET, owner, &[id, "tasks"])?).await
    }

    pub async fn list_latest_webhook_deliveries_for_git_host_connection(
        &self,
        owner: &GitHostConnectionSetOwner,
        id: &str,
    ) -> Result<Vec<IncomingWebhookDeliveryResponse>, ConnectorError> {
        Self::send(self.request(Method::GET, owner, &[id, "deliveries"])?).await
    }

    pub async fn list_repository_grants_for_git_host_connection(
        &self,
        owner: &GitHostConnectionSetOwner,
        id: &str,
    ) -> Result<Vec<RepositoryGrantResponse>, ConnectorError> {
        Self::send(self.request(Method::GET, owner, &[id, "repository-grants"])?).await
    }

    pub async fn create_repository_grant(
        &self,
        owner: &GitHostConnectionSetOwner,
        id: &str,
        body: &CreateRepositoryGrantRequest,
    ) -> Result<RepositoryGrantResponse, ConnectorError> {
        Self::send(
            self.request(Method::PUT, owner, &[id, "repository-grants"])?
                .json(body),
        )
        .await
    }

    pub async fn delete_repository_grant(
        &self,
        owner: &GitHostConnectionSetOwner,
        id: &str,
        repository_grant_uuid: &GitHostConnectionRepositoryGrantId,
    ) -> Result<bool, ConnectorError> {
        Self::send(self.request(
            Method::DELETE,
            owner,
            &[
                id,
                "repository-grants",
                &repository_grant_uuid.0.to_string(),
            ],
        )?)
        .await
    }
}
