// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{CreatePullRequestRequest, PullRequestResponse};
use crate::{Client, ConnectorError, http};
use reqwest::Method;
use std::path::PathBuf;
use std::time::Duration;

pub struct PullRequestsApi<'a>(pub(crate) &'a Client);

impl PullRequestsApi<'_> {
    pub async fn open(
        &self,
        project: &str,
        task: &str,
        body: CreatePullRequestRequest,
    ) -> Result<PullRequestResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["tasks", project, task, "pull-requests"])?
            .json(&body);
        http::decode(req.send().await?).await
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretMaskerAddress {
    HttpUrl(String),
    UnixSocket(PathBuf),
}

pub async fn redact_through_agent(
    address: &SecretMaskerAddress,
    text: Vec<u8>,
) -> Result<Vec<u8>, ConnectorError> {
    let builder = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30));
    let (builder, url) = match address {
        SecretMaskerAddress::HttpUrl(url) => (builder, url.trim_end_matches('/')),
        SecretMaskerAddress::UnixSocket(path) => {
            (builder.unix_socket(path.as_path()), "http://localhost")
        }
    };
    let client =
        crate::http_client(builder).map_err(|e| ConnectorError::Io(std::io::Error::other(e)))?;
    let res = client
        .post(format!("{url}/redact"))
        .body(text)
        .send()
        .await?;
    let status = res.status();
    let body = res.bytes().await?;
    if !status.is_success() {
        return Err(ConnectorError::Api {
            status,
            message: String::from_utf8_lossy(&body).into_owned(),
            machine_readable_parts: Box::default(),
        });
    }
    Ok(body.to_vec())
}
