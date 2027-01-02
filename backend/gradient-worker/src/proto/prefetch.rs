/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use crate::nix::store::{LocalNixStore, referenced_store_paths};
use crate::proto::early_input_download::EarlyInputDownload;
use crate::proto::import_missing_paths::{PrefetchRun, RunInput, download_entry_nar};
use crate::proto::job::JobUpdater;
use crate::proto::nar_daemon_import::{extract_nar_to_folder, holds_claimed_nar};
use crate::proto::progress::{BodyTooLargeError, Progress, ProgressSink, Tally, stage_body};
use anyhow::{Context, Result};
use gradient_derivation::parse_drv;
use gradient_sources::StoreDaemonError;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::http_base_url::presigned_url_without_signature_credential_user_info_and_fragment_for_error_and_log_messages_or_placeholder;
use gradient_util::http_validation::DestinationUrlRejectedError;
use gradient_util::store_path::{nix_store_path, strip_store_prefix};
use gradient_wire::CachedPathInfo;
use gradient_wire::messages::{BuildSpec, CachedPath, QueryMode, Realisation};
use gradient_wire::types::{BuildProgressPhase, JobPhase};
use gradient_worker_client::download_reader::DownloadStateSender;
use gradient_worker_client::http::download_binary_cache_file;
use gradient_worker_client::nar_recv::{DownloadSink, NarPayload, NarReceiver};
use gradient_worker_client::shared_download::{DownloadTiming, LowPriorityDownload};
use gradient_worker_client::throughput::DOWNLOAD;
use harmonia_store_path::StorePath;
use tempfile::TempDir;
use tracing::{debug, warn};

const PRESIGNED_DOWNLOAD_MAX_ATTEMPTS: u32 = 4;

const PRESIGNED_RETRY_BASE: Duration = Duration::from_millis(500);

const MAX_COMPRESSION_OVERHEAD_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Prefetched {
    pub paths: u32,
    pub bytes: u64,
}

impl std::ops::Add for Prefetched {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            paths: self.paths.saturating_add(other.paths),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }
}

#[derive(Debug)]
pub struct MissingInputs(pub Vec<String>);

impl std::fmt::Display for MissingInputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} required input path(s) are missing from local store and not available in the gradient cache; cannot build (first: {})",
            self.0.len(),
            self.0.first().map(String::as_str).unwrap_or("<none>")
        )
    }
}

impl std::error::Error for MissingInputs {}

#[derive(Debug)]
pub struct CorruptCachedNar(pub String);

impl std::fmt::Display for CorruptCachedNar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cached NAR for {} failed integrity verification (stored bytes do not match recorded nar_hash/nar_size)",
            self.0
        )
    }
}

impl std::error::Error for CorruptCachedNar {}

#[derive(Debug)]
pub struct SubstituteNotOnUpstream(pub String);

impl std::fmt::Display for SubstituteNotOnUpstream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "substitute {}: not available on any upstream cache",
            self.0
        )
    }
}

impl std::error::Error for SubstituteNotOnUpstream {}

#[derive(Debug)]
pub struct UpstreamNarInfoMissingNarHash(pub String);

impl std::fmt::Display for UpstreamNarInfoMissingNarHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = &self.0;
        write!(
            f,
            "substitute {path}: upstream answer has no NAR hash or no NAR size, so the worker cannot verify the archive"
        )
    }
}

impl std::error::Error for UpstreamNarInfoMissingNarHash {}

fn presigned_status_is_missing(status: u16) -> bool {
    matches!(status, 404 | 410)
}

fn presigned_status_is_retryable(status: u16) -> bool {
    matches!(status, 408 | 429) || status >= 500
}

fn presigned_body_is_short(declared: Option<u64>, received: u64) -> bool {
    declared.is_some_and(|want| want != received)
}

async fn body_holds_the_nar(body: &NarPayload, cp: &CachedPath) -> bool {
    !presigned_body_is_short(cp.file_size, body.byte_len().await)
        || holds_claimed_nar(body, cp).await
}

fn max_body_bytes(cp: &CachedPath) -> u64 {
    match cp.file_size.max(cp.nar_size) {
        Some(bytes) => bytes.saturating_add(MAX_COMPRESSION_OVERHEAD_BYTES),
        None => crate::executor::download::MAX_FETCHURL_FILE_BYTES,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Staging<'a> {
    nars: &'a NarReceiver,
    job_id: &'a str,
    http_client_for_user_urls: &'a HttpClientForUserSuppliedUrls,
    download_state_sender: Option<&'a DownloadStateSender>,
    download_timing: DownloadTiming,
    low_priority: Option<&'a LowPriorityDownload>,
}

impl<'a> From<&'a JobUpdater> for Staging<'a> {
    fn from(updater: &'a JobUpdater) -> Self {
        Self {
            nars: &updater.nar_recv,
            job_id: &updater.job_id,
            http_client_for_user_urls: &updater.http_client_for_user_urls,
            download_state_sender: None,
            download_timing: updater.download_timing(),
            low_priority: None,
        }
    }
}

impl<'a> Staging<'a> {
    pub(crate) fn report_to_sender(self, sender: &'a DownloadStateSender) -> Self {
        Self {
            download_state_sender: Some(sender),
            ..self
        }
    }

    pub(super) async fn open(&self, store_path: &str) -> Result<DownloadSink> {
        let mut sink = self.nars.stage_download(self.job_id, store_path).await?;
        if let Some(sender) = self.download_state_sender {
            sink.announce_file_and_byte_counts(sender.clone()).await?;
        }
        if let Some(low_priority) = self.low_priority {
            sink.set_low_priority(low_priority.clone());
        }
        Ok(sink)
    }
}

type PresignedFetch = (String, Option<(Vec<u8>, CachedPath)>);
type StagedFetch = (String, Option<(NarPayload, CachedPath)>);

pub(crate) fn download_size<'a>(entries: impl Iterator<Item = &'a CachedPath>) -> Option<u64> {
    entries.map(|c| c.file_size).sum()
}

pub(crate) async fn download_one_presigned(
    http_client_for_user_urls: &HttpClientForUserSuppliedUrls,
    cp: CachedPath,
    progress: &mut Progress<impl ProgressSink>,
) -> Result<PresignedFetch> {
    let in_memory = NarReceiver::new();
    let staging = Staging {
        nars: &in_memory,
        job_id: "",
        http_client_for_user_urls,
        download_state_sender: None,
        download_timing: DownloadTiming::default(),
        low_priority: None,
    };
    let (path, fetched) = stage_one_presigned(cp, staging, progress).await?;
    Ok((
        path,
        match fetched {
            Some((body, cp)) => Some((body.into_bytes().await?, cp)),
            None => None,
        },
    ))
}

pub(crate) async fn stage_one_presigned(
    cp: CachedPath,
    staging: Staging<'_>,
    progress: &mut Progress<impl ProgressSink>,
) -> Result<StagedFetch> {
    let url = cp.url.clone().expect("by_url entries have a URL");
    let presigned_url_without_query_string =
        presigned_url_without_signature_credential_user_info_and_fragment_for_error_and_log_messages_or_placeholder(url.as_full_url_with_access_credential_query());
    let path = cp.path.clone();
    let mut backoff = PRESIGNED_RETRY_BASE;

    for attempt in 1..=PRESIGNED_DOWNLOAD_MAX_ATTEMPTS {
        let attempt_err = match download_binary_cache_file(
            url.as_full_url_with_access_credential_query(),
            staging.http_client_for_user_urls,
        )
        .await
        {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if presigned_status_is_missing(status) {
                    warn!(
                        %path,
                        status,
                        "presigned NAR missing: cached_path claims this object but the bucket \
                         returned {status}; treating as a missing input (self-heal demotes it)"
                    );
                    return Ok((path, None));
                }
                if presigned_status_is_retryable(status) {
                    anyhow::anyhow!("HTTP {status} from {presigned_url_without_query_string}")
                } else if !resp.status().is_success() {
                    return Err(anyhow::anyhow!(
                        "HTTP {status} from {presigned_url_without_query_string} (path {path}) is not a usable NAR response"
                    ));
                } else {
                    let mut sink = staging.open(&path).await?;
                    match stage_body(resp, &mut sink, max_body_bytes(&cp), progress).await {
                        Ok(()) => {
                            let received = sink.len();
                            let body = sink.finish().await.with_context(|| {
                                format!("stage body of {presigned_url_without_query_string}")
                            })?;
                            if !body_holds_the_nar(&body, &cp).await {
                                warn!(
                                    %path,
                                    declared = ?cp.file_size,
                                    received,
                                    "presigned NAR body does not match the declared file_size or nar_hash; \
                                     treating as a missing input (self-heal demotes it)"
                                );
                                return Ok((path, None));
                            }
                            return Ok((path, Some((body, cp))));
                        }
                        Err(e) if e.is::<BodyTooLargeError>() => {
                            warn!(%path, declared = ?cp.file_size, error = %e, "The cached archive isn't the announced one, treating it as a missing input");
                            return Ok((path, None));
                        }
                        Err(e) => {
                            let connection_failed = e.is::<reqwest::Error>();
                            let e = e.context(format!(
                                "read body of {presigned_url_without_query_string}"
                            ));
                            if !connection_failed {
                                return Err(e);
                            }
                            sink.remove_partial_file().await;
                            e
                        }
                    }
                }
            }
            Err(e) => {
                let refused = e.is::<DestinationUrlRejectedError>();
                let e = e.context(format!(
                    "send HTTP GET {presigned_url_without_query_string} (path {path})"
                ));
                if refused {
                    return Err(e);
                }
                e
            }
        };

        if attempt < PRESIGNED_DOWNLOAD_MAX_ATTEMPTS {
            warn!(
                %path,
                attempt,
                error = format!("{attempt_err:#}"),
                "presigned download failed; retrying"
            );
            tokio::time::sleep(backoff).await;
            backoff *= 2;
        } else {
            return Err(attempt_err.context(format!(
                "presigned download for {path} failed after {PRESIGNED_DOWNLOAD_MAX_ATTEMPTS} attempts"
            )));
        }
    }

    unreachable!("loop returns on the final attempt")
}

struct InputPrefetcher<'a> {
    store: &'a LocalNixStore,
    drv_path: String,
    build_id: String,
    input_realisations: &'a [Realisation],
    uncommitted_input_paths: &'a [String],
    updater: &'a JobUpdater,
    valid_paths: HashSet<String>,
    drv_files: HashMap<String, &'a [u8]>,
}

impl<'a> InputPrefetcher<'a> {
    fn new(
        store: &'a LocalNixStore,
        task: &'a BuildSpec,
        updater: &'a JobUpdater,
        uncommitted_input_paths: &'a [String],
    ) -> Self {
        let inline_build_drv = task
            .drv_bytes
            .as_deref()
            .map(|bytes| (nix_store_path(&task.drv_path), bytes));
        let drv_files = task
            .missing_drv_files
            .iter()
            .map(|file| (nix_store_path(&file.path), file.drv_bytes.as_slice()))
            .chain(inline_build_drv)
            .collect();
        Self {
            store,
            drv_path: task.drv_path.clone(),
            build_id: task.build_id.clone(),
            input_realisations: &task.input_realisations,
            uncommitted_input_paths,
            updater,
            valid_paths: HashSet::new(),
            drv_files,
        }
    }

    fn for_path(store: &'a LocalNixStore, label: String, updater: &'a JobUpdater) -> Self {
        Self {
            store,
            drv_path: label.clone(),
            build_id: label,
            input_realisations: &[],
            uncommitted_input_paths: &[],
            updater,
            valid_paths: HashSet::new(),
            drv_files: HashMap::new(),
        }
    }

    async fn fetch_assignment_inputs(
        &mut self,
        task: &BuildSpec,
        progress: &mut Progress<impl ProgressSink>,
    ) -> Result<Prefetched> {
        let inline_drv_store_paths = self.drv_file_references()?;
        let mut spec_store_paths: HashSet<String> = task
            .missing_input_paths
            .iter()
            .flat_map(|cp| {
                std::iter::once(cp.path.clone()).chain(cp.references.clone().unwrap_or_default())
            })
            .collect();
        for (path, references) in &inline_drv_store_paths {
            spec_store_paths.insert(path.clone());
            spec_store_paths.extend(references.iter().cloned());
        }
        self.valid_paths = self
            .store
            .query_valid_paths(&spec_store_paths.iter().cloned().collect::<Vec<_>>())
            .await?;

        let missing_cache_entries: Vec<CachedPath> = task
            .missing_input_paths
            .iter()
            .filter(|cp| !self.valid_paths.contains(&cp.path))
            .cloned()
            .collect();
        let build_spec_paths: HashSet<&str> = missing_cache_entries
            .iter()
            .map(|cp| cp.path.as_str())
            .chain(self.drv_files.keys().map(String::as_str))
            .collect();
        // Bloom filter hits tell the server to skip all inputs already on this worker. False
        // positives leave that input missing on the worker. The worker can request that input
        // from the server cache in the same round.
        let unlisted_missing_paths: Vec<String> = spec_store_paths
            .iter()
            .filter(|path| {
                !self.valid_paths.contains(*path) && !build_spec_paths.contains(path.as_str())
            })
            .cloned()
            .collect();
        let missing_drv_files: Vec<(String, Vec<String>)> = inline_drv_store_paths
            .into_iter()
            .filter(|(path, _)| !self.valid_paths.contains(path))
            .collect();
        if missing_cache_entries.is_empty()
            && unlisted_missing_paths.is_empty()
            && missing_drv_files.is_empty()
        {
            return Ok(Prefetched::default());
        }
        self.fetch_closure_with_cached_paths(
            missing_cache_entries,
            unlisted_missing_paths,
            spec_store_paths,
            missing_drv_files,
            progress,
        )
        .await
    }

    fn drv_file_references(&self) -> Result<Vec<(String, Vec<String>)>> {
        self.drv_files
            .iter()
            .map(|(path, bytes)| {
                let drv =
                    parse_drv(bytes).with_context(|| format!("parse .drv {path} for prefetch"))?;
                Ok((path.clone(), referenced_store_paths(&drv)))
            })
            .collect()
    }

    async fn read_drv(&self, drv_path: &str) -> Result<gradient_derivation::Derivation> {
        match self.drv_files.get(&nix_store_path(drv_path)) {
            Some(bytes) => {
                parse_drv(bytes).with_context(|| format!("parse .drv {drv_path} for prefetch"))
            }
            None => read_local_drv(drv_path).await,
        }
    }

    async fn ensure_self_drv_present(
        &mut self,
        progress: &mut Progress<impl ProgressSink>,
    ) -> Result<()> {
        let full_drv_path = nix_store_path(&self.drv_path);
        if self.valid_paths.contains(&full_drv_path)
            || tokio::fs::try_exists(&full_drv_path).await.unwrap_or(false)
        {
            return Ok(());
        }

        debug!(
            build_id = %self.build_id,
            drv = %self.drv_path,
            "build target drv absent locally; fetching from server cache"
        );

        self.fetch_closure(vec![self.drv_path.to_owned()], progress)
            .await?;

        if !tokio::fs::try_exists(&full_drv_path).await.unwrap_or(false) {
            return Err(anyhow::anyhow!(
                "build target drv {} still missing after fetch+import",
                full_drv_path
            ));
        }

        Ok(())
    }

    async fn enumerate_inputs(&self) -> Result<HashSet<String>> {
        let drv = self.read_drv(&self.drv_path).await?;
        let mut wanted: HashSet<String> = drv.input_sources.iter().cloned().collect();
        for input in &drv.input_derivations {
            let input_drv = self.read_drv(&input.path).await?;
            wanted.extend(
                input_drv
                    .requested_output_paths(&input.outputs)
                    .map(str::to_owned),
            );
        }
        wanted.extend(self.input_realisations.iter().map(|r| r.path.clone()));
        wanted.retain(|path| !self.uncommitted_input_paths.contains(path));

        Ok(wanted)
    }

    async fn filter_missing(&self, wanted: HashSet<String>) -> Result<Vec<String>> {
        let paths_to_check: Vec<String> = wanted
            .into_iter()
            .filter(|path| !self.valid_paths.contains(path))
            .collect();
        let present = self.store.query_valid_paths(&paths_to_check).await?;
        Ok(paths_to_check
            .into_iter()
            .filter(|path| !present.contains(path))
            .collect())
    }

    async fn run(
        &mut self,
        task: &BuildSpec,
        progress: &mut Progress<impl ProgressSink>,
    ) -> Result<Prefetched> {
        let mut prefetched = Prefetched::default();
        if task.drv_bytes.is_some() {
            prefetched = self.fetch_assignment_inputs(task, progress).await?;
        }
        self.ensure_self_drv_present(progress).await?;
        prefetched = prefetched + self.fetch_missing_inputs(progress).await?;
        self.store
            .register_realisations(self.input_realisations)
            .await
            .context("register the realised paths of content-addressed inputs")?;
        Ok(prefetched)
    }

    async fn fetch_missing_inputs(
        &mut self,
        progress: &mut Progress<impl ProgressSink>,
    ) -> Result<Prefetched> {
        let wanted = self.enumerate_inputs().await?;
        if wanted.is_empty() {
            return Ok(Prefetched::default());
        }

        let initial_missing = self.filter_missing(wanted).await?;
        if initial_missing.is_empty() {
            debug!(
                build_id = %self.build_id,
                "all inputs already in local store; no prefetch needed"
            );
            return Ok(Prefetched::default());
        }
        self.fetch_closure(initial_missing, progress).await
    }

    async fn fetch_closure(
        &mut self,
        initial_missing: Vec<String>,
        progress: &mut Progress<impl ProgressSink>,
    ) -> Result<Prefetched> {
        let queried = initial_missing.iter().cloned().collect();
        self.fetch_closure_with_cached_paths(
            Vec::new(),
            initial_missing,
            queried,
            Vec::new(),
            progress,
        )
        .await
    }

    async fn fetch_closure_with_cached_paths(
        &mut self,
        cached_paths: Vec<CachedPath>,
        initial_missing: Vec<String>,
        looked_up_paths: HashSet<String>,
        missing_drv_files: Vec<(String, Vec<String>)>,
        progress: &mut Progress<impl ProgressSink>,
    ) -> Result<Prefetched> {
        debug!(
            build_id = %self.build_id,
            known = cached_paths.len(),
            missing = initial_missing.len(),
            "prefetching missing paths from server cache (closure-expanding)"
        );
        let input = RunInput {
            cached_entries: cached_paths,
            missing_local_paths: initial_missing,
            drv_files: missing_drv_files
                .into_iter()
                .map(|(path, references)| {
                    let text = self.drv_files[&path];
                    (path, references, text)
                })
                .collect(),
            looked_up_paths,
        };
        let (prefetched, present) =
            PrefetchRun::new(self.store, self.updater, &self.build_id, &self.drv_path)
                .run(input, progress)
                .await?;
        self.valid_paths.extend(present);
        Ok(prefetched)
    }
}

pub(super) async fn download_shared_archive(
    staging: Staging<'_>,
    entry: &CachedPath,
    tally: &Tally,
) -> Result<Option<NarPayload>> {
    let mut counted = Progress::counting(tally.clone());
    let mut downloaded = false;
    let download = async |low_priority: Option<LowPriorityDownload>| {
        downloaded = true;
        let staging = Staging {
            low_priority: low_priority.as_ref(),
            ..staging
        };
        let (_, fetched) = stage_one_presigned(entry.clone(), staging, &mut counted).await?;
        Ok(fetched.map(|(body, _)| body))
    };
    let Some(body) = staging
        .nars
        .shared_downloads()
        .fetch_with_timing(staging.download_timing, &entry.path, download)
        .await?
    else {
        return Ok(None);
    };

    if !downloaded {
        counted.at(body.byte_len().await);
    }
    counted.transfer_done();
    Ok(Some(body))
}

pub async fn prefetch_inputs(
    store: &LocalNixStore,
    task: &BuildSpec,
    updater: &mut JobUpdater,
) -> Result<Prefetched> {
    let mut progress = updater.build_progress(task.build_id.clone(), BuildProgressPhase::Prefetch);
    let result = InputPrefetcher::new(store, task, updater, &[])
        .run(task, &mut progress)
        .await;
    progress.finish().await;
    result
}

pub async fn prefetch_committed_inputs(
    store: &LocalNixStore,
    task: &BuildSpec,
    updater: &JobUpdater,
    uncommitted_input_paths: &[String],
) -> Result<Prefetched> {
    InputPrefetcher::new(store, task, updater, uncommitted_input_paths)
        .run(task, &mut Progress::silent())
        .await
}

pub(crate) async fn prefetch_pending_inputs(
    store: &LocalNixStore,
    task: &BuildSpec,
    updater: &JobUpdater,
    download: &EarlyInputDownload,
    uncommitted_input_paths: &[String],
) -> Result<()> {
    let mut prefetcher = InputPrefetcher::new(store, task, updater, uncommitted_input_paths);
    if let Ok(inputs) = prefetcher.enumerate_inputs().await {
        download.root_existing_inputs(store, inputs).await?;
    }
    prefetcher.run(task, &mut Progress::silent()).await?;
    let inputs = prefetcher.enumerate_inputs().await?;
    download.root_existing_inputs(store, inputs).await
}

pub async fn ensure_path(
    store: &LocalNixStore,
    path: &str,
    updater: &mut JobUpdater,
) -> Result<()> {
    if store.has_path(path).await? {
        return Ok(());
    }
    InputPrefetcher::for_path(store, path.to_owned(), updater)
        .fetch_closure(vec![path.to_owned()], &mut Progress::silent())
        .await?;
    Ok(())
}

pub async fn pull_cached(
    store: &LocalNixStore,
    paths: Vec<String>,
    updater: &JobUpdater,
    progress: &mut Progress<impl ProgressSink>,
) -> Result<()> {
    let mut prefetcher = InputPrefetcher::for_path(store, "cached paths".to_owned(), updater);
    let missing = prefetcher
        .filter_missing(paths.into_iter().collect())
        .await?;
    if missing.is_empty() {
        return Ok(());
    }

    let entries = updater
        .query_cache(missing.clone(), QueryMode::Pull)
        .await?;
    let Classified {
        by_url, by_request, ..
    } = classify_cached_entries(&missing, entries);
    let cached: Vec<String> = by_url
        .iter()
        .chain(&by_request)
        .map(|cp| cp.path.clone())
        .collect();
    let uncached: Vec<String> = missing
        .into_iter()
        .filter(|p| !cached.contains(p))
        .collect();
    if !cached.is_empty() {
        prefetcher.fetch_closure(cached, progress).await?;
        progress.finish().await;
    }
    if !uncached.is_empty() {
        return Err(anyhow::Error::new(MissingInputs(uncached)));
    }
    Ok(())
}

pub(crate) async fn request_cached_path(
    store_path: &str,
    updater: &JobUpdater,
) -> Result<CachedPath> {
    StorePath::from_base_path(strip_store_prefix(store_path)).map_err(|cause| {
        StoreDaemonError::InvalidStorePath {
            path: store_path.to_owned(),
            cause,
        }
    })?;
    let asked = vec![store_path.to_owned()];
    let entries = updater.query_cache(asked.clone(), QueryMode::Pull).await?;
    entries
        .into_iter()
        .find(|entry| entry.path == store_path && entry.cached)
        .ok_or_else(|| anyhow::Error::new(MissingInputs(asked)))
}

pub(crate) async fn pull_nar_to_temp(
    cached_path: CachedPath,
    nar_unpack_dir: &Path,
    updater: &JobUpdater,
    progress: &mut Progress<impl ProgressSink>,
) -> Result<TempDir> {
    let store_path = &cached_path.path;
    let name = strip_store_prefix(store_path);
    progress.expect(download_size(std::iter::once(&cached_path)), 1);
    let mut fetch = updater.phase(JobPhase::NarFetch);
    let transfer = DOWNLOAD.start_transfer();
    let tally = progress.tally();
    let nar = progress
        .during(download_entry_nar(updater, &cached_path, &tally))
        .await?
        .ok_or_else(|| anyhow::Error::new(MissingInputs(vec![store_path.clone()])))?;
    let downloaded_bytes = nar.byte_len().await;
    transfer.finish(downloaded_bytes);
    fetch.record(1, downloaded_bytes);
    drop(fetch);
    progress.finish().await;

    tokio::fs::create_dir_all(nar_unpack_dir)
        .await
        .with_context(|| {
            format!(
                "create the folder {} for unpacked build outputs",
                nar_unpack_dir.display()
            )
        })?;
    let folder = tempfile::tempdir_in(nar_unpack_dir)
        .with_context(|| format!("create a temporary folder for the files of {store_path}"))?;
    extract_nar_to_folder(store_path, nar, &cached_path, folder.path().join(name))
        .await
        .inspect_err(|e| {
            if e.downcast_ref::<CorruptCachedNar>().is_some() {
                updater.nar_recv.shared_downloads().evict(store_path);
            }
        })?;
    Ok(folder)
}

async fn read_local_drv(drv_path: &str) -> Result<gradient_derivation::Derivation> {
    let full = nix_store_path(drv_path);
    let bytes = tokio::fs::read(&full)
        .await
        .with_context(|| format!("read .drv {full} for prefetch"))?;
    parse_drv(&bytes).with_context(|| format!("parse .drv {full} for prefetch"))
}

#[derive(Debug, Default)]
pub(super) struct Classified {
    pub(super) by_url: Vec<CachedPath>,
    pub(super) by_request: Vec<CachedPath>,
    pub(super) uncached: Vec<String>,
}

pub(super) fn classify_cached_entries(asked: &[String], entries: Vec<CachedPath>) -> Classified {
    let mut out = Classified::default();
    for cp in entries {
        match cp.as_info() {
            CachedPathInfo::Uncached { path, .. } => {
                out.uncached.push(path.to_owned());
            }
            CachedPathInfo::Cached { download_url, .. } => {
                if download_url.is_some() {
                    out.by_url.push(cp);
                } else {
                    out.by_request.push(cp);
                }
            }
        }
    }

    let answered: HashSet<&str> = out
        .by_url
        .iter()
        .chain(out.by_request.iter())
        .map(|cp| cp.path.as_str())
        .chain(out.uncached.iter().map(String::as_str))
        .collect();
    let omitted: Vec<String> = asked
        .iter()
        .filter(|p| !answered.contains(p.as_str()))
        .cloned()
        .collect();
    out.uncached.extend(omitted);

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached(path: &str, url: Option<&str>) -> CachedPath {
        CachedPath {
            path: path.to_owned(),
            cached: true,
            file_size: None,
            nar_size: Some(0),
            url: url.map(Into::into),
            nar_hash: Some("sha256:0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73".into()),
            file_hash: None,
            references: None,
            signatures: None,
            deriver: None,
            ca: None,
        }
    }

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

    #[test]
    fn classify_splits_cached_by_url_presence() {
        let asked = vec![
            "/nix/store/aaaa-by-url".to_owned(),
            "/nix/store/bbbb-by-ws".to_owned(),
        ];
        let out = classify_cached_entries(
            &asked,
            vec![
                cached("/nix/store/aaaa-by-url", Some("https://s3.example/x")),
                cached("/nix/store/bbbb-by-ws", None),
            ],
        );
        assert_eq!(out.by_url.len(), 1);
        assert_eq!(out.by_request.len(), 1);
        assert!(out.uncached.is_empty());
        assert_eq!(out.by_url[0].path, "/nix/store/aaaa-by-url");
        assert_eq!(out.by_request[0].path, "/nix/store/bbbb-by-ws");
    }

    #[test]
    fn classify_collects_uncached_separately() {
        let asked = vec![
            "/nix/store/aaaa-ok".to_owned(),
            "/nix/store/xxxx-missing-upstream".to_owned(),
            "/nix/store/yyyy-also-missing".to_owned(),
        ];
        let out = classify_cached_entries(
            &asked,
            vec![
                cached("/nix/store/aaaa-ok", None),
                uncached("/nix/store/xxxx-missing-upstream"),
                uncached("/nix/store/yyyy-also-missing"),
            ],
        );
        assert_eq!(out.by_request.len(), 1);
        assert!(out.by_url.is_empty());
        assert_eq!(
            out.uncached,
            vec![
                "/nix/store/xxxx-missing-upstream".to_owned(),
                "/nix/store/yyyy-also-missing".to_owned(),
            ]
        );
    }

    #[test]
    fn classify_empty_input_is_empty_output() {
        let out = classify_cached_entries(&[], vec![]);
        assert!(out.by_url.is_empty());
        assert!(out.by_request.is_empty());
        assert!(out.uncached.is_empty());
    }

    #[test]
    fn a_path_the_reply_omits_is_uncached() {
        let asked = vec![
            "/nix/store/aaaa-served".to_owned(),
            "/nix/store/bbbb-omitted".to_owned(),
        ];

        let out = classify_cached_entries(&asked, vec![cached("/nix/store/aaaa-served", None)]);

        assert_eq!(out.by_request.len(), 1);
        assert_eq!(out.uncached, vec!["/nix/store/bbbb-omitted".to_owned()]);
    }

    #[test]
    fn an_uncached_entry_is_not_also_counted_as_omitted() {
        let asked = vec!["/nix/store/xxxx-missing".to_owned()];

        let out = classify_cached_entries(&asked, vec![uncached("/nix/store/xxxx-missing")]);

        assert_eq!(out.uncached, vec!["/nix/store/xxxx-missing".to_owned()]);
    }

    #[test]
    fn short_body_contradicts_a_declared_file_size() {
        assert!(presigned_body_is_short(Some(227840), 0));
        assert!(presigned_body_is_short(Some(227840), 227839));
        assert!(!presigned_body_is_short(Some(227840), 227840));
        assert!(!presigned_body_is_short(None, 0));
    }

    #[tokio::test]
    async fn presigned_download_follows_a_redirect_to_object_storage() {
        use wiremock::matchers::{method, path as path_matcher};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let objects = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_matcher("/blob"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"NAR-BYTES".to_vec()))
            .mount(&objects)
            .await;

        let cache = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_matcher("/nar/abc.nar"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", &*format!("{}/blob", objects.uri())),
            )
            .mount(&cache)
            .await;

        let mut cp = cached(
            "/nix/store/aaaa-redirected",
            Some(&format!("{}/nar/abc.nar", cache.uri())),
        );
        cp.file_size = Some(9);

        let http = crate::proto::credentials::parse_allowlist_entries_and_build_http_client(&[
            "127.0.0.0/8".to_owned(),
        ])
        .unwrap();
        let (path, fetched) = download_one_presigned(&http, cp, &mut Progress::silent())
            .await
            .expect("download");
        assert_eq!(path, "/nix/store/aaaa-redirected");
        let (bytes, _) = fetched.expect("redirect followed to the object");
        assert_eq!(bytes, b"NAR-BYTES");
    }

    #[tokio::test]
    async fn a_connection_lost_in_the_body_is_tried_again() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        #[expect(clippy::disallowed_methods, reason = "ends with the test runtime")]
        let _server = tokio::spawn(async move {
            for body in [&b"NAR"[..], b"NAR-BYTES"] {
                let (mut connection, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let _ = connection.read(&mut request).await.unwrap();
                let header = b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\nconnection: close\r\n\r\n";
                connection.write_all(header).await.unwrap();
                connection.write_all(body).await.unwrap();
            }
        });

        let mut cp = cached(
            "/nix/store/aaaa-interrupted",
            Some(&format!("http://{address}/nar/abc.nar")),
        );
        cp.file_size = Some(9);
        let http = crate::proto::credentials::parse_allowlist_entries_and_build_http_client(&[
            "127.0.0.0/8".to_owned(),
        ])
        .unwrap();
        let (_, fetched) = download_one_presigned(&http, cp, &mut Progress::silent())
            .await
            .expect("the second attempt succeeds");
        assert_eq!(fetched.expect("complete body").0, b"NAR-BYTES");
    }

    #[tokio::test]
    async fn redirect_without_a_target_is_not_a_download() {
        use wiremock::matchers::{method, path as path_matcher};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let cache = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_matcher("/nar/abc.nar"))
            .respond_with(ResponseTemplate::new(307))
            .mount(&cache)
            .await;

        let mut cp = cached(
            "/nix/store/aaaa-redirected",
            Some(&format!("{}/nar/abc.nar", cache.uri())),
        );
        cp.file_size = Some(227840);

        let http = HttpClientForUserSuppliedUrls::shared_public_only();
        let err = download_one_presigned(http, cp, &mut Progress::silent())
            .await
            .expect_err("an unfollowed 3xx is not a usable NAR response");
        assert!(
            format!("{err:#}").contains("307"),
            "error must name the status: {err:#}"
        );
    }

    #[tokio::test]
    async fn truncated_body_is_reported_as_a_miss() {
        use wiremock::matchers::{method, path as path_matcher};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let cache = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_matcher("/nar/abc.nar"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"short".to_vec()))
            .mount(&cache)
            .await;

        let mut cp = cached(
            "/nix/store/aaaa-truncated",
            Some(&format!("{}/nar/abc.nar", cache.uri())),
        );
        cp.file_size = Some(227840);

        let http = HttpClientForUserSuppliedUrls::shared_public_only();
        let (path, fetched) = download_one_presigned(http, cp, &mut Progress::silent())
            .await
            .expect("download");
        assert_eq!(path, "/nix/store/aaaa-truncated");
        assert!(
            fetched.is_none(),
            "a body shorter than the declared file_size must be a miss, not bytes"
        );
    }

    #[tokio::test]
    async fn a_stale_file_size_does_not_reject_a_body_that_holds_the_claimed_nar() {
        use wiremock::matchers::{method, path as path_matcher};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let nar = b"nix-archive-1 recompressed by the upstream".to_vec();
        let body = zstd::encode_all(nar.as_slice(), 19).expect("compress");
        let cache = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_matcher("/nar/abc.nar.zst"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
            .mount(&cache)
            .await;

        let mut cp = cached(
            "/nix/store/aaaa-recompressed",
            Some(&format!("{}/nar/abc.nar.zst", cache.uri())),
        );
        cp.file_size = Some(body.len() as u64 + 8421);
        cp.nar_size = Some(nar.len() as u64);
        cp.nar_hash = Some(gradient_worker_client::nar::sha256_nix32(&nar));

        let http = HttpClientForUserSuppliedUrls::shared_public_only();
        let (_, fetched) = download_one_presigned(http, cp, &mut Progress::silent())
            .await
            .expect("download");
        let (bytes, _) = fetched.expect("the NAR hash vouches for the body");
        assert_eq!(bytes, body);
    }

    #[tokio::test]
    async fn a_body_far_above_the_announced_size_is_a_miss_and_stops_early() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

        let cache = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; 4 << 20]))
            .mount(&cache)
            .await;
        let mut cp = cached("/nix/store/aaaa-huge", Some(&cache.uri()));
        cp.file_size = Some(100);
        cp.nar_size = Some(200);

        let http = HttpClientForUserSuppliedUrls::shared_public_only();
        let (_, fetched) = download_one_presigned(http, cp, &mut Progress::silent())
            .await
            .unwrap();

        assert!(fetched.is_none());
    }

    #[tokio::test]
    async fn concurrent_presigned_downloads_count_into_the_build_progress() {
        use crate::proto::progress::{Recorded, transferred};
        use wiremock::matchers::{method, path as path_matcher};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let objects = MockServer::start().await;
        for (name, len) in [("a", 300usize), ("b", 200)] {
            Mock::given(method("GET"))
                .and(path_matcher(format!("/{name}")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![1u8; len]))
                .mount(&objects)
                .await;
        }
        let entries: Vec<CachedPath> = [("a", 300), ("b", 200)]
            .into_iter()
            .map(|(name, len)| {
                let mut cp = cached(
                    &format!("/nix/store/aaaa-{name}"),
                    Some(&format!("{}/{name}", objects.uri())),
                );
                cp.file_size = Some(len);
                cp
            })
            .collect();
        let mut sent = Recorded::default();
        let mut progress = Progress::new(&mut sent);
        progress.expect(
            download_size(entries.iter()),
            u32::try_from(entries.len()).expect("entry count fits"),
        );

        let nars = NarReceiver::new();
        let staging = Staging {
            nars: &nars,
            job_id: "job",
            http_client_for_user_urls: HttpClientForUserSuppliedUrls::shared_public_only(),
            download_state_sender: None,
            download_timing: DownloadTiming::default(),
            low_priority: None,
        };
        let tally = progress.tally();
        let fetched = futures::future::join_all(
            entries
                .iter()
                .map(|entry| download_shared_archive(staging, entry, &tally)),
        )
        .await;
        progress.finish().await;

        assert!(fetched.iter().all(|body| matches!(body, Ok(Some(_)))));
        assert_eq!(sent.0, vec![transferred(500, Some(500), 2, Some(2))]);
    }

    #[test]
    fn presigned_404_410_are_missing_inputs_other_statuses_retry() {
        assert!(presigned_status_is_missing(404));
        assert!(presigned_status_is_missing(410));
        for retryable in [200, 403, 429, 500, 502, 503] {
            assert!(
                !presigned_status_is_missing(retryable),
                "status {retryable} must stay retryable, not a missing input"
            );
        }
    }

    #[test]
    fn presigned_retryable_statuses_are_timeout_rate_limit_and_5xx() {
        for s in [408, 429, 500, 502, 503, 504] {
            assert!(presigned_status_is_retryable(s), "status {s} must retry");
        }
        for s in [400, 403, 404, 410] {
            assert!(
                !presigned_status_is_retryable(s),
                "status {s} must not retry"
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod multi_nar_tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "tests stand in for their peers by hand"
    )]

    use super::*;
    use crate::nix::store::tests::content_addressed;
    use crate::proto::job::tests::make_updater;
    use bytes::Bytes;
    use gradient_test_support::content_address_and_store_path::compute_derivation_store_path_and_text_content_address;
    use gradient_test_support::prelude::{MockProtoServer, MockServerConn};
    use gradient_util::sync::Mutex;
    use gradient_wire::messages::{ClientMessage, CompressedNar, ServerMessage};
    use gradient_wire::types::{
        GrantTarget, InlineDrvFile, JobUpdateKind, UploadObject, UploadOutcome,
    };
    use gradient_wire::{JOB_LIMITS_SINCE, NAR_BATCH_REQUEST_NUMBER_SINCE};
    use gradient_worker_client::compression::parse_nar_hash_to_bytes;
    use gradient_worker_client::correlation::deliver_cache_reply;
    use gradient_worker_client::nar::sha256_nix32;
    use gradient_worker_client::nar_recv::MAX_OPEN_SMALL_NAR_REQUESTS;
    use harmonia_protocol::daemon::{
        DaemonError, DaemonResult, DaemonStore, FutureResultExt as _, HandshakeDaemonStore,
        ResultLog, ResultLogExt as _, TrustLevel,
    };
    use harmonia_protocol::daemon_wire::types2::{
        BuildMode, BuildResult, BuildResultFailure, BuildResultInner, BuildResultSuccess,
        CollectGarbageResponse, FailureStatus, GCAction, KeyedBuildResult, SuccessStatus,
    };
    use harmonia_protocol::log::LogMessage;
    use harmonia_protocol::types::ClientOptions;
    use harmonia_protocol::valid_path_info::{NarHash, UnkeyedValidPathInfo, ValidPathInfo};
    use harmonia_protocol::version::FeatureSet;
    use harmonia_store_derivation::derivation::BasicDerivation;
    use harmonia_store_derivation::derived_path::{DerivedPath, SingleDerivedPath};
    use harmonia_store_derivation::realisation::UnkeyedRealisation;
    use harmonia_store_path::{StoreDir, StorePath, StorePathSet};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const A_OUT: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a";
    pub(crate) const B_OUT: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b";
    pub(crate) const C_OUT: &str = "/nix/store/cccccccccccccccccccccccccccccccc-c";
    const BIG_OUT: &str = "/nix/store/dddddddddddddddddddddddddddddddd-big";
    pub(crate) const SMALL: usize = 10 * 1024;
    const BIG: usize = 2 * 1024 * 1024;

    pub(crate) async fn fetch_missing_paths(
        store: &LocalNixStore,
        committed: Vec<CachedPath>,
        updater: &JobUpdater,
    ) -> Result<Prefetched> {
        let paths: Vec<String> = committed.iter().map(|cp| cp.path.clone()).collect();
        let present = store.query_valid_paths(&paths).await?;
        let missing: Vec<CachedPath> = committed
            .into_iter()
            .filter(|cp| !present.contains(&cp.path))
            .collect();
        if missing.is_empty() {
            return Ok(Prefetched::default());
        }
        InputPrefetcher::for_path(store, "committed inputs".to_owned(), updater)
            .fetch_closure_with_cached_paths(
                missing,
                Vec::new(),
                paths.into_iter().collect(),
                Vec::new(),
                &mut Progress::silent(),
            )
            .await
    }

    pub(crate) const TEST_STORE_CONNECTION_POOL_SIZE: usize = 4;

    #[derive(Default)]
    pub(crate) struct FakeDaemon {
        valid: Mutex<HashSet<String>>,
        nar_hashes: Mutex<HashMap<String, String>>,
        ops: Mutex<Vec<&'static str>>,
        pub(crate) invalid_reference_adds: Mutex<Vec<(String, String)>>,
        served_import_count: AtomicUsize,
        max_concurrent_imports: AtomicUsize,
        pub(crate) client_options: Mutex<Vec<ClientOptions>>,
        pub(crate) built_derivations: Mutex<Vec<BasicDerivation>>,
        pub(crate) build_result: Mutex<Option<BuildResult>>,
        pub(crate) normal_build_result: Mutex<Option<BuildResult>>,
        pub(crate) compile_cache_untouched: AtomicBool,
        pub(crate) build_replies: Mutex<HashMap<String, BuildReply>>,
        pub(crate) refuse_delete: AtomicBool,
        pub(crate) prepare_sandbox_reply: Mutex<SandboxPrepareReply>,
        pub(crate) prepared_sandboxes: Mutex<HashMap<usize, String>>,
        pub(crate) builds_in_prepared_sandbox: Mutex<Vec<String>>,
        pub(crate) close_connections: tokio::sync::Notify,
        references: Mutex<HashSet<(String, String)>>,
        connection_protected_paths: Mutex<HashMap<usize, HashSet<String>>>,
        next_connection: AtomicUsize,
        at_next_referrer_query: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub(crate) enum SandboxPrepareReply {
        #[default]
        Prepared,
        SandboxLimitReached,
        DaemonError,
        NeverAnswers,
    }

    #[derive(Clone, Default)]
    pub(crate) struct BuildReply {
        pub(crate) output: String,
        pub(crate) log_line: Option<&'static str>,
        pub(crate) error: Option<&'static str>,
        pub(crate) end: Option<Arc<tokio::sync::Notify>>,
    }

    impl FakeDaemon {
        fn record(&self, op: &'static str) {
            self.ops.lock().push(op);
        }

        fn finish_build(&self, reply: &BuildReply) -> BuildResultInner {
            if let Some(error) = reply.error {
                return BuildResultInner::Failure(BuildResultFailure {
                    status: FailureStatus::PermanentFailure,
                    error_msg: error.into(),
                    is_non_deterministic: false,
                });
            }
            let name = gradient_util::store_path::strip_store_prefix(&reply.output);
            let newly_built = self.valid.lock().insert(name.to_owned());
            let output = UnkeyedRealisation {
                out_path: StorePath::from_base_path(name).unwrap(),
                signatures: Default::default(),
            };
            BuildResultInner::Success(BuildResultSuccess {
                status: match newly_built {
                    true => SuccessStatus::Built,
                    false => SuccessStatus::AlreadyValid,
                },
                built_outputs: [("out".parse().unwrap(), output)].into(),
            })
        }

        pub(crate) fn count(&self, op: &str) -> usize {
            self.ops.lock().iter().filter(|seen| **seen == op).count()
        }

        pub(crate) fn open_connection_count(&self) -> usize {
            self.connection_protected_paths.lock().len()
        }

        pub(crate) fn run_at_next_referrer_query(&self, action: impl FnOnce() + Send + 'static) {
            *self.at_next_referrer_query.lock() = Some(Box::new(action));
        }

        pub(crate) fn protect_path(&self, connection: usize, name: &str) {
            self.connection_protected_paths
                .lock()
                .entry(connection)
                .or_default()
                .insert(name.to_owned());
        }

        fn valid_referrers(&self, name: &str) -> Vec<String> {
            let valid = self.valid.lock();
            self.references
                .lock()
                .iter()
                .filter(|(referrer, path)| path == name && valid.contains(referrer))
                .map(|(referrer, _)| referrer.clone())
                .collect()
        }

        fn path_is_alive(&self, name: &str, deleted: &HashSet<String>) -> bool {
            self.refuse_delete.load(Ordering::Relaxed)
                || self
                    .connection_protected_paths
                    .lock()
                    .values()
                    .any(|paths| paths.contains(name))
                || self
                    .valid_referrers(name)
                    .iter()
                    .any(|referrer| !deleted.contains(referrer))
        }

        pub(crate) fn max_concurrent_imports(&self) -> usize {
            self.max_concurrent_imports.load(Ordering::Relaxed)
        }

        fn write_into_mounted_folder(&self) {
            let options = self.client_options.lock();
            let mount = &options.last().unwrap().other_settings["extra-sandbox-paths"];
            let (_, folder) = std::str::from_utf8(mount).unwrap().split_once('=').unwrap();
            let file = std::path::Path::new(folder).join("build");
            let earlier = std::fs::read_to_string(&file).unwrap_or_default();
            let number = self.built_derivations.lock().len();
            std::fs::write(file, format!("{earlier}{number}")).unwrap();
            if self.compile_cache_untouched.load(Ordering::Relaxed) {
                let marker = std::path::Path::new(folder).join("compile-cache-untouched");
                std::fs::write(marker, "").unwrap();
            }
        }
    }

    struct RecordingDaemonConnection(Arc<FakeDaemon>, usize);

    impl RecordingDaemonConnection {
        fn open(daemon: Arc<FakeDaemon>) -> Self {
            let number = daemon.next_connection.fetch_add(1, Ordering::Relaxed);
            daemon
                .connection_protected_paths
                .lock()
                .insert(number, HashSet::new());
            Self(daemon, number)
        }
    }

    impl Drop for RecordingDaemonConnection {
        fn drop(&mut self) {
            let daemon = Arc::clone(&self.0);
            let number = self.1;
            let close = move || drop(daemon.connection_protected_paths.lock().remove(&number));
            let had_sandbox = self.0.prepared_sandboxes.lock().remove(&number).is_some();
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) if had_sandbox => drop(runtime.spawn(async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    close();
                })),
                _ => close(),
            }
        }
    }

    impl HandshakeDaemonStore for RecordingDaemonConnection {
        type Store = Self;

        fn handshake(self) -> impl ResultLog<Output = DaemonResult<Self>> + Send {
            std::future::ready(Ok(self)).empty_logs()
        }
    }

    impl DaemonStore for RecordingDaemonConnection {
        fn trust_level(&self) -> Option<TrustLevel> {
            None
        }

        fn shutdown(&mut self) -> impl Future<Output = DaemonResult<()>> + Send + '_ {
            std::future::ready(Ok(()))
        }

        fn set_options<'a>(
            &'a mut self,
            options: &'a ClientOptions,
        ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
            self.0.client_options.lock().push(options.clone());
            self.0.prepared_sandboxes.lock().remove(&self.1);
            std::future::ready(Ok(())).empty_logs()
        }

        fn prepare_sandbox<'a>(
            &'a mut self,
            drv_path: Option<&'a StorePath>,
        ) -> impl ResultLog<Output = DaemonResult<bool>> + Send + 'a {
            self.0.record("prepare_sandbox");
            let reply = *self.0.prepare_sandbox_reply.lock();
            let mut prepared = self.0.prepared_sandboxes.lock();
            prepared.remove(&self.1);
            if let (SandboxPrepareReply::Prepared, Some(drv_path)) = (reply, drv_path) {
                prepared.insert(self.1, format!("/nix/store/{drv_path}"));
            }
            drop(prepared);
            async move {
                match reply {
                    SandboxPrepareReply::Prepared => Ok(drv_path.is_some()),
                    SandboxPrepareReply::SandboxLimitReached => Ok(false),
                    SandboxPrepareReply::DaemonError => {
                        Err(DaemonError::custom("the sandbox folder is missing"))
                    }
                    SandboxPrepareReply::NeverAnswers => std::future::pending().await,
                }
            }
            .empty_logs()
        }

        fn add_temp_root<'a>(
            &'a mut self,
            path: &'a StorePath,
        ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
            self.0.record("add_temp_root");
            self.0.protect_path(self.1, &path.to_string());
            std::future::ready(Ok(())).empty_logs()
        }

        fn build_derivation<'a>(
            &'a mut self,
            _drv_path: &'a StorePath,
            drv: &'a BasicDerivation,
            _mode: BuildMode,
        ) -> impl ResultLog<Output = DaemonResult<BuildResult>> + Send + 'a {
            self.0.record("build_derivation");
            self.0.built_derivations.lock().push(drv.clone());
            self.0.write_into_mounted_folder();
            let result = self.0.build_result.lock().clone();
            async move {
                match result {
                    Some(result) => Ok(result),
                    None => std::future::pending().await,
                }
            }
            .empty_logs()
        }

        fn is_valid_path<'a>(
            &'a mut self,
            path: &'a StorePath,
        ) -> impl ResultLog<Output = DaemonResult<bool>> + Send + 'a {
            self.0.record("is_valid_path");
            std::future::ready(Ok(self.0.valid.lock().contains(&path.to_string()))).empty_logs()
        }

        fn query_path_info<'a>(
            &'a mut self,
            path: &'a StorePath,
        ) -> impl ResultLog<Output = DaemonResult<Option<UnkeyedValidPathInfo>>> + Send + 'a
        {
            self.0.record("query_path_info");
            let info = self
                .0
                .nar_hashes
                .lock()
                .get(&path.to_string())
                .map(|nar_hash| {
                    let nar_sha256 = parse_nar_hash_to_bytes(nar_hash).expect("a NAR hash");
                    content_addressed(path.name().as_ref(), &nar_sha256, 1)
                        .expect("content addressed path info")
                        .info
                });
            std::future::ready(Ok(info)).empty_logs()
        }

        fn add_indirect_root<'a>(
            &'a mut self,
            _path: &'a Bytes,
        ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
            std::future::ready(Ok(())).empty_logs()
        }

        fn query_valid_paths<'a>(
            &'a mut self,
            paths: &'a StorePathSet,
            _substitute: bool,
        ) -> impl ResultLog<Output = DaemonResult<StorePathSet>> + Send + 'a {
            self.0.record("query_valid_paths");
            let valid = self.0.valid.lock();
            let found = paths
                .iter()
                .filter(|path| valid.contains(&path.to_string()))
                .cloned()
                .collect();
            std::future::ready(Ok(found)).empty_logs()
        }

        fn query_all_valid_paths(
            &mut self,
        ) -> impl ResultLog<Output = DaemonResult<StorePathSet>> + Send + '_ {
            let valid = self.0.valid.lock();
            let paths = valid
                .iter()
                .map(|name| StorePath::from_base_path(name).unwrap())
                .collect();
            std::future::ready(Ok(paths)).empty_logs()
        }

        fn build_paths_with_results<'a>(
            &'a mut self,
            drvs: &'a [DerivedPath],
            _mode: BuildMode,
        ) -> impl ResultLog<Output = DaemonResult<Vec<KeyedBuildResult>>> + Send + 'a {
            let DerivedPath::Built { drv_path, .. } = &drvs[0] else {
                panic!("the worker asks for the outputs of a derivation");
            };
            let SingleDerivedPath::Opaque(drv_path) = drv_path.as_ref() else {
                panic!("the worker names the derivation by its store path");
            };
            let reply = self
                .0
                .build_replies
                .lock()
                .get(&format!("/nix/store/{drv_path}"))
                .cloned();
            let logs = reply.as_ref().and_then(|reply| reply.log_line);
            let logs = futures::stream::iter(logs.map(|line| {
                LogMessage::Message(harmonia_protocol::log::Message {
                    level: harmonia_protocol::log::Verbosity::Notice,
                    text: line.into(),
                })
            }));
            self.0.record("build_paths_with_results");
            let is_valid = reply.as_ref().is_some_and(|reply| {
                let valid = self.0.valid.lock();
                valid.contains(strip_store_prefix(&reply.output))
            });
            if !is_valid
                && let Some(prepared) = self.0.prepared_sandboxes.lock().remove(&self.1)
                && prepared == format!("/nix/store/{drv_path}")
            {
                self.0.builds_in_prepared_sandbox.lock().push(prepared);
            }
            let fixed_result = self
                .0
                .normal_build_result
                .lock()
                .clone()
                .or_else(|| self.0.build_result.lock().clone());
            async move {
                if let Some(result) = fixed_result {
                    let path = drvs[0].clone();
                    return Ok(vec![KeyedBuildResult { path, result }]);
                }
                let Some(reply) = reply else {
                    return Err(DaemonError::custom("the test has no answer for this build"));
                };
                if let Some(end) = &reply.end {
                    end.notified().await;
                }
                self.0
                    .protect_path(self.1, strip_store_prefix(&reply.output));
                Ok(vec![KeyedBuildResult {
                    path: drvs[0].clone(),
                    result: BuildResult {
                        inner: self.0.finish_build(&reply),
                        times_built: 1,
                        start_time: 0,
                        stop_time: 0,
                        cpu_user: None,
                        cpu_system: None,
                        memory_peak: None,
                        io_read_bytes: None,
                        io_write_bytes: None,
                        oom_kills: None,
                    },
                }])
            }
            .with_logs(logs)
        }

        fn query_referrers<'a>(
            &'a mut self,
            path: &'a StorePath,
        ) -> impl ResultLog<Output = DaemonResult<StorePathSet>> + Send + 'a {
            if let Some(action) = self.0.at_next_referrer_query.lock().take() {
                action();
            }
            let referrers = self
                .0
                .valid_referrers(&path.to_string())
                .iter()
                .map(|name| StorePath::from_base_path(name).unwrap())
                .collect();
            std::future::ready(Ok(referrers)).empty_logs()
        }

        fn collect_garbage<'a>(
            &'a mut self,
            _action: GCAction,
            paths_to_delete: &'a StorePathSet,
            _ignore_liveness: bool,
            _max_freed: u64,
        ) -> impl ResultLog<Output = DaemonResult<CollectGarbageResponse>> + Send + 'a {
            self.0.record("collect_garbage");
            let deleted: HashSet<String> =
                paths_to_delete.iter().map(ToString::to_string).collect();
            let alive = deleted
                .iter()
                .any(|name| self.0.path_is_alive(name, &deleted));
            let answer = match alive {
                true => Err(DaemonError::custom("the path is still alive")),
                false => {
                    self.0.valid.lock().retain(|name| !deleted.contains(name));
                    Ok(CollectGarbageResponse::default())
                }
            };
            std::future::ready(answer).empty_logs()
        }

        fn add_to_store_nar<'s, 'r, 'i, R>(
            &'s mut self,
            info: &'i ValidPathInfo,
            mut source: R,
            _repair: bool,
            _dont_check_sigs: bool,
        ) -> Pin<Box<dyn ResultLog<Output = DaemonResult<()>> + Send + 'r>>
        where
            R: tokio::io::AsyncBufRead + Send + Unpin + 'r,
            's: 'r,
            'i: 'r,
        {
            self.0.record("add_to_store_nar");
            {
                let valid = self.0.valid.lock();
                let path = info.path.to_string();
                let missing = info
                    .info
                    .references
                    .iter()
                    .map(ToString::to_string)
                    .filter(|reference| *reference != path && !valid.contains(reference));
                self.0
                    .invalid_reference_adds
                    .lock()
                    .extend(missing.map(|reference| (reference, path.clone())));
            }
            let daemon = Arc::clone(&self.0);
            daemon.protect_path(self.1, &info.path.to_string());
            async move {
                let running = daemon.served_import_count.fetch_add(1, Ordering::Relaxed) + 1;
                daemon
                    .max_concurrent_imports
                    .fetch_max(running, Ordering::Relaxed);
                let mut nar = Vec::new();
                let read = tokio::io::AsyncReadExt::read_to_end(&mut source, &mut nar).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
                daemon.served_import_count.fetch_sub(1, Ordering::Relaxed);
                read?;
                if nar.len() as u64 != info.info.nar_size
                    || NarHash::digest(&nar) != info.info.nar_hash
                {
                    return Err(DaemonError::custom("hash mismatch importing path"));
                }
                daemon.valid.lock().insert(info.path.to_string());
                Ok(())
            }
            .empty_logs()
            .boxed_result()
        }
    }

    #[derive(Default)]
    pub(crate) struct FakeGradientServer {
        nars: HashMap<String, (CachedPath, Vec<u8>)>,
        corrupted: Mutex<HashSet<String>>,
        pub(crate) paths_without_batch_answer: Mutex<HashSet<String>>,
        requests_before_answer: AtomicUsize,
        unsent_replies: Mutex<Vec<ServerMessage>>,
        pub(crate) paths_with_truncated_archive: Mutex<HashSet<String>>,
        received: Mutex<Vec<ClientMessage>>,
    }

    impl FakeGradientServer {
        pub(crate) async fn wait_for_message_condition(&self, condition: impl Fn(&Self) -> bool) {
            tokio::time::timeout(Duration::from_secs(60), async {
                while !condition(self) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the worker sent the awaited messages");
        }

        pub(crate) async fn expect_fetched(&self, paths: &[&str]) {
            let mut expected: Vec<String> = paths.iter().map(|path| (*path).to_owned()).collect();
            expected.sort();
            self.wait_for_message_condition(|server| {
                let mut fetched = server.nar_batch_request_paths();
                fetched.extend(server.single_nar_transfers());
                fetched.sort();
                fetched == expected
            })
            .await;
        }

        pub(crate) fn build_started(&self) -> bool {
            self.received.lock().iter().any(|msg| {
                matches!(
                    msg,
                    ClientMessage::JobUpdate {
                        update: gradient_wire::types::JobUpdateKind::Building { .. },
                        ..
                    }
                )
            })
        }

        pub(crate) fn sent_job_update_kinds(&self) -> Vec<gradient_wire::types::JobUpdateKind> {
            self.received
                .lock()
                .iter()
                .filter_map(|msg| match msg {
                    ClientMessage::JobUpdate { update, .. } => Some(update.clone()),
                    _ => None,
                })
                .collect()
        }

        pub(crate) fn sent_download_progress(&self) -> Vec<(u64, u32)> {
            self.received
                .lock()
                .iter()
                .filter_map(|msg| match msg {
                    ClientMessage::BuildProgress {
                        phase: BuildProgressPhase::Download,
                        bytes_done,
                        paths_done,
                        ..
                    } => Some((*bytes_done, *paths_done)),
                    _ => None,
                })
                .collect()
        }

        pub(crate) fn sent_build_log(&self) -> String {
            let received = self.received.lock();
            let chunks = received.iter().filter_map(|msg| match msg {
                ClientMessage::LogChunk { data, .. } => Some(String::from_utf8_lossy(data)),
                _ => None,
            });
            chunks.collect()
        }

        pub(crate) fn sent_message_variant_names(&self) -> Vec<&'static str> {
            self.received
                .lock()
                .iter()
                .map(ClientMessage::variant_name)
                .collect()
        }

        fn corrupt(&self, path: &str) {
            self.corrupted.lock().insert(path.to_owned());
        }

        pub(crate) fn count(&self, variant: &str) -> usize {
            self.received
                .lock()
                .iter()
                .filter(|msg| msg.variant_name() == variant)
                .count()
        }

        pub(crate) fn cache_query_paths(&self) -> Vec<String> {
            self.received
                .lock()
                .iter()
                .filter_map(|msg| match msg {
                    ClientMessage::CacheQuery { paths, .. } => Some(paths.clone()),
                    _ => None,
                })
                .flatten()
                .collect()
        }

        fn nar_batch_request_paths(&self) -> Vec<String> {
            let mut paths: Vec<String> = self
                .received
                .lock()
                .iter()
                .filter_map(|msg| match msg {
                    ClientMessage::NarBatchRequest { paths, .. } => Some(paths.clone()),
                    _ => None,
                })
                .flatten()
                .collect();
            paths.sort();
            paths
        }

        fn single_nar_transfers(&self) -> Vec<String> {
            let mut paths: Vec<String> = self
                .received
                .lock()
                .iter()
                .filter_map(|msg| match msg {
                    ClientMessage::NarRequest { paths, .. } => Some(paths.clone()),
                    _ => None,
                })
                .flatten()
                .collect();
            paths.sort();
            paths
        }

        async fn record_and_reply(self: Arc<Self>, mut conn: MockServerConn) {
            while let Ok(msg) = conn.recv().await {
                let replies = self.replies_for_message(&msg);
                self.received.lock().push(msg);
                for reply in replies {
                    if conn.send(reply).await.is_err() {
                        return;
                    }
                }
            }
        }

        fn replies_for_message(&self, msg: &ClientMessage) -> Vec<ServerMessage> {
            match msg {
                ClientMessage::CacheQuery {
                    query_id,
                    paths,
                    mode,
                    ..
                } => vec![ServerMessage::CacheStatus {
                    query_id: query_id.clone(),
                    cached: paths
                        .iter()
                        .filter_map(|path| match self.nars.get(path) {
                            Some((cp, _)) => Some(cp.clone()),
                            None => (*mode == QueryMode::Push).then(|| CachedPath {
                                path: path.clone(),
                                ..CachedPath::default()
                            }),
                        })
                        .collect(),
                }],
                ClientMessage::NarBatchRequest { paths, .. }
                    if paths
                        .iter()
                        .any(|path| self.paths_without_batch_answer.lock().contains(path)) =>
                {
                    Vec::new()
                }
                ClientMessage::NarBatchRequest {
                    job_id,
                    paths,
                    request_id,
                } => {
                    let corrupted = self.corrupted.lock();
                    let nars = paths
                        .iter()
                        .filter_map(|path| {
                            let (_, data) = self.nars.get(path)?;
                            let data = if corrupted.contains(path) {
                                zstd::encode_all(&b"not the claimed archive"[..], 0).unwrap()
                            } else {
                                data.clone()
                            };
                            Some(CompressedNar {
                                store_path: path.clone(),
                                data: Bytes::from(data),
                            })
                        })
                        .collect();
                    let mut unsent = self.unsent_replies.lock();
                    unsent.push(ServerMessage::NarBatch {
                        job_id: job_id.clone(),
                        nars,
                        request_id: *request_id,
                    });
                    if unsent.len() < self.requests_before_answer.load(Ordering::Relaxed) {
                        return Vec::new();
                    }
                    unsent.drain(..).rev().collect()
                }
                ClientMessage::NarRequest { job_id, paths } => paths
                    .iter()
                    .filter_map(|path| {
                        let (_, data) = self.nars.get(path)?;
                        let truncated = self.paths_with_truncated_archive.lock().contains(path);
                        let sent = if truncated {
                            data.len() / 2
                        } else {
                            data.len()
                        };
                        Some(ServerMessage::NarPush {
                            job_id: job_id.clone(),
                            store_path: path.clone(),
                            data: Bytes::from(data[..sent].to_vec()),
                            offset: 0,
                            is_final: !truncated,
                        })
                    })
                    .collect(),
                ClientMessage::UploadRequest { request_id, .. } => {
                    vec![ServerMessage::UploadGrant {
                        request_id: *request_id,
                        target: GrantTarget::Passthrough { resume_offset: 0 },
                    }]
                }
                ClientMessage::UploadFinished { request_id, .. }
                    if self
                        .sent_job_update_kinds()
                        .iter()
                        .any(|update| self.reports_output_of_upload(update, *request_id)) =>
                {
                    vec![upload_committed(*request_id)]
                }
                ClientMessage::JobUpdate { update, .. } => {
                    let received = self.received.lock().clone();
                    received
                        .iter()
                        .filter_map(|msg| match msg {
                            ClientMessage::UploadFinished { request_id, .. } => Some(*request_id),
                            _ => None,
                        })
                        .filter(|request_id| self.reports_output_of_upload(update, *request_id))
                        .map(upload_committed)
                        .collect()
                }
                _ => Vec::new(),
            }
        }

        fn reports_output_of_upload(&self, update: &JobUpdateKind, upload: u64) -> bool {
            let JobUpdateKind::BuildOutput { outputs, .. } = update else {
                return false;
            };
            self.received.lock().iter().any(|msg| {
                matches!(
                    msg,
                    ClientMessage::UploadRequest {
                        request_id,
                        object: UploadObject::Nar { store_path },
                        ..
                    } if *request_id == upload
                        && outputs.iter().any(|output| output.store_path == *store_path)
                )
            })
        }
    }

    fn upload_committed(request_id: u64) -> ServerMessage {
        ServerMessage::UploadCommitted {
            request_id,
            outcome: UploadOutcome::Ok,
        }
    }

    pub(crate) fn make_nar_with_cache_metadata(
        path: &str,
        contents: usize,
    ) -> (CachedPath, Vec<u8>) {
        make_nar_with_cache_metadata_for_contents(path, &vec![7u8; contents])
    }

    pub(crate) fn make_nar_with_cache_metadata_for_contents(
        path: &str,
        contents: &[u8],
    ) -> (CachedPath, Vec<u8>) {
        compress_nar_with_cache_metadata(
            path,
            &gradient_util::nar::single_file_nar(contents, false),
        )
    }

    pub(crate) async fn make_dir_nar_with_cache_metadata(
        path: &str,
        folder: &std::path::Path,
    ) -> (CachedPath, Vec<u8>) {
        let chunks: Vec<Bytes> = futures::TryStreamExt::try_collect(
            harmonia_file_nar::NarByteStream::new(folder.into()),
        )
        .await
        .unwrap();
        compress_nar_with_cache_metadata(path, &chunks.concat())
    }

    pub(crate) fn compress_nar_with_cache_metadata(
        path: &str,
        nar: &[u8],
    ) -> (CachedPath, Vec<u8>) {
        let compressed = zstd::encode_all(nar, 0).unwrap();
        let cp = CachedPath {
            path: path.to_owned(),
            cached: true,
            file_size: Some(compressed.len() as u64),
            nar_size: Some(nar.len() as u64),
            nar_hash: Some(sha256_nix32(nar)),
            file_hash: Some(sha256_nix32(&compressed)),
            references: Some(Vec::new()),
            ..CachedPath::default()
        };
        (cp, compressed)
    }

    fn forward_worker_messages(
        mut reader: gradient_worker_client::connection::ProtoReader,
        updater: &JobUpdater,
    ) {
        let nars = updater.nar_recv.clone();
        let cache_waiters = Arc::clone(&updater.cache_waiters);
        let uploads = updater.uploads.clone();
        tokio::spawn(async move {
            while let Some(msg) = reader.recv().await {
                match nars.absorb(msg).await {
                    Some(ServerMessage::CacheStatus { query_id, cached }) => {
                        deliver_cache_reply(&cache_waiters, &query_id, Ok(cached));
                    }
                    Some(msg) => uploads.deliver(msg),
                    None => {}
                }
            }
        });
    }

    pub(crate) struct PrefetchTestFixture {
        dir: tempfile::TempDir,
        pub(crate) store: LocalNixStore,
        pub(crate) updater: JobUpdater,
        pub(crate) server: Arc<FakeGradientServer>,
        pub(crate) daemon: Arc<FakeDaemon>,
    }

    impl PrefetchTestFixture {
        pub(crate) fn mark_store_path_valid(&self, path: &str) {
            self.daemon
                .valid
                .lock()
                .insert(gradient_util::store_path::strip_store_prefix(path).to_owned());
        }

        pub(crate) fn mark_store_path_valid_with_nar_hash(&self, path: &str, nar_hash: &str) {
            self.mark_store_path_valid(path);
            self.set_nar_hash(path, nar_hash);
        }

        pub(crate) fn add_path_reference(&self, referrer: &str, path: &str) {
            let reference = [referrer, path].map(|path| strip_store_prefix(path).to_owned());
            self.daemon.references.lock().insert(reference.into());
        }

        pub(crate) fn set_nar_hash(&self, path: &str, nar_hash: &str) {
            self.daemon
                .nar_hashes
                .lock()
                .insert(strip_store_prefix(path).to_owned(), nar_hash.to_owned());
        }

        pub(crate) fn fake_daemon_holds_store_path_as_valid(&self, path: &str) -> bool {
            self.daemon
                .valid
                .lock()
                .contains(gradient_util::store_path::strip_store_prefix(path))
        }

        pub(crate) async fn reconnect_to_server(&self) {
            let server = MockProtoServer::bind().await;
            let (conn, client) = tokio::join!(
                server.accept_worker_websocket_with_max_protocol_version(
                    *gradient_wire::PROTO_VERSIONS.end()
                ),
                gradient_worker_client::connection::ProtoConnection::open(server.url()),
            );
            tokio::spawn(Arc::clone(&self.server).record_and_reply(conn));
            let (writer, reader, _flush) = client.unwrap().split();
            forward_worker_messages(reader, &self.updater);
            self.updater.writer.detach();
            self.updater.writer.attach(writer).await.unwrap();
        }

        pub(crate) fn list_downloaded_archive_files(&self) -> Vec<String> {
            std::fs::read_dir(self.dir.path().join("nar-partial"))
                .unwrap()
                .map(|file| file.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        }
    }

    pub(crate) async fn start_fake_daemon_and_updater(
        version: u16,
        entries: Vec<(CachedPath, Vec<u8>)>,
    ) -> PrefetchTestFixture {
        start_fake_daemon_with_features(version, entries, FeatureSet::new()).await
    }

    pub(crate) async fn start_fake_daemon_with_features(
        version: u16,
        entries: Vec<(CachedPath, Vec<u8>)>,
        features: FeatureSet,
    ) -> PrefetchTestFixture {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let daemon = Arc::new(FakeDaemon::default());
        let serving = Arc::clone(&daemon);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let daemon = Arc::clone(&serving);
                let handler = RecordingDaemonConnection::open(Arc::clone(&serving));
                let features = features.clone();
                tokio::spawn(async move {
                    let (read, write) = tokio::io::split(stream);
                    let server = harmonia_daemon::server::Builder::new()
                        .set_store_dir(StoreDir::default())
                        .set_announced_features(features);
                    tokio::select! {
                        _ = server.serve_connection(read, write, handler) => {}
                        () = daemon.close_connections.notified() => {}
                    }
                });
            }
        });
        let store =
            LocalNixStore::connect_at(socket.to_str().unwrap(), TEST_STORE_CONNECTION_POOL_SIZE)
                .unwrap();

        let fake = Arc::new(FakeGradientServer {
            nars: entries
                .into_iter()
                .map(|(cp, data)| (cp.path.clone(), (cp, data)))
                .collect(),
            ..FakeGradientServer::default()
        });
        let server = MockProtoServer::bind().await;
        let (conn, client) = tokio::join!(
            server.accept_worker_websocket_with_max_protocol_version(version),
            gradient_worker_client::connection::ProtoConnection::open(server.url()),
        );
        tokio::spawn(Arc::clone(&fake).record_and_reply(conn));
        let (mut updater, reader) = make_updater("job-1".to_owned(), client.unwrap());
        updater.nar_recv = NarReceiver::with_partial_store(
            gradient_storage::PartialStore::new(dir.path().join("nar-partial")).unwrap(),
        );
        forward_worker_messages(reader, &updater);
        PrefetchTestFixture {
            dir,
            store,
            updater,
            server: fake,
            daemon,
        }
    }

    pub(crate) fn store_path(hash_char: char, name: &str) -> String {
        format!("/nix/store/{}-{name}", hash_char.to_string().repeat(32))
    }

    #[tokio::test]
    async fn pull_nar_to_temp_unpacks_a_folder_without_an_import() {
        use std::os::unix::fs::PermissionsExt as _;
        let tree = tempfile::tempdir().unwrap();
        let program = tree.path().join("bin/app");
        std::fs::create_dir(tree.path().join("bin")).unwrap();
        std::fs::write(&program, "app").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("bin/app", tree.path().join("link")).unwrap();
        let (mut cached, nar) = make_dir_nar_with_cache_metadata(B_OUT, tree.path()).await;
        cached.references = Some(vec!["unknown-reference".to_owned()]);
        let fixture = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, vec![(cached, nar)]).await;

        let base = tempfile::tempdir().unwrap();
        let unpack_dir = base.path().join("unpacked");

        let cached_path = request_cached_path(B_OUT, &fixture.updater).await.unwrap();
        let folder = pull_nar_to_temp(
            cached_path,
            &unpack_dir,
            &fixture.updater,
            &mut Progress::silent(),
        )
        .await
        .unwrap();
        assert_eq!(folder.path().parent(), Some(unpack_dir.as_path()));

        let unpacked = folder.path().join(strip_store_prefix(B_OUT));
        let app = std::fs::metadata(unpacked.join("bin/app")).unwrap();
        assert_eq!(std::fs::read(unpacked.join("bin/app")).unwrap(), b"app");
        assert_ne!(app.permissions().mode() & 0o111, 0);
        assert_eq!(
            std::fs::read_link(unpacked.join("link")).unwrap(),
            std::path::Path::new("bin/app")
        );
        assert_eq!(fixture.server.cache_query_paths(), [B_OUT]);
        assert!(fixture.daemon.ops.lock().is_empty());
        let path = folder.path().to_owned();
        folder.close().unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn pull_nar_to_temp_a_nar_with_a_wrong_hash_is_refused() {
        let (mut cached, nar) = make_nar_with_cache_metadata(B_OUT, SMALL);
        cached.nar_hash = Some(sha256_nix32(b"another archive"));
        let fixture = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, vec![(cached, nar)]).await;

        let unpack_dir = tempfile::tempdir().unwrap();

        let cached_path = request_cached_path(B_OUT, &fixture.updater).await.unwrap();
        let error = pull_nar_to_temp(
            cached_path,
            unpack_dir.path(),
            &fixture.updater,
            &mut Progress::silent(),
        )
        .await
        .unwrap_err();

        assert!(
            error.downcast_ref::<CorruptCachedNar>().is_some(),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn request_cached_path_refuses_a_path_outside_the_store() {
        let fixture = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, vec![]).await;

        let error = request_cached_path("/nix/store/../etc", &fixture.updater)
            .await
            .unwrap_err();

        assert!(
            error.downcast_ref::<StoreDaemonError>().is_some(),
            "{error:#}"
        );
        assert!(fixture.server.cache_query_paths().is_empty());
    }

    pub(crate) fn drv_file(
        name: &str,
        output: &str,
        input_drvs: &[&str],
        sources: &[&str],
    ) -> InlineDrvFile {
        let quoted = |paths: &[&str]| -> Vec<String> {
            paths.iter().map(|path| format!("\"{path}\"")).collect()
        };
        let inputs: Vec<String> = quoted(input_drvs)
            .into_iter()
            .map(|path| format!("({path},[\"out\"])"))
            .collect();
        let text = format!(
            r#"Derive([("out","{output}","","")],[{}],[{}],"x86_64-linux","/bin/sh",[],[("name","{name}")])"#,
            inputs.join(","),
            quoted(sources).join(",")
        );
        let references: Vec<String> = input_drvs
            .iter()
            .chain(sources)
            .map(|path| (*path).to_owned())
            .collect();
        let path = compute_derivation_store_path_and_text_content_address(
            &format!("{name}.drv"),
            text.as_bytes(),
            &references,
        )
        .store_path;
        InlineDrvFile {
            path,
            drv_bytes: text.into_bytes(),
        }
    }

    fn assignment(
        drv: &InlineDrvFile,
        missing_input_paths: Vec<CachedPath>,
        missing_drv_files: Vec<InlineDrvFile>,
    ) -> BuildSpec {
        BuildSpec {
            build_id: "build-1".to_owned(),
            drv_path: drv.path.clone(),
            drv_bytes: Some(drv.drv_bytes.clone()),
            missing_input_paths,
            missing_drv_files,
            ..BuildSpec::default()
        }
    }

    #[tokio::test]
    async fn a_5_level_input_closure_arrives_in_one_round() {
        let levels: Vec<String> = ['1', '2', '3', '4', '5']
            .iter()
            .map(|c| store_path(*c, &format!("level-{c}")))
            .collect();
        let entries: Vec<(CachedPath, Vec<u8>)> = levels
            .iter()
            .enumerate()
            .map(|(depth, path)| {
                let (mut cp, data) = make_nar_with_cache_metadata(path, SMALL);
                cp.references = Some(levels[..depth].last().cloned().into_iter().collect());
                (cp, data)
            })
            .collect();
        let dependency = drv_file("dependency", &levels[4], &[], &[]);
        let target = drv_file(
            "target",
            &store_path('9', "target"),
            &[&dependency.path],
            &[],
        );
        let task = assignment(
            &target,
            entries.iter().map(|(cp, _)| cp.clone()).collect(),
            vec![dependency],
        );
        let mut fixture = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, entries).await;

        prefetch_inputs(&fixture.store, &task, &mut fixture.updater)
            .await
            .unwrap();

        assert_eq!(fixture.server.count("CacheQuery"), 0);
        assert_eq!(fixture.daemon.count("query_valid_paths"), 1);
        assert_eq!(fixture.daemon.count("is_valid_path"), 0);
        assert!(fixture.store.has_path(&task.drv_path).await.unwrap());
        for level in &levels {
            assert!(
                fixture.store.has_path(level).await.unwrap(),
                "{level} imported"
            );
        }
    }

    #[tokio::test]
    async fn a_bloom_false_positive_falls_back_to_a_cache_query() {
        let source = make_nar_with_cache_metadata(A_OUT, SMALL);
        let entries = vec![source.clone(), make_nar_with_cache_metadata(C_OUT, SMALL)];
        let dependency = drv_file("dependency", C_OUT, &[], &[]);
        let target = drv_file(
            "target",
            &store_path('9', "target"),
            &[&dependency.path],
            &[A_OUT],
        );
        let task = assignment(&target, vec![source.0], vec![dependency]);
        let mut fixture = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, entries).await;

        prefetch_inputs(&fixture.store, &task, &mut fixture.updater)
            .await
            .unwrap();

        assert_eq!(fixture.server.cache_query_paths(), vec![C_OUT.to_owned()]);
        assert!(fixture.store.has_path(C_OUT).await.unwrap());
    }

    #[tokio::test]
    async fn a_missing_closure_reference_is_fetched_before_the_path_that_needs_it() {
        let (mut top, top_data) = make_nar_with_cache_metadata(B_OUT, SMALL);
        top.references = Some(vec![C_OUT.to_owned()]);
        let entries = vec![
            (top.clone(), top_data),
            make_nar_with_cache_metadata(C_OUT, SMALL),
        ];
        let target = drv_file("target", &store_path('9', "target"), &[], &[B_OUT]);
        let task = assignment(&target, vec![top], Vec::new());
        let mut fixture = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, entries).await;

        prefetch_inputs(&fixture.store, &task, &mut fixture.updater)
            .await
            .unwrap();

        assert_eq!(fixture.server.cache_query_paths(), vec![C_OUT.to_owned()]);
        assert!(fixture.store.has_path(C_OUT).await.unwrap());
        assert!(fixture.store.has_path(&task.drv_path).await.unwrap());
    }

    #[tokio::test]
    async fn fetched_drv_after_inline_drv() {
        let inline = drv_file("inline", C_OUT, &[], &[]);
        let fetched = drv_file("fetched", B_OUT, &[&inline.path], &[]);
        let (mut fetched_entry, fetched_nar) =
            make_nar_with_cache_metadata_for_contents(&fetched.path, &fetched.drv_bytes);
        fetched_entry.references = Some(vec![inline.path.clone()]);
        let target = drv_file("target", &store_path('9', "target"), &[&fetched.path], &[]);
        let task = assignment(&target, Vec::new(), vec![inline]);
        let fixture =
            start_fake_daemon_and_updater(JOB_LIMITS_SINCE, vec![(fetched_entry, fetched_nar)])
                .await;

        InputPrefetcher::new(&fixture.store, &task, &fixture.updater, &[])
            .fetch_assignment_inputs(&task, &mut Progress::silent())
            .await
            .unwrap();

        assert_eq!(
            *fixture.daemon.invalid_reference_adds.lock(),
            Vec::<(String, String)>::new()
        );
        assert!(fixture.store.has_path(&task.drv_path).await.unwrap());
    }

    #[tokio::test]
    async fn an_older_server_keeps_the_depth_round_prefetch() {
        let target = drv_file("target", &store_path('9', "target"), &[], &[]);
        let task = BuildSpec {
            drv_bytes: None,
            ..assignment(&target, Vec::new(), Vec::new())
        };
        let mut fixture = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, Vec::new()).await;

        let prefetched = prefetch_inputs(&fixture.store, &task, &mut fixture.updater).await;

        assert!(prefetched.is_err(), "the server cache holds no target drv");
        assert_eq!(fixture.server.cache_query_paths(), vec![task.drv_path]);
    }

    #[tokio::test]
    async fn small_nars_travel_as_one_bundle() {
        let entries = vec![
            make_nar_with_cache_metadata(A_OUT, SMALL),
            make_nar_with_cache_metadata(B_OUT, SMALL),
            make_nar_with_cache_metadata(C_OUT, SMALL),
            make_nar_with_cache_metadata(BIG_OUT, BIG),
        ];
        let PrefetchTestFixture {
            dir: _dir,
            store,
            updater,
            server,
            ..
        } = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, entries).await;
        let wanted = [A_OUT, B_OUT, C_OUT, BIG_OUT].map(str::to_owned).to_vec();

        pull_cached(&store, wanted.clone(), &updater, &mut Progress::silent())
            .await
            .unwrap();

        assert_eq!(server.count("NarBatchRequest"), 1);
        assert_eq!(server.nar_batch_request_paths().len(), 3);
        assert_eq!(server.single_nar_transfers(), vec![BIG_OUT.to_owned()]);
        for path in &wanted {
            assert!(store.has_path(path).await.unwrap(), "{path} imported");
        }
    }

    #[derive(Default)]
    struct RecordedInputTransfers(Mutex<Vec<(u64, Option<u64>)>>);

    impl gradient_wire::traits::InputProgressSink for RecordedInputTransfers {
        fn transfer(&self, bytes_done: u64, bytes_total: Option<u64>) {
            self.0.lock().push((bytes_done, bytes_total));
        }
    }

    #[tokio::test]
    async fn cached_input_pull_reports_its_bytes_to_the_input_row() {
        let entries = vec![
            make_nar_with_cache_metadata(A_OUT, SMALL),
            make_nar_with_cache_metadata(BIG_OUT, BIG),
        ];
        let PrefetchTestFixture {
            dir: _dir,
            store,
            updater,
            ..
        } = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, entries).await;
        let recorded = Arc::new(RecordedInputTransfers::default());
        let sink: Arc<dyn gradient_wire::traits::InputProgressSink> = recorded.clone();

        pull_cached(
            &store,
            vec![A_OUT.to_owned(), BIG_OUT.to_owned()],
            &updater,
            &mut Progress::new(sink),
        )
        .await
        .unwrap();

        let (bytes_done, bytes_total) = *recorded.0.lock().last().expect("a progress report");
        assert!(bytes_done > 0);
        assert_eq!(bytes_total, Some(bytes_done));
    }

    #[tokio::test]
    async fn groups_of_small_nars_are_requested_at_the_same_time() {
        let (fixture, paths) = three_groups_of_small_nars_answered_together().await;

        tokio::time::timeout(
            Duration::from_secs(30),
            pull_cached(
                &fixture.store,
                paths.clone(),
                &fixture.updater,
                &mut Progress::silent(),
            ),
        )
        .await
        .expect("the third request does not wait for the first reply")
        .unwrap();

        assert_eq!(fixture.server.count("NarBatchRequest"), 3);
        assert_eq!(fixture.server.nar_batch_request_paths(), paths);
        assert!(fixture.server.single_nar_transfers().is_empty());
    }

    #[tokio::test]
    async fn a_job_opens_one_group_request_while_other_jobs_use_the_shared_limit() {
        let (fixture, paths) = three_groups_of_small_nars_answered_together().await;
        let _open_requests_of_other_jobs: Vec<_> = (0..MAX_OPEN_SMALL_NAR_REQUESTS)
            .map(|_| fixture.updater.nar_recv.try_acquire_batch_request(false))
            .collect();

        let mut progress = Progress::silent();
        let pull = pull_cached(&fixture.store, paths, &fixture.updater, &mut progress);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), pull)
                .await
                .is_err()
        );

        assert_eq!(fixture.server.count("NarBatchRequest"), 1);
    }

    async fn three_groups_of_small_nars_answered_together() -> (PrefetchTestFixture, Vec<String>) {
        let paths: Vec<String> = ('1'..='9')
            .map(|digit| store_path(digit, "incompressible"))
            .collect();
        let entries = paths
            .iter()
            .map(|path| make_nar_with_cache_metadata_for_contents(path, &incompressible(1_000_000)))
            .collect();
        let fixture = start_fake_daemon_and_updater(NAR_BATCH_REQUEST_NUMBER_SINCE, entries).await;
        fixture
            .server
            .requests_before_answer
            .store(3, Ordering::Relaxed);
        (fixture, paths)
    }

    fn incompressible(bytes: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        std::iter::repeat_with(|| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .take(bytes)
        .collect()
    }

    #[tokio::test]
    async fn a_corrupt_nar_fails_only_its_path() {
        let (b, b_data) = make_nar_with_cache_metadata(B_OUT, SMALL);
        let (c, c_data) = make_nar_with_cache_metadata(C_OUT, SMALL);
        let PrefetchTestFixture {
            dir: _dir,
            store,
            updater,
            server,
            ..
        } = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, vec![(b, b_data), (c, c_data)]).await;
        server.corrupt(B_OUT);

        pull_cached(
            &store,
            vec![B_OUT.to_owned(), C_OUT.to_owned()],
            &updater,
            &mut Progress::silent(),
        )
        .await
        .unwrap();

        assert_eq!(server.single_nar_transfers(), vec![B_OUT.to_owned()]);
        assert!(store.has_path(C_OUT).await.unwrap());
        assert!(store.has_path(B_OUT).await.unwrap());
    }

    #[tokio::test]
    async fn a_server_before_job_limits_gets_only_single_nar_requests() {
        let entries = vec![
            make_nar_with_cache_metadata(A_OUT, SMALL),
            make_nar_with_cache_metadata(B_OUT, SMALL),
        ];
        let PrefetchTestFixture {
            dir: _dir,
            store,
            updater,
            server,
            ..
        } = start_fake_daemon_and_updater(JOB_LIMITS_SINCE - 1, entries).await;

        pull_cached(
            &store,
            vec![A_OUT.to_owned(), B_OUT.to_owned()],
            &updater,
            &mut Progress::silent(),
        )
        .await
        .unwrap();

        assert_eq!(server.count("NarBatchRequest"), 0);
        assert_eq!(
            server.single_nar_transfers(),
            vec![A_OUT.to_owned(), B_OUT.to_owned()]
        );
    }
}
