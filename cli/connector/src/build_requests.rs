// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{ChunkReceived, DispatchResponse, SourceFinalize};
use crate::http::RetrySafety;
use crate::{Client, ConnectorError, http};
use bytes::Bytes;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::{Method, StatusCode};

pub struct BuildRequestsApi<'a>(pub(crate) &'a Client);

impl BuildRequestsApi<'_> {
    pub async fn upload_source_chunk(
        &self,
        upload: &str,
        project: &str,
        offset: u64,
        chunk: Bytes,
    ) -> Result<u64, ConnectorError> {
        let timer = self.0.upload_no_progress_timer();
        let body = http::send_upload(self.0, &timer, RetrySafety::Idempotent, || {
            Ok(self
                .0
                .authenticated_request_without_time_limit(
                    Method::PUT,
                    &["build-requests", "source", upload, "chunk"],
                )?
                .query(&[("offset", offset)])
                .query(&[("project", project)])
                .header(CONTENT_TYPE, "application/octet-stream")
                .header(CONTENT_LENGTH, chunk.len())
                .body(timer.request_body_stream_from_bytes_recording_progress(chunk.clone())))
        })
        .await?;
        let received: ChunkReceived = http::decode_body(StatusCode::OK, &body)?;
        Ok(received.received)
    }

    pub async fn finalize_source(
        &self,
        upload: &str,
        project: &str,
        body: SourceFinalize,
    ) -> Result<DispatchResponse, ConnectorError> {
        let timer = self.0.upload_no_progress_timer();
        let body = http::send_upload(self.0, &timer, RetrySafety::RetryWhenUnprocessed, || {
            Ok(self
                .0
                .authenticated_request_without_time_limit(
                    Method::POST,
                    &["build-requests", "source", upload, "finalize"],
                )?
                .query(&[("project", project)])
                .json(&body))
        })
        .await?;
        http::decode_body(StatusCode::OK, &body)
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
