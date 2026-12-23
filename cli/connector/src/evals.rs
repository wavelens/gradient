// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    ArtefactTree, ClosureGraph, EvaluationAction, EvaluationFailureSummary,
    EvaluationMessageResponse, EvaluationResponse, FlakeGraphNode, MakeEvaluationRequest,
    PaginatedBuilds,
};
use crate::{Client, ConnectorError, DownloadedBinaryFile, LiveUpdateEvent, http};
use futures::stream::Stream;
use reqwest::Method;
use serde::Serialize;

pub struct EvalsApi<'a>(pub(crate) &'a Client);

impl EvalsApi<'_> {
    pub async fn get(&self, id: &str) -> Result<EvaluationResponse, ConnectorError> {
        let req = self.0.request(Method::GET, &["evals", id])?;
        http::decode(req.send().await?).await
    }

    pub async fn abort(&self, id: &str, force: bool) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["evals", id])?
            .json(&MakeEvaluationRequest {
                method: if force {
                    EvaluationAction::ForceAbort
                } else {
                    EvaluationAction::Abort
                },
            });
        http::decode(req.send().await?).await
    }

    pub async fn builds(&self, id: &str) -> Result<PaginatedBuilds, ConnectorError> {
        let req = self.0.request(Method::GET, &["evals", id, "builds"])?;
        http::decode(req.send().await?).await
    }

    pub async fn stream_builds(
        &self,
        id: &str,
    ) -> Result<impl Stream<Item = Result<String, ConnectorError>>, ConnectorError> {
        let req = self
            .0
            .authenticated_request_without_time_limit(Method::POST, &["evals", id, "builds"])?;
        http::json_lines(req.send().await?).await
    }

    pub async fn messages(
        &self,
        id: &str,
    ) -> Result<Vec<EvaluationMessageResponse>, ConnectorError> {
        let req = self.0.request(Method::GET, &["evals", id, "messages"])?;
        http::decode(req.send().await?).await
    }

    pub async fn artefacts(&self, id: &str) -> Result<ArtefactTree, ConnectorError> {
        let req = self.0.request(Method::GET, &["evals", id, "artefacts"])?;
        http::decode(req.send().await?).await
    }

    pub async fn retry(&self, id: &str) -> Result<String, ConnectorError> {
        let req = self.0.request(Method::POST, &["evals", id, "retry"])?;
        http::decode(req.send().await?).await
    }

    pub async fn prioritize(&self, id: &str) -> Result<String, ConnectorError> {
        let req = self.0.request(Method::POST, &["evals", id, "prioritize"])?;
        http::decode(req.send().await?).await
    }

    pub async fn summary(&self, id: &str) -> Result<EvaluationFailureSummary, ConnectorError> {
        let req = self
            .0
            .unauthenticated_request(Method::GET, &["evals", id, "summary"])?;
        http::decode(req.send().await?).await
    }

    pub async fn report(
        &self,
        id: &str,
        parameters: &EvaluationReportQueryParameters,
    ) -> Result<DownloadedBinaryFile, ConnectorError> {
        let req = self
            .0
            .authenticated_request_without_time_limit(Method::GET, &["evals", id, "report"])?
            .query(parameters);
        http::decode_downloaded_file(req.send().await?).await
    }

    pub async fn closure(&self, id: &str) -> Result<ClosureGraph, ConnectorError> {
        let req = self
            .0
            .unauthenticated_request(Method::GET, &["evals", id, "closure"])?;
        http::decode(req.send().await?).await
    }

    pub async fn runtime_closure(&self, id: &str) -> Result<ClosureGraph, ConnectorError> {
        let req = self
            .0
            .unauthenticated_request(Method::GET, &["evals", id, "runtime-closure"])?;
        http::decode(req.send().await?).await
    }

    pub async fn flake_graph(&self, id: &str) -> Result<Vec<FlakeGraphNode>, ConnectorError> {
        let req = self
            .0
            .unauthenticated_request(Method::GET, &["evals", id, "flake-graph"])?;
        http::decode(req.send().await?).await
    }

    pub async fn live(
        &self,
        id: &str,
    ) -> Result<impl Stream<Item = Result<LiveUpdateEvent, ConnectorError>> + use<>, ConnectorError>
    {
        http::open_live_events_websocket_stream(self.0, &["evals", id, "live"]).await
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct EvaluationReportQueryParameters {
    pub anonymize_identities: bool,
    pub anonymize_packages: bool,
    pub include_logs: bool,
    pub include_instance: bool,
    pub include_exec: bool,
}
