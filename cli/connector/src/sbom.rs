// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    ProductReleasesResponse, PublishSbomRequest, PublishedSbom, ReleaseRequest,
    ReleaseSbomResponse, ReleaseSummary, TaskProductsResponse,
};
use crate::{Client, ConnectorError, DownloadedBinaryFile, http};
use reqwest::Method;

pub struct SbomApi<'a>(pub(crate) &'a Client);

impl SbomApi<'_> {
    pub async fn list_task_products(
        &self,
        project: &str,
        task: &str,
    ) -> Result<TaskProductsResponse, ConnectorError> {
        self.get(&["tasks", project, task, "products"]).await
    }

    pub async fn list_older_releases(
        &self,
        product: &str,
        before: Option<&str>,
    ) -> Result<ProductReleasesResponse, ConnectorError> {
        let mut req = self
            .0
            .request(Method::GET, &["products", product, "releases"])?;
        if let Some(before) = before {
            req = req.query(&[("before", before)]);
        }
        http::decode(req.send().await?).await
    }

    pub async fn create_release(
        &self,
        project: &str,
        task: &str,
        release: &ReleaseRequest,
    ) -> Result<ReleaseSummary, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::POST,
                &["tasks", project, task, "releases"],
                Some(release),
            )
            .await
    }

    pub async fn get_release_summary(
        &self,
        release: &str,
    ) -> Result<ReleaseSummary, ConnectorError> {
        self.get(&["releases", release]).await
    }

    pub async fn get_release_sbom(
        &self,
        release: &str,
    ) -> Result<ReleaseSbomResponse, ConnectorError> {
        self.get(&["releases", release, "sbom"]).await
    }

    pub async fn download_draft_sbom(
        &self,
        release: &str,
        format: &str,
    ) -> Result<DownloadedBinaryFile, ConnectorError> {
        self.download(&["releases", release, "sbom", format]).await
    }

    pub async fn publish_release(
        &self,
        release: &str,
        request: &PublishSbomRequest,
    ) -> Result<PublishedSbom, ConnectorError> {
        let req = self
            .0
            .authenticated_request_without_time_limit(
                Method::POST,
                &["releases", release, "published"],
            )?
            .json(request);
        http::decode(req.send().await?).await
    }

    pub async fn list_published_documents(
        &self,
        release: &str,
    ) -> Result<Vec<PublishedSbom>, ConnectorError> {
        self.get(&["releases", release, "published"]).await
    }

    pub async fn download_published_sbom(
        &self,
        release: &str,
        document_version: u32,
        format: &str,
    ) -> Result<DownloadedBinaryFile, ConnectorError> {
        let number = document_version.to_string();
        self.download(&["releases", release, "published", &number, format])
            .await
    }

    pub async fn download_published_signature(
        &self,
        release: &str,
        document_version: u32,
        format: &str,
    ) -> Result<DownloadedBinaryFile, ConnectorError> {
        self.download_published_sbom(release, document_version, &format!("{format}.sig"))
            .await
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        path_segments: &[&str],
    ) -> Result<T, ConnectorError> {
        self.0
            .send_authenticated_request(Method::GET, path_segments, None::<&()>)
            .await
    }

    async fn download(
        &self,
        path_segments: &[&str],
    ) -> Result<DownloadedBinaryFile, ConnectorError> {
        let req = self
            .0
            .authenticated_request_without_time_limit(Method::GET, path_segments)?;
        http::decode_downloaded_file(req.send().await?).await
    }
}
