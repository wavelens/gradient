/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result};
use bytes::Bytes;
use gradient_wire::types::{CompletedMultipart, PresignedMultipart, UrlWithSecretQuery};
use tokio::sync::watch;
use tokio::task::JoinSet;

const MAX_INFLIGHT_PARTS: usize = 4;
const MAX_INFLIGHT_PART_BYTES: usize = 128 * 1024 * 1024;

pub struct PartUploader<'a> {
    grant: &'a PresignedMultipart,
    part_size: usize,
    inflight: JoinSet<Result<(usize, String)>>,
    part_task_sender: watch::Sender<()>,
    etags: Vec<Option<String>>,
    pending_compressed_bytes: Vec<u8>,
}

impl<'a> PartUploader<'a> {
    pub fn new(grant: &'a PresignedMultipart) -> Self {
        Self {
            grant,
            part_size: usize::try_from(grant.part_size)
                .unwrap_or(usize::MAX)
                .max(1),
            inflight: JoinSet::new(),
            part_task_sender: watch::Sender::new(()),
            etags: Vec::with_capacity(grant.part_urls.len()),
            pending_compressed_bytes: Vec::new(),
        }
    }

    pub async fn send_bytes(&mut self, mut bytes: &[u8]) -> Result<()> {
        while self.pending_compressed_bytes.len() + bytes.len() >= self.part_size {
            let (end_of_part, rest) =
                bytes.split_at(self.part_size - self.pending_compressed_bytes.len());
            self.pending_compressed_bytes.extend_from_slice(end_of_part);
            let part = std::mem::take(&mut self.pending_compressed_bytes);
            self.send_part(part).await?;
            bytes = rest;
        }
        self.pending_compressed_bytes.extend_from_slice(bytes);
        Ok(())
    }

    pub(crate) fn part_task_sender(&self) -> &watch::Sender<()> {
        &self.part_task_sender
    }

    pub async fn finish(mut self) -> Result<CompletedMultipart> {
        let last_part = std::mem::take(&mut self.pending_compressed_bytes);
        if !last_part.is_empty() {
            self.send_part(last_part).await?;
        }
        while !self.inflight.is_empty() {
            self.settle_one().await?;
        }
        let etags = std::mem::take(&mut self.etags)
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .context("a multipart part finished without an ETag")?;
        Ok(CompletedMultipart {
            upload_id: self.grant.upload_id.clone(),
            etags,
        })
    }

    async fn settle_one(&mut self) -> Result<()> {
        if let Some(joined) = self.inflight.join_next().await {
            let (index, etag) = joined.context("multipart part task panicked")??;
            self.etags[index] = Some(etag);
        }
        Ok(())
    }

    async fn send_part(&mut self, part: Vec<u8>) -> Result<()> {
        let index = self.etags.len();
        let url = self.grant.part_urls.get(index).with_context(|| {
            format!(
                "compressed NAR outgrew its multipart grant of {} parts",
                self.grant.part_urls.len()
            )
        })?;
        while self.inflight.len()
            >= (MAX_INFLIGHT_PART_BYTES / self.part_size).clamp(1, MAX_INFLIGHT_PARTS)
        {
            self.settle_one().await?;
        }
        self.etags.push(None);
        let (url, body) = (url.clone(), Bytes::from(part));
        let part_task = self.part_task_sender.subscribe();
        self.inflight.spawn(async move {
            let _part_task = part_task;
            put_part(url, body).await.map(|etag| (index, etag))
        });
        Ok(())
    }
}

async fn put_part(url: UrlWithSecretQuery, body: Bytes) -> Result<String> {
    crate::object_put::put_object(url.as_full_url_with_access_credential_query(), body, None)
        .await?
        .context("multipart part response carried no ETag")
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn grant(base: &str, parts: usize) -> PresignedMultipart {
        PresignedMultipart {
            upload_id: "up-1".into(),
            part_size: 4,
            part_urls: (1..=parts)
                .map(|i| format!("{base}/part{i}"))
                .map(Into::into)
                .collect(),
        }
    }

    async fn etag_for(server: &MockServer, part: &str) {
        Mock::given(method("PUT"))
            .and(path(format!("/{part}")))
            .respond_with(ResponseTemplate::new(200).insert_header("ETag", format!("\"{part}\"")))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn parts_upload_in_order_and_return_their_etags() {
        let server = MockServer::start().await;
        for part in ["part1", "part2", "part3"] {
            etag_for(&server, part).await;
        }
        let grant = grant(&server.uri(), 3);
        let mut uploader = PartUploader::new(&grant);
        for bytes in [&b"aaaabb"[..], b"b", b"bcc"] {
            uploader.send_bytes(bytes).await.unwrap();
        }
        let receipt = uploader.finish().await.unwrap();
        assert_eq!(receipt.upload_id, "up-1");
        assert_eq!(receipt.etags, vec!["\"part1\"", "\"part2\"", "\"part3\""]);
        let mut bodies: Vec<(String, Vec<u8>)> = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.url.path().to_owned(), r.body))
            .collect();
        bodies.sort();
        assert_eq!(
            bodies,
            vec![
                ("/part1".to_owned(), b"aaaa".to_vec()),
                ("/part2".to_owned(), b"bbbb".to_vec()),
                ("/part3".to_owned(), b"cc".to_vec()),
            ]
        );
    }

    #[tokio::test]
    async fn part_tasks_hold_their_receiver_until_the_part_is_stored() {
        let server = MockServer::start().await;
        let delay = std::time::Duration::from_secs(1);
        let stored = ResponseTemplate::new(200).insert_header("ETag", "\"part1\"");
        Mock::given(method("PUT"))
            .respond_with(stored.set_delay(delay))
            .mount(&server)
            .await;
        let grant = grant(&server.uri(), 1);
        let mut uploader = PartUploader::new(&grant);
        uploader.part_task_sender().closed().await;

        let started = std::time::Instant::now();
        uploader.send_bytes(b"aaaa").await.unwrap();
        uploader.part_task_sender().closed().await;
        assert!(started.elapsed() >= delay);
        assert_eq!(uploader.finish().await.unwrap().etags, vec!["\"part1\""]);
    }

    #[tokio::test]
    async fn a_server_error_on_a_part_is_retried() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        etag_for(&server, "part1").await;
        let grant = grant(&server.uri(), 1);
        let mut uploader = PartUploader::new(&grant);
        uploader.send_bytes(b"aaaa").await.unwrap();
        assert_eq!(uploader.finish().await.unwrap().etags, vec!["\"part1\""]);
    }

    #[tokio::test]
    async fn a_rejected_part_fails_without_retry() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&server)
            .await;
        let grant = grant(&server.uri(), 1);
        let mut uploader = PartUploader::new(&grant);
        uploader.send_bytes(b"aaaa").await.unwrap();
        let err = uploader.finish().await.unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[tokio::test]
    async fn more_parts_than_granted_is_an_error() {
        let grant = grant("http://127.0.0.1:1", 0);
        let mut uploader = PartUploader::new(&grant);
        let err = uploader.send_bytes(b"aaaa").await.unwrap_err();
        assert!(err.to_string().contains("outgrew"), "{err}");
    }
}
