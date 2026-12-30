/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::BuildRequestRefusedError;
use anyhow::Context as _;
use futures::StreamExt as _;
use futures::stream::BoxStream;
use gradient_db::derivation_texts::{
    ReadableDerivation, delete_derivation_text, read_compressed_derivation_text,
    readable_derivations,
};
use gradient_db::store_path_content_variant_reader_choice::trusted_content_variants_for_project_by_store_path_hash_best_ranked_first_up_to_count_per_hash;
use gradient_derivation::{Derivation, discovered_derivation, parse_drv};
use gradient_storage::nar_reader::nar_reader_from_zstd;
use gradient_storage::{NarSource, NarStore};
use gradient_types::*;
use gradient_util::nar::{single_file_nar_frame, single_file_nar_len};
use gradient_util::sync::Mutex;
use gradient_wire::content_addressed_store_path_from_name_address_references::path_for;
use gradient_wire::types::{DerivationOutput, DiscoveredDerivation};
use harmonia_store_content_address::ContentAddress;
use harmonia_store_path::{StorePath as NixStorePath, StorePathSet};
use harmonia_utils_hash::Sha256;
use sea_orm::ConnectionTrait;
use std::collections::{BTreeMap, HashMap};
use std::io::Read as _;
use std::sync::Arc;
use tokio::io::AsyncReadExt as _;
use tokio_util::io::StreamReader;

pub const MAX_DRV_FILE_BYTES_READ_INTO_MEMORY: u64 = 64 * 1024 * 1024;
pub const MAX_TRUSTED_DRV_CONTENT_VARIANTS_READ_AND_VERIFIED_PER_FILE: i64 = 4;
const MAX_CONCURRENT_VERIFIED_DERIVATION_FILE_READS: usize = 16;

/// Only the reader in this module can construct this record. Every derivation record that the graph writer can save must come from a stored derivation file with text identical to the store path.
#[derive(Debug, Clone, PartialEq)]
pub struct StorePathVerifiedDerivationRecord {
    derivation: DiscoveredDerivation,
    original_client_derivation_store_path: String,
    verified_derivation_file_bytes: Arc<[u8]>,
}

impl StorePathVerifiedDerivationRecord {
    pub fn to_discovered_derivation(&self) -> DiscoveredDerivation {
        self.derivation.clone()
    }

    pub fn derivation_file_store_path(&self) -> &str {
        &self.derivation.drv_path
    }

    pub fn outputs(&self) -> &[DerivationOutput] {
        &self.derivation.outputs
    }

    pub fn original_client_derivation_store_path(&self) -> &str {
        &self.original_client_derivation_store_path
    }

    pub fn verified_derivation_file_bytes(&self) -> &[u8] {
        &self.verified_derivation_file_bytes
    }

    pub fn text_content_address(&self) -> ContentAddress {
        ContentAddress::Text(Sha256::digest(&self.verified_derivation_file_bytes))
    }
}

pub fn map_verified_derivation_records_by_store_path<'a>(
    records: impl IntoIterator<Item = &'a StorePathVerifiedDerivationRecord>,
) -> anyhow::Result<HashMap<String, StorePathVerifiedDerivationRecord>> {
    records
        .into_iter()
        .map(|record| {
            let path = record.derivation_file_store_path();
            let stored = StorePath::parse_stored(path).map_err(|error| {
                anyhow::anyhow!("Reported derivation file {path} has no valid store path: {error}")
            })?;
            Ok((stored.full(), record.clone()))
        })
        .collect()
}

#[cfg(test)]
impl crate::messages::EvaluationBatchDerivation {
    pub(crate) fn test_batch_entry_from_discovered_derivation(
        derivation: DiscoveredDerivation,
    ) -> Self {
        Self {
            attr: derivation.attr.clone(),
            ifd: derivation.ifd,
            licenses: derivation.licenses.clone(),
            exec: derivation.exec.clone(),
            store_path_verified_derivation_record: StorePathVerifiedDerivationRecord {
                derivation,
                original_client_derivation_store_path: String::new(),
                verified_derivation_file_bytes: Arc::from([]),
            },
            closure_checked_hash_modulo: Some(crate::derivation_closure_input_addressed_output_verification::VerifiedDerivationHashModulo::verified_derivation_hash_modulo_deferred_form_for_tests()),
            derivation_to_insert: None,
        }
    }
}

pub async fn load_verified_trusted_derivation_record<C: ConnectionTrait>(
    db: &C,
    nar_storage: &NarStore,
    mapping: Arc<dyn StorePathMapping>,
    project: ProjectId,
    drv_path: &str,
) -> anyhow::Result<Option<StorePathVerifiedDerivationRecord>> {
    let mapper = StorePathMapper::for_project(mapping, project).await?;
    load_verified_trusted_derivation_records(
        db,
        nar_storage,
        &mapper,
        project,
        &[drv_path.to_owned()],
    )
    .await?
    .pop()
    .expect("one result per derivation file path")
}

pub async fn load_verified_trusted_derivation_records<C: ConnectionTrait>(
    db: &C,
    nar_storage: &NarStore,
    mapper: &StorePathMapper,
    project: ProjectId,
    drv_paths: &[String],
) -> anyhow::Result<Vec<anyhow::Result<Option<StorePathVerifiedDerivationRecord>>>> {
    let files =
        TrustedDerivationFiles::lookup_trusted_copies(db, nar_storage, mapper, project, drv_paths)
            .await?;
    let reads: Vec<_> = drv_paths
        .iter()
        .map(|drv_path| files.read_verified_derivation(drv_path))
        .collect();
    let mut reads =
        futures::stream::iter(reads).buffered(MAX_CONCURRENT_VERIFIED_DERIVATION_FILE_READS);
    let mut results_up_to_first_unverified_file = Vec::with_capacity(drv_paths.len());
    while let Some(result) = reads.next().await {
        let verified = matches!(result, Ok(Some(_)));
        results_up_to_first_unverified_file.push(result);
        if !verified {
            break;
        }
    }
    Ok(results_up_to_first_unverified_file)
}

pub struct TrustedDerivationFiles<'a, C> {
    db: &'a C,
    nar_storage: &'a NarStore,
    mapper: &'a StorePathMapper,
    project: ProjectId,
    database_derivations_by_hash: HashMap<String, ReadableDerivation>,
    variants_by_hash: HashMap<String, Vec<MCachedPath>>,
    retry_timing: ReadRetryTiming,
}

impl<'a, C: ConnectionTrait> TrustedDerivationFiles<'a, C> {
    pub async fn lookup_trusted_copies(
        db: &'a C,
        nar_storage: &'a NarStore,
        mapper: &'a StorePathMapper,
        project: ProjectId,
        drv_paths: &[String],
    ) -> anyhow::Result<Self> {
        let mut hashes = drv_paths
            .iter()
            .filter_map(|drv_path| StorePath::parse_stored(drv_path).ok())
            .filter(StorePath::is_derivation)
            .map(|stored| stored.hash().to_owned())
            .collect::<Vec<_>>();
        let database_derivations_by_hash = readable_derivations(db, project, &hashes).await?;
        hashes.retain(|hash| !database_derivations_by_hash.contains_key(hash));
        let mut files = Self {
            db,
            nar_storage,
            mapper,
            project,
            database_derivations_by_hash,
            variants_by_hash: HashMap::new(),
            retry_timing: ReadRetryTiming::DEFAULT,
        };
        files.variants_by_hash = files.trusted_variants(&hashes).await?;
        Ok(files)
    }

    async fn trusted_variants(
        &self,
        hashes: &[String],
    ) -> Result<HashMap<String, Vec<MCachedPath>>, sea_orm::DbErr> {
        trusted_content_variants_for_project_by_store_path_hash_best_ranked_first_up_to_count_per_hash(
            self.db,
            self.project,
            hashes,
            MAX_TRUSTED_DRV_CONTENT_VARIANTS_READ_AND_VERIFIED_PER_FILE,
        )
        .await
    }

    pub fn read_once_with_short_timeout(mut self) -> Self {
        self.retry_timing = ReadRetryTiming::SINGLE_ATTEMPT;
        self
    }

    pub async fn read_verified_derivation(
        &self,
        drv_path: &str,
    ) -> anyhow::Result<Option<StorePathVerifiedDerivationRecord>> {
        let stored = derivation_file_path(drv_path)?;
        let copy = self
            .read_verified_derivation_copy(&stored, drv_path)
            .await?;
        Ok(copy.map(|(_, record)| record))
    }

    pub async fn read_verified_derivation_bytes(
        &self,
        drv_path: &str,
        cache: &VerifiedDerivationCache,
    ) -> anyhow::Result<Option<Arc<[u8]>>> {
        let stored = derivation_file_path(drv_path)?;
        let original_client_derivation_store_path = self.mapper.outbound(&stored).base();
        let key = |stored_copy_key: String| VerifiedDrvCacheKey {
            stored_copy_key,
            drv_path: drv_path.to_owned(),
            original_client_derivation_store_path: original_client_derivation_store_path.clone(),
        };
        let text = self.database_derivation(&stored);
        let variants = self.variants_by_hash.get(stored.hash());
        let verified = text
            .map(|text| text.derivation.to_string())
            .into_iter()
            .chain(
                variants
                    .into_iter()
                    .flatten()
                    .map(|variant| variant.nar_object_storage_key.clone()),
            )
            .find_map(|copy| cache.get(&key(copy)));
        if verified.is_some() {
            return Ok(verified);
        }

        let copy = self
            .read_verified_derivation_copy(&stored, drv_path)
            .await?;
        Ok(copy.map(|(stored_copy_key, record)| {
            let bytes = record.verified_derivation_file_bytes;
            cache.insert(key(stored_copy_key), Arc::clone(&bytes));
            bytes
        }))
    }

    pub(crate) fn readable_derivation_files<'p>(
        &self,
        drv_paths: &'p [String],
    ) -> impl Iterator<Item = &'p str> {
        drv_paths.iter().map(String::as_str).filter(|drv_path| {
            StorePath::parse_stored(drv_path)
                .is_ok_and(|stored| self.database_derivation(&stored).is_some())
        })
    }

    pub(crate) async fn remove_mismatched_text(&self, drv_path: &str) -> anyhow::Result<bool> {
        let stored = derivation_file_path(drv_path)?;
        let Some(readable) = self.database_derivation(&stored) else {
            return Ok(false);
        };
        let Some(text) = read_compressed_derivation_text(self.db, readable.derivation).await?
        else {
            return Ok(false);
        };
        let Err(error) =
            verified_derivation_from_compressed_text(self.mapper, &stored, drv_path, &text)
        else {
            return Ok(true);
        };
        let deleted = delete_derivation_text(self.db, readable.derivation, text).await?;
        if deleted {
            tracing::warn!(%drv_path, "Deleted the damaged text of a derivation file. The next evaluation can store the text again. {error:#}");
        }
        Ok(!deleted)
    }

    fn database_derivation(&self, stored: &StorePath) -> Option<&ReadableDerivation> {
        self.database_derivations_by_hash
            .get(stored.hash())
            .filter(|readable| readable.store_path() == *stored)
    }

    async fn read_verified_derivation_copy(
        &self,
        stored: &StorePath,
        drv_path: &str,
    ) -> anyhow::Result<Option<(String, StorePathVerifiedDerivationRecord)>> {
        let mut text_error = None;
        if let Some(readable) = self.database_derivation(stored) {
            match self
                .read_database_derivation(stored, drv_path, readable)
                .await
            {
                Ok(Some(record)) => return Ok(Some((readable.derivation.to_string(), record))),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        "The server failed to read or verify the stored text of the derivation file {drv_path}. The server can look up a stored NAR for that file. {error:#}"
                    );
                    text_error = Some(error);
                }
            }
        }
        let queried;
        let variants = match self.variants_by_hash.get(stored.hash()) {
            None if self
                .database_derivations_by_hash
                .contains_key(stored.hash()) =>
            {
                queried = self.trusted_variants(&[stored.hash().to_owned()]).await?;
                queried.get(stored.hash())
            }
            variants => variants,
        };
        let verified = read_and_verify_first_valid_trusted_variant(
            self.nar_storage,
            self.mapper,
            self.retry_timing,
            stored,
            drv_path,
            variants.map_or(&[], Vec::as_slice),
        )
        .await?;
        match (verified, text_error) {
            (Some((variant, record)), _) => {
                Ok(Some((variant.nar_object_storage_key.clone(), record)))
            }
            (None, Some(error)) => Err(error),
            (None, None) => Ok(None),
        }
    }

    async fn read_database_derivation(
        &self,
        stored: &StorePath,
        drv_path: &str,
        readable: &ReadableDerivation,
    ) -> anyhow::Result<Option<StorePathVerifiedDerivationRecord>> {
        let compressed_drv = read_compressed_derivation_text(self.db, readable.derivation)
            .await
            .map_err(|error| DerivationFileStorageReadError {
                drv_path: stored.full(),
                source: error.into(),
            })?;
        compressed_drv
            .map(|compressed_drv| {
                verified_derivation_from_compressed_text(
                    self.mapper,
                    stored,
                    drv_path,
                    &compressed_drv,
                )
                .map_err(|refusal| BuildRequestRefusedError(format!("{refusal:#}")).into())
            })
            .transpose()
    }
}

fn derivation_file_path(drv_path: &str) -> anyhow::Result<StorePath> {
    let stored = StorePath::parse_stored(drv_path)?;
    anyhow::ensure!(
        stored.is_derivation(),
        BuildRequestRefusedError(format!("{drv_path} is not a derivation file"))
    );
    Ok(stored)
}

pub const DEFAULT_DRV_BYTES_CACHE_CAPACITY: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VerifiedDrvCacheKey {
    stored_copy_key: String,
    drv_path: String,
    original_client_derivation_store_path: String,
}

#[derive(Default)]
struct DrvBytesCacheState {
    entries: HashMap<VerifiedDrvCacheKey, (Arc<[u8]>, u64)>,
    eviction_order: BTreeMap<u64, VerifiedDrvCacheKey>,
    bytes: usize,
    next_use_number: u64,
}

pub struct VerifiedDerivationCache {
    capacity: usize,
    state: Mutex<DrvBytesCacheState>,
}

impl std::fmt::Debug for VerifiedDerivationCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedDerivationCache")
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

impl Default for VerifiedDerivationCache {
    fn default() -> Self {
        Self::new(DEFAULT_DRV_BYTES_CACHE_CAPACITY)
    }
}

impl VerifiedDerivationCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            state: Mutex::new(DrvBytesCacheState::default()),
        }
    }

    fn get(&self, key: &VerifiedDrvCacheKey) -> Option<Arc<[u8]>> {
        let mut state = self.state.lock();
        let DrvBytesCacheState {
            entries,
            eviction_order,
            next_use_number,
            ..
        } = &mut *state;
        let (bytes, last_use) = entries.get_mut(key)?;
        eviction_order.remove(last_use);
        *last_use = *next_use_number;
        *next_use_number += 1;
        eviction_order.insert(*last_use, key.clone());
        Some(Arc::clone(bytes))
    }

    fn insert(&self, key: VerifiedDrvCacheKey, bytes: Arc<[u8]>) {
        if bytes.len() > self.capacity {
            return;
        }
        let mut state = self.state.lock();
        if let Some((old, last_use)) = state.entries.remove(&key) {
            state.eviction_order.remove(&last_use);
            state.bytes -= old.len();
        }
        while state.bytes + bytes.len() > self.capacity {
            let Some((_, evicted)) = state.eviction_order.pop_first() else {
                break;
            };
            if let Some((old, _)) = state.entries.remove(&evicted) {
                state.bytes -= old.len();
            }
        }
        let use_number = state.next_use_number;
        state.next_use_number += 1;
        state.bytes += bytes.len();
        state.eviction_order.insert(use_number, key.clone());
        state.entries.insert(key, (bytes, use_number));
    }
}

async fn read_and_verify_first_valid_trusted_variant<'v>(
    nar_storage: &NarStore,
    mapper: &StorePathMapper,
    retry_timing: ReadRetryTiming,
    stored: &StorePath,
    drv_path: &str,
    variants: &'v [MCachedPath],
) -> anyhow::Result<Option<(&'v MCachedPath, StorePathVerifiedDerivationRecord)>> {
    let mut storage_read_failure = None;
    let mut refusal = None;
    for variant in variants {
        let nar = match read_trusted_derivation_nar_retrying_storage_errors(
            nar_storage,
            retry_timing,
            drv_path,
            &variant.nar_object_storage_key,
        )
        .await
        {
            Ok(Some(nar)) => nar,
            Ok(None) => continue,
            Err(error) if error.is::<DerivationFileDecompressError>() => {
                warn_damaged_derivation_copy(drv_path, &error);
                refusal = Some(error);
                continue;
            }
            Err(source) => {
                storage_read_failure = Some(DerivationFileStorageReadError {
                    drv_path: stored.full(),
                    source,
                });
                continue;
            }
        };
        match verify_derivation_nar_against_store_path(mapper, stored, drv_path, &nar) {
            Ok(record) => return Ok(Some((variant, record))),
            Err(error) => {
                warn_damaged_derivation_copy(drv_path, &error);
                refusal = Some(error);
            }
        }
    }
    match (storage_read_failure, refusal) {
        (Some(failure), _) => Err(failure.into()),
        (None, Some(refusal)) => Err(BuildRequestRefusedError(format!("{refusal:#}")).into()),
        (None, None) => Ok(None),
    }
}

fn warn_damaged_derivation_copy(drv_path: &str, error: &anyhow::Error) {
    tracing::warn!(
        "Verification failed for the trusted copy of {drv_path} in storage. The server can check the next copy. {error:#}"
    );
}

/// A storage error is temporary. The trusted copy can still be valid, so the caller must not report the file as missing or refused.
#[derive(Debug, thiserror::Error)]
#[error("the server can't read derivation file {drv_path} from storage")]
pub struct DerivationFileStorageReadError {
    drv_path: String,
    #[source]
    source: anyhow::Error,
}

#[derive(Debug, thiserror::Error)]
#[error("the server can't decompress the stored copy of the derivation file")]
struct DerivationFileDecompressError(#[source] std::io::Error);

#[derive(Debug, thiserror::Error)]
#[error("{0:#}")]
struct StorageStreamReadError(anyhow::Error);

#[cfg(not(test))]
const DERIVATION_FILE_STORAGE_READ_RETRY_DELAYS: [std::time::Duration; 4] = [
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(3),
    std::time::Duration::from_secs(10),
    std::time::Duration::from_secs(30),
];
#[cfg(test)]
const DERIVATION_FILE_STORAGE_READ_RETRY_DELAYS: [std::time::Duration; 2] = [
    std::time::Duration::from_millis(1),
    std::time::Duration::from_millis(1),
];

#[derive(Clone, Copy)]
struct ReadRetryTiming {
    delays: &'static [std::time::Duration],
    deadline: std::time::Duration,
}

impl ReadRetryTiming {
    const DEFAULT: Self = Self {
        delays: &DERIVATION_FILE_STORAGE_READ_RETRY_DELAYS,
        deadline: std::time::Duration::from_secs(120),
    };
    const SINGLE_ATTEMPT: Self = Self {
        delays: &[],
        deadline: std::time::Duration::from_secs(10),
    };
}

async fn read_trusted_derivation_nar_retrying_storage_errors(
    nar_storage: &NarStore,
    retry_timing: ReadRetryTiming,
    drv_path: &str,
    nar_object_storage_key: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    tokio::time::timeout(
        retry_timing.deadline,
        retry_after_each_failure(retry_timing.delays, drv_path, || {
            read_trusted_derivation_nar(nar_storage, nar_object_storage_key)
        }),
    )
    .await
    .unwrap_or_else(|_| {
        Err(anyhow::anyhow!(
            "reading took longer than {:?}",
            retry_timing.deadline
        ))
    })
}

async fn retry_after_each_failure<T, Attempt>(
    delays: &[std::time::Duration],
    drv_path: &str,
    mut attempt: impl FnMut() -> Attempt,
) -> anyhow::Result<T>
where
    Attempt: Future<Output = anyhow::Result<T>>,
{
    let mut delays = delays.iter();
    loop {
        match attempt().await {
            Err(error) if !error.is::<DerivationFileDecompressError>() => {
                let Some(&delay) = delays.next() else {
                    return Err(error);
                };
                tracing::warn!(
                    "Reading the stored derivation file {drv_path} failed. The server retries in {delay:?}. {error:#}"
                );
                tokio::time::sleep(delay).await;
            }
            read => return read,
        }
    }
}

async fn read_trusted_derivation_nar(
    nar_storage: &NarStore,
    nar_object_storage_key: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    let compressed: BoxStream<'static, _> =
        match nar_storage.open(nar_object_storage_key, 0).await? {
            None => return Ok(None),
            Some(NarSource::Hot(bytes)) => futures::stream::iter([Ok(bytes)]).boxed(),
            Some(NarSource::Stream { stream, .. }) => stream,
        };
    let compressed = StreamReader::new(
        compressed.map(|chunk| chunk.map_err(|e| std::io::Error::other(StorageStreamReadError(e)))),
    );

    let mut nar = Vec::new();
    let read = nar_reader_from_zstd(compressed)
        .take(MAX_DRV_FILE_BYTES_READ_INTO_MEMORY + 1)
        .read_to_end(&mut nar)
        .await;
    match read {
        Ok(_) => Ok(Some(nar)),
        Err(e)
            if e.get_ref()
                .is_some_and(|e| e.is::<StorageStreamReadError>()) =>
        {
            Err(e.into())
        }
        Err(e) => Err(DerivationFileDecompressError(e).into()),
    }
}

pub fn verify_and_compress_drv_text(
    mapper: &StorePathMapper,
    drv_path: &str,
    drv_bytes: &[u8],
) -> anyhow::Result<(StorePathVerifiedDerivationRecord, Vec<u8>)> {
    let stored = StorePath::parse_stored(drv_path)?;
    anyhow::ensure!(
        stored.is_derivation(),
        "{drv_path} is not a derivation file"
    );
    anyhow::ensure!(
        single_file_nar_len(drv_bytes.len() as u64, false) <= MAX_DRV_FILE_BYTES_READ_INTO_MEMORY,
        "The stored NAR for {drv_path} is larger than {limit} bytes",
        limit = MAX_DRV_FILE_BYTES_READ_INTO_MEMORY
    );
    let record = verified_derivation_from_bytes(mapper, &stored, drv_path, drv_bytes)?;
    let compressed_drv = zstd::bulk::compress(drv_bytes, zstd::DEFAULT_COMPRESSION_LEVEL)?;
    Ok((record, compressed_drv))
}

fn verified_derivation_from_compressed_text(
    mapper: &StorePathMapper,
    stored: &StorePath,
    drv_path: &str,
    compressed_drv: &[u8],
) -> anyhow::Result<StorePathVerifiedDerivationRecord> {
    let mut contents = Vec::new();
    zstd::Decoder::new(compressed_drv)?
        .take(MAX_DRV_FILE_BYTES_READ_INTO_MEMORY + 1)
        .read_to_end(&mut contents)
        .with_context(|| {
            format!("Decompress the stored text of the derivation file {drv_path}.")
        })?;
    anyhow::ensure!(
        contents.len() as u64 <= MAX_DRV_FILE_BYTES_READ_INTO_MEMORY,
        "The compressed text of a derivation file is larger than {limit} bytes after decompression",
        limit = MAX_DRV_FILE_BYTES_READ_INTO_MEMORY
    );
    verified_derivation_from_bytes(mapper, stored, drv_path, &contents)
}

fn verify_derivation_nar_against_store_path(
    mapper: &StorePathMapper,
    stored: &StorePath,
    drv_path: &str,
    nar: &[u8],
) -> anyhow::Result<StorePathVerifiedDerivationRecord> {
    anyhow::ensure!(
        nar.len() as u64 <= MAX_DRV_FILE_BYTES_READ_INTO_MEMORY,
        "The stored NAR for {drv_path} is larger than {limit} bytes",
        limit = MAX_DRV_FILE_BYTES_READ_INTO_MEMORY
    );
    let contents = read_single_regular_file_contents_from_nar(nar).ok_or_else(|| {
        anyhow::anyhow!("The NAR for {drv_path} doesn't contain exactly one regular file.")
    })?;
    verified_derivation_from_bytes(mapper, stored, drv_path, contents)
}

fn verified_derivation_from_bytes(
    mapper: &StorePathMapper,
    stored: &StorePath,
    drv_path: &str,
    contents: &[u8],
) -> anyhow::Result<StorePathVerifiedDerivationRecord> {
    let drv = parse_drv(contents)?;
    let original = mapper.outbound(stored);
    let references = drv
        .input_derivations
        .iter()
        .map(|input| input.path.as_str())
        .chain(drv.input_sources.iter().map(String::as_str))
        .map(|path| {
            let base = path.strip_prefix(STORE_DIR).unwrap_or(path);
            NixStorePath::from_base_path(base.trim_start_matches('/'))
                .map_err(|e| anyhow::anyhow!("{path}: {e}"))
        })
        .collect::<anyhow::Result<StorePathSet>>()?;
    let computed = path_for(
        original.name(),
        &ContentAddress::Text(Sha256::digest(contents)),
        &references,
    )?
    .to_string();
    anyhow::ensure!(
        computed == original.base(),
        "The text of {drv_path} does not match its store path. The hash is {computed}."
    );

    let drv = with_stored_paths(mapper, drv)?;
    let mut derivation = discovered_derivation(None, stored.base(), &drv);
    for dependency in &mut derivation.dependencies {
        *dependency = StorePath::parse_stored(dependency)?.base();
    }
    Ok(StorePathVerifiedDerivationRecord {
        derivation,
        original_client_derivation_store_path: original.base(),
        verified_derivation_file_bytes: Arc::from(contents),
    })
}

fn with_stored_paths(mapper: &StorePathMapper, mut drv: Derivation) -> anyhow::Result<Derivation> {
    for output in drv.outputs.iter_mut().filter(|o| !o.path.is_empty()) {
        output.path = mapper.inbound_text_if_exact_store_path(&output.path)?;
    }
    for input in &mut drv.input_derivations {
        input.path = mapper.inbound_text_if_exact_store_path(&input.path)?;
    }
    for source in &mut drv.input_sources {
        *source = mapper.inbound_text_if_exact_store_path(source)?;
    }
    Ok(drv)
}

fn read_single_regular_file_contents_from_nar(nar: &[u8]) -> Option<&[u8]> {
    let (head, _) = single_file_nar_frame(0, false);
    let length = u64::from_le_bytes(nar.get(head.len() - 8..head.len())?.try_into().ok()?);
    let (head, tail) = single_file_nar_frame(length, false);
    let end = head.len().checked_add(usize::try_from(length).ok()?)?;
    (nar.starts_with(&head) && nar.get(end..)? == tail.as_slice()).then(|| &nar[head.len()..end])
}

#[cfg(test)]
mod tests;
