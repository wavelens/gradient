/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::BuildRequestRefusedError;
use futures::StreamExt as _;
use gradient_db::store_path_content_variant_reader_choice::trusted_content_variants_for_project_by_store_path_hash_best_ranked_first_up_to_count_per_hash;
use gradient_derivation::{Derivation, discovered_derivation, parse_drv};
use gradient_storage::NarStore;
use gradient_types::*;
use gradient_util::nar::{single_file_nar, single_file_nar_frame, single_file_nar_len};
use gradient_util::sync::Mutex;
use gradient_wire::content_addressed_store_path_from_name_address_references::path_for;
use gradient_wire::types::{DerivationOutput, DiscoveredDerivation};
use harmonia_store_content_address::ContentAddress;
use harmonia_store_path::{StorePath as NixStorePath, StorePathSet};
use harmonia_utils_hash::Sha256;
use sea_orm::ConnectionTrait;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tokio::io::AsyncReadExt as _;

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

pub struct TrustedDerivationFiles<'a> {
    nar_storage: &'a NarStore,
    mapper: &'a StorePathMapper,
    variants_by_hash: HashMap<String, Vec<MCachedPath>>,
}

impl<'a> TrustedDerivationFiles<'a> {
    pub async fn lookup_trusted_copies<C: ConnectionTrait>(
        db: &C,
        nar_storage: &'a NarStore,
        mapper: &'a StorePathMapper,
        project: ProjectId,
        drv_paths: &[String],
    ) -> anyhow::Result<Self> {
        let hashes = drv_paths
            .iter()
            .filter_map(|drv_path| StorePath::parse_stored(drv_path).ok())
            .filter(StorePath::is_derivation)
            .map(|stored| stored.hash().to_owned())
            .collect::<Vec<_>>();
        let variants_by_hash =
            trusted_content_variants_for_project_by_store_path_hash_best_ranked_first_up_to_count_per_hash(
                db,
                project,
                &hashes,
                MAX_TRUSTED_DRV_CONTENT_VARIANTS_READ_AND_VERIFIED_PER_FILE,
            )
            .await?;
        Ok(Self {
            nar_storage,
            mapper,
            variants_by_hash,
        })
    }

    pub async fn read_verified_derivation(
        &self,
        drv_path: &str,
    ) -> anyhow::Result<Option<StorePathVerifiedDerivationRecord>> {
        let (stored, variants) = self.trusted_variants_for_derivation(drv_path)?;
        let verified = read_and_verify_first_valid_trusted_variant(
            self.nar_storage,
            self.mapper,
            &stored,
            drv_path,
            variants,
        )
        .await?;
        Ok(verified.map(|(_, record)| record))
    }

    pub async fn read_verified_derivation_bytes(
        &self,
        drv_path: &str,
        cache: &VerifiedDerivationCache,
    ) -> anyhow::Result<Option<Arc<[u8]>>> {
        let (stored, variants) = self.trusted_variants_for_derivation(drv_path)?;
        let original_client_derivation_store_path = self.mapper.outbound(&stored).base();
        let key = |variant: &MCachedPath| VerifiedDrvCacheKey {
            nar_object_storage_key: variant.nar_object_storage_key.clone(),
            drv_path: drv_path.to_owned(),
            original_client_derivation_store_path: original_client_derivation_store_path.clone(),
        };
        if let Some(bytes) = variants.iter().find_map(|variant| cache.get(&key(variant))) {
            return Ok(Some(bytes));
        }

        let verified = read_and_verify_first_valid_trusted_variant(
            self.nar_storage,
            self.mapper,
            &stored,
            drv_path,
            variants,
        )
        .await?;
        Ok(verified.map(|(variant, record)| {
            let bytes = record.verified_derivation_file_bytes;
            cache.insert(key(variant), Arc::clone(&bytes));
            bytes
        }))
    }

    fn trusted_variants_for_derivation(
        &self,
        drv_path: &str,
    ) -> anyhow::Result<(StorePath, &[MCachedPath])> {
        let stored = StorePath::parse_stored(drv_path)?;
        anyhow::ensure!(
            stored.is_derivation(),
            BuildRequestRefusedError(format!("{drv_path} is not a derivation file"))
        );
        let variants = self
            .variants_by_hash
            .get(stored.hash())
            .map(Vec::as_slice)
            .unwrap_or_default();
        Ok((stored, variants))
    }
}

pub const DEFAULT_DRV_BYTES_CACHE_CAPACITY: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VerifiedDrvCacheKey {
    nar_object_storage_key: String,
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
    stored: &StorePath,
    drv_path: &str,
    variants: &'v [MCachedPath],
) -> anyhow::Result<Option<(&'v MCachedPath, StorePathVerifiedDerivationRecord)>> {
    let mut storage_read_failure = None;
    let mut refusal = None;
    for variant in variants {
        let nar = match read_trusted_derivation_nar_retrying_storage_errors(
            nar_storage,
            drv_path,
            &variant.nar_object_storage_key,
        )
        .await
        {
            Ok(Some(nar)) => nar,
            Ok(None) => continue,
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
                tracing::warn!(
                    "Verification failed for the trusted copy of {drv_path} in storage. The server can check the next copy. {error:#}"
                );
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

/// A storage error is temporary. The trusted copy can still be valid, so the caller must not report the file as missing or refused.
#[derive(Debug, thiserror::Error)]
#[error("the server can't read derivation file {drv_path} from storage")]
pub struct DerivationFileStorageReadError {
    drv_path: String,
    #[source]
    source: anyhow::Error,
}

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

const DERIVATION_FILE_STORAGE_READ_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(120);

async fn read_trusted_derivation_nar_retrying_storage_errors(
    nar_storage: &NarStore,
    drv_path: &str,
    nar_object_storage_key: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    tokio::time::timeout(
        DERIVATION_FILE_STORAGE_READ_DEADLINE,
        retry_after_each_failure(&DERIVATION_FILE_STORAGE_READ_RETRY_DELAYS, drv_path, || {
            read_trusted_derivation_nar(nar_storage, nar_object_storage_key)
        }),
    )
    .await
    .unwrap_or_else(|_| {
        Err(anyhow::anyhow!(
            "reading took longer than {DERIVATION_FILE_STORAGE_READ_DEADLINE:?}"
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
            Err(error) => {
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
    let Some(reader) = nar_storage
        .open_uncompressed(nar_object_storage_key)
        .await?
    else {
        return Ok(None);
    };

    let mut nar = Vec::new();
    reader
        .take(MAX_DRV_FILE_BYTES_READ_INTO_MEMORY + 1)
        .read_to_end(&mut nar)
        .await?;
    Ok(Some(nar))
}

pub fn verify_inline_derivation_nar_against_store_path(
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
    Ok((record, single_file_nar(drv_bytes, false)))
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
