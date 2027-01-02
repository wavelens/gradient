/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use anyhow::{Context, Result};
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt as _};
use gradient_wire::messages::{CachedPath, CompressedNar, QueryMode};
use gradient_wire::types::{JobPhase, UrlWithSecretQuery};
use gradient_wire::{MAX_NAR_SIZE_IN_MULTI_NAR, MAX_PROTO_BATCH_BYTES};
use gradient_worker_client::compression::resolve_compression;
use gradient_worker_client::nar_recv::{MAX_OPEN_REQUESTS, NarBatchGuard, NarPayload};
use gradient_worker_client::shared_download::DownloadTiming;
use gradient_worker_client::throughput::DOWNLOAD;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, error, warn};

use crate::count::clamp_to_u32;
use crate::executor::timeline::PhaseSpan;
use crate::nix::store::LocalNixStore;
use crate::proto::compression::drv_closure_seeds_from_compressed_nar;
use crate::proto::job::JobUpdater;
use crate::proto::nar_daemon_import::{holds_claimed_nar, import_received_nar};
use crate::proto::prefetch::{
    Classified, CorruptCachedNar, MissingInputs, Prefetched, Staging, classify_cached_entries,
    download_shared_archive, download_size,
};
use crate::proto::progress::{Progress, ProgressSink, Tally};

const MAX_CONCURRENT_DOWNLOADS: usize = 8;
const MAX_BATCH_REQUESTS_PER_JOB: usize = 4;
const MAX_CONCURRENT_NAR_IMPORTS_PER_JOB: usize = 8;
const DOWNLOADED_ARCHIVE_BYTES_LIMIT: usize = 2 << 30;

#[derive(Default)]
pub(super) struct RunInput<'a> {
    pub(super) cached_entries: Vec<CachedPath>,
    pub(super) missing_local_paths: Vec<String>,
    pub(super) drv_files: Vec<(String, Vec<String>, &'a [u8])>,
    pub(super) looked_up_paths: HashSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DownloadTransport {
    MultiArchiveWebSocket,
    WebSocket,
    PresignedUrl,
}

struct JobArchiveDiskLimit {
    total_archive_bytes: Arc<Semaphore>,
    archive_bytes_waiting_for_referenced_path_import: Arc<Semaphore>,
}

impl JobArchiveDiskLimit {
    fn new(limit: usize) -> Self {
        Self {
            total_archive_bytes: Arc::new(Semaphore::new(limit)),
            archive_bytes_waiting_for_referenced_path_import: Arc::new(Semaphore::new(limit / 2)),
        }
    }

    fn try_acquire_archive_permits(
        &self,
        bytes: u64,
        has_missing_reference: bool,
    ) -> Option<Vec<OwnedSemaphorePermit>> {
        let bytes = u32::try_from(bytes).ok()?;
        let take = |permits: &Arc<Semaphore>| Arc::clone(permits).try_acquire_many_owned(bytes);
        let mut permits = vec![take(&self.total_archive_bytes).ok()?];
        if has_missing_reference {
            permits.push(take(&self.archive_bytes_waiting_for_referenced_path_import).ok()?);
        }
        Some(permits)
    }
}

struct QueuedDownload {
    entry: CachedPath,
    disk_space_permits: Vec<OwnedSemaphorePermit>,
}

struct DownloadedArchive {
    entry: CachedPath,
    body: NarPayload,
    bytes: u64,
    transport: DownloadTransport,
    named_input_paths: Vec<String>,
    disk_space_permits: Vec<OwnedSemaphorePermit>,
}

impl QueuedDownload {
    async fn build_downloaded_archive(
        self,
        body: NarPayload,
        transport: DownloadTransport,
    ) -> DownloadedArchive {
        DownloadedArchive {
            bytes: body.byte_len().await,
            named_input_paths: read_drv_inputs(&body, &self.entry).await,
            entry: self.entry,
            body,
            transport,
            disk_space_permits: self.disk_space_permits,
        }
    }
}

struct TransportWaitingDownloads {
    transport: DownloadTransport,
    max_concurrent_downloads: usize,
    running: usize,
    queue: BTreeMap<(bool, u64), QueuedDownload>,
}

impl TransportWaitingDownloads {
    fn new(transport: DownloadTransport, max_concurrent_downloads: usize) -> Self {
        Self {
            transport,
            max_concurrent_downloads,
            running: 0,
            queue: BTreeMap::new(),
        }
    }
}

enum ImportContentSource<'a> {
    Archive(Box<DownloadedArchive>),
    DrvText(&'a [u8]),
}

struct UnimportedStorePath<'a> {
    missing_paths: HashSet<String>,
    source: Option<ImportContentSource<'a>>,
    queue_position: Option<(DownloadTransport, u64)>,
}

enum StepResult {
    Lookup {
        present: HashSet<String>,
        asked: Vec<String>,
        entries: Vec<CachedPath>,
    },
    Download {
        transport: DownloadTransport,
        archives: Vec<DownloadedArchive>,
        no_archive_cache_entries: Vec<CachedPath>,
    },
    Import {
        path: String,
        bytes: u64,
        imported: Result<()>,
        corrupt_cache_entry: Option<CachedPath>,
    },
}

/// The lookup, download and import of one closure run in parallel. Import can't start until the
/// archive download is complete and every reference of that path is in the local store. All
/// archives that wait for references share at most half the disk limit. That share is a total, not
/// a limit for each archive. Archives that arrive ready for import download first and use the
/// other half. The run can always reserve room for the imports that other archives wait for.
pub(super) struct PrefetchRun<'a> {
    store: &'a LocalNixStore,
    updater: &'a JobUpdater,
    build_id: &'a str,
    drv_path: &'a str,
    tally: Tally,
    looked_up_paths: HashSet<String>,
    unconfirmed_paths: HashSet<String>,
    present_store_paths: HashSet<String>,
    unimported_store_paths: HashMap<String, UnimportedStorePath<'a>>,
    paths_waiting_for_import: HashMap<String, Vec<String>>,
    import_ready_paths: VecDeque<String>,
    paths_to_check: Vec<String>,
    missing_local_paths: Vec<String>,
    missing_paths: Vec<String>,
    lookup_running: bool,
    waiting_downloads_by_transport: [TransportWaitingDownloads; 3],
    queued_download_count: u64,
    archive_byte_permits: JobArchiveDiskLimit,
    running_downloads: PhaseSpan,
    running_import_span: PhaseSpan,
    running: FuturesUnordered<BoxFuture<'a, Result<StepResult>>>,
    prefetched: Prefetched,
}

impl<'a> PrefetchRun<'a> {
    pub(super) fn new(
        store: &'a LocalNixStore,
        updater: &'a JobUpdater,
        build_id: &'a str,
        drv_path: &'a str,
    ) -> Self {
        let max_websocket_downloads = match updater.download_timing() {
            DownloadTiming::ForRunningJob => MAX_OPEN_REQUESTS,
            DownloadTiming::AdvanceLowPriority => 1,
        };
        let max_batch_requests = match updater.supports_multiple_open_nar_requests() {
            true => max_websocket_downloads.min(MAX_BATCH_REQUESTS_PER_JOB),
            false => 1,
        };
        Self {
            store,
            updater,
            build_id,
            drv_path,
            tally: Tally::default(),
            looked_up_paths: HashSet::new(),
            unconfirmed_paths: HashSet::new(),
            present_store_paths: HashSet::new(),
            unimported_store_paths: HashMap::new(),
            paths_waiting_for_import: HashMap::new(),
            import_ready_paths: VecDeque::new(),
            paths_to_check: Vec::new(),
            missing_local_paths: Vec::new(),
            missing_paths: Vec::new(),
            lookup_running: false,
            waiting_downloads_by_transport: [
                TransportWaitingDownloads::new(
                    DownloadTransport::MultiArchiveWebSocket,
                    max_batch_requests,
                ),
                TransportWaitingDownloads::new(
                    DownloadTransport::WebSocket,
                    max_websocket_downloads,
                ),
                TransportWaitingDownloads::new(
                    DownloadTransport::PresignedUrl,
                    MAX_CONCURRENT_DOWNLOADS,
                ),
            ],
            queued_download_count: 0,
            archive_byte_permits: JobArchiveDiskLimit::new(DOWNLOADED_ARCHIVE_BYTES_LIMIT),
            running_downloads: PhaseSpan::new(&updater.timeline, JobPhase::NarFetch),
            running_import_span: PhaseSpan::new(&updater.timeline, JobPhase::NarImport),
            running: FuturesUnordered::new(),
            prefetched: Prefetched::default(),
        }
    }

    pub(super) async fn run(
        mut self,
        input: RunInput<'a>,
        progress: &mut Progress<impl ProgressSink>,
    ) -> Result<(Prefetched, HashSet<String>)> {
        self.tally = progress.tally();
        self.apply_input(input, progress);
        self.run_import_steps(progress).await?;

        if !self.unimported_store_paths.is_empty() {
            warn!(
                remaining = self.unimported_store_paths.len(),
                "topo import left paths unimported (cycle in references?)"
            );
        }
        debug!(
            build_id = %self.build_id,
            imported = self.prefetched.paths,
            bytes = self.prefetched.bytes,
            "prefetch complete"
        );
        Ok((self.prefetched, self.present_store_paths))
    }

    async fn run_import_steps(&mut self, progress: &mut Progress<impl ProgressSink>) -> Result<()> {
        loop {
            if self.missing_paths.is_empty() {
                self.start_ready_imports();
                self.start_missing_lookup();
            }
            self.start_queued_downloads();
            match progress.during(self.running.next()).await {
                None => break,
                Some(step) => {
                    let recorded = step.and_then(|step| self.record_step_result(step, progress));
                    if self.missing_paths.is_empty() {
                        recorded?;
                    } else if let Err(error) = recorded {
                        warn!(
                            build_id = %self.build_id,
                            error = %format!("{error:#}"),
                            "An input of the build failed to download or import. The job already reports other inputs as missing, so this error is not part of the job result."
                        );
                    }
                }
            }
        }

        if !self.missing_paths.is_empty() {
            let missing_paths = std::mem::take(&mut self.missing_paths);
            return Err(anyhow::Error::new(MissingInputs(missing_paths)));
        }
        Ok(())
    }

    fn apply_input(&mut self, input: RunInput<'a>, progress: &mut Progress<impl ProgressSink>) {
        self.looked_up_paths = input.looked_up_paths;
        let asked: Vec<String> = input
            .cached_entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        let Classified {
            by_url,
            by_request,
            uncached,
        } = classify_cached_entries(&asked, input.cached_entries);

        self.missing_local_paths = input.missing_local_paths;
        self.missing_local_paths.extend(uncached);
        self.unconfirmed_paths
            .extend(self.missing_local_paths.iter().cloned());
        self.unconfirmed_paths
            .extend(input.drv_files.iter().map(|(path, ..)| path.clone()));
        self.looked_up_paths
            .extend(self.unconfirmed_paths.iter().cloned());

        self.take_response_entries(by_url.into_iter().chain(by_request).collect(), progress);
        for (path, references, text) in input.drv_files {
            if self.unimported_store_paths.contains_key(&path) {
                continue;
            }
            let missing_paths = self.record_references(&path, references);
            self.unimported_store_paths.insert(
                path.clone(),
                UnimportedStorePath {
                    missing_paths,
                    source: Some(ImportContentSource::DrvText(text)),
                    queue_position: None,
                },
            );
            self.move_path_to_ready(path);
        }
    }

    fn take_response_entries(
        &mut self,
        mut entries: Vec<CachedPath>,
        progress: &mut Progress<impl ProgressSink>,
    ) {
        entries.retain(|entry| !self.unimported_store_paths.contains_key(&entry.path));
        if entries.is_empty() {
            return;
        }
        progress.expect(download_size(entries.iter()), clamp_to_u32(entries.len()));
        for entry in &entries {
            self.looked_up_paths.insert(entry.path.clone());
            self.unconfirmed_paths.insert(entry.path.clone());
        }

        let multi_archive = self.updater.supports_multi_nar_requests();
        for entry in entries {
            let references = entry.references.clone().unwrap_or_default();
            let missing_paths = self.record_references(&entry.path, references);
            self.unimported_store_paths.insert(
                entry.path.clone(),
                UnimportedStorePath {
                    missing_paths,
                    source: None,
                    queue_position: None,
                },
            );
            let small = entry
                .nar_size
                .is_some_and(|size| size <= MAX_NAR_SIZE_IN_MULTI_NAR);
            let transport = if multi_archive && small {
                DownloadTransport::MultiArchiveWebSocket
            } else {
                entry_download_transport(&entry)
            };
            self.enqueue_cache_entry(entry, transport);
        }
    }

    fn record_references(&mut self, path: &str, references: Vec<String>) -> HashSet<String> {
        let mut missing_paths = HashSet::new();
        for reference in references.into_iter().filter(|reference| reference != path) {
            if self.looked_up_paths.insert(reference.clone()) {
                self.unconfirmed_paths.insert(reference.clone());
                self.paths_to_check.push(reference.clone());
            }
            if self.unconfirmed_paths.contains(&reference) {
                self.paths_waiting_for_import
                    .entry(reference.clone())
                    .or_default()
                    .push(path.to_owned());
                missing_paths.insert(reference);
            }
        }
        missing_paths
    }

    fn unblock_waiting_paths(&mut self, present: String) {
        self.unconfirmed_paths.remove(&present);
        for waiting in self
            .paths_waiting_for_import
            .remove(&present)
            .unwrap_or_default()
        {
            let unblocked = self
                .unimported_store_paths
                .get_mut(&waiting)
                .is_some_and(|path| path.missing_paths.remove(&present));
            if unblocked {
                self.move_path_to_ready(waiting);
            }
        }
        self.present_store_paths.insert(present);
    }

    fn move_path_to_ready(&mut self, path: String) {
        let Some(state) = self
            .unimported_store_paths
            .get(&path)
            .filter(|state| state.missing_paths.is_empty())
        else {
            return;
        };
        if state.source.is_some() {
            self.import_ready_paths.push_back(path);
        } else if let Some((transport, number)) = state.queue_position {
            let queue = &mut self.waiting_downloads_by_transport[transport as usize].queue;
            if let Some(download) = queue.remove(&(true, number)) {
                queue.insert((false, number), download);
            }
        }
    }

    fn enqueue_cache_entry(&mut self, entry: CachedPath, transport: DownloadTransport) {
        let number = self.queued_download_count;
        self.queued_download_count += 1;
        let mut has_missing_reference = false;
        if let Some(state) = self.unimported_store_paths.get_mut(&entry.path) {
            state.queue_position = Some((transport, number));
            has_missing_reference = !state.missing_paths.is_empty();
        }
        let download = QueuedDownload {
            entry,
            disk_space_permits: Vec::new(),
        };
        self.waiting_downloads_by_transport[transport as usize]
            .queue
            .insert((has_missing_reference, number), download);
    }

    fn start_missing_lookup(&mut self) {
        if self.lookup_running
            || (self.paths_to_check.is_empty() && self.missing_local_paths.is_empty())
        {
            return;
        }
        self.lookup_running = true;
        let to_check = std::mem::take(&mut self.paths_to_check);
        let mut asked = std::mem::take(&mut self.missing_local_paths);
        let (store, updater, drv_path) = (self.store, self.updater, self.drv_path);
        self.running.push(Box::pin(async move {
            let present = store.query_valid_paths(&to_check).await?;
            asked.extend(to_check.into_iter().filter(|path| !present.contains(path)));
            let entries = if asked.is_empty() {
                Vec::new()
            } else {
                updater
                    .query_cache(asked.clone(), QueryMode::Pull)
                    .await
                    .with_context(|| {
                        format!(
                            "CacheQuery Pull for {} missing inputs of {drv_path}",
                            asked.len()
                        )
                    })?
            };
            Ok(StepResult::Lookup {
                present,
                asked,
                entries,
            })
        }));
    }

    fn start_queued_downloads(&mut self) {
        while let Some((transport, downloads, batch_request)) = self.take_fitting_download() {
            self.start_download(transport, downloads, batch_request);
        }
        if self.running.is_empty()
            && let Some((transport, download)) = self.take_download_over_limit()
        {
            self.start_download(transport, vec![download], None);
        }
    }

    fn take_fitting_download(
        &mut self,
    ) -> Option<(
        DownloadTransport,
        Vec<QueuedDownload>,
        Option<NarBatchGuard>,
    )> {
        let limit = &self.archive_byte_permits;
        let updater = self.updater;
        let for_running_job = updater.download_timing() == DownloadTiming::ForRunningJob;
        self.waiting_downloads_by_transport
            .iter_mut()
            .filter(|waiting| !waiting.queue.is_empty())
            .filter(|waiting| waiting.running < waiting.max_concurrent_downloads)
            .find_map(|waiting| {
                let batch_request = match waiting.transport {
                    DownloadTransport::MultiArchiveWebSocket if for_running_job => Some(
                        updater
                            .nar_recv
                            .try_acquire_batch_request(waiting.running > 0)?,
                    ),
                    _ => None,
                };
                let mut downloads = Vec::new();
                let mut message_bytes = 0;
                loop {
                    let fitting = waiting.queue.iter().find_map(|(&position, download)| {
                        let bytes = compressed_archive_size(&download.entry);
                        let permits = limit.try_acquire_archive_permits(bytes, position.0)?;
                        Some((position, bytes + download.entry.path.len() as u64, permits))
                    });
                    let Some((position, bytes, permits)) = fitting else {
                        break;
                    };
                    message_bytes += bytes;
                    if !downloads.is_empty() && message_bytes > MAX_PROTO_BATCH_BYTES as u64 {
                        break;
                    }
                    let mut download = waiting.queue.remove(&position)?;
                    download.disk_space_permits = permits;
                    downloads.push(download);
                    if waiting.transport != DownloadTransport::MultiArchiveWebSocket {
                        break;
                    }
                }
                (!downloads.is_empty()).then_some((waiting.transport, downloads, batch_request))
            })
    }

    fn take_download_over_limit(&mut self) -> Option<(DownloadTransport, QueuedDownload)> {
        let (transport, first) = self
            .waiting_downloads_by_transport
            .iter_mut()
            .filter_map(|waiting| Some((waiting.transport, waiting.queue.first_entry()?)))
            .min_by_key(|(_, first)| first.key().0)?;
        Some((transport, first.remove()))
    }

    fn start_download(
        &mut self,
        transport: DownloadTransport,
        downloads: Vec<QueuedDownload>,
        batch_request: Option<NarBatchGuard>,
    ) {
        self.waiting_downloads_by_transport[transport as usize].running += 1;
        self.running_downloads.begin_step();
        let (updater, tally) = (self.updater, self.tally.clone());
        self.running.push(Box::pin(async move {
            let _batch_request = batch_request;
            if let Some(early_download) = &updater.early_input_download {
                for download in &downloads {
                    early_download
                        .reserve_download_space(&download.entry)
                        .await?;
                }
            }
            let transfer = (updater.download_timing() == DownloadTiming::ForRunningJob)
                .then(|| DOWNLOAD.start_transfer());
            let (archives, no_archive_cache_entries) = match transport {
                DownloadTransport::MultiArchiveWebSocket => {
                    request_archives_to_files(updater, downloads, &tally).await
                }
                DownloadTransport::WebSocket | DownloadTransport::PresignedUrl => {
                    let mut archives = Vec::new();
                    let mut lost = Vec::new();
                    for download in downloads {
                        match download_archive(updater, download, transport, &tally).await? {
                            Ok(archive) => archives.push(archive),
                            Err(entry) => lost.push(entry),
                        }
                    }
                    (archives, lost)
                }
            };
            if let Some(transfer) = transfer {
                transfer.finish(archives.iter().map(|archive| archive.bytes).sum());
            }
            Ok(StepResult::Download {
                transport,
                archives,
                no_archive_cache_entries,
            })
        }));
    }

    fn start_ready_imports(&mut self) {
        while self.running_import_span.running < MAX_CONCURRENT_NAR_IMPORTS_PER_JOB
            && let Some(path) = self.import_ready_paths.pop_front()
        {
            let Some(source) = self
                .unimported_store_paths
                .get_mut(&path)
                .and_then(|state| state.source.take())
            else {
                continue;
            };
            self.running_import_span.begin_step();
            let (store, updater) = (self.store, self.updater);
            self.running.push(Box::pin(async move {
                Ok(import_content(store, updater, path, source).await)
            }));
        }
    }

    fn record_step_result(
        &mut self,
        step: StepResult,
        progress: &mut Progress<impl ProgressSink>,
    ) -> Result<()> {
        match step {
            StepResult::Lookup {
                present,
                asked,
                entries,
            } => self.apply_lookup_result(present, &asked, entries, progress),
            StepResult::Download {
                transport,
                archives,
                no_archive_cache_entries,
            } => {
                self.finish_downloads(transport, archives, no_archive_cache_entries);
                Ok(())
            }
            StepResult::Import {
                path,
                bytes,
                imported,
                corrupt_cache_entry,
            } => self.finish_import(path, bytes, imported, corrupt_cache_entry, progress),
        }
    }

    fn apply_lookup_result(
        &mut self,
        present: HashSet<String>,
        asked: &[String],
        entries: Vec<CachedPath>,
        progress: &mut Progress<impl ProgressSink>,
    ) -> Result<()> {
        self.lookup_running = false;
        for path in present {
            self.unblock_waiting_paths(path);
        }
        let Classified {
            by_url,
            by_request,
            uncached,
        } = classify_cached_entries(asked, entries);
        if !uncached.is_empty() {
            error!(
                build_id = %self.build_id,
                drv = %self.drv_path,
                missing = uncached.len(),
                sample = ?uncached.iter().take(5).collect::<Vec<_>>(),
                "prefetch: our cache cannot serve required inputs"
            );
            self.missing_paths.extend(uncached);
            return Err(anyhow::Error::new(MissingInputs(std::mem::take(
                &mut self.missing_paths,
            ))));
        }
        self.take_response_entries(by_url.into_iter().chain(by_request).collect(), progress);
        Ok(())
    }

    fn finish_downloads(
        &mut self,
        transport: DownloadTransport,
        archives: Vec<DownloadedArchive>,
        no_archive_cache_entries: Vec<CachedPath>,
    ) {
        let bytes = archives.iter().map(|archive| archive.bytes).sum();
        self.waiting_downloads_by_transport[transport as usize].running -= 1;
        self.running_downloads.finish_step(archives.len(), bytes);
        self.prefetched.bytes += bytes;

        for entry in no_archive_cache_entries {
            if transport == DownloadTransport::MultiArchiveWebSocket {
                let single = entry_download_transport(&entry);
                self.enqueue_cache_entry(entry, single);
            } else {
                self.record_missing_path(entry.path);
            }
        }
        for archive in archives {
            self.note_drv_refs_and_keep_archive(archive);
        }
    }

    fn note_drv_refs_and_keep_archive(&mut self, mut archive: DownloadedArchive) {
        if !self.missing_paths.is_empty() {
            return;
        }
        let path = archive.entry.path.clone();
        let named_input_paths = std::mem::take(&mut archive.named_input_paths);
        let missing_paths = self.record_references(&path, named_input_paths);
        if let Some(state) = self.unimported_store_paths.get_mut(&path) {
            state.missing_paths.extend(missing_paths);
            state.source = Some(ImportContentSource::Archive(Box::new(archive)));
        }
        self.move_path_to_ready(path);
    }

    fn record_missing_path(&mut self, path: String) {
        self.missing_paths.push(path);
        self.unimported_store_paths.clear();
        self.import_ready_paths.clear();
    }

    fn finish_import(
        &mut self,
        path: String,
        bytes: u64,
        imported: Result<()>,
        corrupt_cache_entry: Option<CachedPath>,
        progress: &mut Progress<impl ProgressSink>,
    ) -> Result<()> {
        self.running_import_span
            .finish_step(usize::from(imported.is_ok()), bytes);
        match (imported, corrupt_cache_entry) {
            (Ok(()), _) => {
                self.prefetched.paths += 1;
                self.unimported_store_paths.remove(&path);
                self.unblock_waiting_paths(path);
                Ok(())
            }
            (Err(e), Some(entry)) => {
                warn!(
                    %path,
                    error = %e,
                    "NAR from multi-NAR response unusable. Fetch that NAR on its own."
                );
                progress.expect(download_size(std::iter::once(&entry)), 1);
                let single = entry_download_transport(&entry);
                self.enqueue_cache_entry(entry, single);
                Ok(())
            }
            (Err(e), None) => {
                error!(%path, error = ?e, "dep NAR import failed; aborting prefetch");
                Err(e.context(format!("prefetch import failed for {path}")))
            }
        }
    }
}

fn entry_download_transport(entry: &CachedPath) -> DownloadTransport {
    match entry.url {
        Some(_) => DownloadTransport::PresignedUrl,
        None => DownloadTransport::WebSocket,
    }
}

fn compressed_archive_size(entry: &CachedPath) -> u64 {
    entry.file_size.or(entry.nar_size).unwrap_or(0)
}

async fn download_archive(
    updater: &JobUpdater,
    download: QueuedDownload,
    transport: DownloadTransport,
    tally: &Tally,
) -> Result<std::result::Result<DownloadedArchive, CachedPath>> {
    Ok(
        match download_entry_nar(updater, &download.entry, tally).await? {
            Some(body) => Ok(download.build_downloaded_archive(body, transport).await),
            None => Err(download.entry),
        },
    )
}

pub(super) async fn download_entry_nar(
    updater: &JobUpdater,
    entry: &CachedPath,
    tally: &Tally,
) -> Result<Option<NarPayload>> {
    match entry_download_transport(entry) {
        DownloadTransport::PresignedUrl => {
            download_shared_archive(Staging::from(updater), entry, tally)
                .await
                .context("download the presigned NAR")
        }
        _ => updater.shared_nar(&entry.path, tally).await,
    }
}

async fn request_archives_to_files(
    updater: &JobUpdater,
    downloads: Vec<QueuedDownload>,
    tally: &Tally,
) -> (Vec<DownloadedArchive>, Vec<CachedPath>) {
    let paths = downloads
        .iter()
        .map(|download| download.entry.path.clone())
        .collect();
    let mut unanswered: HashMap<String, QueuedDownload> = downloads
        .into_iter()
        .map(|download| (download.entry.path.clone(), download))
        .collect();
    let answered: Vec<(QueuedDownload, CompressedNar)> = updater
        .request_nar_batch(paths)
        .await
        .into_iter()
        .filter_map(|nar| Some((unanswered.remove(&nar.store_path)?, nar)))
        .collect();

    let staging = Staging::from(updater);
    let mut staged = futures::stream::iter(answered)
        .map(|(download, nar)| async move {
            let body = async {
                let mut sink = staging.open(&nar.store_path).await?;
                sink.append(&nar.data).await?;
                sink.finish().await
            };
            match body.await {
                Ok(body) => Ok(download
                    .build_downloaded_archive(body, DownloadTransport::MultiArchiveWebSocket)
                    .await),
                Err(e) => Err((download.entry, e)),
            }
        })
        .buffer_unordered(MAX_CONCURRENT_DOWNLOADS);

    let mut archives = Vec::new();
    let mut unusable: Vec<CachedPath> = unanswered
        .into_values()
        .map(|download| download.entry)
        .collect();
    while let Some(outcome) = staged.next().await {
        match outcome {
            Ok(archive) => {
                tally.count_transfer(archive.bytes);
                archives.push(archive);
            }
            Err((entry, e)) => {
                warn!(
                    path = %entry.path,
                    error = %e,
                    "NAR from multi-NAR response unusable. Fetch that NAR on its own."
                );
                unusable.push(entry);
            }
        }
    }
    (archives, unusable)
}

async fn read_drv_inputs(body: &NarPayload, entry: &CachedPath) -> Vec<String> {
    if !entry.path.ends_with(".drv") || !holds_claimed_nar(body, entry).await {
        return Vec::new();
    }
    let bytes = match body.read_bytes().await {
        Ok(bytes) => bytes,
        Err(e) => {
            warn!(drv = %entry.path, error = %e, "could not read staged .drv for closure seeds");
            return Vec::new();
        }
    };
    let compression = resolve_compression(
        &bytes,
        entry
            .url
            .as_ref()
            .map(UrlWithSecretQuery::as_full_url_with_access_credential_query),
    );
    drv_closure_seeds_from_compressed_nar(&bytes, compression, &entry.path).await
}

async fn import_content(
    store: &LocalNixStore,
    updater: &JobUpdater,
    path: String,
    source: ImportContentSource<'_>,
) -> StepResult {
    let mut bytes = 0;
    let mut corrupt_cache_entry = None;
    let imported = match source {
        ImportContentSource::DrvText(text) => store.write_derivation(&path, text).await,
        ImportContentSource::Archive(archive) => {
            let archive = *archive;
            bytes = archive.bytes;
            let imported = import_received_nar(store, &path, archive.body, &archive.entry).await;
            if imported.as_ref().is_err_and(|e| e.is::<CorruptCachedNar>()) {
                updater.nar_recv.shared_downloads().evict(&path);
                corrupt_cache_entry = (archive.transport
                    == DownloadTransport::MultiArchiveWebSocket)
                    .then_some(archive.entry);
            }
            drop(archive.disk_space_permits);
            if imported.is_ok()
                && let Some(early_download) = &updater.early_input_download
            {
                early_download.keep_store_path_as_gc_root(&path).await;
            }
            imported
        }
    }
    .with_context(|| format!("import {path} into local store"));
    StepResult::Import {
        path,
        bytes,
        imported,
        corrupt_cache_entry,
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "tests stand in for their peers by hand"
    )]

    use std::time::Duration;

    use gradient_util::sync::Mutex;
    use gradient_wire::JOB_LIMITS_SINCE;
    use gradient_wire::messages::ServerMessage;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::watch;

    use super::*;
    use crate::proto::prefetch::multi_nar_tests::{
        PrefetchTestFixture, SMALL, fetch_missing_paths, make_nar_with_cache_metadata,
        start_fake_daemon_and_updater, store_path,
    };

    const ONLY_SINGLE_NARS: u16 = JOB_LIMITS_SINCE - 1;

    type PathResponse = (u16, Vec<u8>);

    #[derive(Clone)]
    struct ArchiveServer {
        url: String,
        archives: Arc<Mutex<HashMap<String, PathResponse>>>,
        requested: Arc<Mutex<Vec<String>>>,
        held: Arc<watch::Sender<HashSet<String>>>,
    }

    impl ArchiveServer {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let server = Self {
                url: format!("http://{}", listener.local_addr().unwrap()),
                archives: Arc::default(),
                requested: Arc::default(),
                held: Arc::new(watch::Sender::default()),
            };
            let accepting = server.clone();
            tokio::spawn(async move {
                while let Ok((connection, _)) = listener.accept().await {
                    tokio::spawn(accepting.clone().answer(connection));
                }
            });
            server
        }

        async fn answer(self, mut connection: TcpStream) {
            let mut request = vec![0; 8192];
            let len = connection.read(&mut request).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..len]).into_owned();
            let Some(path) = request.split(' ').nth(1).map(str::to_owned) else {
                return;
            };
            let (status, body) = self.archives.lock()[&path].clone();
            self.requested.lock().push(path.clone());
            let head = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let mut held = self.held.subscribe();
            if status != 200 {
                let _ = held.wait_for(|held| !held.contains(&path)).await;
            }
            let (first, second) = body.split_at(body.len() / 2);
            if connection.write_all(head.as_bytes()).await.is_err()
                || connection.write_all(first).await.is_err()
            {
                return;
            }
            let _ = held.wait_for(|held| !held.contains(&path)).await;
            let _ = connection.write_all(second).await;
        }

        fn serve_archive(&self, status: u16, mut entry: CachedPath, body: Vec<u8>) -> CachedPath {
            self.archives
                .lock()
                .insert(entry.path.clone(), (status, body));
            entry.url = Some(format!("{}{}", self.url, entry.path).as_str().into());
            entry
        }

        fn hold_second_half_until_released(&self, path: &str) {
            self.held.send_modify(|held| {
                held.insert(path.to_owned());
            });
        }

        fn release_archive(&self, path: &str) {
            self.held.send_modify(|held| {
                held.remove(path);
            });
        }

        fn store_requested_paths(&self) -> Vec<String> {
            self.requested.lock().clone()
        }
    }

    async fn wait_for_condition(what: &str, condition: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    async fn start(version: u16, entries: Vec<(CachedPath, Vec<u8>)>) -> PrefetchTestFixture {
        let mut fixture = start_fake_daemon_and_updater(version, entries).await;
        fixture.updater.http_client_for_user_urls =
            crate::proto::credentials::parse_allowlist_entries_and_build_http_client(&[
                "127.0.0.0/8".to_owned(),
            ])
            .unwrap();
        fixture
    }

    fn archive(server: &ArchiveServer, path: &str, references: &[&str]) -> CachedPath {
        let (mut entry, body) = make_nar_with_cache_metadata(path, SMALL);
        entry.references = Some(references.iter().map(|path| (*path).to_owned()).collect());
        server.serve_archive(200, entry, body)
    }

    async fn drive_until<T>(
        fetch: &mut (impl Future<Output = Result<Prefetched>> + Unpin),
        until: impl Future<Output = T>,
    ) -> T {
        tokio::select! {
            fetched = fetch => panic!("the fetch ended early: {fetched:?}"),
            out = until => out,
        }
    }

    #[tokio::test]
    async fn an_import_starts_while_another_download_still_runs() {
        let server = ArchiveServer::start().await;
        let (slow, fast) = (store_path('1', "slow"), store_path('2', "fast"));
        let entries = vec![archive(&server, &slow, &[]), archive(&server, &fast, &[])];
        server.hold_second_half_until_released(&slow);
        let fixture = start(ONLY_SINGLE_NARS, Vec::new()).await;

        let mut fetch = Box::pin(fetch_missing_paths(
            &fixture.store,
            entries,
            &fixture.updater,
        ));
        drive_until(
            &mut fetch,
            wait_for_condition("fast is imported before slow arrives", || {
                fixture.fake_daemon_holds_store_path_as_valid(&fast)
            }),
        )
        .await;
        assert!(!fixture.fake_daemon_holds_store_path_as_valid(&slow));
        server.release_archive(&slow);

        assert_eq!(fetch.await.unwrap().paths, 2);
        assert!(fixture.fake_daemon_holds_store_path_as_valid(&slow));
    }

    #[tokio::test]
    async fn a_reference_is_imported_before_the_path_that_needs_it() {
        let server = ArchiveServer::start().await;
        let (top, middle, leaf, free) = (
            store_path('1', "top"),
            store_path('2', "middle"),
            store_path('3', "leaf"),
            store_path('4', "free"),
        );
        let entries = vec![
            archive(&server, &top, &[&middle, &leaf]),
            archive(&server, &middle, &[&leaf, &middle]),
            archive(&server, &leaf, &[]),
            archive(&server, &free, &[]),
        ];
        server.hold_second_half_until_released(&leaf);
        let fixture = start(ONLY_SINGLE_NARS, Vec::new()).await;

        let mut fetch = Box::pin(fetch_missing_paths(
            &fixture.store,
            entries,
            &fixture.updater,
        ));
        drive_until(
            &mut fetch,
            wait_for_condition("free is imported before leaf arrives", || {
                fixture.fake_daemon_holds_store_path_as_valid(&free)
                    && fixture.list_downloaded_archive_files().len() == 4
            }),
        )
        .await;
        assert!(!fixture.fake_daemon_holds_store_path_as_valid(&top));
        assert!(!fixture.fake_daemon_holds_store_path_as_valid(&middle));
        server.release_archive(&leaf);

        assert_eq!(fetch.await.unwrap().paths, 4);
        assert_eq!(
            *fixture.daemon.invalid_reference_adds.lock(),
            Vec::<(String, String)>::new()
        );
    }

    #[tokio::test]
    async fn a_reference_is_looked_up_while_the_path_that_names_it_still_downloads() {
        let server = ArchiveServer::start().await;
        let (top, leaf) = (store_path('1', "top"), store_path('2', "leaf"));
        let entries = vec![archive(&server, &top, &[&leaf])];
        server.hold_second_half_until_released(&top);
        let fixture = start(
            ONLY_SINGLE_NARS,
            vec![make_nar_with_cache_metadata(&leaf, SMALL)],
        )
        .await;

        let mut fetch = Box::pin(fetch_missing_paths(
            &fixture.store,
            entries,
            &fixture.updater,
        ));
        drive_until(
            &mut fetch,
            wait_for_condition("leaf is imported before top arrives", || {
                fixture.fake_daemon_holds_store_path_as_valid(&leaf)
            }),
        )
        .await;
        server.release_archive(&top);

        assert_eq!(fetch.await.unwrap().paths, 2);
    }

    #[tokio::test]
    async fn a_large_download_starts_beside_the_batch_of_small_ones() {
        let server = ArchiveServer::start().await;
        let (small, large) = (store_path('1', "small"), store_path('2', "large"));
        let small_nar = make_nar_with_cache_metadata(&small, SMALL);
        let (large_entry, large_nar) = make_nar_with_cache_metadata(&large, 2 << 20);
        let entries = vec![
            small_nar.0.clone(),
            server.serve_archive(200, large_entry, large_nar),
        ];
        let fixture = start(JOB_LIMITS_SINCE, vec![small_nar]).await;
        fixture
            .server
            .paths_without_batch_answer
            .lock()
            .insert(small);

        let mut fetch = Box::pin(fetch_missing_paths(
            &fixture.store,
            entries,
            &fixture.updater,
        ));
        drive_until(
            &mut fetch,
            wait_for_condition("large is imported while the batch is unanswered", || {
                fixture.fake_daemon_holds_store_path_as_valid(&large)
            }),
        )
        .await;
    }

    #[tokio::test]
    async fn a_failed_download_stops_the_others_and_leaves_no_file() {
        let server = ArchiveServer::start().await;
        let (held, refused, waiting) = (
            store_path('1', "held"),
            store_path('2', "refused"),
            store_path('3', "waiting"),
        );
        let (refused_entry, _) = make_nar_with_cache_metadata(&refused, SMALL);
        let entries = vec![
            archive(&server, &held, &[]),
            archive(&server, &waiting, &[&held]),
            server.serve_archive(403, refused_entry, b"denied".to_vec()),
        ];
        server.hold_second_half_until_released(&held);
        let fixture = start(ONLY_SINGLE_NARS, Vec::new()).await;

        let failed = tokio::time::timeout(
            Duration::from_secs(5),
            fetch_missing_paths(&fixture.store, entries, &fixture.updater),
        )
        .await
        .expect("the refusal ends the fetch while another download hangs")
        .unwrap_err();

        assert!(format!("{failed:#}").contains("403"), "{failed:#}");
        wait_for_condition("no downloaded file is left over", || {
            fixture.list_downloaded_archive_files().is_empty()
        })
        .await;
        assert!(!fixture.fake_daemon_holds_store_path_as_valid(&waiting));
    }

    #[tokio::test]
    async fn a_failed_download_stops_a_websocket_transfer_and_leaves_no_file() {
        let server = ArchiveServer::start().await;
        let (pushed, refused) = (store_path('1', "pushed"), store_path('2', "refused"));
        let pushed_nar = make_nar_with_cache_metadata(&pushed, SMALL);
        let (refused_entry, _) = make_nar_with_cache_metadata(&refused, SMALL);
        let entries = vec![
            pushed_nar.0.clone(),
            server.serve_archive(403, refused_entry, b"denied".to_vec()),
        ];
        server.hold_second_half_until_released(&refused);
        let fixture = start(ONLY_SINGLE_NARS, vec![pushed_nar]).await;
        fixture
            .server
            .paths_with_truncated_archive
            .lock()
            .insert(pushed);

        let mut fetch = Box::pin(fetch_missing_paths(
            &fixture.store,
            entries,
            &fixture.updater,
        ));
        drive_until(
            &mut fetch,
            wait_for_condition("half of the pushed archive is on disk", || {
                !fixture.list_downloaded_archive_files().is_empty()
            }),
        )
        .await;
        server.release_archive(&refused);
        let failed = fetch.await.unwrap_err();

        assert!(format!("{failed:#}").contains("403"), "{failed:#}");
        wait_for_condition("no downloaded file is left over", || {
            fixture.list_downloaded_archive_files().is_empty()
        })
        .await;
    }

    async fn send_archive_chunk(
        fixture: &PrefetchTestFixture,
        (entry, nar): &(CachedPath, Vec<u8>),
        part: std::ops::Range<usize>,
    ) {
        let push = ServerMessage::NarPush {
            job_id: fixture.updater.job_id.clone(),
            store_path: entry.path.clone(),
            data: nar[part.clone()].to_vec().into(),
            offset: part.start as u64,
            is_final: part.end == nar.len(),
        };
        assert!(fixture.updater.nar_recv.absorb(push).await.is_none());
    }

    #[tokio::test]
    async fn a_failed_fetch_does_not_stop_another_fetch_of_the_same_path() {
        let server = ArchiveServer::start().await;
        let (shared, refused) = (store_path('1', "shared"), store_path('2', "refused"));
        let shared_nar = make_nar_with_cache_metadata(&shared, SMALL);
        let (refused_entry, _) = make_nar_with_cache_metadata(&refused, SMALL);
        let refused_entry = server.serve_archive(403, refused_entry, b"denied".to_vec());
        let fixture = start(ONLY_SINGLE_NARS, vec![shared_nar.clone()]).await;
        fixture
            .server
            .paths_with_truncated_archive
            .lock()
            .insert(shared.clone());

        let mut finishing = Box::pin(fetch_missing_paths(
            &fixture.store,
            vec![shared_nar.0.clone()],
            &fixture.updater,
        ));
        drive_until(
            &mut finishing,
            wait_for_condition("half of the shared archive is on disk", || {
                !fixture.list_downloaded_archive_files().is_empty()
            }),
        )
        .await;
        let failed = drive_until(
            &mut finishing,
            fetch_missing_paths(
                &fixture.store,
                vec![shared_nar.0.clone(), refused_entry],
                &fixture.updater,
            ),
        )
        .await
        .unwrap_err();
        assert!(format!("{failed:#}").contains("403"), "{failed:#}");

        let half = shared_nar.1.len() / 2;
        send_archive_chunk(&fixture, &shared_nar, half..shared_nar.1.len()).await;
        assert_eq!(finishing.await.unwrap().paths, 1);
        assert!(fixture.fake_daemon_holds_store_path_as_valid(&shared));
    }

    #[tokio::test]
    async fn a_waiting_fetch_requests_its_own_path_after_another_fetch_fails_or_drops() {
        for fails in [true, false] {
            let server = ArchiveServer::start().await;
            let (shared, refused) = (store_path('1', "shared"), store_path('2', "refused"));
            let shared_nar = make_nar_with_cache_metadata(&shared, SMALL);
            let (refused_entry, _) = make_nar_with_cache_metadata(&refused, SMALL);
            let refused_entry = server.serve_archive(403, refused_entry, b"denied".to_vec());
            server.hold_second_half_until_released(&refused);
            let fixture = start(ONLY_SINGLE_NARS, vec![shared_nar.clone()]).await;
            let truncated = &fixture.server.paths_with_truncated_archive;
            truncated.lock().insert(shared.clone());

            let mut stopped = Box::pin(fetch_missing_paths(
                &fixture.store,
                vec![shared_nar.0.clone(), refused_entry],
                &fixture.updater,
            ));
            drive_until(
                &mut stopped,
                wait_for_condition("half of the shared archive is on disk", || {
                    !fixture.list_downloaded_archive_files().is_empty()
                }),
            )
            .await;
            let mut waiting = Box::pin(fetch_missing_paths(
                &fixture.store,
                vec![shared_nar.0.clone()],
                &fixture.updater,
            ));
            let waits_for_the_other_fetch = tokio::time::sleep(Duration::from_millis(50));
            drive_until(&mut waiting, waits_for_the_other_fetch).await;

            let (half, len) = (shared_nar.1.len() / 2, shared_nar.1.len());
            send_archive_chunk(&fixture, &shared_nar, half..len - 2).await;
            if fails {
                server.release_archive(&refused);
                let failed = drive_until(&mut waiting, &mut stopped).await.unwrap_err();
                assert!(format!("{failed:#}").contains("403"), "{failed:#}");
            }
            drop(stopped);
            let old_transfer_still_runs = tokio::time::sleep(Duration::from_millis(50));
            drive_until(&mut waiting, old_transfer_still_runs).await;

            truncated.lock().clear();
            send_archive_chunk(&fixture, &shared_nar, len - 2..len).await;
            let fetched = tokio::time::timeout(Duration::from_secs(5), waiting)
                .await
                .expect("the waiting fetch ends");
            assert_eq!(fetched.unwrap().paths, 1);
            assert!(fixture.fake_daemon_holds_store_path_as_valid(&shared));
            wait_for_condition("no downloaded file is left over", || {
                fixture.list_downloaded_archive_files().is_empty()
            })
            .await;
        }
    }

    #[tokio::test]
    async fn an_archive_with_other_content_is_never_a_valid_path() {
        let server = ArchiveServer::start().await;
        let (_, other) = make_nar_with_cache_metadata("/nix/store/other", 3 << 20);
        let (_, mut cut) = make_nar_with_cache_metadata("/nix/store/cut", 3 << 20);
        cut.truncate(cut.len() - 5);
        let shorter = zstd::encode_all(&b"nix-archive-1"[..], 0).unwrap();
        for (name, body) in [("hash", other), ("cut", cut), ("size", shorter)] {
            let path = store_path('1', name);
            let top = store_path('2', "top");
            let mut content = vec![7u8; 3 << 20];
            content[2 << 20] = 8;
            let nar = gradient_util::nar::single_file_nar(&content, false);
            let entry = CachedPath {
                path: path.clone(),
                cached: true,
                nar_size: Some(nar.len() as u64),
                nar_hash: Some(gradient_worker_client::nar::sha256_nix32(&nar)),
                ..CachedPath::default()
            };
            let entries = vec![
                server.serve_archive(200, entry, body),
                archive(&server, &top, &[&path]),
            ];
            let fixture = start(ONLY_SINGLE_NARS, Vec::new()).await;

            let refused = fetch_missing_paths(&fixture.store, entries, &fixture.updater)
                .await
                .unwrap_err();

            assert_eq!(
                refused
                    .downcast_ref::<CorruptCachedNar>()
                    .map(|corrupt| corrupt.0.as_str()),
                Some(path.as_str()),
                "{name}: {refused:#}"
            );
            assert!(!fixture.fake_daemon_holds_store_path_as_valid(&path));
            assert!(!fixture.fake_daemon_holds_store_path_as_valid(&top));
            wait_for_condition("no downloaded file is left over", || {
                fixture.list_downloaded_archive_files().is_empty()
            })
            .await;
        }
    }

    #[tokio::test]
    async fn all_missing_archives_are_reported_together() {
        let server = ArchiveServer::start().await;
        let names = ['1', '2', '3', '4'].map(|c| store_path(c, "input"));
        let entries: Vec<CachedPath> = names
            .iter()
            .enumerate()
            .map(|(at, path)| {
                let (entry, body) = make_nar_with_cache_metadata(path, SMALL);
                server.serve_archive(if at % 2 == 0 { 404 } else { 200 }, entry, body)
            })
            .collect();
        server.hold_second_half_until_released(&names[2]);
        let fixture = start(ONLY_SINGLE_NARS, Vec::new()).await;

        let mut fetch = Box::pin(fetch_missing_paths(
            &fixture.store,
            entries,
            &fixture.updater,
        ));
        drive_until(&mut fetch, tokio::time::sleep(Duration::from_millis(200))).await;
        server.release_archive(&names[2]);
        let missing = fetch.await.unwrap_err();

        let mut missing = missing.downcast::<MissingInputs>().unwrap().0;
        missing.sort();
        assert_eq!(missing, vec![names[0].clone(), names[2].clone()]);
        wait_for_condition("no downloaded file is left over", || {
            fixture.list_downloaded_archive_files().is_empty()
        })
        .await;
    }

    #[tokio::test]
    async fn downloads_and_imports_stay_within_their_limits() {
        let server = ArchiveServer::start().await;
        let paths: Vec<String> = ('a'..='z')
            .filter(|c| !"etuo".contains(*c))
            .map(|c| store_path(c, "input"))
            .collect();
        let entries: Vec<CachedPath> = paths
            .iter()
            .map(|path| archive(&server, path, &[]))
            .collect();
        for path in &paths {
            server.hold_second_half_until_released(path);
        }
        let fixture = start(ONLY_SINGLE_NARS, Vec::new()).await;

        let mut fetch = Box::pin(fetch_missing_paths(
            &fixture.store,
            entries,
            &fixture.updater,
        ));
        drive_until(&mut fetch, async {
            wait_for_condition("eight downloads run", || {
                server.store_requested_paths().len() == 8
            })
            .await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        })
        .await;
        assert_eq!(server.store_requested_paths().len(), 8);
        for path in &paths {
            server.release_archive(path);
        }

        assert_eq!(fetch.await.unwrap().paths as usize, paths.len());
        let concurrent = fixture.daemon.max_concurrent_imports();
        assert!(
            (2..=8).contains(&concurrent),
            "{concurrent} imports at once"
        );
    }

    #[tokio::test]
    async fn overlapping_downloads_and_imports_are_siblings_in_the_timeline() {
        let server = ArchiveServer::start().await;
        let (slow, fast) = (store_path('1', "slow"), store_path('2', "fast"));
        let entries = vec![archive(&server, &slow, &[]), archive(&server, &fast, &[])];
        let archive_bytes: u64 = entries.iter().filter_map(|entry| entry.file_size).sum();
        server.hold_second_half_until_released(&slow);
        let fixture = start(ONLY_SINGLE_NARS, Vec::new()).await;

        let prefetch = fixture.updater.phase(JobPhase::Prefetch);
        let mut fetch = Box::pin(fetch_missing_paths(
            &fixture.store,
            entries,
            &fixture.updater,
        ));
        drive_until(&mut fetch, async {
            wait_for_condition("fast is imported before slow arrives", || {
                fixture.fake_daemon_holds_store_path_as_valid(&fast)
            })
            .await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        })
        .await;
        server.release_archive(&slow);
        fetch.await.unwrap();
        drop(prefetch);

        let spans = fixture.updater.timeline.snapshot().spans;
        let of = |phase| -> Vec<_> { spans.iter().filter(|span| span.phase == phase).collect() };
        let (fetched, imported) = (of(JobPhase::NarFetch), of(JobPhase::NarImport));
        assert_eq!((fetched.len(), imported.len()), (1, 2), "{spans:?}");
        assert!(imported[0].end_ms < fetched[0].end_ms, "{spans:?}");
        for span in &spans[1..] {
            assert_eq!(span.parent, Some(0), "{spans:?}");
            assert!(span.end_ms <= spans[0].end_ms, "{spans:?}");
        }
        assert_eq!((fetched[0].paths, fetched[0].bytes), (2, archive_bytes));
        assert_eq!(imported.iter().map(|span| span.paths).sum::<u32>(), 2);
    }

    async fn run_with_byte_limit(
        fixture: &PrefetchTestFixture,
        entries: Vec<CachedPath>,
        archive_byte_limit: u64,
    ) -> Result<Prefetched> {
        let mut run = PrefetchRun::new(&fixture.store, &fixture.updater, "build", "inputs");
        run.archive_byte_permits =
            JobArchiveDiskLimit::new(usize::try_from(archive_byte_limit).unwrap());
        let input = RunInput {
            cached_entries: entries,
            ..RunInput::default()
        };
        let (prefetched, _) = run.run(input, &mut Progress::silent()).await?;
        Ok(prefetched)
    }

    #[tokio::test]
    async fn archives_on_disk_stay_below_the_byte_limit() {
        let server = ArchiveServer::start().await;
        let leaf = store_path('1', "leaf");
        let mut entries = vec![archive(&server, &leaf, &[])];
        for c in ['2', '3', '4', '5'] {
            entries.push(archive(&server, &store_path(c, "top"), &[&leaf]));
        }
        let size = entries[0].file_size.unwrap();
        server.hold_second_half_until_released(&leaf);
        let fixture = start(ONLY_SINGLE_NARS, Vec::new()).await;

        let mut fetch = Box::pin(run_with_byte_limit(&fixture, entries, 4 * size));
        drive_until(&mut fetch, async {
            wait_for_condition("three downloads run", || {
                server.store_requested_paths().len() >= 3
            })
            .await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        })
        .await;
        assert_eq!(server.store_requested_paths().len(), 3);
        server.release_archive(&leaf);

        assert_eq!(fetch.await.unwrap().paths, 5);
    }

    #[tokio::test]
    async fn archives_download_in_parallel_when_dependents_listed_first() {
        for (leaves_are_listed, leaves_at_once, tops_at_once) in [(true, 6, 0), (false, 3, 3)] {
            let server = ArchiveServer::start().await;
            let leaves = ["a", "b", "c", "d", "f", "g", "h", "i"].map(|name| store_path('1', name));
            let tops = ["p", "q", "r", "s", "v", "w"].map(|name| store_path('2', name));
            let references: Vec<&str> = leaves.iter().map(String::as_str).collect();
            let mut entries: Vec<CachedPath> = tops
                .iter()
                .map(|path| archive(&server, path, &references))
                .collect();
            let size = entries[0].file_size.unwrap();
            let leaf_entries = leaves.iter().map(|path| archive(&server, path, &[]));
            let mut looked_up = Vec::new();
            if leaves_are_listed {
                entries.extend(leaf_entries);
            } else {
                looked_up.extend(leaf_entries.map(|entry| (entry, Vec::new())));
            }
            for leaf in &leaves {
                server.hold_second_half_until_released(leaf);
            }
            let fixture = start(ONLY_SINGLE_NARS, looked_up).await;

            let mut fetch = Box::pin(run_with_byte_limit(&fixture, entries, 6 * size));
            drive_until(
                &mut fetch,
                wait_for_condition("six archives are on disk", || {
                    fixture.list_downloaded_archive_files().len() >= 6
                }),
            )
            .await;
            drive_until(&mut fetch, tokio::time::sleep(Duration::from_millis(50))).await;
            let requested = server.store_requested_paths();
            let count = |paths: &[String]| paths.iter().filter(|p| requested.contains(p)).count();
            assert_eq!(
                (count(&leaves), count(&tops)),
                (leaves_at_once, tops_at_once)
            );
            for leaf in &leaves {
                server.release_archive(leaf);
            }
            assert_eq!(fetch.await.unwrap().paths, 14);
        }
    }

    #[tokio::test]
    async fn cycle_filling_disk_still_imports_other_paths() {
        let server = ArchiveServer::start().await;
        let cycle = ["a", "b", "c", "d"].map(|name| store_path('1', name));
        let leaves = ["p", "q"].map(|name| store_path('2', name));
        let unlisted = store_path('3', "unlisted");
        let (unlisted_entry, unlisted_nar) = make_nar_with_cache_metadata(&unlisted, SMALL);
        let mut entries: Vec<CachedPath> = cycle
            .iter()
            .zip(cycle.iter().cycle().skip(1))
            .map(|(path, next)| archive(&server, path, &[next]))
            .collect();
        entries.push(archive(&server, &leaves[0], &[&unlisted]));
        entries.push(archive(&server, &leaves[1], &[]));
        let size = entries[0].file_size.unwrap();
        for limit in [4 * size, size, 1] {
            let fixture = start(
                ONLY_SINGLE_NARS,
                vec![(unlisted_entry.clone(), unlisted_nar.clone())],
            )
            .await;
            let fetched = tokio::time::timeout(
                Duration::from_secs(5),
                run_with_byte_limit(&fixture, entries.clone(), limit),
            )
            .await
            .expect("the run ends")
            .unwrap();
            assert_eq!(fetched.paths, 3, "limit {limit}");
        }
    }

    #[tokio::test]
    async fn an_archive_above_the_byte_limit_waits_for_its_references() {
        let server = ArchiveServer::start().await;
        let (top, middle, leaf) = (
            store_path('1', "top"),
            store_path('2', "middle"),
            store_path('3', "leaf"),
        );
        let (mut large, body) = make_nar_with_cache_metadata(&top, 2 << 20);
        large.references = Some(vec![middle.clone()]);
        let entries = vec![
            server.serve_archive(200, large, body),
            archive(&server, &middle, &[&leaf]),
            archive(&server, &leaf, &[]),
        ];
        let fixture = start(ONLY_SINGLE_NARS, Vec::new()).await;

        let fetched = run_with_byte_limit(&fixture, entries, 1).await.unwrap();

        assert_eq!(fetched.paths, 3);
        assert_eq!(server.store_requested_paths(), vec![leaf, middle, top]);
    }

    #[tokio::test]
    async fn an_answered_batch_waits_for_the_import_as_staged_files() {
        let nars = ['1', '2'].map(|c| make_nar_with_cache_metadata(&store_path(c, "in"), SMALL));
        let downloads = nars
            .iter()
            .map(|(entry, _)| QueuedDownload {
                entry: entry.clone(),
                disk_space_permits: Vec::new(),
            })
            .collect();
        let fixture = start(JOB_LIMITS_SINCE, nars.to_vec()).await;

        let (archives, unusable) =
            request_archives_to_files(&fixture.updater, downloads, &Tally::default()).await;

        assert!(unusable.is_empty());
        assert_eq!(archives.len(), 2);
        for archive in &archives {
            assert!(
                matches!(archive.body, NarPayload::File(_)),
                "{} is held as {:?}",
                archive.entry.path,
                archive.body
            );
        }
    }
}
