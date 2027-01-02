/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#[cfg(feature = "exec")]
use std::io::SeekFrom;
#[cfg(feature = "exec")]
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use gradient_util::error_cause_chain_formatting::redact_and_truncate;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::http_base_url::presigned_url_without_signature_credential_user_info_and_fragment_for_error_and_log_messages_or_placeholder;
use gradient_wire::messages::{
    BuildMetrics, BuildOutput, CachedPath, ClientMessage, CompressedNar, DiscoveredDerivation,
    EvalCachePullOutcome, EvalMessageLevel, EvalStatsReport, GitSshHostKeyObservation,
    JOB_LIMITS_SINCE, JobPhase, JobUpdateKind, NAR_BATCH_REQUEST_NUMBER_SINCE, QueryMode,
    SAVED_ENTRY_POINT_SHORT_FORM_SINCE, StepResult, TRANSFER_TIMEOUT, UNCOMMITTED_INPUTS_SINCE,
    WorkerReportAssignment,
};
use gradient_worker_client::correlation::{
    AssignmentHandle, CacheWaiters, ImportWaiters, InputWaiters, KnownDerivationWaiters,
    cache_query_with_timeout, known_derivations_with_timeout,
};
#[cfg(feature = "exec")]
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::count::clamp_to_u32;
use crate::executor::timeline::{JobTimeline, PhaseGuard};
use crate::nix::store::LocalNixStore;
use crate::proto::early_input_download::EarlyInputDownload;
use crate::proto::eval_cache_recv::{EvalCacheReceiver, PendingPull};
use crate::proto::eval_shard_replies::EvalShardReplies;
use crate::proto::job_log::JobLog;
use crate::proto::prefetch::MissingInputs;
use crate::proto::progress::{
    BuildProgressSink, EvalProgressSender, Progress, Tally, count_delivery,
};
use gradient_wire::traits::{EvalProgressSink, InputProgressSink, JobReporter};
use gradient_wire::types::{
    BuildProgressPhase, BuildStage, DerivationMetaReport, EvalShardOutcome, EvalShardSpec,
    FinishedShard, GrantTarget, ImportOutcome, InputOutcome, NixChannelInputPinned, Realisation,
    SegmentFetch, SegmentSource, UploadMetadata, UploadObject, UrlWithSecretQuery,
    WorkerBuildInput,
};
#[cfg(feature = "exec")]
use gradient_wire::types::{EXEC_METRICS_SINCE, ExecMetrics};
use gradient_worker_client::connection::reconnecting::ReconnectingWriter;
use gradient_worker_client::nar_recv::{NarPayload, NarReceiver, NarUnavailable, PendingNar};
use gradient_worker_client::shared_download::{DownloadTiming, LowPriorityDownload};
use gradient_worker_client::upload::{UploadClient, UploadJob};

pub struct JobUpdater {
    pub(crate) job_id: String,
    pub(crate) assignment_id: AssignmentHandle,
    pub(crate) writer: ReconnectingWriter,
    pub(crate) cache_waiters: CacheWaiters,
    pub(crate) known_derivation_waiters: KnownDerivationWaiters,
    pub(crate) import_waiters: ImportWaiters,
    pub(crate) input_waiters: InputWaiters,
    pub(crate) nar_recv: NarReceiver,
    pub(crate) eval_cache_recv: EvalCacheReceiver,
    pub(crate) eval_shard_replies: EvalShardReplies,
    pub(crate) store: Option<Arc<LocalNixStore>>,
    pub(crate) timeline: Arc<JobTimeline>,
    pub(crate) uploads: UploadClient,
    pub(crate) output_reported: Option<watch::Receiver<bool>>,
    pub(crate) log: JobLog,
    pub(crate) eval_result_batch_byte_limit: usize,
    pub(crate) http_client_for_user_urls: HttpClientForUserSuppliedUrls,
    pub(crate) early_input_download: Option<Arc<EarlyInputDownload>>,
}

async fn wait_for_pause(low_priority: &mut Option<LowPriorityDownload>) {
    match low_priority {
        Some(low_priority) => low_priority.wait_for_running_download().await,
        None => std::future::pending().await,
    }
}

async fn passthrough_blob(
    uploads: &UploadClient,
    request_id: u64,
    bytes: &[u8],
    resume_offset: u64,
) -> Result<()> {
    let writer = uploads.writer();
    let start = usize::try_from(resume_offset)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    let mut offset = start as u64;
    for chunk in bytes[start..].chunks(uploads.chunk_bytes()) {
        writer
            .send_now(ClientMessage::UploadChunk {
                request_id,
                data: Bytes::copy_from_slice(chunk),
                offset,
                is_final: false,
            })
            .await?;
        offset += chunk.len() as u64;
    }
    writer
        .send_now(ClientMessage::UploadChunk {
            request_id,
            data: Bytes::new(),
            offset,
            is_final: true,
        })
        .await
}

#[cfg(feature = "exec")]
pub(crate) async fn passthrough_file(
    uploads: &UploadClient,
    request_id: u64,
    file: &Path,
    resume_offset: u64,
) -> Result<()> {
    let writer = uploads.writer();
    let mut staged = tokio::fs::File::open(file)
        .await
        .with_context(|| format!("open {}", file.display()))?;
    let mut offset = staged.seek(SeekFrom::Start(resume_offset)).await?;
    let mut chunk = vec![0; uploads.chunk_bytes()];
    loop {
        let read = staged.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        writer
            .send_now(ClientMessage::UploadChunk {
                request_id,
                data: Bytes::copy_from_slice(&chunk[..read]),
                offset,
                is_final: false,
            })
            .await?;
        offset += read as u64;
    }
    writer
        .send_now(ClientMessage::UploadChunk {
            request_id,
            data: Bytes::new(),
            offset,
            is_final: true,
        })
        .await
}

#[cfg(feature = "exec")]
pub(crate) async fn push_exec_output(
    uploads: &UploadClient,
    job: &UploadJob,
    object: UploadObject,
    file: &Path,
    size_bytes: u64,
) -> Result<()> {
    let mut upload = uploads.start(job, object, size_bytes).await?;
    while let Some((request_id, target)) = upload.next_grant().await? {
        let sent = match target {
            GrantTarget::Passthrough { resume_offset } => {
                passthrough_file(uploads, request_id, file, resume_offset).await
            }
            other => Err(anyhow::anyhow!("an exec output cannot use {other:?}")),
        };
        if upload
            .settle(sent.map(|()| UploadMetadata::ExecOutput { size_bytes }))
            .await?
        {
            break;
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
pub struct PulledSegments {
    pub keys: Vec<String>,
    pub segments: Vec<(String, Vec<u8>)>,
}

async fn fetch_segments(
    fetch: Vec<SegmentFetch>,
    pending: &mut PendingPull,
    http_client_for_user_urls: &HttpClientForUserSuppliedUrls,
) -> Vec<(String, Vec<u8>)> {
    let presigned = futures::future::join_all(fetch.iter().filter_map(|f| match &f.source {
        SegmentSource::Presigned { url } => Some(download_segment(url, http_client_for_user_urls)),
        SegmentSource::Inline { .. } => None,
    }));
    let inline = async {
        let mut streamed = Vec::new();
        for f in &fetch {
            if let SegmentSource::Inline { size_bytes } = f.source {
                streamed.push(inline_segment(pending, size_bytes).await);
            }
        }

        streamed
    };
    let (downloaded, streamed) = tokio::join!(presigned, inline);

    let mut downloaded = downloaded.into_iter();
    let mut streamed = streamed.into_iter();
    fetch
        .into_iter()
        .filter_map(|f| {
            let fetched = match f.source {
                SegmentSource::Presigned { .. } => downloaded.next(),
                SegmentSource::Inline { .. } => streamed.next(),
            }?;
            match fetched {
                Ok(bytes) => Some((f.key, bytes)),
                Err(e) => {
                    warn!(key = %f.key, error = %e, "eval cache segment fetch failed; skipping it");
                    None
                }
            }
        })
        .collect()
}

async fn inline_segment(pending: &mut PendingPull, size_bytes: u64) -> Result<Vec<u8>> {
    let bytes = pending.await_inline_segment().await?;
    if bytes.len() as u64 != size_bytes {
        bail!(
            "inline eval cache segment holds {} bytes, {size_bytes} announced",
            bytes.len()
        );
    }

    Ok(bytes)
}

async fn download_segment(
    url: &UrlWithSecretQuery,
    http_client_for_user_urls: &HttpClientForUserSuppliedUrls,
) -> Result<Vec<u8>> {
    let presigned_url_without_query_string =
        presigned_url_without_signature_credential_user_info_and_fragment_for_error_and_log_messages_or_placeholder(url.as_full_url_with_access_credential_query());
    let download = async {
        let response = gradient_worker_client::http::download_binary_cache_file(
            url.as_full_url_with_access_credential_query(),
            http_client_for_user_urls,
        )
        .await?;
        let body = async { response.error_for_status()?.bytes().await };
        let body = body.await.map_err(reqwest::Error::without_url)?;
        anyhow::Ok(body.to_vec())
    };
    tokio::time::timeout(gradient_util::http::DEFAULT_TIMEOUT, download)
        .await
        .map_err(anyhow::Error::from)
        .flatten()
        .with_context(|| format!("eval-cache GET {presigned_url_without_query_string}"))
}

impl JobUpdater {
    #[expect(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    pub fn new(
        job_id: String,
        assignment_id: AssignmentHandle,
        writer: ReconnectingWriter,
        cache_waiters: CacheWaiters,
        known_derivation_waiters: KnownDerivationWaiters,
        import_waiters: ImportWaiters,
        input_waiters: InputWaiters,
        nar_recv: NarReceiver,
        eval_cache_recv: EvalCacheReceiver,
        eval_shard_replies: EvalShardReplies,
        store: Option<Arc<LocalNixStore>>,
        timeline: Arc<JobTimeline>,
        uploads: UploadClient,
        log: JobLog,
    ) -> Self {
        Self {
            job_id,
            assignment_id,
            writer,
            cache_waiters,
            known_derivation_waiters,
            import_waiters,
            input_waiters,
            nar_recv,
            eval_cache_recv,
            eval_shard_replies,
            store,
            timeline,
            uploads,
            output_reported: None,
            log,
            eval_result_batch_byte_limit: gradient_wire::constants::BULK_CHUNK_SIZE,
            http_client_for_user_urls: HttpClientForUserSuppliedUrls::shared_public_only().clone(),
            early_input_download: None,
        }
    }

    pub(crate) fn with_early_input_download(mut self, download: Arc<EarlyInputDownload>) -> Self {
        self.early_input_download = Some(download);
        self
    }

    pub(crate) fn download_timing(&self) -> DownloadTiming {
        match self.early_input_download {
            Some(_) => DownloadTiming::AdvanceLowPriority,
            None => DownloadTiming::ForRunningJob,
        }
    }

    pub fn with_http_client_for_user_urls(mut self, client: HttpClientForUserSuppliedUrls) -> Self {
        self.http_client_for_user_urls = client;
        self
    }

    pub fn with_eval_result_batch_byte_limit(mut self, bytes: usize) -> Self {
        self.eval_result_batch_byte_limit = bytes;
        self
    }

    pub fn phase(&self, phase: JobPhase) -> PhaseGuard {
        self.timeline.enter(phase)
    }

    pub fn concurrent(&self) -> Self {
        Self {
            job_id: self.job_id.clone(),
            assignment_id: self.assignment_id.clone(),
            writer: self.writer.clone(),
            cache_waiters: Arc::clone(&self.cache_waiters),
            known_derivation_waiters: Arc::clone(&self.known_derivation_waiters),
            import_waiters: Arc::clone(&self.import_waiters),
            input_waiters: Arc::clone(&self.input_waiters),
            nar_recv: self.nar_recv.clone(),
            eval_cache_recv: self.eval_cache_recv.clone(),
            eval_shard_replies: self.eval_shard_replies.clone(),
            store: self.store.clone(),
            timeline: self.timeline.concurrent(),
            uploads: self.uploads.clone(),
            output_reported: self.output_reported.clone(),
            log: self.log.clone(),
            eval_result_batch_byte_limit: self.eval_result_batch_byte_limit,
            http_client_for_user_urls: self.http_client_for_user_urls.clone(),
            early_input_download: self.early_input_download.clone(),
        }
    }

    pub async fn pull_eval_cache(
        &self,
        fingerprint: &str,
        applied: Vec<String>,
    ) -> Result<PulledSegments> {
        let mut guard = self.phase(JobPhase::EvalCachePull);
        let mut pending = self.eval_cache_recv.register_pull(&self.job_id);
        let session = self
            .writer
            .current_session()
            .context("no session to pull the eval cache over")?;
        self.writer
            .send_now(ClientMessage::EvalCachePull {
                job_id: self.job_id.clone(),
                fingerprint: fingerprint.to_owned(),
                applied,
            })
            .await?;

        let outcome = self
            .within_session(session, pending.await_outcome())
            .await?;
        let (keys, fetch) = match outcome {
            EvalCachePullOutcome::Miss => return Ok(PulledSegments::default()),
            EvalCachePullOutcome::Segments { keys, fetch, .. } => (keys, fetch),
            other => bail!("a segment pull cannot be answered with {other:?}"),
        };

        let segments = self
            .within_session(session, async {
                Ok(fetch_segments(fetch, &mut pending, &self.http_client_for_user_urls).await)
            })
            .await?;
        let bytes = segments.iter().map(|(_, s)| s.len() as u64).sum();
        guard.record(clamp_to_u32(segments.len()), bytes);
        Ok(PulledSegments { keys, segments })
    }

    async fn within_session<T>(
        &self,
        session: u64,
        answer: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::select! {
            answered = answer => answered,
            () = self.writer.lost(session) => bail!("the session ended during the eval-cache pull"),
        }
    }

    pub async fn push_eval_cache_segment(&self, fingerprint: &str, bytes: Vec<u8>) -> Result<()> {
        let size_bytes = bytes.len() as u64;
        let bytes = bytes::Bytes::from(bytes);
        let mut guard = self.phase(JobPhase::EvalCachePush);
        guard.record(1, size_bytes);
        let object = UploadObject::EvalCacheSegment {
            fingerprint: fingerprint.to_owned(),
        };
        let mut upload = self
            .uploads
            .start(&self.upload_job(), object, size_bytes)
            .await?;
        while let Some((request_id, target)) = upload.next_grant().await? {
            let sent = self
                .send_eval_cache(request_id, &bytes, target)
                .await
                .map(|()| UploadMetadata::EvalCache { size_bytes });
            if upload.settle(sent).await? {
                break;
            }
        }
        Ok(())
    }

    pub async fn announce_eval_source(
        &self,
        store_path: String,
        fingerprint: String,
    ) -> Result<()> {
        self.writer
            .send(ClientMessage::EvalSourceReady {
                job_id: self.job_id.clone(),
                store_path,
                fingerprint,
            })
            .await
    }

    pub async fn announce_eval_shards(&self, shards: Vec<EvalShardSpec>) -> Result<()> {
        self.writer
            .send(ClientMessage::EvalShardsPlanned {
                job_id: self.job_id.clone(),
                shards,
            })
            .await
    }

    pub async fn request_eval_shard(
        &self,
        have_source: bool,
        finished: Option<FinishedShard>,
        held: Vec<String>,
    ) -> Result<EvalShardOutcome> {
        let replied = self.eval_shard_replies.register(&self.job_id);
        self.writer
            .send(ClientMessage::EvalShardRequest {
                job_id: self.job_id.clone(),
                have_source,
                finished,
                held,
            })
            .await?;

        self.eval_shard_replies.wait(&self.job_id, replied).await
    }

    async fn send_eval_cache(
        &self,
        request_id: u64,
        bytes: &bytes::Bytes,
        target: GrantTarget,
    ) -> Result<()> {
        match target {
            GrantTarget::Passthrough { resume_offset } => {
                passthrough_blob(&self.uploads, request_id, bytes, resume_offset).await
            }
            GrantTarget::Put { url } => {
                gradient_worker_client::object_put::put_object(url.as_full_url_with_access_credential_query(), bytes.clone(), None)
                    .await
                    .with_context(|| {
                        format!(
                            "eval-cache PUT {}",
                            presigned_url_without_signature_credential_user_info_and_fragment_for_error_and_log_messages_or_placeholder(url.as_full_url_with_access_credential_query())
                        )
                    })?;
                Ok(())
            }
            other => bail!("an eval-cache upload cannot use {other:?}"),
        }
    }

    pub async fn query_cache(
        &self,
        paths: Vec<String>,
        mode: QueryMode,
    ) -> Result<Vec<CachedPath>> {
        let mut guard = self.phase(JobPhase::CacheQueryWait);
        guard.record(clamp_to_u32(paths.len()), 0);
        cache_query_with_timeout(
            &self.job_id,
            &self.writer,
            &self.cache_waiters,
            paths,
            Vec::new(),
            mode,
            false,
        )
        .await
    }

    pub async fn query_upstream(&self, path: String) -> Result<Option<CachedPath>> {
        let mut guard = self.phase(JobPhase::CacheQueryWait);
        guard.record(1, 0);
        let answers = cache_query_with_timeout(
            &self.job_id,
            &self.writer,
            &self.cache_waiters,
            vec![path],
            Vec::new(),
            QueryMode::Pull,
            true,
        )
        .await?;

        Ok(answers.into_iter().find(|cp| cp.cached && cp.url.is_some()))
    }

    pub async fn query_push(
        &self,
        paths: Vec<String>,
        sizes: Vec<Option<u64>>,
    ) -> Result<Vec<CachedPath>> {
        let mut nar_sizes = sizes;
        nar_sizes.resize(paths.len(), None);
        if let Some(store) = &self.store {
            let unknown: Vec<usize> = (0..paths.len())
                .filter(|&i| nar_sizes[i].is_none())
                .collect();
            let unknown_paths: Vec<String> = unknown.iter().map(|&i| paths[i].clone()).collect();
            for (i, size) in unknown
                .into_iter()
                .zip(store.nar_sizes(&unknown_paths).await)
            {
                nar_sizes[i] = size;
            }
        }

        let mut guard = self.phase(JobPhase::CacheQueryWait);
        guard.record(clamp_to_u32(paths.len()), 0);
        self.query_cached_paths(paths, nar_sizes).await
    }

    pub(crate) async fn query_cached_paths(
        &self,
        paths: Vec<String>,
        nar_sizes: Vec<Option<u64>>,
    ) -> Result<Vec<CachedPath>> {
        cache_query_with_timeout(
            &self.job_id,
            &self.writer,
            &self.cache_waiters,
            paths,
            nar_sizes,
            QueryMode::Push,
            false,
        )
        .await
    }

    pub(crate) async fn request_nars(
        &self,
        paths: Vec<String>,
        tally: &Tally,
    ) -> Result<Vec<(String, NarPayload)>> {
        let transfers = paths.into_iter().map(|path| async move {
            let nar = self.shared_nar(&path, tally).await;
            (path, nar)
        });

        let mut out = Vec::new();
        let mut unavailable = Vec::new();
        let mut first_err: Option<anyhow::Error> = None;
        for (path, nar) in futures::future::join_all(transfers).await {
            match nar {
                Ok(Some(body)) => out.push((path, body)),
                Ok(None) => unavailable.push(path),
                Err(e) => first_err = first_err.or(Some(e)),
            }
        }
        // A path missing from the cache is a missing input, not a transport failure.
        // A transient error would only spend another attempt on a NAR no retry can produce.
        if !unavailable.is_empty() {
            return Err(anyhow::Error::new(MissingInputs(unavailable)));
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    pub(crate) fn supports_multi_nar_requests(&self) -> bool {
        self.writer
            .current_protocol_version()
            .is_some_and(|version| version >= JOB_LIMITS_SINCE)
    }

    pub(crate) fn supports_multiple_open_nar_requests(&self) -> bool {
        self.writer
            .current_protocol_version()
            .is_some_and(|version| version >= NAR_BATCH_REQUEST_NUMBER_SINCE)
    }

    pub(crate) async fn request_nar_batch(&self, paths: Vec<String>) -> Vec<CompressedNar> {
        let Some(session) = self.writer.current_session() else {
            return Vec::new();
        };
        let downloads = self.nar_recv.shared_downloads();
        let _running = match self.download_timing() {
            DownloadTiming::ForRunningJob => Some(downloads.start_download()),
            DownloadTiming::AdvanceLowPriority => {
                downloads.create_early_batch().wait_for_no_download().await;
                None
            }
        };
        let numbered = self.supports_multiple_open_nar_requests();
        let Some((request_id, pending)) = self
            .nar_recv
            .try_register_batch_waiter(&self.job_id, numbered)
        else {
            return Vec::new();
        };
        let request = ClientMessage::NarBatchRequest {
            job_id: self.job_id.clone(),
            paths,
            request_id,
        };
        if self.writer.send_now(request).await.is_err() {
            return Vec::new();
        }
        tokio::select! {
            reply = tokio::time::timeout(TRANSFER_TIMEOUT, pending) => {
                reply.ok().and_then(Result::ok).unwrap_or_default()
            }
            () = self.writer.lost(session) => Vec::new(),
        }
    }

    pub(crate) async fn shared_nar(
        &self,
        store_path: &str,
        tally: &Tally,
    ) -> Result<Option<NarPayload>> {
        let mut requested = false;
        let request = async |low_priority| {
            requested = true;
            self.request_nar(store_path, tally.clone(), low_priority)
                .await
        };
        let downloads = self.nar_recv.shared_downloads();
        let Some(body) = downloads
            .fetch_with_timing(self.download_timing(), store_path, request)
            .await?
        else {
            return Ok(None);
        };

        if !requested {
            tally.count_transfer(body.byte_len().await);
        }
        Ok(Some(body))
    }

    async fn request_nar(
        &self,
        store_path: &str,
        tally: Tally,
        mut low_priority: Option<LowPriorityDownload>,
    ) -> Result<Option<NarPayload>> {
        let mut pending = self.nar_recv.begin_download(&self.job_id, store_path);
        loop {
            if let Some(low_priority) = &mut low_priority {
                low_priority.wait_for_no_download().await;
            }
            let _permit = self.nar_recv.acquire_permit().await?;
            let session = self.writer.attached().await;
            let delivery = async {
                self.nar_recv.register(&mut pending, session).await;
                let request = self.nar_request(&pending).await;
                self.writer.send_now(request).await.ok()?;
                pending.mark_request_sent();
                let received = pending.received();
                let delivered = self.nar_recv.await_pending(&mut pending);
                Some(count_delivery(tally.clone(), received, delivered).await)
            };
            let delivered = tokio::select! {
                delivered = delivery => delivered,
                () = self.writer.lost(session) => None,
                () = wait_for_pause(&mut low_priority) => {
                    let cancel = ClientMessage::CancelNarTransfer {
                        job_id: self.job_id.clone(),
                        store_path: store_path.to_owned(),
                    };
                    let _ = self.writer.send_now(cancel).await;
                    None
                }
            };
            match delivered {
                Some(Ok(body)) => return Ok(Some(body)),
                Some(Err(e)) if e.is::<NarUnavailable>() => return Ok(None),
                Some(Err(e)) => return Err(e),
                None => pending.interrupt().await,
            }
        }
    }

    async fn nar_request(&self, pending: &PendingNar) -> ClientMessage {
        let store_path = pending.store_path();
        match pending.resumable().await {
            (received_bytes, Some(stream_token)) if received_bytes > 0 => {
                ClientMessage::NarRequestResume {
                    job_id: self.job_id.clone(),
                    store_path: store_path.to_owned(),
                    received_bytes,
                    stream_token,
                }
            }
            _ => ClientMessage::NarRequest {
                job_id: self.job_id.clone(),
                paths: vec![store_path.to_owned()],
            },
        }
    }

    pub async fn report_fetch_result(
        &self,
        flake_source: Option<String>,
        flake_generated: bool,
        nix_channel_pins: Vec<NixChannelInputPinned>,
    ) -> Result<()> {
        self.send_update(JobUpdateKind::FetchResult {
            flake_source,
            flake_generated,
            nix_channel_pins,
        })
        .await
    }

    pub async fn report_evaluating_flake(&self) -> Result<()> {
        self.send_update(JobUpdateKind::EvaluatingFlake).await
    }

    pub async fn report_eval_stats(&self, report: EvalStatsReport) -> Result<()> {
        self.send_update(JobUpdateKind::EvalStats(report)).await
    }

    pub async fn report_building(&self, build_id: String) -> Result<()> {
        self.send_update(JobUpdateKind::Building { build_id })
            .await?;
        self.log.release_hold_and_upload(&self.writer);
        Ok(())
    }

    pub async fn report_build_output(
        &self,
        build_id: String,
        outputs: Vec<BuildOutput>,
        metrics: Option<BuildMetrics>,
        substituted: bool,
        used_compile_cache: bool,
    ) -> Result<()> {
        self.send_update(JobUpdateKind::BuildOutput {
            build_id,
            outputs,
            metrics,
            substituted,
            used_compile_cache,
        })
        .await
    }

    pub(crate) fn build_progress(
        &self,
        build_id: String,
        phase: BuildProgressPhase,
    ) -> Progress<BuildProgressSink> {
        Progress::new(BuildProgressSink {
            writer: self.writer.clone(),
            job_id: self.job_id.clone(),
            assignment_id: self.assignment_id.clone(),
            build_id,
            phase,
        })
    }

    pub async fn report_stage(&self, stage: BuildStage) -> Result<()> {
        self.send_update(JobUpdateKind::Stage(stage)).await
    }

    pub(crate) async fn report_early_build_output(
        &self,
        outputs: Vec<BuildOutput>,
        metrics: BuildMetrics,
        inputs: Vec<WorkerBuildInput>,
    ) -> Result<()> {
        self.send_update_before_commit(JobUpdateKind::EarlyBuildOutput {
            outputs,
            metrics: Some(metrics),
            inputs,
        })
        .await
    }

    pub(crate) async fn report_early_build_failure(&self) -> Result<()> {
        self.send_update_before_commit(JobUpdateKind::EarlyBuildFailed)
            .await
    }

    async fn send_update_before_commit(&self, update: JobUpdateKind) -> Result<()> {
        if self.server_supports_uncommitted_inputs() {
            self.send_update(update).await?;
        }
        Ok(())
    }

    pub(crate) fn server_supports_uncommitted_inputs(&self) -> bool {
        self.writer
            .current_protocol_version()
            .is_some_and(|version| version >= UNCOMMITTED_INPUTS_SINCE)
    }

    pub(crate) fn upload_job(&self) -> UploadJob {
        UploadJob {
            job_id: self.job_id.clone(),
            assignment_id: self.assignment_id.clone(),
            output_reported: self.output_reported.clone(),
        }
    }

    pub(crate) fn is_output_reported(&self) -> bool {
        self.upload_job().is_output_reported()
    }

    pub(crate) fn wait_for_output_report(&self) -> impl Future<Output = ()> + use<> {
        let reported = self.output_reported.clone();
        async move {
            if let Some(mut reported) = reported
                && reported.wait_for(|reported| *reported).await.is_err()
            {
                std::future::pending().await
            }
        }
    }

    pub async fn report_step_result(&self, result: StepResult) -> Result<()> {
        self.send_update(JobUpdateKind::StepResult(result)).await
    }

    pub async fn send_log_chunk(&self, data: Vec<u8>) {
        self.log.send(&self.writer, data).await;
    }

    #[cfg(feature = "exec")]
    pub async fn send_log_note(&self, line: &str) {
        self.log
            .send_note(&self.writer, format!("\n{line}\n").into_bytes())
            .await;
    }

    #[cfg(feature = "exec")]
    pub async fn skip_log_bytes(&self, bytes: u64) {
        self.log.skip(bytes).await;
    }

    #[cfg(feature = "exec")]
    pub async fn report_program_started(&self) -> Result<()> {
        self.send_update(JobUpdateKind::ProgramStarted).await
    }

    #[cfg(feature = "exec")]
    pub async fn report_program_exited(&self, code: i32) -> Result<()> {
        self.send_update(JobUpdateKind::ProgramExited { code })
            .await
    }

    #[cfg(feature = "exec")]
    pub async fn report_abort_requested(&self) -> Result<()> {
        self.send_update(JobUpdateKind::AbortRequested).await
    }

    #[cfg(feature = "exec")]
    pub async fn send_job_phase(
        &self,
        name: String,
        payload: Vec<u8>,
        finish_on_abort: bool,
    ) -> Result<()> {
        self.writer
            .send(ClientMessage::JobPhase {
                job_id: self.job_id.clone(),
                name,
                payload,
                finish_on_abort,
            })
            .await
    }

    #[cfg(feature = "exec")]
    pub async fn send_exec_metrics(&self, metrics: ExecMetrics) -> Result<()> {
        if self
            .writer
            .current_protocol_version()
            .is_none_or(|version| version < EXEC_METRICS_SINCE)
        {
            return Ok(());
        }
        self.writer
            .send_now(ClientMessage::ExecMetrics {
                job_id: self.job_id.clone(),
                metrics,
            })
            .await
    }

    #[cfg(feature = "exec")]
    pub async fn send_guest_channel_data(&self, channel_id: u64, data: Vec<u8>) -> Result<()> {
        self.writer
            .send_now(ClientMessage::GuestChannelData { channel_id, data })
            .await
    }

    #[cfg(feature = "exec")]
    pub async fn send_guest_channel_closed(
        &self,
        channel_id: u64,
        exit_code: Option<i32>,
        message: Option<String>,
    ) -> Result<()> {
        self.writer
            .send_now(ClientMessage::CloseGuestChannel {
                channel_id,
                exit_code,
                message,
            })
            .await
    }

    async fn send_update(&self, update: JobUpdateKind) -> Result<()> {
        debug!(job_id = %self.job_id, update = update.variant_name(), "sending job update");
        if update.needs_acknowledgement() {
            return self
                .writer
                .send_job_update_until_acknowledged(&self.job_id, self.assignment_id.get(), update)
                .await;
        }
        self.writer
            .send(ClientMessage::JobUpdate {
                job_id: self.job_id.clone(),
                assignment_id: self.assignment_id.get(),
                update,
                update_number: 0,
            })
            .await
    }
}

#[async_trait]
impl JobReporter for JobUpdater {
    fn start_phase(&self, phase: JobPhase) -> Box<dyn Send> {
        Box::new(self.phase(phase))
    }

    fn eval_progress_sink(&self) -> Arc<dyn EvalProgressSink> {
        Arc::new(EvalProgressSender {
            writer: self.writer.clone(),
            job_id: self.job_id.clone(),
            assignment_id: self.assignment_id.clone(),
        })
    }

    async fn query_upstream(&self, path: String) -> Result<Option<CachedPath>> {
        JobUpdater::query_upstream(self, path).await
    }

    async fn query_cache(&self, paths: Vec<String>, mode: QueryMode) -> Result<Vec<CachedPath>> {
        cache_query_with_timeout(
            &self.job_id,
            &self.writer,
            &self.cache_waiters,
            paths,
            Vec::new(),
            mode,
            false,
        )
        .await
    }

    #[tracing::instrument(level = "debug", skip_all, fields(job_id = %self.job_id, paths = drv_paths.len()))]
    async fn query_known_derivations(&self, drv_paths: Vec<String>) -> Result<Vec<String>> {
        let mut guard = self.phase(JobPhase::KnownDerivationsWait);
        guard.record(clamp_to_u32(drv_paths.len()), 0);
        known_derivations_with_timeout(
            &self.job_id,
            &self.writer,
            &self.known_derivation_waiters,
            drv_paths,
            Vec::new(),
        )
        .await
    }

    fn server_supports_short_entry_points(&self) -> bool {
        self.writer
            .current_protocol_version()
            .is_some_and(|version| version >= SAVED_ENTRY_POINT_SHORT_FORM_SINCE)
    }

    #[tracing::instrument(level = "debug", skip_all, fields(job_id = %self.job_id, entry_points = entry_points.len()))]
    async fn wait_and_query_known_derivations(
        &self,
        entry_points: Vec<(String, String)>,
    ) -> Result<Vec<String>> {
        let mut guard = self.phase(JobPhase::KnownDerivationsWait);
        guard.record(clamp_to_u32(entry_points.len()), 0);
        self.writer
            .wait_for_all_results_acknowledged(&self.job_id)
            .await;
        let session = self.writer.current_session();
        let (attributes, drv_paths) = entry_points.into_iter().unzip();
        let saved = known_derivations_with_timeout(
            &self.job_id,
            &self.writer,
            &self.known_derivation_waiters,
            drv_paths,
            attributes,
        )
        .await?;
        let answered_in_session = session.is_some_and(|session| self.writer.is_current(session));
        if !answered_in_session || !self.server_supports_short_entry_points() {
            bail!(
                "The server did not confirm the saved entry points over one connection with protocol version {SAVED_ENTRY_POINT_SHORT_FORM_SINCE} or later."
            );
        }
        Ok(saved)
    }

    async fn report_fetching(&mut self) -> Result<()> {
        self.send_update(JobUpdateKind::Fetching).await
    }

    async fn report_fetch_result(
        &mut self,
        flake_source: Option<String>,
        flake_generated: bool,
        nix_channel_pins: Vec<NixChannelInputPinned>,
    ) -> Result<()> {
        self.send_update(JobUpdateKind::FetchResult {
            flake_source,
            flake_generated,
            nix_channel_pins,
        })
        .await
    }

    async fn report_input_update(
        &mut self,
        candidate_lock: String,
        bumped: Vec<gradient_wire::messages::BumpedInputWire>,
    ) -> Result<()> {
        self.send_update(JobUpdateKind::InputUpdateResult {
            candidate_lock,
            bumped,
        })
        .await
    }

    async fn report_input_expansion(&mut self, matched: Vec<String>) -> Result<()> {
        self.send_update(JobUpdateKind::InputUpdateExpansion { matched })
            .await
    }

    async fn report_input_sources(
        &mut self,
        sources: Vec<gradient_wire::messages::FlakeInputSourceWire>,
    ) -> Result<()> {
        self.send_update(JobUpdateKind::InputSources { sources })
            .await
    }

    async fn report_git_ssh_host_key_observations(
        &mut self,
        observations: Vec<GitSshHostKeyObservation>,
    ) -> Result<()> {
        if observations.is_empty() {
            return Ok(());
        }
        self.writer
            .send(ClientMessage::SshHostKeyObservations {
                assignment: WorkerReportAssignment::Job {
                    job_id: self.job_id.clone(),
                },
                observations,
            })
            .await
    }

    async fn report_evaluating_flake(&mut self) -> Result<()> {
        self.send_update(JobUpdateKind::EvaluatingFlake).await
    }

    async fn report_evaluating_derivations(&mut self) -> Result<()> {
        self.send_update(JobUpdateKind::EvaluatingDerivations).await
    }

    #[tracing::instrument(level = "debug", skip_all, fields(job_id = %self.job_id, derivations = derivations.len()))]
    async fn report_eval_result(
        &self,
        derivations: Vec<DiscoveredDerivation>,
        warnings: Vec<String>,
        errors: Vec<String>,
    ) -> Result<()> {
        self.send_update(JobUpdateKind::EvalResult {
            derivations,
            warnings,
            errors,
        })
        .await
    }

    async fn report_package_descriptions(
        &self,
        descriptions: Vec<DerivationMetaReport>,
    ) -> Result<()> {
        self.send_update(JobUpdateKind::SbomEvalReport(descriptions))
            .await
    }

    fn should_push_drv_files(&self) -> bool {
        self.writer
            .current_protocol_version()
            .is_none_or(|version| version < JOB_LIMITS_SINCE)
    }

    fn eval_result_batch_byte_limit(&self) -> usize {
        self.eval_result_batch_byte_limit
    }

    async fn push_paths(&self, paths: &[(String, Option<u64>)]) -> Result<()> {
        let Some(store) = self.store.clone() else {
            return Ok(());
        };

        crate::executor::push_paths(paths, self, &store).await
    }

    async fn pull_paths(
        &self,
        paths: Vec<String>,
        progress: Arc<dyn InputProgressSink>,
    ) -> Result<()> {
        let Some(store) = self.store.clone() else {
            return Ok(());
        };

        crate::proto::prefetch::pull_cached(&store, paths, self, &mut Progress::new(progress)).await
    }

    async fn register_realisations(&self, realisations: Vec<Realisation>) -> Result<()> {
        let Some(store) = self.store.clone() else {
            return Ok(());
        };

        store.register_realisations(&realisations).await
    }

    #[tracing::instrument(level = "debug", skip_all, fields(job_id = %self.job_id, paths = drv_paths.len()))]
    async fn request_import(&self, drv_paths: Vec<String>) -> Result<ImportOutcome> {
        gradient_worker_client::correlation::request_import(
            &self.job_id,
            &self.writer,
            &self.import_waiters,
            drv_paths,
        )
        .await
    }

    async fn request_input(
        &self,
        request: String,
        progress: Arc<dyn InputProgressSink>,
    ) -> Result<InputOutcome> {
        gradient_worker_client::correlation::request_input(
            &self.job_id,
            &self.writer,
            &self.input_waiters,
            request,
            progress,
        )
        .await
    }

    async fn report_building(&mut self, build_id: String) -> Result<()> {
        self.send_update(JobUpdateKind::Building { build_id }).await
    }

    async fn report_build_output(
        &mut self,
        build_id: String,
        outputs: Vec<BuildOutput>,
        metrics: Option<BuildMetrics>,
        substituted: bool,
    ) -> Result<()> {
        self.send_update(JobUpdateKind::BuildOutput {
            build_id,
            outputs,
            metrics,
            substituted,
            used_compile_cache: false,
        })
        .await
    }

    async fn send_log_chunk(&mut self, data: Vec<u8>) -> Result<()> {
        JobUpdater::send_log_chunk(self, data).await;
        Ok(())
    }

    async fn send_eval_message(
        &mut self,
        level: EvalMessageLevel,
        source: &str,
        message: &str,
    ) -> Result<()> {
        self.writer
            .send(ClientMessage::EvalMessage {
                job_id: self.job_id.clone(),
                level,
                source: source.to_owned(),
                message: redact_and_truncate(message),
            })
            .await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "tests stand in for their peers by hand"
    )]

    use super::*;
    use gradient_test_support::prelude::MockProtoServer;
    use gradient_util::sync::Mutex;
    use gradient_wire::messages::CACHE_QUERY_MAX_PATHS;
    use gradient_worker_client::correlation::{deliver_cache_reply, deliver_known_derivations};
    use std::collections::HashMap;

    macro_rules! server_then_client {
        ($job_id:expr, |$sc:ident| $server_body:expr) => {{
            let server = MockProtoServer::bind().await;
            let url = server.url().to_owned();

            let server_task = tokio::spawn(async move {
                let mut $sc = server.accept().await;
                $server_body
            });

            let conn = gradient_worker_client::connection::ProtoConnection::open(&url)
                .await
                .unwrap();
            let job_id: String = $job_id.to_owned();
            (conn, server_task, job_id)
        }};
    }

    pub(crate) fn make_updater(
        job_id: String,
        conn: gradient_worker_client::connection::ProtoConnection,
    ) -> (JobUpdater, gradient_worker_client::connection::ProtoReader) {
        let (writer, reader, _flush) = conn.split();
        let writer = ReconnectingWriter::attached_to(writer);
        let writer_for_uploads = writer.clone();
        let cache_waiters = Arc::new(Mutex::new(HashMap::new()));
        let known_derivation_waiters = Arc::new(Mutex::new(HashMap::new()));
        let import_waiters = Arc::new(Mutex::new(HashMap::new()));
        let input_waiters = Arc::new(Mutex::new(HashMap::new()));
        let nar_recv = NarReceiver::new();
        let eval_cache_recv = EvalCacheReceiver::new();
        let log = JobLog::open(
            &std::env::temp_dir(),
            &job_id,
            crate::proto::job_log::JOB_LOG_BUFFER_CAP,
        );
        let updater = JobUpdater::new(
            job_id,
            AssignmentHandle::new("dispatch-1".to_owned()),
            writer,
            cache_waiters,
            known_derivation_waiters,
            import_waiters,
            input_waiters,
            nar_recv,
            eval_cache_recv,
            Default::default(),
            None,
            JobTimeline::new(),
            UploadClient::new(writer_for_uploads, 8),
            log,
        );
        (updater, reader)
    }

    fn cached(path: &str) -> CachedPath {
        CachedPath {
            path: path.to_owned(),
            cached: true,
            file_size: None,
            nar_size: None,
            url: None,
            nar_hash: None,
            file_hash: None,
            references: None,
            signatures: None,
            deriver: None,
            ca: None,
        }
    }

    fn pump_replies(
        mut reader: gradient_worker_client::connection::ProtoReader,
        cache_waiters: CacheWaiters,
        known_waiters: KnownDerivationWaiters,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Some(msg) = reader.recv().await {
                match msg {
                    gradient_wire::messages::ServerMessage::CacheStatus { query_id, cached } => {
                        deliver_cache_reply(&cache_waiters, &query_id, Ok(cached));
                    }
                    gradient_wire::messages::ServerMessage::KnownDerivations {
                        query_id,
                        known,
                    } => {
                        deliver_known_derivations(&known_waiters, &query_id, known);
                    }
                    _ => {}
                }
            }
        })
    }

    #[tokio::test]
    async fn jobs_requesting_the_same_path_together_transfer_it_once() {
        use gradient_wire::messages::ServerMessage;
        const PATH: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-shared";
        let (conn, server_task, job_id) = server_then_client!("job-a", |sc| {
            let ClientMessage::NarRequest { job_id, paths } = sc.recv().await.unwrap() else {
                panic!("expected a NarRequest");
            };
            assert_eq!(paths, vec![PATH.to_owned()]);
            sc.send(ServerMessage::NarPush {
                job_id,
                store_path: PATH.to_owned(),
                data: Bytes::from_static(b"nar"),
                offset: 0,
                is_final: true,
            })
            .await
            .unwrap();
            tokio::time::timeout(std::time::Duration::from_millis(200), sc.recv())
                .await
                .is_err()
        });

        let (first, mut reader) = make_updater(job_id, conn);
        let mut second = first.concurrent();
        second.job_id = "job-b".to_owned();
        let nars = first.nar_recv.clone();
        let pump = tokio::spawn(async move {
            while let Some(msg) = reader.recv().await {
                nars.absorb(msg).await;
            }
        });

        let tally = Tally::default();
        let (a, b) = tokio::join!(
            first.request_nars(vec![PATH.to_owned()], &tally),
            second.request_nars(vec![PATH.to_owned()], &tally)
        );

        for fetched in [a, b] {
            let (_, body) = fetched.unwrap().pop().unwrap();
            assert_eq!(body.into_bytes().await.unwrap(), b"nar");
        }
        assert!(
            server_task.await.unwrap(),
            "the second job must take the transfer of the first"
        );
        pump.abort();
    }

    #[tokio::test]
    async fn an_early_transfer_ends_at_every_pause_and_resumes_at_its_offset() {
        use gradient_wire::messages::ServerMessage;
        use gradient_worker_client::nar_recv::MAX_OPEN_REQUESTS;
        use std::time::Duration;
        const PATH: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-early";
        const TOKEN: &str = "object-9";
        const PARTS: [&[u8]; 3] = [b"abc", b"def", b"ghi"];

        let canceled = Arc::new(tokio::sync::Notify::new());
        let server_canceled = Arc::clone(&canceled);
        let (conn, server_task, job_id) = server_then_client!("early-inputs-1", |sc| {
            for (n, part) in PARTS.into_iter().enumerate() {
                let offset = (n * 3) as u64;
                let job_id = match sc.recv().await.unwrap() {
                    ClientMessage::NarRequest { job_id, paths } if n == 0 => {
                        assert_eq!(paths, [PATH]);
                        job_id
                    }
                    ClientMessage::NarRequestResume {
                        job_id,
                        store_path,
                        received_bytes,
                        stream_token,
                    } => {
                        assert_eq!(
                            (store_path.as_str(), received_bytes, stream_token.as_str()),
                            (PATH, offset, TOKEN)
                        );
                        job_id
                    }
                    other => panic!("unexpected {other:?}"),
                };
                let store_path = PATH.to_owned();
                sc.send(ServerMessage::NarStreamHeader {
                    job_id: job_id.clone(),
                    store_path: store_path.clone(),
                    total_bytes: 9,
                    stream_token: TOKEN.to_owned(),
                })
                .await
                .unwrap();
                let is_final = n + 1 == PARTS.len();
                sc.send(ServerMessage::NarPush {
                    job_id: job_id.clone(),
                    store_path: store_path.clone(),
                    data: Bytes::from_static(part),
                    offset,
                    is_final,
                })
                .await
                .unwrap();
                if is_final {
                    break;
                }
                assert_eq!(
                    sc.recv().await.unwrap(),
                    ClientMessage::CancelNarTransfer {
                        job_id: job_id.clone(),
                        store_path: store_path.clone(),
                    }
                );
                sc.send(ServerMessage::NarAbort {
                    job_id,
                    store_path,
                    reason: "paused".to_owned(),
                })
                .await
                .unwrap();
                server_canceled.notify_one();
            }
        });

        let (mut early, mut reader) = make_updater(job_id, conn);
        let dir = tempfile::tempdir().unwrap();
        early.nar_recv = NarReceiver::with_partial_store(
            gradient_storage::PartialStore::new(dir.path()).unwrap(),
        );
        let early = early.with_early_input_download(
            crate::proto::early_input_download::tests::download_without_store(),
        );
        let (received, mut received_parts) = tokio::sync::watch::channel(0);
        let nars = early.nar_recv.clone();
        let pump = tokio::spawn(async move {
            while let Some(message) = reader.recv().await {
                let is_part = matches!(message, ServerMessage::NarPush { .. });
                nars.absorb(message).await;
                received.send_modify(|parts| *parts += usize::from(is_part));
            }
        });

        let nars = early.nar_recv.clone();
        let pause_twice = async {
            for parts in 1..PARTS.len() {
                received_parts.wait_for(|n| *n == parts).await.unwrap();
                let running_job = nars.shared_downloads().start_download();
                canceled.notified().await;
                let mut permits = Vec::new();
                for _ in 0..MAX_OPEN_REQUESTS {
                    permits.push(nars.acquire_permit().await.unwrap());
                }
                drop((permits, running_job));
            }
        };
        let tally = Tally::default();
        let download = early.request_nars(vec![PATH.to_owned()], &tally);
        let (fetched, ()) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(download, pause_twice)
        })
        .await
        .expect("every pause frees the permit and ends");

        let (_, body) = fetched.unwrap().pop().unwrap();
        assert_eq!(body.into_bytes().await.unwrap(), b"abcdefghi");
        server_task.await.unwrap();
        pump.abort();
    }

    #[tokio::test]
    async fn cache_queries_are_pipelined_to_the_window_and_reassembled_in_order() {
        use gradient_wire::messages::{CACHE_QUERY_WINDOW, ServerMessage};
        let chunks = CACHE_QUERY_WINDOW * 2 + 1;
        let total = CACHE_QUERY_MAX_PATHS * (chunks - 1) + 5;
        let (conn, server_task, job_id) = server_then_client!("job-window", |sc| {
            let mut pending: Vec<(String, Vec<String>)> = Vec::new();
            let mut answered = 0usize;
            let mut widest = 0usize;
            while answered < chunks {
                let outstanding = chunks - answered;
                let want = outstanding.min(CACHE_QUERY_WINDOW);
                while pending.len() < want {
                    let msg = sc.recv().await.unwrap();
                    let ClientMessage::CacheQuery {
                        query_id, paths, ..
                    } = msg
                    else {
                        panic!("expected CacheQuery, got {msg:?}");
                    };
                    assert!(paths.len() <= CACHE_QUERY_MAX_PATHS);
                    pending.push((query_id, paths));
                }
                widest = widest.max(pending.len());
                if outstanding > CACHE_QUERY_WINDOW {
                    let extra =
                        tokio::time::timeout(std::time::Duration::from_millis(200), sc.recv())
                            .await;
                    assert!(
                        extra.is_err(),
                        "a query arrived beyond the window: {extra:?}"
                    );
                }
                for (query_id, paths) in pending.drain(..).rev() {
                    let cached = paths.iter().map(|p| cached(p)).collect();
                    sc.send(ServerMessage::CacheStatus { query_id, cached })
                        .await
                        .unwrap();
                    answered += 1;
                }
            }
            widest
        });

        let (updater, reader) = make_updater(job_id, conn);
        let pump = pump_replies(
            reader,
            updater.cache_waiters.clone(),
            updater.known_derivation_waiters.clone(),
        );
        let paths: Vec<String> = (0..total).map(|i| format!("/nix/store/path-{i}")).collect();
        let got = updater
            .query_cache(paths.clone(), QueryMode::Push)
            .await
            .unwrap();

        assert_eq!(got.into_iter().map(|c| c.path).collect::<Vec<_>>(), paths);
        assert_eq!(
            server_task.await.unwrap(),
            CACHE_QUERY_WINDOW,
            "the window must fill"
        );
        pump.abort();
    }

    #[tokio::test]
    async fn a_push_query_without_a_store_marks_every_size_unknown() {
        use gradient_wire::messages::ServerMessage;
        let (conn, server_task, job_id) = server_then_client!("job-sizes", |sc| {
            let msg = sc.recv().await.unwrap();
            let ClientMessage::CacheQuery {
                query_id,
                paths,
                nar_sizes,
                mode,
                ..
            } = msg
            else {
                panic!("expected a CacheQuery");
            };
            assert_eq!(mode, QueryMode::Push);
            assert_eq!(nar_sizes, vec![None; paths.len()]);
            let cached = paths.iter().map(|p| cached(p)).collect();
            sc.send(ServerMessage::CacheStatus { query_id, cached })
                .await
                .unwrap();
        });

        let (updater, reader) = make_updater(job_id, conn);
        let pump = pump_replies(
            reader,
            updater.cache_waiters.clone(),
            updater.known_derivation_waiters.clone(),
        );
        let paths: Vec<String> = (0..3).map(|i| format!("/nix/store/path-{i}")).collect();
        let got = updater
            .query_push(paths.clone(), vec![None; paths.len()])
            .await
            .unwrap();

        assert_eq!(got.into_iter().map(|c| c.path).collect::<Vec<_>>(), paths);
        server_task.await.unwrap();
        pump.abort();
    }

    #[tokio::test]
    async fn an_unsized_push_query_still_carries_one_size_per_path() {
        use gradient_wire::messages::ServerMessage;
        let (conn, server_task, job_id) = server_then_client!("job-unsized-push", |sc| {
            let msg = sc.recv().await.unwrap();
            let ClientMessage::CacheQuery {
                query_id,
                paths,
                nar_sizes,
                mode,
                ..
            } = msg
            else {
                panic!("expected a CacheQuery");
            };
            assert_eq!(mode, QueryMode::Push);
            assert_eq!(nar_sizes, vec![None; paths.len()]);
            let cached = paths.iter().map(|p| cached(p)).collect();
            sc.send(ServerMessage::CacheStatus { query_id, cached })
                .await
                .unwrap();
        });

        let (updater, reader) = make_updater(job_id, conn);
        let pump = pump_replies(
            reader,
            updater.cache_waiters.clone(),
            updater.known_derivation_waiters.clone(),
        );
        let paths: Vec<String> = (0..2).map(|i| format!("/nix/store/path-{i}")).collect();
        let got = updater
            .query_cache(paths.clone(), QueryMode::Push)
            .await
            .unwrap();

        assert_eq!(got.into_iter().map(|c| c.path).collect::<Vec<_>>(), paths);
        server_task.await.unwrap();
        pump.abort();
    }

    #[tokio::test]
    async fn known_derivation_queries_are_pipelined_and_correlate_by_query_id() {
        use gradient_wire::messages::{CACHE_QUERY_WINDOW, ServerMessage};
        let chunks = CACHE_QUERY_WINDOW * 2 + 1;
        let total = CACHE_QUERY_MAX_PATHS * (chunks - 1) + 5;
        let (conn, server_task, job_id) = server_then_client!("job-known-window", |sc| {
            let mut pending: Vec<(String, Vec<String>)> = Vec::new();
            let mut answered = 0usize;
            let mut widest = 0usize;
            while answered < chunks {
                let outstanding = chunks - answered;
                let want = outstanding.min(CACHE_QUERY_WINDOW);
                while pending.len() < want {
                    let msg = sc.recv().await.unwrap();
                    let ClientMessage::QueryKnownDerivations {
                        query_id,
                        drv_paths,
                        ..
                    } = msg
                    else {
                        panic!("expected QueryKnownDerivations, got {msg:?}");
                    };
                    assert!(drv_paths.len() <= CACHE_QUERY_MAX_PATHS);
                    pending.push((query_id, drv_paths));
                }
                widest = widest.max(pending.len());
                if outstanding > CACHE_QUERY_WINDOW {
                    let extra =
                        tokio::time::timeout(std::time::Duration::from_millis(200), sc.recv())
                            .await;
                    assert!(
                        extra.is_err(),
                        "a query arrived beyond the window: {extra:?}"
                    );
                }
                for (query_id, drv_paths) in pending.drain(..).rev() {
                    sc.send(ServerMessage::KnownDerivations {
                        query_id,
                        known: drv_paths,
                    })
                    .await
                    .unwrap();
                    answered += 1;
                }
            }
            widest
        });

        let (updater, reader) = make_updater(job_id, conn);
        let pump = pump_replies(
            reader,
            updater.cache_waiters.clone(),
            updater.known_derivation_waiters.clone(),
        );
        let drvs: Vec<String> = (0..total)
            .map(|i| format!("/nix/store/d-{i}.drv"))
            .collect();
        let got = JobReporter::query_known_derivations(&updater, drvs.clone())
            .await
            .unwrap();

        assert_eq!(got, drvs);
        assert_eq!(
            server_task.await.unwrap(),
            CACHE_QUERY_WINDOW,
            "the window must fill"
        );
        pump.abort();
    }

    #[tokio::test]
    async fn a_path_split_over_two_questions_is_saved_only_if_both_answers_say_so() {
        use gradient_wire::messages::ServerMessage;
        let (conn, server_task, job_id) = server_then_client!("job-saved-entries", |sc| {
            for _ in 0..2 {
                let msg = sc.recv().await.unwrap();
                let ClientMessage::QueryKnownDerivations {
                    query_id,
                    mut drv_paths,
                    entry_point_attributes,
                    ..
                } = msg
                else {
                    panic!("expected QueryKnownDerivations, got {msg:?}");
                };
                assert_eq!(entry_point_attributes.len(), drv_paths.len());
                if entry_point_attributes == ["unsaved"] {
                    drv_paths.clear();
                }
                sc.send(ServerMessage::KnownDerivations {
                    query_id,
                    known: drv_paths,
                })
                .await
                .unwrap();
            }
        });

        let (updater, reader) = make_updater(job_id, conn);
        assert!(updater.server_supports_short_entry_points());
        let pump = pump_replies(
            reader,
            updater.cache_waiters.clone(),
            updater.known_derivation_waiters.clone(),
        );
        let mut entry_points: Vec<(String, String)> = (0..CACHE_QUERY_MAX_PATHS)
            .map(|i| (format!("saved-{i}"), format!("/nix/store/d-{i}.drv")))
            .collect();
        entry_points.push(("unsaved".into(), "/nix/store/d-0.drv".into()));
        let saved = updater
            .wait_and_query_known_derivations(entry_points)
            .await
            .unwrap();

        assert_eq!(saved.len(), CACHE_QUERY_MAX_PATHS - 1);
        assert!(!saved.contains(&"/nix/store/d-0.drv".to_owned()));
        server_task.await.unwrap();
        pump.abort();
    }

    async fn answer_that_every_path_is_known(server: &mut gradient_wire::testing::MockServerConn) {
        let msg = server.recv().await.unwrap();
        let ClientMessage::QueryKnownDerivations {
            query_id,
            drv_paths,
            ..
        } = msg
        else {
            panic!("expected QueryKnownDerivations, got {msg:?}");
        };
        server
            .send(gradient_wire::messages::ServerMessage::KnownDerivations {
                query_id,
                known: drv_paths,
            })
            .await
            .unwrap();
    }

    async fn connect_to_older_server() -> (
        gradient_wire::testing::MockServerConn,
        gradient_worker_client::connection::ProtoConnection,
    ) {
        let server = MockProtoServer::bind().await;
        let (server_side, conn) = tokio::join!(
            server.accept_worker_websocket_with_max_protocol_version(
                SAVED_ENTRY_POINT_SHORT_FORM_SINCE - 1
            ),
            gradient_worker_client::connection::ProtoConnection::open(server.url()),
        );
        (server_side, conn.unwrap())
    }

    #[tokio::test]
    async fn an_older_server_does_not_confirm_saved_entry_points() {
        let (mut server, conn) = connect_to_older_server().await;
        let (updater, reader) = make_updater("job-older-server".to_owned(), conn);
        let pump = pump_replies(
            reader,
            updater.cache_waiters.clone(),
            updater.known_derivation_waiters.clone(),
        );

        let (saved, ()) = tokio::join!(
            updater
                .wait_and_query_known_derivations(vec![("attr".into(), "/nix/store/d.drv".into())]),
            answer_that_every_path_is_known(&mut server)
        );

        assert!(saved.is_err(), "{saved:?}");
        pump.abort();
    }

    #[tokio::test]
    async fn a_reconnect_to_an_older_server_during_the_question_confirms_no_saved_entry_points() {
        let newer = MockProtoServer::bind().await;
        let (mut newer_server, conn) = tokio::join!(
            newer.accept(),
            gradient_worker_client::connection::ProtoConnection::open(newer.url()),
        );
        let (updater, _reader) = make_updater("job-reconnect".to_owned(), conn.unwrap());
        let (mut older_server, older_conn) = connect_to_older_server().await;
        let (older_writer, older_reader, _flush) = older_conn.split();
        let pump = pump_replies(
            older_reader,
            updater.cache_waiters.clone(),
            updater.known_derivation_waiters.clone(),
        );
        let reconnect = async {
            newer_server.recv().await.unwrap();
            updater.writer.detach();
            updater.writer.attach(older_writer).await.unwrap();
            answer_that_every_path_is_known(&mut older_server).await;
        };

        let (saved, ()) = tokio::join!(
            updater
                .wait_and_query_known_derivations(vec![("attr".into(), "/nix/store/d.drv".into())]),
            reconnect
        );

        assert!(saved.is_err(), "{saved:?}");
        pump.abort();
    }

    struct NoProgress;

    impl InputProgressSink for NoProgress {
        fn transfer(&self, _bytes_done: u64, _bytes_total: Option<u64>) {}
    }

    #[tokio::test]
    async fn request_input_sends_an_input_request_and_returns_the_result() {
        use gradient_wire::messages::ServerMessage;
        const REQUEST: &str =
            r#"{"builtin":"fetchTree","args":{"type":"tarball","url":"https://x"}}"#;
        let (conn, server_task, job_id) = server_then_client!("job-input", |sc| {
            let ClientMessage::InputRequest {
                job_id,
                request_id,
                request,
            } = sc.recv().await.unwrap()
            else {
                panic!("expected an InputRequest");
            };
            assert_eq!((job_id.as_str(), request.as_str()), ("job-input", REQUEST));
            sc.send(ServerMessage::InputResult {
                job_id,
                request_id,
                outcome: InputOutcome::Fetched {
                    response: r#"{"storePath":"/nix/store/aaaa-source"}"#.into(),
                },
            })
            .await
            .unwrap();
        });

        let (updater, mut reader) = make_updater(job_id, conn);
        let waiters = Arc::clone(&updater.input_waiters);
        let pump = tokio::spawn(async move {
            while let Some(msg) = reader.recv().await {
                if let ServerMessage::InputResult {
                    request_id,
                    outcome,
                    ..
                } = msg
                {
                    gradient_worker_client::correlation::deliver_input_result(
                        &waiters,
                        &request_id,
                        outcome,
                    );
                }
            }
        });

        let outcome = updater
            .request_input(REQUEST.into(), Arc::new(NoProgress))
            .await
            .unwrap();

        assert_eq!(
            outcome,
            InputOutcome::Fetched {
                response: r#"{"storePath":"/nix/store/aaaa-source"}"#.into()
            }
        );
        server_task.await.unwrap();
        pump.abort();
    }

    #[cfg(feature = "exec")]
    fn build_sample_exec_metrics() -> ExecMetrics {
        ExecMetrics {
            sequence: 1,
            window_ms: 10_000,
            cpu_avg: 0.5,
            cpu_max: 1.0,
            ram_avg_bytes: 1,
            ram_max_bytes: 2,
            ram_total_bytes: 4,
            disk_max_bytes: 1,
            disk_total_bytes: 8,
        }
    }

    #[tokio::test]
    async fn only_a_server_before_job_limits_needs_drv_files_pushed() {
        for (version, pushes) in [(JOB_LIMITS_SINCE - 1, true), (JOB_LIMITS_SINCE, false)] {
            let server = MockProtoServer::bind().await;
            let (_sc, conn) = tokio::join!(
                server.accept_worker_websocket_with_max_protocol_version(version),
                gradient_worker_client::connection::ProtoConnection::open(server.url()),
            );
            let (updater, _reader) = make_updater("job-a".to_owned(), conn.unwrap());

            assert_eq!(updater.should_push_drv_files(), pushes, "version {version}");
        }
    }

    #[cfg(feature = "exec")]
    fn is_program_started_job_update(msg: &ClientMessage) -> bool {
        matches!(
            msg,
            ClientMessage::JobUpdate {
                update: JobUpdateKind::ProgramStarted,
                ..
            }
        )
    }

    #[cfg(feature = "exec")]
    #[tokio::test]
    async fn sending_usage_window_is_skipped_for_protocol_version_67_and_later_job_update_still_reaches_server()
     {
        let server = MockProtoServer::bind().await;
        let (mut sc, conn) = tokio::join!(
            server.accept_worker_websocket_with_max_protocol_version(EXEC_METRICS_SINCE - 1),
            gradient_worker_client::connection::ProtoConnection::open(server.url()),
        );
        let (updater, _reader) = make_updater("job-a".to_owned(), conn.unwrap());
        assert_eq!(
            updater.writer.current_protocol_version(),
            Some(EXEC_METRICS_SINCE - 1)
        );
        let session = updater.writer.current_session().unwrap();

        updater
            .send_exec_metrics(build_sample_exec_metrics())
            .await
            .unwrap();
        updater.report_program_started().await.unwrap();

        assert!(updater.writer.is_current(session));
        let received = tokio::time::timeout(std::time::Duration::from_secs(5), sc.recv())
            .await
            .expect("the job update reaches the server")
            .unwrap();
        assert!(is_program_started_job_update(&received), "got {received:?}");
    }

    #[cfg(feature = "exec")]
    #[tokio::test]
    async fn a_usage_window_sent_while_disconnected_is_dropped_and_does_not_arrive_after_reconnect()
    {
        let server = MockProtoServer::bind().await;
        let (_sc, conn) = tokio::join!(
            server.accept(),
            gradient_worker_client::connection::ProtoConnection::open(server.url()),
        );
        let (updater, _reader) = make_updater("job-a".to_owned(), conn.unwrap());
        updater.writer.detach();

        updater
            .send_exec_metrics(build_sample_exec_metrics())
            .await
            .unwrap();

        let mut next = gradient_worker_client::testing::mock_session().await;
        updater.writer.attach(next.writer.clone()).await.unwrap();
        updater.report_program_started().await.unwrap();
        let received = tokio::time::timeout(std::time::Duration::from_secs(5), next.server.recv())
            .await
            .expect("the job update reaches the next session")
            .unwrap();
        assert!(is_program_started_job_update(&received), "got {received:?}");
    }
}
