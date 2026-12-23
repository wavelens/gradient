// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    BlobsResponse, ChunkReceived, DispatchRequest, DispatchResponse, ManifestRequest,
    ManifestResponse, SourceFinalize,
};
use crate::{Client, ConnectorError, http};
use bytes::Bytes;
use reqwest::Method;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};

pub struct BuildRequestsApi<'a>(pub(crate) &'a Client);

impl BuildRequestsApi<'_> {
    pub async fn submit_manifest(
        &self,
        body: ManifestRequest,
    ) -> Result<ManifestResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["build-requests", "manifest"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn upload_blobs(
        &self,
        session: &str,
        blobs_by_hash: Vec<(String, Bytes)>,
    ) -> Result<BlobsResponse, ConnectorError> {
        let timer = self.0.transfer_no_progress_timer();
        let form = blobs_by_hash.into_iter().fold(
            reqwest::multipart::Form::new(),
            |form, (hash, blob)| {
                let length = blob.len() as u64;
                let body = timer.request_body_stream_from_bytes_recording_progress(blob);
                let part = reqwest::multipart::Part::stream_with_length(body, length)
                    .file_name(hash.clone());
                form.part(hash, part)
            },
        );
        let req = self
            .0
            .authenticated_request_without_time_limit(
                Method::POST,
                &["build-requests", session, "blobs"],
            )?
            .multipart(form);
        let res = timer
            .send_request_and_timeout_when_no_progress_for_idle_limit(req)
            .await?;
        http::decode(res).await
    }

    pub async fn upload_source_chunk(
        &self,
        upload: &str,
        project: &str,
        offset: u64,
        chunk: Bytes,
    ) -> Result<u64, ConnectorError> {
        let timer = self.0.transfer_no_progress_timer();
        let req = self
            .0
            .authenticated_request_without_time_limit(
                Method::PUT,
                &["build-requests", "source", upload, "chunk"],
            )?
            .query(&[("offset", offset)])
            .query(&[("project", project)])
            .header(CONTENT_TYPE, "application/octet-stream")
            .header(CONTENT_LENGTH, chunk.len())
            .body(timer.request_body_stream_from_bytes_recording_progress(chunk));
        let res = timer
            .send_request_and_timeout_when_no_progress_for_idle_limit(req)
            .await?;
        let received: ChunkReceived = http::decode(res).await?;
        Ok(received.received)
    }

    pub async fn finalize_source(
        &self,
        upload: &str,
        project: &str,
        body: SourceFinalize,
    ) -> Result<DispatchResponse, ConnectorError> {
        let req = self
            .0
            .authenticated_request_without_time_limit(
                Method::POST,
                &["build-requests", "source", upload, "finalize"],
            )?
            .query(&[("project", project)])
            .json(&body);
        let res = self
            .0
            .upload_complete_no_progress_timer()
            .send_request_and_timeout_when_no_progress_for_idle_limit(req)
            .await?;
        http::decode(res).await
    }

    pub async fn start(
        &self,
        session: &str,
        body: DispatchRequest,
    ) -> Result<DispatchResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["build-requests", session, "dispatch"])?
            .json(&body);
        http::decode(req.send().await?).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::InputOverrideBody;

    #[test]
    fn input_overrides_skipped_when_empty_and_present_when_set() {
        let empty = SourceFinalize::default();
        assert!(
            !serde_json::to_string(&empty)
                .unwrap()
                .contains("input_overrides")
        );
        let set = SourceFinalize {
            input_overrides: vec![InputOverrideBody {
                input_name: "nixpkgs".into(),
                url: "github:NixOS/nixpkgs".into(),
            }],
            ..Default::default()
        };
        assert!(serde_json::to_string(&set).unwrap().contains("nixpkgs"));
    }
}
