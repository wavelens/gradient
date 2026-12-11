/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result};
use gradient_util::telemetry::MinuteStats;
use gradient_wire::types::{CompletedMultipart, PresignedMultipart};
use object_store::aws::AmazonS3;
use object_store::multipart::{MultipartStore as _, PartId};
use object_store::path::Path;
use object_store::signer::{SignedUrlOptions, Signer};
use std::future::Future;
use std::time::Duration;

use crate::timed::OpGuard;

const MIB: u64 = 1024 * 1024;
const MIN_PART_BYTES: u64 = 64 * MIB;
const MAX_PARTS: u64 = 10_000;
const MAX_SIGV4_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
pub(crate) const MINIMUM_TEMPORARY_NAR_UPLOAD_OBJECT_AGE_BEFORE_GARBAGE_COLLECTION: Duration =
    Duration::from_secs(2 * MAX_SIGV4_TTL.as_secs());
const COMPLETE_BUDGET: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Layout {
    pub part_size: u64,
    pub part_count: u64,
}

pub(crate) fn layout(nar_size: u64) -> Layout {
    let bound = compressed_bound(nar_size);
    let part_size = MIN_PART_BYTES
        .max(bound.div_ceil(MAX_PARTS))
        .next_multiple_of(MIB);
    Layout {
        part_size,
        part_count: bound.div_ceil(part_size).max(1),
    }
}

fn compressed_bound(nar_size: u64) -> u64 {
    nar_size.saturating_add(nar_size / 128).saturating_add(MIB)
}

pub(crate) fn presigned_nar_upload_and_lease_duration(nar_size: u64) -> Duration {
    let transfer = Duration::from_secs(
        compressed_bound(nar_size) / crate::nar::MIN_WRITE_THROUGHPUT_BYTES_PER_SEC,
    );
    (gradient_wire::constants::PRESIGN_TTL + transfer).min(MAX_SIGV4_TTL)
}

pub(crate) fn is_temporary_nar_upload_old_enough_to_delete(
    last_modified: std::time::SystemTime,
    now: std::time::SystemTime,
) -> bool {
    now.duration_since(last_modified)
        .is_ok_and(|age| age > MINIMUM_TEMPORARY_NAR_UPLOAD_OBJECT_AGE_BEFORE_GARBAGE_COLLECTION)
}

async fn timed<T>(
    stats: &'static MinuteStats,
    op: &'static str,
    call: impl Future<Output = object_store::Result<T>>,
) -> object_store::Result<T> {
    let guard = OpGuard::start(stats, op);
    let result = call.await;
    guard.finish_with(result.is_ok());
    result
}

pub(crate) async fn presign(
    s3: &AmazonS3,
    stats: &'static MinuteStats,
    path: &Path,
    nar_size: u64,
) -> Result<PresignedMultipart> {
    let upload_id = timed(stats, "multipart_create", s3.create_multipart(path))
        .await
        .context("create multipart upload")?;
    let layout = layout(nar_size);
    match sign_parts(
        s3,
        path,
        &upload_id,
        layout.part_count,
        presigned_nar_upload_and_lease_duration(nar_size),
    )
    .await
    {
        Ok(part_urls) => Ok(PresignedMultipart {
            upload_id,
            part_size: layout.part_size,
            part_urls,
        }),
        Err(e) => {
            if let Err(error) = abort(s3, path, &upload_id).await {
                tracing::warn!(%path, upload_id, error = format!("{error:#}"), "failed to abort multipart upload");
            }
            Err(e)
        }
    }
}

pub(crate) async fn sign_parts(
    signer: &impl Signer,
    path: &Path,
    upload_id: &str,
    part_count: u64,
    ttl: Duration,
) -> Result<Vec<gradient_wire::types::UrlWithSecretQuery>> {
    let mut urls =
        Vec::with_capacity(usize::try_from(part_count).context("count multipart parts")?);
    for part_number in 1..=part_count {
        let options = SignedUrlOptions::default().with_query([
            ("partNumber", part_number.to_string()),
            ("uploadId", upload_id.to_owned()),
        ]);
        let url = signer
            .signed_url_opts(reqwest::Method::PUT, path, ttl, &options)
            .await
            .context("presign multipart part")?;
        urls.push(url.to_string().into());
    }
    Ok(urls)
}

pub(crate) async fn complete(
    s3: &AmazonS3,
    stats: &'static MinuteStats,
    path: &Path,
    receipt: &CompletedMultipart,
) -> Result<()> {
    anyhow::ensure!(
        !receipt.etags.is_empty(),
        "multipart upload reported no parts"
    );
    let parts = receipt
        .etags
        .iter()
        .map(|etag| PartId {
            content_id: etag.clone(),
        })
        .collect();
    crate::nar::bounded(
        timed(
            stats,
            "multipart_complete",
            s3.complete_multipart(path, &receipt.upload_id, parts),
        ),
        COMPLETE_BUDGET,
        "failed to complete multipart upload",
    )
    .await?;
    Ok(())
}

/// An upload left open is only costing storage until the bucket's `AbortIncompleteMultipartUpload`
/// lifecycle rule is reaping it.
pub(crate) async fn abort(s3: &AmazonS3, path: &Path, upload_id: &str) -> Result<()> {
    match s3.abort_multipart(path, &upload_id.to_owned()).await {
        Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
        Err(e) => Err(e).context("abort the multipart upload"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::types::UrlWithSecretQuery;

    const GIB: u64 = 1024 * MIB;

    #[test]
    fn layout_covers_the_compressed_bound_within_the_part_cap() {
        let l = layout(GIB);
        assert_eq!(l.part_size, MIN_PART_BYTES);
        assert!(l.part_size * l.part_count >= compressed_bound(GIB));
        assert_eq!(l.part_count, 17);

        let big = layout(2048 * GIB);
        assert!(big.part_count <= MAX_PARTS);
        assert!(big.part_size > MIN_PART_BYTES);
        assert_eq!(big.part_size % MIB, 0);
        assert!(big.part_size * big.part_count >= compressed_bound(2048 * GIB));

        let saturated = layout(u64::MAX);
        assert!(saturated.part_count <= MAX_PARTS);
        assert!(
            u128::from(saturated.part_size) * u128::from(saturated.part_count)
                >= u128::from(u64::MAX)
        );
    }

    #[test]
    fn presigned_nar_upload_and_lease_duration_scales_with_size_and_caps_at_the_sigv4_limit() {
        assert!(
            presigned_nar_upload_and_lease_duration(GIB) > gradient_wire::constants::PRESIGN_TTL
        );
        assert!(
            presigned_nar_upload_and_lease_duration(100 * GIB)
                > presigned_nar_upload_and_lease_duration(GIB)
        );
        assert_eq!(
            presigned_nar_upload_and_lease_duration(1024 * 1024 * GIB),
            MAX_SIGV4_TTL
        );
    }

    #[test]
    fn test_gc_age_keeps_temporary_nar_upload_at_longest_lease_and_deletes_older() {
        let now = std::time::SystemTime::now();
        assert!(!is_temporary_nar_upload_old_enough_to_delete(
            now - MAX_SIGV4_TTL,
            now
        ));
        assert!(!is_temporary_nar_upload_old_enough_to_delete(
            now + Duration::from_secs(60),
            now
        ));
        assert!(is_temporary_nar_upload_old_enough_to_delete(
            now - MINIMUM_TEMPORARY_NAR_UPLOAD_OBJECT_AGE_BEFORE_GARBAGE_COLLECTION
                - Duration::from_secs(1),
            now
        ));
    }

    fn leaked_stats() -> &'static MinuteStats {
        Box::leak(Box::default())
    }

    fn latencies(stats: &MinuteStats, op: &str) -> i64 {
        stats
            .snapshot()
            .iter()
            .filter(|(k, _)| {
                k.metric == gradient_util::telemetry::metric::STORAGE_OP_MS && k.label == op
            })
            .map(|(_, a)| a.count)
            .sum()
    }

    fn s3(endpoint: Option<&str>) -> AmazonS3 {
        let mut builder = object_store::aws::AmazonS3Builder::new()
            .with_bucket_name("bucket")
            .with_region("us-east-1")
            .with_access_key_id("key")
            .with_secret_access_key("secret")
            .with_http_connector(crate::nar::SharedHttpConnector {
                no_progress_timeout: std::time::Duration::from_secs(5),
                allow_http: endpoint.is_some(),
            });
        if let Some(endpoint) = endpoint {
            builder = builder.with_endpoint(endpoint).with_allow_http(true);
        }
        builder
            .build()
            .expect("an S3 client builds without a network")
    }

    #[tokio::test]
    async fn presign_opens_an_upload_and_signs_every_part() {
        use wiremock::matchers::{method, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(query_param("uploads", ""))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                "<InitiateMultipartUploadResult><UploadId>up-1</UploadId></InitiateMultipartUploadResult>",
            ))
            .expect(1)
            .mount(&server)
            .await;

        let stats = leaked_stats();
        let grant = presign(
            &s3(Some(&server.uri())),
            stats,
            &Path::from("nars/ab/cd.nar.zst"),
            2 * GIB,
        )
        .await
        .expect("presign");
        assert_eq!(grant.upload_id, "up-1");
        assert_eq!(grant.part_size, layout(2 * GIB).part_size);
        assert_eq!(grant.part_urls.len() as u64, layout(2 * GIB).part_count);
        assert!(
            grant.part_urls[0]
                .as_full_url_with_access_credential_query()
                .contains("partNumber=1")
        );
        assert_eq!(latencies(stats, "multipart_create"), 1);
    }

    #[tokio::test]
    async fn complete_sends_the_etags_in_part_order() {
        use wiremock::matchers::{method, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(query_param("uploadId", "up-1"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                "<CompleteMultipartUploadResult><ETag>\"all\"</ETag></CompleteMultipartUploadResult>",
            ))
            .expect(1)
            .mount(&server)
            .await;

        let receipt = CompletedMultipart {
            upload_id: "up-1".into(),
            etags: vec!["\"e1\"".into(), "\"e2\"".into()],
        };
        let stats = leaked_stats();
        complete(
            &s3(Some(&server.uri())),
            stats,
            &Path::from("nars/ab/cd.nar.zst"),
            &receipt,
        )
        .await
        .expect("complete");

        assert_eq!(latencies(stats, "multipart_complete"), 1);
        let body =
            String::from_utf8(server.received_requests().await.unwrap()[0].body.clone()).unwrap();
        let first = body.find("e1").expect("first etag");
        let second = body.find("e2").expect("second etag");
        assert!(first < second, "{body}");
        assert!(body.contains("<PartNumber>1</PartNumber>"), "{body}");
    }

    #[tokio::test]
    async fn complete_rejects_an_empty_receipt() {
        let receipt = CompletedMultipart {
            upload_id: "up-1".into(),
            etags: vec![],
        };
        assert!(
            complete(&s3(None), leaked_stats(), &Path::from("x"), &receipt)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn sign_parts_binds_part_number_and_upload_id() {
        let s3 = s3(None);
        let urls = sign_parts(
            &s3,
            &Path::from("nars/ab/cd.nar.zst"),
            "up-1",
            3,
            Duration::from_secs(60),
        )
        .await
        .expect("sign");
        assert_eq!(urls.len(), 3);
        for (i, url) in urls
            .iter()
            .map(UrlWithSecretQuery::as_full_url_with_access_credential_query)
            .enumerate()
        {
            assert!(url.contains(&format!("partNumber={}", i + 1)), "{url}");
            assert!(url.contains("uploadId=up-1"), "{url}");
            assert!(url.contains("X-Amz-Signature="), "{url}");
        }
    }
}
