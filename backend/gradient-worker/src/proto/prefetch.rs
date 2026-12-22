/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::{Context, Result};
use futures::stream::{FuturesUnordered, StreamExt as _};
use gradient_derivation::parse_drv;
use gradient_util::store_path::nix_store_path;
use gradient_wire::messages::{BuildSpec, CachedPath, CompressedNar, QueryMode, Realisation};
use gradient_wire::types::{BuildProgressPhase, JobPhase, UrlWithSecretQuery};
use gradient_wire::{
    CachedPathInfo, MAX_NAR_SIZE_IN_MULTI_NAR, MAX_PROTO_BATCH_BYTES, chunk_by_encoded_size,
};
use tracing::{debug, error, warn};

use crate::count::clamp_to_u32;
use crate::nix::store::{LocalNixStore, referenced_store_paths};
use crate::proto::compression::drv_closure_seeds_from_compressed_nar;
use crate::proto::job::JobUpdater;
use crate::proto::nar_daemon_import::{holds_claimed_nar, import_received_nar};
use crate::proto::progress::{BodyTooLargeError, Progress, ProgressSink, Tally, stage_body};
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::http_base_url::presigned_url_without_signature_credential_user_info_and_fragment_for_error_and_log_messages_or_placeholder;
use gradient_util::http_validation::DestinationUrlRejectedError;
use gradient_worker_client::compression::resolve_compression;
use gradient_worker_client::http::download_binary_cache_file;
use gradient_worker_client::nar_recv::{DownloadSink, NarPayload, NarReceiver};
use gradient_worker_client::shared_download::SharedDownloads;

const PREFETCH_CONCURRENCY: usize = 8;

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
            "substitute {path}: upstream answer has no NAR hash, so the worker cannot verify the archive before import"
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
}

impl<'a> From<&'a JobUpdater> for Staging<'a> {
    fn from(updater: &'a JobUpdater) -> Self {
        Self {
            nars: &updater.nar_recv,
            job_id: &updater.job_id,
            http_client_for_user_urls: &updater.http_client_for_user_urls,
        }
    }
}

impl<'a> Staging<'a> {
    async fn open(&self, store_path: &str) -> Result<DownloadSink> {
        self.nars.stage_download(self.job_id, store_path).await
    }
}

type PresignedFetch = (String, Option<(Vec<u8>, CachedPath)>);
type StagedFetch = (String, Option<(NarPayload, CachedPath)>);
type SharedFetch = (CachedPath, Option<NarPayload>);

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

    async fn query_and_split(
        &mut self,
        missing: Vec<String>,
    ) -> Result<(Vec<CachedPath>, Vec<CachedPath>)> {
        let cached_entries = self
            .updater
            .query_cache(missing.clone(), QueryMode::Pull)
            .await
            .with_context(|| {
                format!(
                    "CacheQuery Pull for {} missing inputs of {}",
                    missing.len(),
                    self.drv_path
                )
            })?;

        let Classified {
            by_url,
            by_request,
            uncached,
        } = classify_cached_entries(&missing, cached_entries);

        if !uncached.is_empty() {
            error!(
                build_id = %self.build_id,
                drv = %self.drv_path,
                missing = uncached.len(),
                sample = ?uncached.iter().take(5).collect::<Vec<_>>(),
                "prefetch: our cache cannot serve required inputs"
            );
            return Err(anyhow::Error::new(MissingInputs(uncached)));
        }

        Ok((by_url, by_request))
    }

    async fn fetch_by_request(
        &self,
        by_request: Vec<CachedPath>,
        tally: &Tally,
    ) -> Result<Vec<(String, NarPayload, CachedPath)>> {
        if by_request.is_empty() {
            return Ok(vec![]);
        }

        let paths: Vec<String> = by_request.iter().map(|c| c.path.clone()).collect();
        let nars_by_path = self.updater.request_nars(paths, tally).await?;

        let mut meta_by_path: HashMap<String, CachedPath> = by_request
            .into_iter()
            .map(|c| (c.path.clone(), c))
            .collect();

        Ok(nars_by_path
            .into_iter()
            .filter_map(|(path, nar)| meta_by_path.remove(&path).map(|meta| (path, nar, meta)))
            .collect())
    }

    async fn import_all(
        &self,
        results: Vec<(String, NarPayload, CachedPath)>,
        mut referenced_paths_by_drv: HashMap<String, Vec<String>>,
        missing_drv_files: Vec<(String, Vec<String>)>,
    ) -> Result<Vec<String>> {
        let store = self.store;
        let downloads = self.updater.nar_recv.shared_downloads();

        let mut references: HashMap<String, Vec<String>> = HashMap::new();
        let mut payload: HashMap<String, ImportOrigin> = HashMap::new();
        for (path, nar, meta) in results {
            let mut refs = meta.references.clone().unwrap_or_default();
            refs.extend(referenced_paths_by_drv.remove(&path).unwrap_or_default());
            references.insert(path.clone(), refs);
            payload.insert(path, ImportOrigin::Nar(nar, Box::new(meta)));
        }
        for (path, refs) in
            prune_unimportable_inline_drvs(missing_drv_files, &self.valid_paths, &payload)
        {
            references.entry(path.clone()).or_insert(refs);
            let drv_bytes = self.drv_files[&path];
            payload
                .entry(path)
                .or_insert(ImportOrigin::InlineDrv(drv_bytes));
        }
        if payload.is_empty() {
            return Ok(Vec::new());
        }

        let mut pending_deps: HashMap<String, HashSet<String>> = HashMap::new();
        let mut wanted_by: HashMap<String, Vec<String>> = HashMap::new();

        for (path, refs) in references {
            let restricted: HashSet<String> = refs
                .into_iter()
                .filter(|r| *r != path && payload.contains_key(r))
                .collect();
            for r in &restricted {
                wanted_by.entry(r.clone()).or_default().push(path.clone());
            }
            pending_deps.insert(path.clone(), restricted);
        }

        let mut ready: Vec<String> = pending_deps
            .iter()
            .filter(|(_, deps)| deps.is_empty())
            .map(|(p, _)| p.clone())
            .collect();

        let mut imports: FuturesUnordered<_> = FuturesUnordered::new();
        let mut imported = Vec::new();

        loop {
            while !ready.is_empty() && imports.len() < PREFETCH_CONCURRENCY {
                let path = ready.pop().expect("ready is non-empty");
                let origin = payload
                    .remove(&path)
                    .expect("payload present for ready path");
                pending_deps.remove(&path);
                imports.push(async move {
                    let result = match origin {
                        ImportOrigin::Nar(nar, meta) => {
                            import_missing_nar(store, downloads, &path, nar, &meta).await
                        }
                        ImportOrigin::InlineDrv(drv_bytes) => {
                            store.write_derivation(&path, drv_bytes).await
                        }
                    }
                    .with_context(|| format!("import {} into local store", path));
                    (path, result)
                });
            }

            let Some((path, result)) = imports.next().await else {
                break;
            };

            if let Err(e) = result {
                error!(path = %path, error = ?e, "dep NAR import failed; aborting prefetch");
                return Err(e.context(format!("prefetch import failed for {}", path)));
            }

            if let Some(kids) = wanted_by.remove(&path) {
                for k in kids {
                    if let Some(deps) = pending_deps.get_mut(&k) {
                        deps.remove(&path);
                        if deps.is_empty() {
                            ready.push(k);
                        }
                    }
                }
            }
            imported.push(path);
        }

        if !pending_deps.is_empty() {
            warn!(
                remaining = pending_deps.len(),
                "topo import left paths unimported (cycle in references?)"
            );
        }

        Ok(imported)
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
        mut queried: HashSet<String>,
        missing_drv_files: Vec<(String, Vec<String>)>,
        progress: &mut Progress<impl ProgressSink>,
    ) -> Result<Prefetched> {
        const MAX_ITERATIONS: usize = 1024;

        debug!(
            build_id = %self.build_id,
            known = cached_paths.len(),
            missing = initial_missing.len(),
            "prefetching missing paths from server cache (closure-expanding)"
        );

        let asked: Vec<String> = cached_paths.iter().map(|cp| cp.path.clone()).collect();
        let Classified {
            mut by_url,
            mut by_request,
            uncached,
        } = classify_cached_entries(&asked, cached_paths);
        let mut all_results: Vec<(String, NarPayload, CachedPath)> = Vec::new();
        let mut fetched_bytes = 0u64;
        let mut to_query: Vec<String> = initial_missing;
        to_query.extend(uncached);
        let mut iterations = 0usize;
        let mut referenced_paths_by_drv: HashMap<String, Vec<String>> = HashMap::new();

        while !to_query.is_empty() || !by_url.is_empty() || !by_request.is_empty() {
            iterations += 1;
            if iterations > MAX_ITERATIONS {
                warn!(
                    build_id = %self.build_id,
                    pending = to_query.len(),
                    "closure expansion exceeded MAX_ITERATIONS; proceeding with what we have"
                );
                break;
            }

            if !to_query.is_empty() {
                let (url, request) = self.query_and_split(std::mem::take(&mut to_query)).await?;
                by_url.extend(url);
                by_request.extend(request);
            }
            progress.expect(
                download_size(by_url.iter().chain(&by_request)),
                clamp_to_u32(by_url.len() + by_request.len()),
            );
            let tally = progress.tally();
            let batch = progress
                .during(self.fetch_round(
                    std::mem::take(&mut by_url),
                    std::mem::take(&mut by_request),
                    &tally,
                ))
                .await?;
            fetched_bytes += payload_bytes(&batch).await;

            for (path, _, meta) in &batch {
                tracing::trace!(
                    path = %path,
                    refs = ?meta.references.as_ref().map(|r| r.len()).unwrap_or(0),
                    "closure walk: examining references"
                );
            }
            let mut refs: HashSet<String> = batch
                .iter()
                .flat_map(|(_, _, meta)| meta.references.clone().unwrap_or_default())
                .filter(|r| !queried.contains(r))
                .collect();

            // The `.drv` inputs are read from the parsed file, not `cached_path.references`.
            // The eval worker is storing `NULL` references when its metadata query fails.
            for (path, nar, meta) in &batch {
                if !path.ends_with(".drv") {
                    continue;
                }
                let bytes = match nar.read_bytes().await {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        warn!(drv = %path, error = %e, "could not read staged .drv for closure seeds");
                        continue;
                    }
                };
                let compression = resolve_compression(
                    &bytes,
                    meta.url
                        .as_ref()
                        .map(UrlWithSecretQuery::as_full_url_with_access_credential_query),
                );
                let seeds = drv_closure_seeds_from_compressed_nar(&bytes, compression, path).await;
                for seed in &seeds {
                    if !queried.contains(seed) {
                        tracing::trace!(
                            drv = %path,
                            seed = %seed,
                            "closure walk: discovered drv-content seed"
                        );
                        refs.insert(seed.clone());
                    }
                }
                referenced_paths_by_drv.insert(path.clone(), seeds);
            }

            all_results.extend(batch);

            let refs: Vec<String> = refs.into_iter().collect();
            let present = self.store.query_valid_paths(&refs).await?;
            queried.extend(refs.iter().cloned());
            to_query = refs.into_iter().filter(|r| !present.contains(r)).collect();
            self.valid_paths.extend(present);
            tracing::trace!(
                missing = to_query.len(),
                "closure walk: refs missing locally"
            );
        }

        let total_queried = all_results.len();
        debug!(
            build_id = %self.build_id,
            iterations,
            total_downloaded = total_queried,
            "closure expansion complete"
        );

        let mut import = self.updater.phase(JobPhase::NarImport);
        let imported = self
            .import_all(all_results, referenced_paths_by_drv, missing_drv_files)
            .await?;
        let imported_count = clamp_to_u32(imported.len());
        self.valid_paths.extend(imported);
        import.record(imported_count, fetched_bytes);
        debug!(build_id = %self.build_id, imported = imported_count, "prefetch complete");

        Ok(Prefetched {
            paths: imported_count,
            bytes: fetched_bytes,
        })
    }

    async fn fetch_round(
        &mut self,
        by_url: Vec<CachedPath>,
        by_request: Vec<CachedPath>,
        tally: &Tally,
    ) -> Result<Vec<(String, NarPayload, CachedPath)>> {
        let mut fetch = self.updater.phase(JobPhase::NarFetch);
        let transfer = gradient_worker_client::throughput::DOWNLOAD.start_transfer();
        let (mut batch, by_url, by_request) =
            self.fetch_grouped_requests(by_url, by_request, tally).await;
        let staging = Staging::from(self.updater);
        let (requested, downloaded) = tokio::join!(
            self.fetch_by_request(by_request, tally),
            download_by_url(by_url, staging, tally),
        );
        batch.extend(requested?);
        batch.extend(downloaded?);
        let downloaded_bytes = payload_bytes(&batch).await;
        transfer.finish(downloaded_bytes);
        fetch.record(clamp_to_u32(batch.len()), downloaded_bytes);
        Ok(batch)
    }

    async fn fetch_grouped_requests(
        &self,
        by_url: Vec<CachedPath>,
        by_request: Vec<CachedPath>,
        tally: &Tally,
    ) -> (FetchedNars, Vec<CachedPath>, Vec<CachedPath>) {
        if !self.updater.supports_multi_nar_requests() {
            return (Vec::new(), by_url, by_request);
        }
        let (small_by_url, mut by_url) = split_cached_paths_for_multi_nar(by_url);
        let (small_by_request, mut by_request) = split_cached_paths_for_multi_nar(by_request);
        let small: Vec<CachedPath> = small_by_url.into_iter().chain(small_by_request).collect();
        let groups = chunk_by_encoded_size(small.clone(), MAX_PROTO_BATCH_BYTES, |cp| {
            let size = cp.file_size.or(cp.nar_size).unwrap_or(0);
            usize::try_from(size).unwrap_or(usize::MAX) + cp.path.len()
        });
        let mut remaining: HashMap<String, CachedPath> =
            small.into_iter().map(|cp| (cp.path.clone(), cp)).collect();

        let staging = Staging::from(self.updater);
        let mut received = Vec::new();
        for group in groups {
            let paths = group.into_iter().map(|cp| cp.path).collect();
            let nars = self.updater.request_nar_batch(paths).await;
            for (path, verified) in verify_prefetched_nars(nars, &remaining).await {
                let staged = match verified {
                    Ok(body) => stage_batch_nar(staging, &path, &body).await,
                    failed => failed,
                };
                match staged {
                    Ok(body) => {
                        if let Some(cp) = remaining.remove(&path) {
                            tally.count_transfer(body.byte_len().await);
                            received.push((path, body, cp));
                        }
                    }
                    Err(e) => warn!(
                        %path,
                        error = %e,
                        "NAR from multi-NAR response unusable. Fetch that NAR on its own."
                    ),
                }
            }
        }

        for cp in remaining.into_values() {
            match cp.url {
                Some(_) => by_url.push(cp),
                None => by_request.push(cp),
            }
        }
        (received, by_url, by_request)
    }
}

type FetchedNars = Vec<(String, NarPayload, CachedPath)>;

enum ImportOrigin<'a> {
    Nar(NarPayload, Box<CachedPath>),
    InlineDrv(&'a [u8]),
}

fn prune_unimportable_inline_drvs(
    mut drvs: Vec<(String, Vec<String>)>,
    valid: &HashSet<String>,
    downloaded: &HashMap<String, ImportOrigin<'_>>,
) -> Vec<(String, Vec<String>)> {
    loop {
        let inline: HashSet<String> = drvs.iter().map(|(path, _)| path.clone()).collect();
        let before = drvs.len();
        drvs.retain(|(path, refs)| {
            refs.iter().all(|r| {
                r == path || valid.contains(r) || downloaded.contains_key(r) || inline.contains(r)
            })
        });
        if drvs.len() == before {
            return drvs;
        }
    }
}

fn split_cached_paths_for_multi_nar(
    entries: Vec<CachedPath>,
) -> (Vec<CachedPath>, Vec<CachedPath>) {
    entries.into_iter().partition(|cp| {
        cp.nar_size
            .is_some_and(|size| size <= MAX_NAR_SIZE_IN_MULTI_NAR)
    })
}

async fn verify_prefetched_nars(
    nars: Vec<CompressedNar>,
    expected: &HashMap<String, CachedPath>,
) -> Vec<(String, Result<NarPayload>)> {
    let checks = nars.into_iter().filter_map(|nar| {
        let cp = expected.get(&nar.store_path)?;
        Some(async move {
            let body = NarPayload::from(nar.data.to_vec());
            let verified = if holds_claimed_nar(&body, cp).await {
                Ok(body)
            } else {
                Err(anyhow::Error::new(CorruptCachedNar(nar.store_path.clone())))
            };
            (nar.store_path, verified)
        })
    });
    futures::future::join_all(checks).await
}

async fn stage_batch_nar(
    staging: Staging<'_>,
    path: &str,
    body: &NarPayload,
) -> Result<NarPayload> {
    let mut sink = staging.open(path).await?;
    sink.append(&body.read_bytes().await?).await?;
    sink.finish().await
}

async fn download_by_url(
    by_url: Vec<CachedPath>,
    staging: Staging<'_>,
    tally: &Tally,
) -> Result<Vec<(String, NarPayload, CachedPath)>> {
    if by_url.is_empty() {
        return Ok(vec![]);
    }

    let outcomes: Vec<Result<SharedFetch>> = futures::stream::iter(by_url.into_iter().map(|cp| {
        let mut counted = Progress::counting(tally.clone());
        async move {
            let mut downloaded = false;
            let download = async {
                downloaded = true;
                let (_, fetched) = stage_one_presigned(cp.clone(), staging, &mut counted).await?;
                Ok(fetched.map(|(body, _)| body))
            };
            let fetched = staging
                .nars
                .shared_downloads()
                .fetch(&cp.path, || download)
                .await?;
            let Some(body) = fetched else {
                return Ok((cp, None));
            };

            if !downloaded {
                counted.at(body.byte_len().await);
            }
            counted.transfer_done();
            Ok((cp, Some(body)))
        }
    }))
    .buffer_unordered(PREFETCH_CONCURRENCY)
    .collect()
    .await;

    let mut results = Vec::new();
    let mut missing = Vec::new();
    for outcome in outcomes {
        let (cp, fetched) = outcome.context("download the presigned NAR")?;
        match fetched {
            Some(body) => results.push((cp.path.clone(), body, cp)),
            None => missing.push(cp.path),
        }
    }

    if !missing.is_empty() {
        return Err(anyhow::Error::new(MissingInputs(missing)));
    }

    Ok(results)
}

async fn import_missing_nar(
    store: &LocalNixStore,
    downloads: &SharedDownloads,
    path: &str,
    nar: NarPayload,
    meta: &CachedPath,
) -> Result<()> {
    import_received_nar(store, path, nar, meta)
        .await
        .inspect_err(|e| {
            if e.downcast_ref::<CorruptCachedNar>().is_some() {
                downloads.evict(path);
            }
        })
}

async fn payload_bytes(batch: &[(String, NarPayload, CachedPath)]) -> u64 {
    let mut bytes = 0;
    for (_, nar, _) in batch {
        bytes += nar.byte_len().await;
    }

    bytes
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

pub async fn fetch_missing_paths(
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

async fn read_local_drv(drv_path: &str) -> Result<gradient_derivation::Derivation> {
    let full = nix_store_path(drv_path);
    let bytes = tokio::fs::read(&full)
        .await
        .with_context(|| format!("read .drv {full} for prefetch"))?;
    parse_drv(&bytes).with_context(|| format!("parse .drv {full} for prefetch"))
}

#[derive(Debug, Default)]
struct Classified {
    by_url: Vec<CachedPath>,
    by_request: Vec<CachedPath>,
    uncached: Vec<String>,
}

fn classify_cached_entries(asked: &[String], entries: Vec<CachedPath>) -> Classified {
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
        };
        let fetched = download_by_url(entries, staging, &progress.tally())
            .await
            .unwrap();
        progress.finish().await;

        assert_eq!(fetched.len(), 2);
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
    use crate::proto::job::tests::make_updater;
    use bytes::Bytes;
    use gradient_test_support::content_address_and_store_path::compute_derivation_store_path_and_text_content_address;
    use gradient_test_support::prelude::{MockProtoServer, MockServerConn};
    use gradient_util::sync::Mutex;
    use gradient_wire::JOB_LIMITS_SINCE;
    use gradient_wire::messages::{ClientMessage, CompressedNar, ServerMessage};
    use gradient_wire::types::InlineDrvFile;
    use gradient_worker_client::correlation::deliver_cache_reply;
    use gradient_worker_client::nar::sha256_nix32;
    use harmonia_protocol::daemon::{
        DaemonResult, DaemonStore, FutureResultExt as _, HandshakeDaemonStore, ResultLog,
        ResultLogExt as _, TrustLevel,
    };
    use harmonia_protocol::valid_path_info::ValidPathInfo;
    use harmonia_store_path::{StoreDir, StorePath, StorePathSet};
    use std::pin::Pin;
    use std::sync::Arc;

    const A_OUT: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a";
    pub(crate) const B_OUT: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b";
    pub(crate) const C_OUT: &str = "/nix/store/cccccccccccccccccccccccccccccccc-c";
    const BIG_OUT: &str = "/nix/store/dddddddddddddddddddddddddddddddd-big";
    pub(crate) const SMALL: usize = 10 * 1024;
    const BIG: usize = 2 * 1024 * 1024;

    #[derive(Default)]
    struct FakeDaemon {
        valid: Mutex<HashSet<String>>,
        ops: Mutex<Vec<&'static str>>,
        invalid_reference_adds: Mutex<Vec<(String, String)>>,
    }

    impl FakeDaemon {
        fn record(&self, op: &'static str) {
            self.ops.lock().push(op);
        }

        fn count(&self, op: &str) -> usize {
            self.ops.lock().iter().filter(|seen| **seen == op).count()
        }
    }

    struct RecordingDaemonConnection(Arc<FakeDaemon>);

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

        fn is_valid_path<'a>(
            &'a mut self,
            path: &'a StorePath,
        ) -> impl ResultLog<Output = DaemonResult<bool>> + Send + 'a {
            self.0.record("is_valid_path");
            std::future::ready(Ok(self.0.valid.lock().contains(&path.to_string()))).empty_logs()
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
            async move {
                let mut nar = Vec::new();
                let _ = tokio::io::AsyncReadExt::read_to_end(&mut source, &mut nar).await;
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
        received: Mutex<Vec<ClientMessage>>,
    }

    impl FakeGradientServer {
        pub(crate) async fn wait_for_message_condition(&self, condition: impl Fn(&Self) -> bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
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

        fn count(&self, variant: &str) -> usize {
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
                    query_id, paths, ..
                } => vec![ServerMessage::CacheStatus {
                    query_id: query_id.clone(),
                    cached: paths
                        .iter()
                        .filter_map(|path| self.nars.get(path).map(|(cp, _)| cp.clone()))
                        .collect(),
                }],
                ClientMessage::NarBatchRequest { job_id, paths } => {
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
                    vec![ServerMessage::NarBatch {
                        job_id: job_id.clone(),
                        nars,
                    }]
                }
                ClientMessage::NarRequest { job_id, paths } => paths
                    .iter()
                    .filter_map(|path| {
                        let (_, data) = self.nars.get(path)?;
                        Some(ServerMessage::NarPush {
                            job_id: job_id.clone(),
                            store_path: path.clone(),
                            data: Bytes::from(data.clone()),
                            offset: 0,
                            is_final: true,
                        })
                    })
                    .collect(),
                _ => Vec::new(),
            }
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
        let nar = gradient_util::nar::single_file_nar(contents, false);
        let compressed = zstd::encode_all(nar.as_slice(), 0).unwrap();
        let cp = CachedPath {
            path: path.to_owned(),
            cached: true,
            file_size: Some(compressed.len() as u64),
            nar_size: Some(nar.len() as u64),
            nar_hash: Some(sha256_nix32(&nar)),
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
        tokio::spawn(async move {
            while let Some(msg) = reader.recv().await {
                if let Some(ServerMessage::CacheStatus { query_id, cached }) =
                    nars.absorb(msg).await
                {
                    deliver_cache_reply(&cache_waiters, &query_id, Ok(cached));
                }
            }
        });
    }

    pub(crate) struct PrefetchTestFixture {
        _dir: tempfile::TempDir,
        pub(crate) store: LocalNixStore,
        pub(crate) updater: JobUpdater,
        pub(crate) server: Arc<FakeGradientServer>,
        daemon: Arc<FakeDaemon>,
    }

    impl PrefetchTestFixture {
        pub(crate) fn mark_store_path_valid(&self, path: &str) {
            self.daemon
                .valid
                .lock()
                .insert(gradient_util::store_path::strip_store_prefix(path).to_owned());
        }
    }

    pub(crate) async fn start_fake_daemon_and_updater(
        version: u16,
        entries: Vec<(CachedPath, Vec<u8>)>,
    ) -> PrefetchTestFixture {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let daemon = Arc::new(FakeDaemon::default());
        let serving = Arc::clone(&daemon);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = RecordingDaemonConnection(Arc::clone(&serving));
                tokio::spawn(async move {
                    let (read, write) = tokio::io::split(stream);
                    let _ = harmonia_daemon::server::Builder::new()
                        .set_store_dir(StoreDir::default())
                        .serve_connection(read, write, handler)
                        .await;
                });
            }
        });
        let store = LocalNixStore::connect_at(socket.to_str().unwrap(), 4).unwrap();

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
            _dir: dir,
            store,
            updater,
            server: fake,
            daemon,
        }
    }

    pub(crate) fn store_path(hash_char: char, name: &str) -> String {
        format!("/nix/store/{}-{name}", hash_char.to_string().repeat(32))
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
            _dir,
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
            _dir,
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
    async fn verified_bundled_nars_wait_for_the_import_as_staged_files() {
        let entries = vec![
            make_nar_with_cache_metadata(A_OUT, SMALL),
            make_nar_with_cache_metadata(B_OUT, SMALL),
        ];
        let wanted: Vec<CachedPath> = entries.iter().map(|(cp, _)| cp.clone()).collect();
        let PrefetchTestFixture {
            _dir,
            store,
            updater,
            server,
            ..
        } = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, entries).await;
        let prefetcher = InputPrefetcher::for_path(&store, "bundle".to_owned(), &updater);
        let tally = Progress::silent().tally();

        let (fetched, by_url, by_request) = prefetcher
            .fetch_grouped_requests(Vec::new(), wanted, &tally)
            .await;

        assert_eq!(server.count("NarBatchRequest"), 1);
        assert!(by_url.is_empty() && by_request.is_empty());
        assert_eq!(fetched.len(), 2);
        for (path, body, _) in &fetched {
            assert!(
                matches!(body, NarPayload::File(_)),
                "{path} is held as {body:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_corrupt_nar_fails_only_its_path() {
        let (b, b_data) = make_nar_with_cache_metadata(B_OUT, SMALL);
        let (c, c_data) = make_nar_with_cache_metadata(C_OUT, SMALL);
        let expected: HashMap<String, CachedPath> = [b.clone(), c.clone()]
            .map(|cp| (cp.path.clone(), cp))
            .into();
        let bundle = vec![
            CompressedNar {
                store_path: B_OUT.to_owned(),
                data: Bytes::from(zstd::encode_all(&b"tampered"[..], 0).unwrap()),
            },
            CompressedNar {
                store_path: C_OUT.to_owned(),
                data: Bytes::from(c_data.clone()),
            },
        ];
        let verified: HashMap<String, Result<NarPayload>> =
            verify_prefetched_nars(bundle, &expected)
                .await
                .into_iter()
                .collect();
        assert!(verified[B_OUT].is_err());
        assert!(verified[C_OUT].is_ok());

        let PrefetchTestFixture {
            _dir,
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
            _dir,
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
