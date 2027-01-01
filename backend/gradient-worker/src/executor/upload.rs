/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Every job kind is ending in this push of its own outputs and of the uncached paths they refer to.
//! Only a recursive Nix build leaves such paths; nothing else would ever upload them.
//! The gate that dispatched the job made its build closure complete in our cache first.
//! The server is requesting a substitute's runtime references itself.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use futures::FutureExt as _;
use gradient_util::store_path::nix_store_path;
use gradient_wire::messages::{
    BuildProgressPhase, BuildStage, CachedPath, MAX_NAR_SIZE_IN_MULTI_NAR, MAX_PROTO_BATCH_BYTES,
    chunk_by_encoded_size,
};
use gradient_wire::types::{ComputeStep, JobPhase, UploadedNar as BundledNar};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::NarUpload;
use super::compute::{RunningComputeJob, Step};
use crate::count::clamp_to_u32;
use crate::nix::store::LocalNixStore;
use crate::proto::job::JobUpdater;
use crate::proto::progress::{BuildProgressSink, Progress, Tally, report_during};
use gradient_worker_client::nar::{
    NarSource, PathMeta, PathMetaSource, UploadedNar, read_compress_nar,
};

const MAX_IN_FLIGHT_BUNDLES: usize = 4;

pub(crate) struct OutputNar<'a> {
    pub build_id: String,
    pub store_path: String,
    pub source: NarSource<'a>,
}

pub(crate) struct CompressedOutput<'a> {
    pub fallback_upload: NarUpload<'a>,
    pub nar_upload: BundledNar,
}

pub async fn push_outputs(
    updater: &mut JobUpdater,
    outputs: Vec<OutputNar<'_>>,
    output_cache_entries: Vec<CachedPath>,
    abort: &super::AbortSignal,
) -> Result<UploadedNar> {
    if outputs.is_empty() {
        return Ok(UploadedNar::default());
    }

    let reported = updater.wait_for_output_report();
    let downloads = wait_for_nar_downloads(&outputs);
    let mut downloads = std::pin::pin!(async {
        reported.await;
        downloads.await
    });
    let downloaded = downloads.as_mut().now_or_never().transpose()?.is_some();
    if downloaded {
        updater.report_stage(BuildStage::Upload).await?;
    }
    let mut seen = outputs
        .iter()
        .map(|output| nix_store_path(&output.store_path))
        .collect();
    let pending = uncached(updater, outputs, output_cache_entries).await?;
    let resolved = ResolvedMeta::of(&pending).await;
    let referenced = unseen_references(&pending, &resolved, &mut seen);
    let (mut progress, tallies) = upload_progress(updater, &pending, &resolved);
    let uploads = pending
        .into_iter()
        .map(|(cached, output)| NarUpload {
            tally: tallies[&output.build_id].clone(),
            cached,
            source: resolved.source(output.source),
        })
        .collect();
    let closure_updater = updater.concurrent();
    let mut upload = std::pin::pin!(async {
        let (mut uploaded, closure) = futures::try_join!(
            upload_job_outputs(updater, uploads, &resolved, abort),
            upload_unseen_closure(&closure_updater, referenced, seen, abort),
        )?;
        uploaded += closure;
        Ok(uploaded)
    });
    if !downloaded {
        tokio::select! {
            biased;
            uploaded = &mut upload => return uploaded,
            ended = downloads => ended?,
        }
        updater.report_stage(BuildStage::Upload).await?;
    }
    let uploaded = report_during(&mut progress, upload).await;
    for build in &mut progress {
        build.finish().await;
    }
    uploaded
}

async fn upload_unseen_closure(
    updater: &JobUpdater,
    referenced: Vec<OutputNar<'_>>,
    seen: HashSet<String>,
    abort: &super::AbortSignal,
) -> Result<UploadedNar> {
    updater.wait_for_output_report().await;
    let (pending, resolved) = uncached_closure(updater, referenced, seen).await?;
    let uploads = pending
        .into_iter()
        .map(|(cached, output)| NarUpload {
            tally: Tally::default(),
            cached,
            source: resolved.source(output.source),
        })
        .collect();
    upload_job_outputs(updater, uploads, &resolved, abort).await
}

fn wait_for_nar_downloads(outputs: &[OutputNar<'_>]) -> impl Future<Output = Result<()>> + use<> {
    let nars: Vec<_> = outputs
        .iter()
        .filter_map(|output| match &output.source {
            NarSource::Stream { nar, .. } => Some(Arc::clone(nar)),
            _ => None,
        })
        .collect();
    async move {
        futures::future::try_join_all(nars.iter().map(|nar| nar.wait_for_download())).await?;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct OutputCacheQuery {
    running: JoinSet<Result<Vec<CachedPath>>>,
    entries: Vec<CachedPath>,
}

impl OutputCacheQuery {
    pub(super) fn start(&mut self, updater: &JobUpdater, paths: Vec<String>) {
        if !paths.is_empty() && self.running.is_empty() {
            let updater = updater.concurrent();
            self.running
                .spawn(async move { updater.query_cached_paths(paths, Vec::new()).await });
        }
    }

    pub(super) async fn wait(&mut self) -> Result<Vec<CachedPath>> {
        if let Some(entries) = self.running.join_next().await {
            self.entries = entries??;
        }
        Ok(self.entries.clone())
    }
}

#[derive(Default)]
pub(super) struct OutputUploadState {
    has_upload_step: bool,
    pub(super) cache_query: OutputCacheQuery,
    output_reported: watch::Sender<bool>,
    upload_before_input_commit: JoinSet<Option<Result<UploadedNar>>>,
}

impl OutputUploadState {
    pub(super) fn new(steps: &[ComputeStep]) -> Self {
        Self {
            has_upload_step: steps.contains(&ComputeStep::Upload),
            ..Self::default()
        }
    }

    pub(super) fn start_upload(
        &mut self,
        store: Arc<LocalNixStore>,
        build_id: &str,
        store_paths: Vec<String>,
        updater: &JobUpdater,
        abort: &super::AbortSignal,
    ) {
        let Some(session) = updater.writer.current_session() else {
            return;
        };
        if !self.has_upload_step || !updater.server_supports_uncommitted_inputs() {
            return;
        }
        let mut updater = updater.concurrent();
        updater.output_reported = Some(self.output_reported.subscribe());
        let mut cache_query = std::mem::take(&mut self.cache_query);
        let (build_id, abort) = (build_id.to_owned(), abort.clone());
        self.upload_before_input_commit.spawn(async move {
            let outputs = store_paths
                .into_iter()
                .map(|store_path| OutputNar {
                    build_id: build_id.clone(),
                    store_path,
                    source: NarSource::Path {
                        meta: Some(&*store),
                    },
                })
                .collect();
            let writer = updater.writer.clone();
            tokio::select! {
                biased;
                () = writer.lost(session) => None,
                uploaded = upload_outputs_and_count(&mut updater, outputs, &mut cache_query, &abort) => {
                    Some(uploaded)
                }
            }
        });
    }

    async fn finish_upload(
        &mut self,
        updater: &mut JobUpdater,
        outputs: Vec<OutputNar<'_>>,
        abort: &super::AbortSignal,
    ) -> Result<UploadedNar> {
        self.output_reported.send_replace(true);
        match self.upload_before_input_commit.join_next().await {
            Some(Ok(Some(uploaded))) => uploaded,
            _ => upload_outputs_and_count(updater, outputs, &mut self.cache_query, abort).await,
        }
    }
}

async fn upload_outputs_and_count(
    updater: &mut JobUpdater,
    outputs: Vec<OutputNar<'_>>,
    cache_query: &mut OutputCacheQuery,
    abort: &super::AbortSignal,
) -> Result<UploadedNar> {
    let mut compress = updater.phase(JobPhase::Compress);
    compress.record(clamp_to_u32(outputs.len()), 0);
    let cache_entries = cache_query.wait().await.unwrap_or_default();
    let uploaded = push_outputs(updater, outputs, cache_entries, abort).await?;
    compress.record(0, uploaded.nar_size);
    Ok(uploaded)
}

pub(super) struct Upload;

#[async_trait]
impl Step for Upload {
    async fn before_first_step(&self, job: &mut RunningComputeJob<'_>) -> Result<()> {
        job.start_output_cache_lookup();
        Ok(())
    }

    async fn run(&self, job: &mut RunningComputeJob<'_>) -> Result<()> {
        let outputs = std::mem::take(&mut job.outputs);
        job.output_upload
            .finish_upload(job.updater, outputs, &job.abort)
            .await
            .map_err(|e| super::failure::classify_upload_build_failure(&job.build.build_id, e))?;
        job.executor
            .locally_built_unuploaded_derivations
            .remove_derivation_with_uploaded_outputs(&job.build.drv_path);
        Ok(())
    }
}

async fn upload_job_outputs(
    updater: &JobUpdater,
    uploads: Vec<NarUpload<'_>>,
    resolved: &ResolvedMeta,
    abort: &super::AbortSignal,
) -> Result<UploadedNar> {
    let (small, single) = split_small_uploads(updater, uploads, resolved);
    let small_output_upload = updater.concurrent();
    let single_path_upload = updater.concurrent();
    let (mut uploaded, large) = futures::try_join!(
        upload_small_outputs(&small_output_upload, small, abort),
        super::upload_all(&single_path_upload, single, Some(abort)),
    )?;
    uploaded += large;
    Ok(uploaded)
}

async fn upload_small_outputs(
    updater: &JobUpdater,
    small: Vec<(u64, NarUpload<'_>)>,
    abort: &super::AbortSignal,
) -> Result<UploadedNar> {
    use futures::stream::StreamExt as _;

    let bundles: Vec<_> = chunk_by_encoded_size(small, MAX_PROTO_BATCH_BYTES, |(nar_size, _)| {
        usize::try_from(*nar_size).unwrap_or(usize::MAX)
    })
    .into_iter()
    .map(|bundle| {
        let bundle_update = updater.concurrent();
        async move { upload_bundle_then_per_path(&bundle_update, bundle, abort).await }
    })
    .collect();
    let mut running = futures::stream::iter(bundles).buffer_unordered(MAX_IN_FLIGHT_BUNDLES);
    let mut total = UploadedNar::default();
    while let Some(uploaded) = running.next().await {
        total += uploaded?;
    }
    Ok(total)
}

async fn upload_bundle_then_per_path(
    updater: &JobUpdater,
    bundle: Vec<(u64, NarUpload<'_>)>,
    abort: &super::AbortSignal,
) -> Result<UploadedNar> {
    abort.check()?;
    let mut nar_compress = updater.phase(JobPhase::NarCompress);
    let (compressed, mut single) = split_outputs_for_compression(updater, bundle).await;
    nar_compress.record(clamp_to_u32(compressed.len()), 0);
    drop(nar_compress);
    let sent = sum_uploaded_sizes(&compressed);
    let rest = upload_small_outputs_together(updater, compressed).await?;
    let kept = sum_uploaded_sizes(&rest);
    single.extend(rest.into_iter().map(|output| output.fallback_upload));
    let mut uploaded = UploadedNar {
        nar_size: sent.nar_size - kept.nar_size,
        file_size: sent.file_size - kept.file_size,
    };
    uploaded += super::upload_all(updater, single, Some(abort)).await?;
    Ok(uploaded)
}

fn split_small_uploads<'a>(
    updater: &JobUpdater,
    uploads: Vec<NarUpload<'a>>,
    resolved: &ResolvedMeta,
) -> (Vec<(u64, NarUpload<'a>)>, Vec<NarUpload<'a>>) {
    if !updater.supports_multi_nar_requests() {
        return (Vec::new(), uploads);
    }
    let mut small = Vec::new();
    let mut single = Vec::new();
    for upload in uploads {
        let nar_size = upload
            .source
            .nar_size()
            .or_else(|| resolved.nar_size(&upload.cached.path));
        match nar_size {
            Some(nar_size) if nar_size <= MAX_NAR_SIZE_IN_MULTI_NAR => {
                small.push((nar_size, upload));
            }
            _ => single.push(upload),
        }
    }
    (small, single)
}

async fn split_outputs_for_compression<'a>(
    updater: &JobUpdater,
    uploads: Vec<(u64, NarUpload<'a>)>,
) -> (Vec<CompressedOutput<'a>>, Vec<NarUpload<'a>>) {
    let semaphores = updater.uploads.compression_semaphores();
    let compressions = uploads.into_iter().map(|(_, upload)| async move {
        let mut pending = updater.timeline.track_unfinished_upload();
        let downloaded = match &upload.source {
            NarSource::Stream { nar, .. } => {
                pending.set_waiting(true);
                nar.wait_for_download().await
            }
            _ => Ok(()),
        };
        pending.set_waiting(false);
        let nar_upload = match downloaded {
            Ok(()) => read_compress_nar(semaphores, &upload.cached.path, &upload.source).await,
            Err(e) => Err(e),
        };
        (upload, nar_upload)
    });
    let mut compressed = Vec::new();
    let mut uncompressed = Vec::new();
    for (upload, nar_upload) in futures::future::join_all(compressions).await {
        match nar_upload {
            Ok(nar_upload) => compressed.push(CompressedOutput {
                fallback_upload: upload,
                nar_upload,
            }),
            Err(e) => {
                tracing::debug!(store_path = %upload.cached.path, error = %e, "compressing a small output failed");
                uncompressed.push(upload);
            }
        }
    }
    (compressed, uncompressed)
}

fn sum_uploaded_sizes(outputs: &[CompressedOutput<'_>]) -> UploadedNar {
    let mut total = UploadedNar::default();
    for output in outputs {
        total += UploadedNar {
            nar_size: output.nar_upload.metadata.nar_size,
            file_size: output.nar_upload.metadata.file_size,
        };
    }
    total
}

pub(crate) async fn upload_small_outputs_together<'a>(
    updater: &JobUpdater,
    outputs: Vec<CompressedOutput<'a>>,
) -> Result<Vec<CompressedOutput<'a>>> {
    if !updater.supports_multi_nar_requests() {
        return Ok(outputs);
    }
    let (small, mut rest): (Vec<_>, Vec<_>) = outputs.into_iter().partition(|output| {
        output.nar_upload.metadata.nar_size <= MAX_NAR_SIZE_IN_MULTI_NAR
            && output.nar_upload.data.len() as u64 <= MAX_NAR_SIZE_IN_MULTI_NAR
    });
    for group in chunk_by_encoded_size(small, MAX_PROTO_BATCH_BYTES, |output| {
        let nar = &output.nar_upload;
        nar.data.len()
            + nar.store_path.len()
            + nar
                .metadata
                .references
                .iter()
                .map(String::len)
                .sum::<usize>()
    }) {
        let nars = group
            .iter()
            .map(|output| output.nar_upload.clone())
            .collect();
        let mut nar_push_guard = updater.phase(JobPhase::NarPush);
        let waits_for_report = !updater.is_output_reported();
        let mut timing = super::UploadTiming::start(updater);
        timing.transfer = Some(gradient_worker_client::throughput::UPLOAD.start_transfer());
        timing.set_waiting(waits_for_report);
        let rejected: HashMap<String, String> = updater
            .uploads
            .upload_outputs(&updater.upload_job(), nars)
            .await?
            .into_iter()
            .collect();
        let mut accepted_outputs = 0usize;
        let mut accepted_compressed_bytes = 0u64;
        for output in group {
            let nar = &output.nar_upload;
            match rejected.get(&nar.store_path) {
                Some(reason) => {
                    tracing::warn!(store_path = %nar.store_path, %reason, "The server does not store the bundled output. The worker can upload that output on its own.");
                    rest.push(output);
                }
                None => {
                    accepted_outputs += 1;
                    accepted_compressed_bytes += nar.metadata.file_size;
                    output
                        .fallback_upload
                        .tally
                        .count_transfer(nar.metadata.nar_size);
                }
            }
        }
        if accepted_outputs > 0 {
            if let Some(transfer) = timing.transfer.filter(|_| !waits_for_report) {
                transfer.finish(accepted_compressed_bytes);
            }
            nar_push_guard.record(clamp_to_u32(accepted_outputs), accepted_compressed_bytes);
        }
    }
    Ok(rest)
}

type Pending<'a> = Vec<(CachedPath, OutputNar<'a>)>;

async fn uncached_closure<'a>(
    updater: &JobUpdater,
    mut frontier: Vec<OutputNar<'a>>,
    mut seen: HashSet<String>,
) -> Result<(Pending<'a>, ResolvedMeta)> {
    let mut pending = Vec::new();
    let mut resolved = ResolvedMeta::default();
    while !frontier.is_empty() {
        let found = uncached(updater, frontier, Vec::new()).await?;
        let found_meta = ResolvedMeta::of(&found).await;
        frontier = unseen_references(&found, &found_meta, &mut seen);
        resolved.0.extend(found_meta.0);
        pending.extend(found);
    }
    Ok((pending, resolved))
}

async fn uncached<'a>(
    updater: &JobUpdater,
    outputs: Vec<OutputNar<'a>>,
    mut entries: Vec<CachedPath>,
) -> Result<Pending<'a>> {
    entries.retain(|entry| !entry.cached);
    let missing: HashSet<String> = entries.iter().map(|cp| nix_store_path(&cp.path)).collect();
    let (paths, sizes) = outputs
        .iter()
        .map(|o| (nix_store_path(&o.store_path), o.source.nar_size()))
        .filter(|(path, _)| !missing.contains(path))
        .unzip();
    entries.extend(super::query_fetched_paths(updater, paths, sizes).await?);
    let mut sources: HashMap<String, OutputNar<'a>> = outputs
        .into_iter()
        .map(|o| (nix_store_path(&o.store_path), o))
        .collect();
    Ok(entries
        .into_iter()
        .filter(|cp| !cp.cached)
        .filter_map(|cp| {
            sources
                .remove(&nix_store_path(&cp.path))
                .map(|output| (cp, output))
        })
        .collect())
}

fn unseen_references<'a>(
    found: &Pending<'a>,
    meta: &ResolvedMeta,
    seen: &mut HashSet<String>,
) -> Vec<OutputNar<'a>> {
    found
        .iter()
        .filter_map(|(cached, output)| match output.source {
            NarSource::Path { meta: Some(store) } => Some((cached, output, store)),
            _ => None,
        })
        .flat_map(|(cached, output, store)| {
            meta.references(&cached.path)
                .iter()
                .map(|reference| nix_store_path(reference))
                .filter(|reference| seen.insert(reference.clone()))
                .map(move |store_path| OutputNar {
                    build_id: output.build_id.clone(),
                    store_path,
                    source: NarSource::Path { meta: Some(store) },
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

fn upload_progress(
    updater: &JobUpdater,
    pending: &[(CachedPath, OutputNar<'_>)],
    resolved: &ResolvedMeta,
) -> (Vec<Progress<BuildProgressSink>>, HashMap<String, Tally>) {
    let mut totals: BTreeMap<&str, (Option<u64>, u32)> = BTreeMap::new();
    for (cached, output) in pending {
        let size = output
            .source
            .nar_size()
            .or_else(|| resolved.nar_size(&cached.path));
        let (bytes, paths) = totals.entry(&output.build_id).or_insert((Some(0), 0));
        *bytes = bytes.zip(size).map(|(had, more)| had + more);
        *paths += 1;
    }

    let mut tallies = HashMap::new();
    let progress = totals
        .into_iter()
        .map(|(build_id, (bytes, paths))| {
            let mut build = updater.build_progress(build_id.to_owned(), BuildProgressPhase::Upload);
            build.set_total(bytes, paths);
            tallies.insert(build_id.to_owned(), build.tally());
            build
        })
        .collect();
    (progress, tallies)
}

#[derive(Default)]
struct ResolvedMeta(HashMap<String, PathMeta>);

impl ResolvedMeta {
    fn references(&self, store_path: &str) -> &[String] {
        self.0
            .get(&nix_store_path(store_path))
            .map_or(&[], |meta| meta.references.as_slice())
    }

    async fn of(pending: &[(CachedPath, OutputNar<'_>)]) -> Self {
        let lookups = pending
            .iter()
            .filter_map(|(cached, output)| match output.source {
                NarSource::Path { meta: Some(meta) } => Some(async move {
                    let path = nix_store_path(&cached.path);
                    let found = meta.path_meta(&path).await;
                    found.map(|found| (path, found))
                }),
                _ => None,
            });
        Self(
            futures::future::join_all(lookups)
                .await
                .into_iter()
                .flatten()
                .collect(),
        )
    }

    fn nar_size(&self, store_path: &str) -> Option<u64> {
        self.0.get(&nix_store_path(store_path))?.nar_size
    }

    fn source<'a>(&'a self, source: NarSource<'a>) -> NarSource<'a> {
        match source {
            NarSource::Path { meta: Some(_) } => NarSource::Path { meta: Some(self) },
            other => other,
        }
    }
}

#[async_trait::async_trait]
impl PathMetaSource for ResolvedMeta {
    async fn path_meta(&self, store_path: &str) -> Option<PathMeta> {
        self.0.get(&nix_store_path(store_path)).cloned()
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "tests stand in for their peers by hand"
    )]

    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use gradient_test_support::prelude::MockProtoServer;
    use gradient_util::sync::Mutex;
    use gradient_wire::messages::{
        CachedPath, ClientMessage, JOB_LIMITS_SINCE, MAX_NAR_SIZE_IN_MULTI_NAR, PROTO_VERSIONS,
        ServerMessage,
    };
    use gradient_wire::types::{GrantTarget, UploadObject, UploadOutcome};

    use crate::executor::timeline::JobTimeline;
    use crate::proto::eval_cache_recv::EvalCacheReceiver;
    use crate::proto::job::JobUpdater;
    use gradient_worker_client::connection::reconnecting::ReconnectingWriter;
    use gradient_worker_client::connection::{ProtoConnection, ProtoReader};
    use gradient_worker_client::correlation::{
        AssignmentHandle, CacheWaiters, deliver_cache_reply,
    };
    use gradient_worker_client::nar::{NarReader, NarSource, read_compress_nar};
    use gradient_worker_client::nar_recv::NarReceiver;
    use gradient_worker_client::nar_send_compressed::CompressionSemaphores;
    use gradient_worker_client::upload::UploadClient;

    use super::{CompressedOutput, OutputNar, push_outputs, upload_small_outputs_together};

    fn uncached(path: &str) -> CachedPath {
        CachedPath {
            path: path.to_owned(),
            cached: false,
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

    /// The pump must route the `CacheStatus` answer as well as the upload handshake.
    /// [`push_outputs`] is asking the cache first and is timing out without that answer.
    fn pump(
        mut reader: ProtoReader,
        cache_waiters: CacheWaiters,
        uploads: UploadClient,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Some(msg) = reader.recv().await {
                match msg {
                    ServerMessage::CacheStatus { query_id, cached } => {
                        deliver_cache_reply(&cache_waiters, &query_id, Ok(cached));
                    }
                    msg => uploads.deliver(msg),
                }
            }
        })
    }

    fn updater(
        job: &str,
        writer: gradient_worker_client::connection::ProtoWriter,
        cache_waiters: CacheWaiters,
        uploads: UploadClient,
    ) -> JobUpdater {
        JobUpdater::new(
            job.to_owned(),
            AssignmentHandle::new("dispatch-1".to_owned()),
            ReconnectingWriter::attached_to(writer),
            cache_waiters,
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashMap::new())),
            NarReceiver::new(),
            EvalCacheReceiver::new(),
            Default::default(),
            None,
            JobTimeline::new(),
            uploads,
            crate::proto::job_log::JobLog::open(
                &std::env::temp_dir(),
                job,
                crate::proto::job_log::JOB_LOG_BUFFER_CAP,
            ),
        )
    }

    #[tokio::test]
    async fn the_uploads_settle_before_upload_all_returns() {
        const PATHS: usize = 3;

        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let mut sc = server.accept().await;
            let mut finished = Vec::new();
            while finished.len() < PATHS {
                match sc.recv().await.unwrap() {
                    ClientMessage::UploadRequest { request_id, .. } => sc
                        .send(ServerMessage::UploadGrant {
                            request_id,
                            target: GrantTarget::Passthrough { resume_offset: 0 },
                        })
                        .await
                        .unwrap(),
                    ClientMessage::UploadChunk { .. } => {}
                    ClientMessage::UploadFinished { request_id, .. } => finished.push(request_id),
                    other => panic!("unexpected {other:?}"),
                }
            }
            let withheld = finished.pop().unwrap();
            for request_id in finished {
                sc.send(ServerMessage::UploadCommitted {
                    request_id,
                    outcome: UploadOutcome::Ok,
                })
                .await
                .unwrap();
            }
            release_rx.await.unwrap();
            sc.send(ServerMessage::UploadCommitted {
                request_id: withheld,
                outcome: UploadOutcome::Ok,
            })
            .await
            .unwrap();
        });

        let conn = ProtoConnection::open(&url).await.unwrap();
        let (writer, reader, _flush) = conn.split();
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(writer.clone()), 8);
        let cache_waiters: CacheWaiters = Arc::new(Mutex::new(HashMap::new()));
        let updater = updater(
            "job-upload-settle",
            writer,
            cache_waiters.clone(),
            uploads.clone(),
        );
        let pump = pump(reader, cache_waiters, uploads);

        let task = tokio::spawn(async move {
            let sources = (0..PATHS)
                .map(|i| crate::executor::NarUpload {
                    cached: uncached(&format!("/nix/store/{}-p{i}", "a".repeat(32))),
                    source: NarSource::Raw {
                        nar: b"nar bytes".to_vec(),
                        references: Vec::new(),
                        deriver: None,
                        ca: None,
                    },
                    tally: Default::default(),
                })
                .collect();
            crate::executor::upload_all(&updater, sources, None)
                .await
                .unwrap();
            updater.timeline.snapshot().spans
        });

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !task.is_finished(),
            "an unacknowledged upload keeps the job open"
        );
        release_tx.send(()).unwrap();
        let spans = task.await.unwrap();
        let push = spans
            .iter()
            .position(|span| span.phase == super::JobPhase::NarPush)
            .unwrap();
        let parts_of_the_push: Vec<_> = spans
            .iter()
            .filter(|span| span.parent == Some(u32::try_from(push).unwrap()))
            .collect();
        for part in [
            super::JobPhase::NarCompress,
            super::JobPhase::SendingNarBytes,
            super::JobPhase::NarStoreWait,
        ] {
            let of_part = || parts_of_the_push.iter().filter(|span| span.phase == part);
            assert_eq!(
                of_part().map(|span| span.paths).sum::<u32>(),
                3,
                "{part:?} in {spans:?}"
            );
            let longest = of_part().map(|span| span.end_ms - span.start_ms).max();
            assert_eq!(
                longest >= Some(200),
                part == super::JobPhase::NarStoreWait,
                "{part:?} in {spans:?}"
            );
        }
        server_task.await.unwrap();
        pump.abort();
    }

    #[tokio::test]
    async fn push_outputs_pushes_exactly_what_it_is_given() {
        const JOB: &str = "job-push-outputs";
        let cached = format!("/nix/store/{}-cached", "c".repeat(32));
        let raw_path = format!("/nix/store/{}-raw", "r".repeat(32));
        let raw_nar = b"\x0d\x00\x00\x00\x00\x00\x00\x00nix-archive-1\x00\x00\x00".to_vec();

        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let cached_for_server = cached.clone();
        let server_task = tokio::spawn(async move {
            let mut sc = server
                .accept_worker_websocket_with_max_protocol_version(JOB_LIMITS_SINCE - 1)
                .await;
            let mut queried: Vec<String> = Vec::new();
            let mut opened: Vec<String> = Vec::new();
            loop {
                match sc.recv().await.unwrap() {
                    ClientMessage::CacheQuery {
                        query_id, paths, ..
                    } => {
                        queried.extend(paths.iter().cloned());
                        let cached: Vec<CachedPath> = paths
                            .into_iter()
                            .map(|p| CachedPath {
                                cached: p == cached_for_server,
                                ..uncached(&p)
                            })
                            .collect();
                        sc.send(ServerMessage::CacheStatus { query_id, cached })
                            .await
                            .unwrap();
                    }
                    ClientMessage::UploadRequest {
                        request_id,
                        object: UploadObject::Nar { store_path },
                        ..
                    } => {
                        opened.push(store_path);
                        sc.send(ServerMessage::UploadGrant {
                            request_id,
                            target: GrantTarget::Passthrough { resume_offset: 0 },
                        })
                        .await
                        .unwrap();
                    }
                    ClientMessage::UploadFinished { request_id, .. } => {
                        sc.send(ServerMessage::UploadCommitted {
                            request_id,
                            outcome: UploadOutcome::Ok,
                        })
                        .await
                        .unwrap();
                        break;
                    }
                    _ => {}
                }
            }
            (queried, opened)
        });

        let conn = ProtoConnection::open(&url).await.unwrap();
        let (writer, reader, _flush) = conn.split();
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(writer.clone()), 8);
        let cache_waiters: CacheWaiters = Arc::new(Mutex::new(HashMap::new()));
        let mut updater = updater(JOB, writer, cache_waiters.clone(), uploads.clone());
        let pump = pump(reader, cache_waiters, uploads);
        let (_tx, abort) = crate::executor::AbortSignal::channel();

        push_outputs(
            &mut updater,
            vec![
                OutputNar {
                    build_id: "b1".to_owned(),
                    store_path: cached.clone(),
                    source: NarSource::Path { meta: None },
                },
                OutputNar {
                    build_id: "b1".to_owned(),
                    store_path: raw_path.clone(),
                    source: NarSource::Raw {
                        nar: raw_nar,
                        references: vec![],
                        deriver: None,
                        ca: None,
                    },
                },
            ],
            Vec::new(),
            &abort,
        )
        .await
        .unwrap();

        let (queried, opened) = server_task.await.unwrap();
        assert_eq!(
            queried,
            vec![cached, raw_path.clone()],
            "only the two outputs are named"
        );
        assert_eq!(
            opened,
            vec![raw_path],
            "only the uncached output is streamed"
        );
        pump.abort();
    }

    #[tokio::test]
    async fn uncached_paths_an_output_refers_to_are_pushed_with_it() {
        use gradient_worker_client::nar::{PathMeta, PathMetaSource};

        let path = |name: &str| format!("/nix/store/{}-{name}", "q".repeat(32));
        let (output, produced, nested, input) =
            (path("out"), path("produced"), path("nested"), path("input"));

        struct Store(HashMap<String, Vec<String>>);

        #[async_trait::async_trait]
        impl PathMetaSource for Store {
            async fn path_meta(&self, store_path: &str) -> Option<PathMeta> {
                Some(PathMeta {
                    nar_size: Some(1),
                    references: self.0.get(store_path)?.clone(),
                    ..Default::default()
                })
            }
        }

        let store: &'static Store = Box::leak(Box::new(Store(HashMap::from([
            (
                output.clone(),
                vec![output.clone(), produced.clone(), input.clone()],
            ),
            (produced.clone(), vec![nested.clone(), input.clone()]),
            (nested.clone(), vec![]),
            (input.clone(), vec![]),
        ]))));

        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let cached_input = input.clone();
        let server_task = tokio::spawn(async move {
            let mut sc = server.accept().await;
            let mut queried: Vec<Vec<String>> = Vec::new();
            let mut opened: Vec<String> = Vec::new();
            while opened.len() < 3 {
                match sc.recv().await.unwrap() {
                    ClientMessage::CacheQuery {
                        query_id, paths, ..
                    } => {
                        queried.push(paths.clone());
                        let cached = paths
                            .into_iter()
                            .map(|p| CachedPath {
                                cached: p == cached_input,
                                ..uncached(&p)
                            })
                            .collect();
                        sc.send(ServerMessage::CacheStatus { query_id, cached })
                            .await
                            .unwrap();
                    }
                    ClientMessage::UploadRequest {
                        object: UploadObject::Nar { store_path },
                        ..
                    } => opened.push(store_path),
                    _ => {}
                }
            }
            (queried, opened)
        });

        let conn = ProtoConnection::open(&url).await.unwrap();
        let (writer, reader, _flush) = conn.split();
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(writer.clone()), 8);
        let cache_waiters: CacheWaiters = Arc::new(Mutex::new(HashMap::new()));
        let mut updater = updater(
            "job-recursive-nix",
            writer,
            cache_waiters.clone(),
            uploads.clone(),
        );
        let pump = pump(reader, cache_waiters, uploads);
        let (_tx, abort) = crate::executor::AbortSignal::channel();

        let push = tokio::spawn(async move {
            let _ = push_outputs(
                &mut updater,
                vec![OutputNar {
                    build_id: "b1".to_owned(),
                    store_path: output.clone(),
                    source: NarSource::Path { meta: Some(store) },
                }],
                Vec::new(),
                &abort,
            )
            .await;
        });

        let (queried, mut opened) = server_task.await.unwrap();
        push.abort();
        opened.sort_unstable();
        let mut expected = vec![path("out"), path("produced"), path("nested")];
        expected.sort_unstable();
        assert_eq!(opened, expected);
        assert_eq!(
            queried,
            vec![
                vec![path("out")],
                vec![path("produced"), path("input")],
                vec![path("nested")],
            ],
            "a cached reference is not followed"
        );
        pump.abort();
    }

    #[tokio::test]
    async fn an_early_upload_the_server_refuses_is_repeated_after_the_output_report() {
        use gradient_worker_client::nar::{PathMeta, PathMetaSource};

        struct Store;

        #[async_trait::async_trait]
        impl PathMetaSource for Store {
            async fn path_meta(&self, _store_path: &str) -> Option<PathMeta> {
                Some(PathMeta {
                    nar_size: Some(MAX_NAR_SIZE_IN_MULTI_NAR + 1),
                    ..Default::default()
                })
            }
        }

        let output = format!("/nix/store/{}-out", "y".repeat(32));
        let session = gradient_worker_client::testing::mock_session().await;
        let mut server = session.server;
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(session.writer.clone()), 1);
        let cache_waiters: CacheWaiters = Arc::default();
        let mut updater = updater(
            "job-early-refused",
            session.writer.clone(),
            cache_waiters.clone(),
            uploads.clone(),
        );
        let (reported, receiver) = tokio::sync::watch::channel(false);
        updater.output_reported = Some(receiver);
        let pump = pump(session.reader, cache_waiters, uploads.clone());
        let output_to_push = OutputNar {
            build_id: "b1".to_owned(),
            store_path: output.clone(),
            source: NarSource::Path { meta: Some(&Store) },
        };
        let push = tokio::spawn(async move {
            let (_tx, abort) = crate::executor::AbortSignal::channel();
            push_outputs(
                &mut updater,
                vec![output_to_push],
                vec![uncached(&output)],
                &abort,
            )
            .await
        });

        let ClientMessage::UploadRequest { request_id, .. } = server.recv().await.unwrap() else {
            panic!("the upload starts before the output report")
        };
        server
            .send(ServerMessage::UploadCommitted {
                request_id,
                outcome: UploadOutcome::EarlyUploadLimitReached {
                    reason: "full".into(),
                },
            })
            .await
            .unwrap();
        let other_object = UploadObject::ExecOutput {
            job: "other".into(),
            path: "other".into(),
        };
        let other_job = gradient_worker_client::testing::upload_job("other");
        let free_slot = uploads.start(&other_job, other_object, u64::MAX);
        let free_slot = tokio::time::timeout(Duration::from_secs(5), free_slot).await;
        drop(
            free_slot
                .expect("a refused upload keeps no upload slot")
                .unwrap(),
        );
        let early = tokio::time::timeout(Duration::from_millis(100), server.recv()).await;
        assert!(early.is_err(), "{early:?}");
        assert!(!push.is_finished());

        reported.send_replace(true);
        loop {
            if let ClientMessage::UploadRequest { .. } = server.recv().await.unwrap() {
                break;
            }
        }
        push.abort();
        pump.abort();
    }

    #[tokio::test]
    async fn references_of_an_output_are_looked_up_only_after_the_output_report() {
        use gradient_worker_client::nar::{PathMeta, PathMetaSource};

        struct Store(String);

        #[async_trait::async_trait]
        impl PathMetaSource for Store {
            async fn path_meta(&self, _store_path: &str) -> Option<PathMeta> {
                Some(PathMeta {
                    references: vec![self.0.clone()],
                    nar_size: Some(1),
                    ..Default::default()
                })
            }
        }

        let path = |name: &str| format!("/nix/store/{}-{name}", "y".repeat(32));
        let (output, input) = (path("out"), path("input"));
        let store: &'static Store = Box::leak(Box::new(Store(input.clone())));
        let session = gradient_worker_client::testing::mock_session().await;
        let mut server = session.server;
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(session.writer.clone()), 8);
        let cache_waiters: CacheWaiters = Arc::default();
        let mut updater = updater(
            "job-early-references",
            session.writer.clone(),
            cache_waiters.clone(),
            uploads.clone(),
        );
        let (reported, receiver) = tokio::sync::watch::channel(false);
        updater.output_reported = Some(receiver);
        let pump = pump(session.reader, cache_waiters, uploads);
        let output_to_push = OutputNar {
            build_id: "b1".to_owned(),
            store_path: output.clone(),
            source: NarSource::Path { meta: Some(store) },
        };
        let push = tokio::spawn(async move {
            let (_tx, abort) = crate::executor::AbortSignal::channel();
            let _ = push_outputs(
                &mut updater,
                vec![output_to_push],
                vec![uncached(&output)],
                &abort,
            )
            .await;
        });

        let first = server.recv().await.unwrap();
        assert!(
            matches!(first, ClientMessage::UploadRequest { .. }),
            "{first:?}"
        );
        let early = tokio::time::timeout(Duration::from_millis(100), server.recv()).await;
        assert!(early.is_err(), "{early:?}");

        reported.send_replace(true);
        let queried = loop {
            if let ClientMessage::CacheQuery { paths, .. } = server.recv().await.unwrap() {
                break paths;
            }
        };
        assert_eq!(queried, [input]);
        push.abort();
        pump.abort();
    }

    #[tokio::test]
    async fn an_output_missing_during_the_build_uploads_before_the_cache_answers_for_its_references()
     {
        use gradient_worker_client::nar::{PathMeta, PathMetaSource};

        let path = |name: &str| format!("/nix/store/{}-{name}", "w".repeat(32));
        let (missing, landed_later, input) = (path("out"), path("dev"), path("input"));

        struct Store(String);

        #[async_trait::async_trait]
        impl PathMetaSource for Store {
            async fn path_meta(&self, _store_path: &str) -> Option<PathMeta> {
                Some(PathMeta {
                    nar_size: Some(1),
                    references: vec![self.0.clone()],
                    ..Default::default()
                })
            }
        }

        let store: &'static Store = Box::leak(Box::new(Store(input.clone())));
        let output = |store_path: &str| OutputNar {
            build_id: "b1".to_owned(),
            store_path: store_path.to_owned(),
            source: NarSource::Path { meta: Some(store) },
        };

        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let landed_path = landed_later.clone();
        let server_task = tokio::spawn(async move {
            let mut sc = server
                .accept_worker_websocket_with_max_protocol_version(JOB_LIMITS_SINCE - 1)
                .await;
            let mut queried: Vec<Vec<String>> = Vec::new();
            loop {
                match sc.recv().await.unwrap() {
                    ClientMessage::CacheQuery {
                        query_id, paths, ..
                    } => {
                        queried.push(paths.clone());
                        if paths.contains(&landed_path) {
                            let cached = paths
                                .iter()
                                .map(|p| CachedPath {
                                    cached: true,
                                    ..uncached(p)
                                })
                                .collect();
                            sc.send(ServerMessage::CacheStatus { query_id, cached })
                                .await
                                .unwrap();
                        }
                    }
                    ClientMessage::UploadRequest {
                        object: UploadObject::Nar { store_path },
                        ..
                    } => return (queried, store_path),
                    _ => {}
                }
            }
        });

        let conn = ProtoConnection::open(&url).await.unwrap();
        let (writer, reader, _flush) = conn.split();
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(writer.clone()), 8);
        let cache_waiters: CacheWaiters = Arc::new(Mutex::new(HashMap::new()));
        let mut updater = updater(
            "job-early-cache-answer",
            writer,
            cache_waiters.clone(),
            uploads.clone(),
        );
        let pump = pump(reader, cache_waiters, uploads);
        let (_tx, abort) = crate::executor::AbortSignal::channel();
        let output_cache_entries = vec![
            uncached(&missing),
            CachedPath {
                cached: true,
                ..uncached(&landed_later)
            },
        ];
        let outputs = vec![output(&missing), output(&landed_later)];
        let push = tokio::spawn(async move {
            let _ = push_outputs(&mut updater, outputs, output_cache_entries, &abort).await;
        });

        let (queried, uploaded) = tokio::time::timeout(Duration::from_secs(10), server_task)
            .await
            .expect("the upload starts without the answer for the references")
            .unwrap();

        push.abort();
        pump.abort();
        assert_eq!(uploaded, missing);
        assert_eq!(
            queried.first(),
            Some(&vec![landed_later]),
            "only an output reported as cached is asked for again"
        );
        assert!(
            queried.iter().flatten().all(|p| *p != missing),
            "{queried:?}"
        );
    }

    #[tokio::test]
    async fn push_outputs_uploads_uncached_input_addressed_reference_and_output() {
        use gradient_worker_client::nar::{PathMeta, PathMetaSource};

        let temporary_build_output_directory = tempfile::TempDir::new().unwrap();
        std::fs::write(
            temporary_build_output_directory.path().join("hello"),
            b"output",
        )
        .unwrap();
        let output = temporary_build_output_directory
            .path()
            .to_str()
            .unwrap()
            .to_owned();
        let temporary_input_addressed_store_path_content_directory =
            tempfile::TempDir::new().unwrap();
        let input_addressed_store_path_referenced_by_output =
            temporary_input_addressed_store_path_content_directory
                .path()
                .to_str()
                .unwrap()
                .to_owned();

        struct Store(HashMap<String, PathMeta>);

        #[async_trait::async_trait]
        impl PathMetaSource for Store {
            async fn path_meta(&self, store_path: &str) -> Option<PathMeta> {
                self.0.get(store_path).cloned()
            }
        }

        let store: &'static Store = Box::leak(Box::new(Store(HashMap::from([
            (
                output.clone(),
                PathMeta {
                    references: vec![input_addressed_store_path_referenced_by_output.clone()],
                    ..Default::default()
                },
            ),
            (
                input_addressed_store_path_referenced_by_output.clone(),
                PathMeta {
                    nar_size: Some(1),
                    ..Default::default()
                },
            ),
        ]))));

        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let received_upload_store_paths: Arc<Mutex<Vec<String>>> = Arc::default();
        let received_by_server = received_upload_store_paths.clone();
        let server_task = tokio::spawn(async move {
            let mut sc = server
                .accept_worker_websocket_with_max_protocol_version(JOB_LIMITS_SINCE - 1)
                .await;
            loop {
                match sc.recv().await.unwrap() {
                    ClientMessage::CacheQuery {
                        query_id, paths, ..
                    } => {
                        let cached = paths.iter().map(|p| uncached(p)).collect();
                        sc.send(ServerMessage::CacheStatus { query_id, cached })
                            .await
                            .unwrap();
                    }
                    ClientMessage::UploadRequest {
                        request_id,
                        object: UploadObject::Nar { store_path },
                        ..
                    } => {
                        received_by_server.lock().push(store_path);
                        sc.send(ServerMessage::UploadGrant {
                            request_id,
                            target: GrantTarget::Passthrough { resume_offset: 0 },
                        })
                        .await
                        .unwrap();
                    }
                    ClientMessage::UploadFinished { request_id, .. } => {
                        sc.send(ServerMessage::UploadCommitted {
                            request_id,
                            outcome: UploadOutcome::Ok,
                        })
                        .await
                        .unwrap();
                    }
                    _ => {}
                }
            }
        });

        let conn = ProtoConnection::open(&url).await.unwrap();
        let (writer, reader, _flush) = conn.split();
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(writer.clone()), 8);
        let cache_waiters: CacheWaiters = Arc::new(Mutex::new(HashMap::new()));
        let mut updater = updater(
            "job-referenced-store-path",
            writer,
            cache_waiters.clone(),
            uploads.clone(),
        );
        let pump = pump(reader, cache_waiters, uploads);
        let (_tx, abort) = crate::executor::AbortSignal::channel();

        let pushed = tokio::time::timeout(
            Duration::from_secs(30),
            push_outputs(
                &mut updater,
                vec![OutputNar {
                    build_id: "b1".to_owned(),
                    store_path: output.clone(),
                    source: NarSource::Path { meta: Some(store) },
                }],
                Vec::new(),
                &abort,
            ),
        )
        .await
        .expect("The push finishes.");

        server_task.abort();
        pump.abort();
        assert!(pushed.is_ok(), "{pushed:?}");
        let mut received = received_upload_store_paths.lock().clone();
        received.sort_unstable();
        let mut expected = vec![output, input_addressed_store_path_referenced_by_output];
        expected.sort_unstable();
        assert_eq!(received, expected);
    }

    #[tokio::test]
    async fn each_build_reports_the_upload_of_its_own_uncached_outputs() {
        use gradient_wire::messages::BuildProgressPhase;

        let path = |name: &str| format!("/nix/store/{}-{name}", "p".repeat(32));
        let raw = |len: usize| NarSource::Raw {
            nar: vec![0u8; len],
            references: vec![],
            deriver: None,
            ca: None,
        };
        let cached = path("cached");

        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let cached_for_server = cached.clone();
        let server_task = tokio::spawn(async move {
            let mut sc = server.accept().await;
            let mut reports = Vec::new();
            while reports.len() < 2 {
                match sc.recv().await.unwrap() {
                    ClientMessage::CacheQuery {
                        query_id, paths, ..
                    } => {
                        let cached = paths
                            .into_iter()
                            .map(|p| CachedPath {
                                cached: p == cached_for_server,
                                ..uncached(&p)
                            })
                            .collect();
                        sc.send(ServerMessage::CacheStatus { query_id, cached })
                            .await
                            .unwrap();
                    }
                    ClientMessage::UploadRequest { request_id, .. } => sc
                        .send(ServerMessage::UploadGrant {
                            request_id,
                            target: GrantTarget::Passthrough { resume_offset: 0 },
                        })
                        .await
                        .unwrap(),
                    ClientMessage::UploadFinished { request_id, .. } => sc
                        .send(ServerMessage::UploadCommitted {
                            request_id,
                            outcome: UploadOutcome::Ok,
                        })
                        .await
                        .unwrap(),
                    ClientMessage::UploadOutputs { request_id, .. } => sc
                        .send(ServerMessage::UploadPathResults {
                            request_id,
                            rejected: vec![],
                        })
                        .await
                        .unwrap(),
                    ClientMessage::BuildProgress {
                        build_id,
                        phase,
                        bytes_done,
                        bytes_total,
                        paths_done,
                        paths_total,
                        ..
                    } => reports.push((
                        build_id,
                        phase,
                        bytes_done,
                        bytes_total,
                        paths_done,
                        paths_total,
                    )),
                    _ => {}
                }
            }
            reports.sort_by(|a, b| a.0.cmp(&b.0));
            reports
        });

        let conn = ProtoConnection::open(&url).await.unwrap();
        let (writer, reader, _flush) = conn.split();
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(writer.clone()), 8);
        let cache_waiters: CacheWaiters = Arc::new(Mutex::new(HashMap::new()));
        let mut updater = updater(
            "job-upload-progress",
            writer,
            cache_waiters.clone(),
            uploads.clone(),
        );
        let pump = pump(reader, cache_waiters, uploads);
        let (_tx, abort) = crate::executor::AbortSignal::channel();
        let output = |build_id: &str, store_path: String, source| OutputNar {
            build_id: build_id.to_owned(),
            store_path,
            source,
        };

        push_outputs(
            &mut updater,
            vec![
                output("b1", path("one"), raw(100)),
                output("b1", path("two"), raw(50)),
                output("b2", cached, raw(999)),
                output("b2", path("three"), raw(30)),
            ],
            Vec::new(),
            &abort,
        )
        .await
        .unwrap();

        let upload = BuildProgressPhase::Upload;
        assert_eq!(
            server_task.await.unwrap(),
            vec![
                ("b1".to_owned(), upload, 150, Some(150), 2, Some(2)),
                ("b2".to_owned(), upload, 30, Some(30), 1, Some(1)),
            ]
        );
        pump.abort();
    }

    #[tokio::test]
    async fn a_failed_upload_ends_its_open_parts_in_the_timeline() {
        use crate::executor::{ActiveUploadParts, PushSpans};
        use gradient_wire::types::JobPhase;

        let session = gradient_worker_client::testing::mock_session().await;
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(session.writer.clone()), 8);
        let updater = updater(
            "job-open-parts",
            session.writer.clone(),
            Arc::default(),
            uploads,
        );
        let spans = PushSpans::start(&updater);
        spans.granted();
        let mut unfinished = ActiveUploadParts::new(&spans);
        unfinished.start(JobPhase::SendingNarBytes);
        unfinished.start(JobPhase::SendingNarBytes);
        drop(unfinished);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let snapshot = updater.timeline.snapshot();
        let recorded = snapshot.spans;
        let sending = recorded
            .iter()
            .find(|span| span.phase == JobPhase::SendingNarBytes)
            .unwrap();
        assert_eq!(sending.paths, 0);
        assert!(sending.end_ms + 50 <= snapshot.elapsed_ms, "{recorded:?}");
    }

    struct TwoOpenNarReader {
        opened_reader_count: Arc<AtomicUsize>,
    }

    impl NarReader for TwoOpenNarReader {
        fn open(&self) -> anyhow::Result<Box<dyn std::io::Read + Send + '_>> {
            self.opened_reader_count.fetch_add(1, Ordering::SeqCst);
            for _ in 0..1000 {
                if self.opened_reader_count.load(Ordering::SeqCst) == 2 {
                    return Ok(Box::new(&b"nar"[..]));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            anyhow::bail!("no second NAR was opened")
        }
    }

    #[tokio::test]
    async fn the_outputs_of_a_bundle_are_compressed_at_the_same_time() {
        if std::thread::available_parallelism().map_or(1, |cores| cores.get()) < 3 {
            return;
        }
        let session = gradient_worker_client::testing::mock_session().await;
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(session.writer.clone()), 8);
        let updater = updater(
            "job-parallel-compression",
            session.writer.clone(),
            Arc::default(),
            uploads,
        );
        let opened_reader_count = Arc::new(AtomicUsize::new(0));
        let outputs = ["a", "b"].map(|name| {
            let upload = crate::executor::NarUpload {
                cached: uncached(&format!("/nix/store/{}-{name}", name.repeat(32))),
                source: NarSource::Stream {
                    nar: Arc::new(TwoOpenNarReader {
                        opened_reader_count: opened_reader_count.clone(),
                    }),
                    nar_size: 3,
                    nar_hash: gradient_worker_client::nar::sha256_nix32(b"nar"),
                    references: vec![],
                    deriver: None,
                    ca: None,
                },
                tally: Default::default(),
            };
            (3, upload)
        });

        let (compressed, single) =
            super::split_outputs_for_compression(&updater, outputs.into()).await;

        assert_eq!((compressed.len(), single.len()), (2, 0));
    }

    async fn compressed_output(name: &str, nar_len: usize) -> CompressedOutput<'static> {
        let path = format!("/nix/store/{}-{name}", "s".repeat(32));
        let source = NarSource::Raw {
            nar: vec![7u8; nar_len],
            references: vec![],
            deriver: None,
            ca: None,
        };
        let nar_upload = read_compress_nar(&CompressionSemaphores::default(), &path, &source)
            .await
            .unwrap();
        CompressedOutput {
            fallback_upload: crate::executor::NarUpload {
                cached: uncached(&path),
                source,
                tally: Default::default(),
            },
            nar_upload,
        }
    }

    async fn upload_with_server_capped_at(
        max_protocol_version: u16,
        outputs: Vec<CompressedOutput<'static>>,
    ) -> (Vec<String>, Vec<&'static str>) {
        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let received: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        let received_by_server = received.clone();
        let server_task = tokio::spawn(async move {
            let mut sc = server
                .accept_worker_websocket_with_max_protocol_version(max_protocol_version)
                .await;
            while let Ok(msg) = sc.recv().await {
                received_by_server.lock().push(msg.variant_name());
                if let ClientMessage::UploadOutputs { request_id, .. } = msg {
                    sc.send(ServerMessage::UploadPathResults {
                        request_id,
                        rejected: vec![],
                    })
                    .await
                    .unwrap();
                }
            }
        });

        let conn = ProtoConnection::open(&url).await.unwrap();
        let (writer, reader, _flush) = conn.split();
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(writer.clone()), 8);
        let cache_waiters: CacheWaiters = Arc::new(Mutex::new(HashMap::new()));
        let updater = updater(
            "job-bundled-outputs",
            writer,
            cache_waiters.clone(),
            uploads.clone(),
        );
        let pump = pump(reader, cache_waiters, uploads);

        let rest = upload_small_outputs_together(&updater, outputs)
            .await
            .unwrap();

        server_task.abort();
        pump.abort();
        let rest = rest
            .into_iter()
            .map(|output| output.nar_upload.store_path)
            .collect();
        let received = received.lock().clone();
        (rest, received)
    }

    fn count_of(received: &[&str], variant: &str) -> usize {
        received.iter().filter(|name| **name == variant).count()
    }

    #[tokio::test]
    async fn outputs_up_to_1_mib_use_one_message_and_larger_ones_the_grant() {
        let small_a = compressed_output("small-a", 1024).await;
        let small_b = compressed_output(
            "small-b",
            usize::try_from(MAX_NAR_SIZE_IN_MULTI_NAR).unwrap(),
        )
        .await;
        let big = compressed_output(
            "big",
            2 * usize::try_from(MAX_NAR_SIZE_IN_MULTI_NAR).unwrap(),
        )
        .await;
        let big_path = big.nar_upload.store_path.clone();

        let (rest, received) =
            upload_with_server_capped_at(*PROTO_VERSIONS.end(), vec![small_a, big, small_b]).await;

        assert_eq!(count_of(&received, "UploadOutputs"), 1);
        assert_eq!(count_of(&received, "UploadRequest"), 0);
        assert_eq!(rest, vec![big_path]);
    }

    #[tokio::test]
    async fn an_older_server_gets_every_output_through_the_upload_grant() {
        let small_a = compressed_output("small-a", 1024).await;
        let small_b = compressed_output("small-b", 2048).await;
        let expected = vec![
            small_a.nar_upload.store_path.clone(),
            small_b.nar_upload.store_path.clone(),
        ];

        let (rest, received) =
            upload_with_server_capped_at(JOB_LIMITS_SINCE - 1, vec![small_a, small_b]).await;

        assert_eq!(count_of(&received, "UploadOutputs"), 0);
        assert_eq!(rest, expected);
    }

    #[tokio::test]
    async fn a_bundled_output_the_server_rejects_is_uploaded_through_the_grant() {
        let path = |name: &str| format!("/nix/store/{}-{name}", "f".repeat(32));
        let (kept, refused) = (path("kept"), path("refused"));

        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let refused_by_server = refused.clone();
        let bundled: Arc<Mutex<Vec<String>>> = Arc::default();
        let granted: Arc<Mutex<Vec<String>>> = Arc::default();
        let (bundled_by_server, granted_by_server) = (bundled.clone(), granted.clone());
        let server_task = tokio::spawn(async move {
            let mut sc = server.accept().await;
            loop {
                match sc.recv().await.unwrap() {
                    ClientMessage::CacheQuery {
                        query_id, paths, ..
                    } => {
                        let cached = paths.iter().map(|p| uncached(p)).collect();
                        sc.send(ServerMessage::CacheStatus { query_id, cached })
                            .await
                            .unwrap();
                    }
                    ClientMessage::UploadOutputs {
                        request_id, nars, ..
                    } => {
                        bundled_by_server
                            .lock()
                            .extend(nars.into_iter().map(|nar| nar.store_path));
                        sc.send(ServerMessage::UploadPathResults {
                            request_id,
                            rejected: vec![(refused_by_server.clone(), "corrupt".to_owned())],
                        })
                        .await
                        .unwrap();
                    }
                    ClientMessage::UploadRequest {
                        request_id,
                        object: UploadObject::Nar { store_path },
                        ..
                    } => {
                        granted_by_server.lock().push(store_path);
                        sc.send(ServerMessage::UploadGrant {
                            request_id,
                            target: GrantTarget::Passthrough { resume_offset: 0 },
                        })
                        .await
                        .unwrap();
                    }
                    ClientMessage::UploadFinished { request_id, .. } => {
                        sc.send(ServerMessage::UploadCommitted {
                            request_id,
                            outcome: UploadOutcome::Ok,
                        })
                        .await
                        .unwrap();
                    }
                    _ => {}
                }
            }
        });

        let conn = ProtoConnection::open(&url).await.unwrap();
        let (writer, reader, _flush) = conn.split();
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(writer.clone()), 8);
        let cache_waiters: CacheWaiters = Arc::new(Mutex::new(HashMap::new()));
        let mut updater = updater(
            "job-bundle-rejected",
            writer,
            cache_waiters.clone(),
            uploads.clone(),
        );
        let pump = pump(reader, cache_waiters, uploads);
        let (_tx, abort) = crate::executor::AbortSignal::channel();
        let raw = |store_path: &str| OutputNar {
            build_id: "b1".to_owned(),
            store_path: store_path.to_owned(),
            source: NarSource::Raw {
                nar: vec![3u8; 64],
                references: vec![],
                deriver: None,
                ca: None,
            },
        };

        tokio::time::timeout(
            Duration::from_secs(30),
            push_outputs(
                &mut updater,
                vec![raw(&kept), raw(&refused)],
                Vec::new(),
                &abort,
            ),
        )
        .await
        .expect("The push finishes.")
        .unwrap();

        server_task.abort();
        pump.abort();
        let mut bundled = bundled.lock().clone();
        bundled.sort_unstable();
        assert_eq!(bundled, vec![kept, refused.clone()]);
        assert_eq!(*granted.lock(), vec![refused]);
    }

    #[tokio::test]
    async fn a_bundled_output_records_a_nar_push_span() {
        let path = |name: &str| format!("/nix/store/{}-{name}", "e".repeat(32));
        let (first, second) = (path("first"), path("second"));

        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let server_task = tokio::spawn(async move {
            let mut sc = server.accept().await;
            loop {
                match sc.recv().await.unwrap() {
                    ClientMessage::CacheQuery {
                        query_id, paths, ..
                    } => {
                        let cached = paths.iter().map(|p| uncached(p)).collect();
                        sc.send(ServerMessage::CacheStatus { query_id, cached })
                            .await
                            .unwrap();
                    }
                    ClientMessage::UploadOutputs { request_id, .. } => {
                        sc.send(ServerMessage::UploadPathResults {
                            request_id,
                            rejected: Vec::new(),
                        })
                        .await
                        .unwrap();
                    }
                    _ => {}
                }
            }
        });

        let conn = ProtoConnection::open(&url).await.unwrap();
        let (writer, reader, _flush) = conn.split();
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(writer.clone()), 8);
        let cache_waiters: CacheWaiters = Arc::new(Mutex::new(HashMap::new()));
        let mut updater = updater(
            "job-bundle-span",
            writer,
            cache_waiters.clone(),
            uploads.clone(),
        );
        let pump = pump(reader, cache_waiters, uploads);
        let (_tx, abort) = crate::executor::AbortSignal::channel();
        let raw = |store_path: &str| OutputNar {
            build_id: "b1".to_owned(),
            store_path: store_path.to_owned(),
            source: NarSource::Raw {
                nar: vec![3u8; 64],
                references: vec![],
                deriver: None,
                ca: None,
            },
        };

        {
            let _compress = updater.phase(super::JobPhase::Compress);
            tokio::time::timeout(
                Duration::from_secs(30),
                push_outputs(
                    &mut updater,
                    vec![raw(&first), raw(&second)],
                    Vec::new(),
                    &abort,
                ),
            )
            .await
            .expect("The push finishes.")
            .unwrap();
        }

        server_task.abort();
        pump.abort();
        let spans = updater.timeline.snapshot().spans;
        let nar_push = spans
            .iter()
            .find(|span| span.phase == super::JobPhase::NarPush)
            .expect("bundled upload records a NarPush span");
        assert_eq!(nar_push.parent, Some(0));
        assert_eq!(nar_push.paths, 2);
        let nar_compress = spans
            .iter()
            .find(|span| span.phase == super::JobPhase::NarCompress)
            .expect("bundled upload records the compression");
        assert_eq!((nar_compress.parent, nar_compress.paths), (Some(0), 2));
        assert!(nar_push.bytes > 0);
    }

    #[tokio::test]
    async fn an_output_path_is_looked_up_once_for_its_total_and_its_upload() {
        use super::ResolvedMeta;
        use gradient_worker_client::nar::{PathMeta, PathMetaSource};

        struct Counted(AtomicUsize);

        #[async_trait::async_trait]
        impl PathMetaSource for Counted {
            async fn path_meta(&self, _: &str) -> Option<PathMeta> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Some(PathMeta {
                    nar_size: Some(7),
                    ..Default::default()
                })
            }
        }

        let store = Counted(AtomicUsize::new(0));
        let path = format!("/nix/store/{}-out", "o".repeat(32));
        let pending = vec![(
            uncached(&path),
            OutputNar {
                build_id: "b1".to_owned(),
                store_path: path.clone(),
                source: NarSource::Path { meta: Some(&store) },
            },
        )];

        let resolved = ResolvedMeta::of(&pending).await;
        let NarSource::Path {
            meta: Some(upload_meta),
        } = resolved.source(NarSource::Path { meta: Some(&store) })
        else {
            panic!("a path output stays a path upload");
        };

        assert_eq!(resolved.nar_size(&path), Some(7));
        let upload_size = upload_meta.path_meta(&path).await.and_then(|m| m.nar_size);
        assert_eq!(upload_size, Some(7));
        assert_eq!(store.0.load(Ordering::SeqCst), 1);
    }
}
