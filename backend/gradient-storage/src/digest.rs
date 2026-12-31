/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::nar_reader::nar_reader_from_zstd;
use bytes::{Bytes, BytesMut};
use gradient_util::nix_hash::{is_nix32_char, is_nix32_hash, normalize_nar_hash};
use gradient_wire::constants::NAR_ZSTD_LEVEL;
use gradient_wire::content_addressed_store_path_from_name_address_references::path_for_with_self_reference;
use gradient_wire::nar_content_address::ContentAddressHasher;
use harmonia_store_content_address::{ContentAddress, ContentAddressMethodAlgorithm};
use harmonia_store_path::{StorePath, StorePathSet};
use harmonia_utils_hash::{Algorithm, Context, HashFormat as _, Sha256};
use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Poll, ready};
use tokio::io::{AsyncRead, AsyncReadExt as _, BufReader, ReadBuf};
use tokio::sync::OwnedSemaphorePermit;
use tokio::task::{JoinHandle, JoinSet};

pub fn file_hash_sri(bytes: &[u8]) -> String {
    Sha256::digest(bytes).as_sri().to_string()
}

#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    #[error("NAR object missing from storage")]
    Missing,
    #[error("NAR size mismatch: expected {expected} bytes, got {actual}")]
    Size { expected: u64, actual: u64 },
    #[error("NAR content hash mismatch: expected {expected}, computed {computed}")]
    Hash { expected: String, computed: String },
    #[error("compressed upload is longer than the declared {limit} bytes")]
    CompressedUploadExceedsClaimedFileSize { limit: u64 },
    #[error("The decoded NAR is longer than the declared {limit} bytes.")]
    DecodedNarLargerThanClaimedNarSize { limit: u64 },
    #[error("Uploaded file is not valid zstd data: {0}")]
    UploadedFileIsNotValidZstd(std::io::Error),
    #[error("The decoded NAR has {actual} bytes, but the expected size is {expected} bytes.")]
    DecodedNarSizeDiffersFromClaimedNarSize { expected: u64, actual: u64 },
    #[error("Decoded NAR hash does not match: expected {expected}, computed {computed}")]
    DecodedNarHashMismatch { expected: String, computed: String },
    #[error("Hash {expected} of the NAR file is not SHA-256")]
    HashAlgorithmIsNotSha256 { expected: String },
    #[error("The decoded NAR does not include the claimed reference {reference}.")]
    ReferenceNotInDecodedNar { reference: String },
    #[error(
        "The asserted reference {reference} is not a store path with a 32-character nix32 hash part."
    )]
    ClaimedReferenceNotStorePathWith32CharacterNix32Hash { reference: String },
    #[error(
        "The .drv suffix and content address {content_address} of store path {store_path} conflict. The content address is not in text format."
    )]
    DrvPathHasNonTextContentAddress {
        store_path: String,
        content_address: String,
    },
    #[error("Content address and uploaded content disagree: {stated} vs {computed}.")]
    ContentAddressHashMismatch { stated: String, computed: String },
    #[error(
        "The content address, name and references of store path {uploaded} do not produce that path. Those inputs produce {computed}."
    )]
    ComputedStorePathDiffersFromUploadedStorePath { uploaded: String, computed: String },
    #[error(
        "The NAR can't have the content address {content_address}. A flat or text address needs exactly one regular file and a Git address needs SHA-1 or SHA-256. Store paths with their own hash part need a complete NAR with at most 1048576 copies of that hash."
    )]
    NarCannotHaveContentAddressMethod { content_address: String },
    #[error(transparent)]
    Store(#[from] anyhow::Error),
}

impl VerifyError {
    pub fn is_caused_by_uploader(&self) -> bool {
        !matches!(self, Self::Missing | Self::Store(_))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ClientClaimedNarUploadHashesAndSizes<'a> {
    pub file_hash: &'a str,
    pub file_size: u64,
    pub nar_hash: &'a str,
    pub nar_size: u64,
    pub claimed_store_path_references: &'a [String],
    pub uploaded_nar_with_stated_content_address_to_check:
        Option<UploadedStorePathAndContentAddress<'a>>,
}

impl ClientClaimedNarUploadHashesAndSizes<'_> {
    pub(crate) fn object_storage_key_from_claimed_sha256(
        &self,
        hash: &str,
    ) -> Result<String, VerifyError> {
        let file_hash = normalize_client_hash_or_reject_if_not_sha256(self.file_hash)?;
        Ok(storage_key_from_store_path_and_file_hashes(
            hash, &file_hash,
        ))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct UploadedStorePathAndContentAddress<'a> {
    pub store_path: &'a str,
    pub content_address: Option<ContentAddress>,
}

impl UploadedStorePathAndContentAddress<'_> {
    fn base_name(&self) -> &str {
        self.store_path
            .rsplit('/')
            .next()
            .unwrap_or(self.store_path)
    }

    fn content_address_method_and_hash_algorithm_to_check(
        &self,
    ) -> Result<Option<ContentAddressMethodAlgorithm>, VerifyError> {
        let is_drv = self.base_name().ends_with(".drv");
        match self.content_address {
            Some(ca) if is_drv && !matches!(ca, ContentAddress::Text(_)) => {
                Err(VerifyError::DrvPathHasNonTextContentAddress {
                    store_path: self.store_path.to_owned(),
                    content_address: ca.to_string(),
                })
            }
            Some(ca) => Ok(Some(ca.method_algorithm())),
            None if is_drv => Ok(Some(ContentAddressMethodAlgorithm::Text)),
            None => Ok(None),
        }
    }
}

/// Only this module and a saved verification of a chunked upload can create a value. The presence of a value is proof that the server read all bytes itself.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServerComputedNarAndCompressedFileHashesAndSizes {
    file_hash: String,
    file_size: u64,
    nar_hash: String,
    nar_size: u64,
    server_computed_store_path: bool,
}

impl ServerComputedNarAndCompressedFileHashesAndSizes {
    pub fn server_computed_store_path(&self) -> bool {
        self.server_computed_store_path
    }

    pub fn file_hash(&self) -> &str {
        &self.file_hash
    }

    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    pub fn nar_hash(&self) -> &str {
        &self.nar_hash
    }

    pub fn nar_size(&self) -> u64 {
        self.nar_size
    }

    pub fn object_storage_key_for_store_path_hash_and_compressed_file_sha256(
        &self,
        hash: &str,
    ) -> String {
        storage_key_from_store_path_and_file_hashes(hash, &self.file_hash)
    }
}

fn storage_key_from_store_path_and_file_hashes(hash: &str, file_hash: &str) -> String {
    let file_sha256 = file_hash.strip_prefix("sha256:").unwrap_or(file_hash);
    format!("{hash}-{file_sha256}")
}

pub fn compress_nar_and_compute_hashes_and_sizes(
    nar: &[u8],
    claimed_store_path_references: &[String],
    uploaded: UploadedStorePathAndContentAddress<'_>,
) -> Result<(Vec<u8>, ServerComputedNarAndCompressedFileHashesAndSizes), VerifyError> {
    let mut verifier = NarDigestVerifier::new(claimed_store_path_references, Some(uploaded))?;
    verifier.feed(nar);
    let server_computed_store_path = verifier.verify_references_and_content_address()?;
    let nar_hash = normalize_nar_hash(&file_hash_sri(nar));
    let compressed =
        zstd::encode_all(nar, NAR_ZSTD_LEVEL).map_err(|e| VerifyError::Store(e.into()))?;
    let file_hash = normalize_nar_hash(&file_hash_sri(&compressed));
    let file_size = compressed.len() as u64;
    Ok((
        compressed,
        ServerComputedNarAndCompressedFileHashesAndSizes {
            file_hash,
            file_size,
            nar_hash,
            nar_size: nar.len() as u64,
            server_computed_store_path,
        },
    ))
}

#[cfg(feature = "testing")]
fn run_without_runtime<F: Future<Output: Send> + Send>(future: F) -> F::Output {
    std::thread::scope(|threads| {
        threads
            .spawn(|| futures::executor::block_on(future))
            .join()
            .expect("the future does not panic")
    })
}

#[cfg(feature = "testing")]
pub fn compress_nar_bytes_and_verify_stream(
    nar: &[u8],
) -> ServerComputedNarAndCompressedFileHashesAndSizes {
    let compressed =
        zstd::encode_all(nar, 0).expect("zstd compression of the in-memory byte slice");
    run_without_runtime(
        verify_server_hashes_and_sizes_for_in_memory_nar_and_compressed_bytes(
            nar,
            &compressed,
            &[],
            None,
        ),
    )
    .expect("Honest claims pass the verifier")
}

#[cfg(feature = "testing")]
pub fn compress_nar_bytes_as_two_zstd_frames_and_verify_hashes_and_sizes(
    nar: &[u8],
) -> ServerComputedNarAndCompressedFileHashesAndSizes {
    let (head, tail) = nar.split_at(nar.len() / 2);
    let mut compressed =
        zstd::encode_all(head, 0).expect("zstd compression of the in-memory byte slice");
    compressed
        .extend(zstd::encode_all(tail, 0).expect("zstd compression of the in-memory byte slice"));
    run_without_runtime(
        verify_server_hashes_and_sizes_for_in_memory_nar_and_compressed_bytes(
            nar,
            &compressed,
            &[],
            None,
        ),
    )
    .expect("Honest claims pass the verifier")
}

#[cfg(feature = "testing")]
async fn verify_server_hashes_and_sizes_for_in_memory_nar_and_compressed_bytes(
    nar: &[u8],
    compressed: &[u8],
    claimed_store_path_references: &[String],
    uploaded_nar_with_stated_content_address_to_check: Option<
        UploadedStorePathAndContentAddress<'_>,
    >,
) -> Result<ServerComputedNarAndCompressedFileHashesAndSizes, VerifyError> {
    let claimed = ClientClaimedNarUploadHashesAndSizes {
        file_hash: &file_hash_sri(compressed),
        file_size: compressed.len() as u64,
        nar_hash: &file_hash_sri(nar),
        nar_size: nar.len() as u64,
        claimed_store_path_references,
        uploaded_nar_with_stated_content_address_to_check,
    };
    verify_zstd_nar_stream_sha256_and_sizes_against_claims(compressed, &claimed).await
}

pub(crate) struct Sha256AndByteCountReaderWithClaimedSizeLimit<R> {
    inner: R,
    hash: Context,
    len: u64,
    limit: u64,
    storage_read_failed: bool,
}

impl<R> Sha256AndByteCountReaderWithClaimedSizeLimit<R> {
    pub(crate) fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            hash: Context::new(Algorithm::SHA256),
            len: 0,
            limit,
            storage_read_failed: false,
        }
    }

    pub(crate) fn into_reader_sha256_and_count(self) -> Result<(R, Sha256, u64), VerifyError> {
        let digest = Sha256::try_from(self.hash.finish()).map_err(|_| {
            VerifyError::Store(anyhow::anyhow!("sha256 finalize produced non-sha256"))
        })?;
        Ok((self.inner, digest, self.len))
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Sha256AndByteCountReaderWithClaimedSizeLimit<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        if let Err(e) = ready!(Pin::new(&mut this.inner).poll_read(cx, buf)) {
            this.storage_read_failed = true;
            return Poll::Ready(Err(e));
        }
        let fresh = &buf.filled()[before..];
        this.len += fresh.len() as u64;
        if this.len > this.limit {
            return Poll::Ready(Err(std::io::Error::other(
                VerifyError::CompressedUploadExceedsClaimedFileSize { limit: this.limit },
            )));
        }
        this.hash.update(fresh);
        Poll::Ready(Ok(()))
    }
}

const NIX32_HASH_PART_CHARACTER_LENGTH: usize = 32;
const MAX_REMEMBERED_HASH_PARTS: usize = 65_536;
const SHA256_THREAD_MIN_NAR_SIZE: u64 = 8 * 1024 * 1024;
const HASH_BATCH_BYTES: usize = 1024 * 1024;
const NAR_CHUNK_BYTES: usize = 256 * 1024;

/// The last 31 bytes of the previous chunk stay in the buffer, so the scanner can also find hash parts that span two chunks. The scanner can check each 32-byte window in reverse, starting at its last byte. The first byte outside the nix32 alphabet is the signal for the scanner to skip every window that contains it, so most bytes can go unread.
#[derive(Default)]
struct Nix32WindowScanner {
    previous_chunk_tail: Vec<u8>,
}

impl Nix32WindowScanner {
    fn feed(&mut self, chunk: &[u8], mut on_window: impl FnMut(&[u8])) {
        let mut joined = std::mem::take(&mut self.previous_chunk_tail);
        let boundary_len = joined.len();
        joined.extend_from_slice(&chunk[..chunk.len().min(NIX32_HASH_PART_CHARACTER_LENGTH - 1)]);
        Self::scan(&joined, &mut on_window);
        Self::scan(chunk, &mut on_window);
        joined.truncate(boundary_len);
        joined.extend_from_slice(
            &chunk[chunk
                .len()
                .saturating_sub(NIX32_HASH_PART_CHARACTER_LENGTH - 1)..],
        );
        let keep_from = joined
            .len()
            .saturating_sub(NIX32_HASH_PART_CHARACTER_LENGTH - 1);
        joined.drain(..keep_from);
        self.previous_chunk_tail = joined;
    }

    fn scan(bytes: &[u8], on_window: &mut impl FnMut(&[u8])) {
        let mut start = 0;
        while let Some(window) = bytes.get(start..start + NIX32_HASH_PART_CHARACTER_LENGTH) {
            if let Some(outside_alphabet) = window.iter().rposition(|byte| !is_nix32_char(*byte)) {
                start += outside_alphabet + 1;
                continue;
            }
            let nix32_run = bytes[start..]
                .split(|byte| !is_nix32_char(*byte))
                .next()
                .unwrap_or_default();
            nix32_run
                .windows(NIX32_HASH_PART_CHARACTER_LENGTH)
                .for_each(&mut *on_window);
            start += nix32_run.len();
        }
    }
}

struct NarReferenceHashPartScanner<'a> {
    claimed: Vec<(&'a str, [u8; NIX32_HASH_PART_CHARACTER_LENGTH])>,
    unseen: HashSet<[u8; NIX32_HASH_PART_CHARACTER_LENGTH]>,
    windows: Nix32WindowScanner,
}

impl<'a> NarReferenceHashPartScanner<'a> {
    fn new(references: &'a [String]) -> Result<Self, VerifyError> {
        let claimed = references
            .iter()
            .map(|reference| {
                let base_name = reference.rsplit('/').next().unwrap_or(reference);
                base_name
                    .split_once('-')
                    .filter(|(hash_part, _)| is_nix32_hash(hash_part))
                    .and_then(|(hash_part, _)| hash_part.as_bytes().try_into().ok())
                    .map(|hash_part| (reference.as_str(), hash_part))
                    .ok_or_else(|| {
                        VerifyError::ClaimedReferenceNotStorePathWith32CharacterNix32Hash {
                            reference: reference.clone(),
                        }
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let unseen = claimed.iter().map(|(_, hash_part)| *hash_part).collect();
        Ok(Self {
            claimed,
            unseen,
            windows: Nix32WindowScanner::default(),
        })
    }

    fn feed_next_decoded_nar_bytes_chunk(&mut self, chunk: &[u8]) {
        if !self.unseen.is_empty() {
            self.windows.feed(chunk, |hash_part| {
                self.unseen.remove(hash_part);
            });
        }
    }

    fn finish_scan_and_error_on_first_unseen_reference_hash_part(self) -> Result<(), VerifyError> {
        match self
            .claimed
            .iter()
            .find(|(_, hash_part)| self.unseen.contains(hash_part))
        {
            Some((reference, _)) => Err(VerifyError::ReferenceNotInDecodedNar {
                reference: (*reference).to_owned(),
            }),
            None => Ok(()),
        }
    }
}

fn verify_content_address_and_uploaded_store_path(
    uploaded: &UploadedStorePathAndContentAddress<'_>,
    method_algorithm: ContentAddressMethodAlgorithm,
    computed: Option<ContentAddress>,
    references: &[String],
) -> Result<(), VerifyError> {
    let computed = computed.ok_or_else(|| VerifyError::NarCannotHaveContentAddressMethod {
        content_address: uploaded
            .content_address
            .map_or_else(|| method_algorithm.to_string(), |ca| ca.to_string()),
    })?;
    if let Some(stated) = uploaded.content_address
        && stated != computed
    {
        return Err(VerifyError::ContentAddressHashMismatch {
            stated: stated.to_string(),
            computed: computed.to_string(),
        });
    }
    let mut references = references
        .iter()
        .map(|reference| {
            StorePath::from_base_path(reference.rsplit('/').next().unwrap_or(reference)).map_err(
                |_| VerifyError::ClaimedReferenceNotStorePathWith32CharacterNix32Hash {
                    reference: reference.clone(),
                },
            )
        })
        .collect::<Result<StorePathSet, _>>()?;
    let base_name = uploaded.base_name();
    let name = base_name
        .split_once('-')
        .map_or(base_name, |(_, name)| name);
    let refers_to_itself =
        StorePath::from_base_path(base_name).is_ok_and(|own_path| references.remove(&own_path));
    let computed_path =
        path_for_with_self_reference(name, &computed, &references, refers_to_itself)
            .map_or_else(|error| error.to_string(), |path| path.to_string());
    if computed_path != base_name {
        return Err(VerifyError::ComputedStorePathDiffersFromUploadedStorePath {
            uploaded: uploaded.store_path.to_owned(),
            computed: computed_path,
        });
    }
    Ok(())
}

pub(crate) fn finish_sha256_context_to_nix32_string(hash: Context) -> Result<String, VerifyError> {
    let digest = Sha256::try_from(hash.finish())
        .map_err(|_| VerifyError::Store(anyhow::anyhow!("sha256 finalize produced non-sha256")))?;
    Ok(normalize_nar_hash(&digest.as_sri().to_string()))
}

fn normalize_client_hash_or_reject_if_not_sha256(claimed: &str) -> Result<String, VerifyError> {
    let normalized = normalize_nar_hash(claimed);
    if !normalized.starts_with("sha256:") {
        return Err(VerifyError::HashAlgorithmIsNotSha256 {
            expected: claimed.to_owned(),
        });
    }
    Ok(normalized)
}

struct NarDigestVerifier<'a> {
    claimed_store_path_references: &'a [String],
    reference_scanner: NarReferenceHashPartScanner<'a>,
    content_address_check: Option<(
        UploadedStorePathAndContentAddress<'a>,
        ContentAddressMethodAlgorithm,
        ContentAddressHasher,
    )>,
}

impl<'a> NarDigestVerifier<'a> {
    fn new(
        claimed_store_path_references: &'a [String],
        uploaded: Option<UploadedStorePathAndContentAddress<'a>>,
    ) -> Result<Self, VerifyError> {
        let reference_scanner = NarReferenceHashPartScanner::new(claimed_store_path_references)?;
        let content_address_check = match uploaded {
            Some(uploaded) => uploaded
                .content_address_method_and_hash_algorithm_to_check()?
                .map(|method_algorithm| {
                    let base_name = uploaded.base_name();
                    let refers_to_itself = claimed_store_path_references
                        .iter()
                        .any(|reference| reference.rsplit('/').next() == Some(base_name));
                    let hasher = match base_name.split_once('-') {
                        Some((own_hash, _)) if refers_to_itself => {
                            ContentAddressHasher::new_with_own_hash(method_algorithm, own_hash)
                        }
                        _ => ContentAddressHasher::new(method_algorithm),
                    };
                    (uploaded, method_algorithm, hasher)
                }),
            None => None,
        };
        Ok(Self {
            claimed_store_path_references,
            reference_scanner,
            content_address_check,
        })
    }

    fn feed(&mut self, chunk: &[u8]) {
        self.reference_scanner
            .feed_next_decoded_nar_bytes_chunk(chunk);
        if let Some((_, _, hasher)) = &mut self.content_address_check {
            hasher.feed(chunk);
        }
    }

    fn verify_references_and_content_address(self) -> Result<bool, VerifyError> {
        self.reference_scanner
            .finish_scan_and_error_on_first_unseen_reference_hash_part()?;
        let server_computed_store_path = self.content_address_check.is_some();
        if let Some((uploaded, method_algorithm, hasher)) = self.content_address_check {
            verify_content_address_and_uploaded_store_path(
                &uploaded,
                method_algorithm,
                hasher.finish(),
                self.claimed_store_path_references,
            )?;
        }
        Ok(server_computed_store_path)
    }
}

pub async fn verify_zstd_nar_stream_sha256_and_sizes_against_claims<R: AsyncRead + Unpin>(
    compressed: R,
    claimed: &ClientClaimedNarUploadHashesAndSizes<'_>,
) -> Result<ServerComputedNarAndCompressedFileHashesAndSizes, VerifyError> {
    let claimed_file_hash = normalize_client_hash_or_reject_if_not_sha256(claimed.file_hash)?;
    let claimed_nar_hash = normalize_client_hash_or_reject_if_not_sha256(claimed.nar_hash)?;
    let mut verifier = NarDigestVerifier::new(
        claimed.claimed_store_path_references,
        claimed.uploaded_nar_with_stated_content_address_to_check,
    )?;

    let computed = hash_compressed_nar_stream(compressed, claimed.file_size, |chunk, nar_size| {
        if nar_size > claimed.nar_size {
            return Err(VerifyError::DecodedNarLargerThanClaimedNarSize {
                limit: claimed.nar_size,
            });
        }
        verifier.feed(chunk);
        Ok(())
    })
    .await?;
    if computed.file_size != claimed.file_size {
        return Err(VerifyError::Size {
            expected: claimed.file_size,
            actual: computed.file_size,
        });
    }
    if computed.file_hash != claimed_file_hash {
        return Err(VerifyError::Hash {
            expected: claimed_file_hash,
            computed: computed.file_hash,
        });
    }
    if computed.nar_size != claimed.nar_size {
        return Err(VerifyError::DecodedNarSizeDiffersFromClaimedNarSize {
            expected: claimed.nar_size,
            actual: computed.nar_size,
        });
    }
    if computed.nar_hash != claimed_nar_hash {
        return Err(VerifyError::DecodedNarHashMismatch {
            expected: claimed_nar_hash,
            computed: computed.nar_hash,
        });
    }
    let server_computed_store_path = verifier.verify_references_and_content_address()?;

    Ok(ServerComputedNarAndCompressedFileHashesAndSizes {
        file_hash: computed.file_hash,
        file_size: computed.file_size,
        nar_hash: computed.nar_hash,
        nar_size: computed.nar_size,
        server_computed_store_path,
    })
}

struct CompressedNarMeasurements {
    file_hash: String,
    file_size: u64,
    nar_hash: String,
    nar_size: u64,
}

struct NarHasher {
    hash: Context,
    running: Option<JoinHandle<Context>>,
    waiting: Vec<Bytes>,
    waiting_bytes: usize,
}

impl NarHasher {
    fn new() -> Self {
        Self {
            hash: Context::new(Algorithm::SHA256),
            running: None,
            waiting: Vec::new(),
            waiting_bytes: 0,
        }
    }

    async fn feed(&mut self, chunk: Bytes) -> anyhow::Result<()> {
        self.waiting_bytes += chunk.len();
        self.waiting.push(chunk);
        if self.waiting_bytes >= HASH_BATCH_BYTES {
            self.hash_waiting_chunks().await?;
        }
        Ok(())
    }

    async fn hash_waiting_chunks(&mut self) -> anyhow::Result<()> {
        self.wait_for_running().await?;
        let mut hash = std::mem::replace(&mut self.hash, Context::new(Algorithm::SHA256));
        let chunks = std::mem::take(&mut self.waiting);
        self.waiting_bytes = 0;
        self.running = Some(tokio::task::spawn_blocking(move || {
            for chunk in chunks {
                hash.update(&chunk);
            }
            hash
        }));
        Ok(())
    }

    async fn wait_for_running(&mut self) -> anyhow::Result<()> {
        if let Some(running) = self.running.take() {
            self.hash = running.await?;
        }
        Ok(())
    }

    async fn finish(mut self) -> anyhow::Result<Context> {
        self.wait_for_running().await?;
        for chunk in self.waiting {
            self.hash.update(&chunk);
        }
        Ok(self.hash)
    }
}

async fn hash_compressed_nar_stream<R: AsyncRead + Unpin>(
    compressed: R,
    file_size_limit: u64,
    mut on_nar_chunk: impl FnMut(&[u8], u64) -> Result<(), VerifyError>,
) -> Result<CompressedNarMeasurements, VerifyError> {
    let mut decoder = nar_reader_from_zstd(BufReader::new(
        Sha256AndByteCountReaderWithClaimedSizeLimit::new(compressed, file_size_limit),
    ));
    let mut hasher = NarHasher::new();
    let mut nar_size = 0;
    let mut decoded = BytesMut::new();
    loop {
        decoded.reserve(NAR_CHUNK_BYTES);
        let chunk = match decoder.read_buf(&mut decoded).await {
            Ok(_) => decoded.split().freeze(),
            Err(e) => {
                let source = decoder.get_ref().get_ref();
                return Err(if source.len > source.limit {
                    VerifyError::CompressedUploadExceedsClaimedFileSize {
                        limit: source.limit,
                    }
                } else if source.storage_read_failed {
                    VerifyError::Store(e.into())
                } else {
                    VerifyError::UploadedFileIsNotValidZstd(e)
                });
            }
        };
        if chunk.is_empty() {
            break;
        }
        nar_size += chunk.len() as u64;
        on_nar_chunk(&chunk, nar_size)?;
        if nar_size > SHA256_THREAD_MIN_NAR_SIZE {
            hasher.feed(chunk).await?;
        } else {
            hasher.hash.update(&chunk);
        }
        tokio::task::yield_now().await;
    }

    let compressed = decoder.into_inner().into_inner();
    Ok(CompressedNarMeasurements {
        file_hash: finish_sha256_context_to_nix32_string(compressed.hash)?,
        file_size: compressed.len,
        nar_hash: finish_sha256_context_to_nix32_string(hasher.finish().await?)?,
        nar_size,
    })
}

pub struct CompressedNarCheck {
    digest: JoinSet<Option<NarDigest>>,
}

impl CompressedNarCheck {
    pub(crate) fn start<R: AsyncRead + Unpin + Send + 'static>(
        compressed: R,
        nar_size_limit: u64,
        slot: OwnedSemaphorePermit,
    ) -> Self {
        let mut digest = JoinSet::new();
        digest.spawn(async move {
            let _slot = slot;
            NarDigest::of(compressed, nar_size_limit).await
        });
        Self { digest }
    }

    pub(crate) async fn wait_for_verified_digest(
        mut self,
        claimed: &ClientClaimedNarUploadHashesAndSizes<'_>,
    ) -> Option<NarDigest> {
        let digest = self.digest.join_next().await?.ok()??;
        digest.proves_all_claims(claimed).then_some(digest)
    }
}

pub(crate) struct NarDigest {
    measurements: CompressedNarMeasurements,
    hash_parts: HashSet<[u8; NIX32_HASH_PART_CHARACTER_LENGTH]>,
}

impl NarDigest {
    async fn of<R: AsyncRead + Unpin>(compressed: R, nar_size_limit: u64) -> Option<Self> {
        let mut hash_parts = HashSet::new();
        let mut windows = Nix32WindowScanner::default();
        let measurements = hash_compressed_nar_stream(compressed, u64::MAX, |chunk, nar_size| {
            if nar_size > nar_size_limit {
                return Err(VerifyError::DecodedNarLargerThanClaimedNarSize {
                    limit: nar_size_limit,
                });
            }
            if hash_parts.len() < MAX_REMEMBERED_HASH_PARTS {
                windows.feed(chunk, |window| {
                    if hash_parts.len() < MAX_REMEMBERED_HASH_PARTS {
                        hash_parts
                            .extend(<[u8; NIX32_HASH_PART_CHARACTER_LENGTH]>::try_from(window));
                    }
                });
            }
            Ok(())
        })
        .await
        .ok()?;
        Some(Self {
            measurements,
            hash_parts,
        })
    }

    fn proves_all_claims(&self, claimed: &ClientClaimedNarUploadHashesAndSizes<'_>) -> bool {
        let equals = |claimed_hash, computed: &str| {
            normalize_client_hash_or_reject_if_not_sha256(claimed_hash)
                .is_ok_and(|claimed_hash| claimed_hash == computed)
        };
        self.measurements.file_size == claimed.file_size
            && self.measurements.nar_size == claimed.nar_size
            && equals(claimed.file_hash, &self.measurements.file_hash)
            && equals(claimed.nar_hash, &self.measurements.nar_hash)
            && NarReferenceHashPartScanner::new(claimed.claimed_store_path_references)
                .is_ok_and(|claimed| claimed.unseen.is_subset(&self.hash_parts))
    }
}

async fn file_hash_and_size(path: PathBuf) -> anyhow::Result<(String, u64)> {
    tokio::task::spawn_blocking(move || {
        let mut file = std::fs::File::open(path)?;
        let mut hash = Context::new(Algorithm::SHA256);
        let mut size = 0;
        let mut chunk = vec![0; 256 * 1024];
        loop {
            match file.read(&mut chunk)? {
                0 => break,
                read => {
                    hash.update(&chunk[..read]);
                    size += read as u64;
                }
            }
        }
        Ok((finish_sha256_context_to_nix32_string(hash)?, size))
    })
    .await?
}

pub async fn verify_received_nar_file_against_claims(
    check: Option<CompressedNarCheck>,
    path: &Path,
    claimed: &ClientClaimedNarUploadHashesAndSizes<'_>,
) -> Result<ServerComputedNarAndCompressedFileHashesAndSizes, VerifyError> {
    let has_content_address = match claimed.uploaded_nar_with_stated_content_address_to_check {
        Some(uploaded) => uploaded
            .content_address_method_and_hash_algorithm_to_check()?
            .is_some(),
        None => false,
    };
    if let Some(check) = check.filter(|_| !has_content_address)
        && let Some(NarDigest { measurements, .. }) = check.wait_for_verified_digest(claimed).await
    {
        let (file_hash, file_size) = file_hash_and_size(path.to_owned()).await?;
        if file_hash == measurements.file_hash && file_size == measurements.file_size {
            return Ok(ServerComputedNarAndCompressedFileHashesAndSizes {
                file_hash,
                file_size,
                nar_hash: measurements.nar_hash,
                nar_size: measurements.nar_size,
                server_computed_store_path: false,
            });
        }
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|error| VerifyError::Store(error.into()))?;
    verify_zstd_nar_stream_sha256_and_sizes_against_claims(file, claimed).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::content_addressed_store_path_from_name_address_references::path_for;
    use harmonia_utils_hash::Hash;
    use std::sync::Arc;

    const NAR: &[u8] = b"gradient nar integrity check";
    const BLAKE3: &str = "blake3:11cxppanr71mzl1xnyax8rccaj5milx2fx9vnvzk6la672nb6dv4";

    fn zstd_compress_nar_bytes(nar: &[u8]) -> Vec<u8> {
        zstd::encode_all(nar, 3).unwrap()
    }

    fn expected_sri_sha256_hashes_for_compressed_file_and_nar(
        compressed: &[u8],
        nar: &[u8],
    ) -> (String, String) {
        (file_hash_sri(compressed), file_hash_sri(nar))
    }

    async fn run_zstd_nar_verifier_with_claimed_hashes_and_sizes(
        compressed: &[u8],
        file_hash: &str,
        file_size: u64,
        nar_hash: &str,
        nar_size: u64,
    ) -> Result<ServerComputedNarAndCompressedFileHashesAndSizes, VerifyError> {
        verify_zstd_nar_stream_sha256_and_sizes_against_claims(
            compressed,
            &ClientClaimedNarUploadHashesAndSizes {
                file_hash,
                file_size,
                nar_hash,
                nar_size,
                claimed_store_path_references: &[],
                uploaded_nar_with_stated_content_address_to_check: None,
            },
        )
        .await
    }

    const REFERENCED_HASH_PART: &str = "0c9w7q7v4lkmn4ir1a3ciaclnh2hwzxm";
    const SELF_HASH_PART: &str = "1bnnhb0pfx49mg15fmk3jx34wj8j24yg";

    async fn verify_nar_with_claimed_references(
        nar: &[u8],
        references: &[String],
    ) -> Result<ServerComputedNarAndCompressedFileHashesAndSizes, VerifyError> {
        let compressed = zstd_compress_nar_bytes(nar);
        verify_zstd_nar_stream_sha256_and_sizes_against_claims(
            compressed.as_slice(),
            &ClientClaimedNarUploadHashesAndSizes {
                file_hash: &file_hash_sri(&compressed),
                file_size: compressed.len() as u64,
                nar_hash: &file_hash_sri(nar),
                nar_size: nar.len() as u64,
                claimed_store_path_references: references,
                uploaded_nar_with_stated_content_address_to_check: None,
            },
        )
        .await
    }

    #[tokio::test]
    async fn claimed_reference_present_in_nar_and_self_reference_pass() {
        let nar = format!(
            "prefix /nix/store/{REFERENCED_HASH_PART}-dep/lib and /nix/store/{SELF_HASH_PART}-self"
        );
        let references = [
            format!("/nix/store/{REFERENCED_HASH_PART}-dep"),
            format!("{SELF_HASH_PART}-self"),
        ];
        verify_nar_with_claimed_references(nar.as_bytes(), &references)
            .await
            .expect("Every claimed reference occurs in the NAR");
    }

    #[tokio::test]
    async fn claimed_reference_absent_from_nar_is_refused() {
        let nar = format!("only /nix/store/{SELF_HASH_PART}-self");
        let reference = format!("/nix/store/{REFERENCED_HASH_PART}-dep");
        let error =
            verify_nar_with_claimed_references(nar.as_bytes(), std::slice::from_ref(&reference))
                .await
                .unwrap_err();
        assert!(
            matches!(&error, VerifyError::ReferenceNotInDecodedNar { reference: r } if *r == reference)
        );
        assert!(error.is_caused_by_uploader());
    }

    #[tokio::test]
    async fn claimed_reference_that_is_not_a_store_path_is_refused() {
        let error = verify_nar_with_claimed_references(b"nar", &["not-a-store-path".to_owned()])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            VerifyError::ClaimedReferenceNotStorePathWith32CharacterNix32Hash { .. }
        ));
    }

    #[test]
    fn scanner_finds_claimed_reference_hash_part_across_one_byte_chunks() {
        let references = [format!("/nix/store/{REFERENCED_HASH_PART}-dep")];
        let nar = format!("x{REFERENCED_HASH_PART}y");
        let mut scanner = NarReferenceHashPartScanner::new(&references).unwrap();
        for byte in nar.as_bytes() {
            scanner.feed_next_decoded_nar_bytes_chunk(std::slice::from_ref(byte));
        }
        scanner
            .finish_scan_and_error_on_first_unseen_reference_hash_part()
            .expect("A hash part across 32 chunks is found");
    }

    #[tokio::test]
    async fn claimed_reference_spanning_the_read_buffer_boundary_is_found() {
        let mut nar = vec![b' '; 256 * 1024 - 10];
        nar.extend_from_slice(REFERENCED_HASH_PART.as_bytes());
        nar.extend_from_slice(&[b' '; 64]);
        verify_nar_with_claimed_references(
            &nar,
            &[format!("/nix/store/{REFERENCED_HASH_PART}-dep")],
        )
        .await
        .expect("A hash part across two reads is found");
    }

    #[tokio::test]
    async fn honest_claims_return_server_computed_hashes_and_sizes() {
        let bytes = zstd_compress_nar_bytes(NAR);
        let (file_hash, nar_hash) =
            expected_sri_sha256_hashes_for_compressed_file_and_nar(&bytes, NAR);
        let facts = run_zstd_nar_verifier_with_claimed_hashes_and_sizes(
            &bytes,
            &file_hash,
            bytes.len() as u64,
            &nar_hash,
            NAR.len() as u64,
        )
        .await
        .unwrap();
        assert_eq!(facts.file_hash(), normalize_nar_hash(&file_hash));
        assert_eq!(facts.nar_hash(), normalize_nar_hash(&nar_hash));
        assert_eq!(facts.file_size(), bytes.len() as u64);
        assert_eq!(facts.nar_size(), NAR.len() as u64);
    }

    #[tokio::test]
    async fn claimed_nar_hash_of_other_content_gives_nar_hash_mismatch_error() {
        let bytes = zstd_compress_nar_bytes(NAR);
        let (file_hash, _) = expected_sri_sha256_hashes_for_compressed_file_and_nar(&bytes, NAR);
        let other = file_hash_sri(b"gradient nar integrity CHECK");
        assert!(matches!(
            run_zstd_nar_verifier_with_claimed_hashes_and_sizes(
                &bytes,
                &file_hash,
                bytes.len() as u64,
                &other,
                NAR.len() as u64
            )
            .await
            .unwrap_err(),
            VerifyError::DecodedNarHashMismatch { .. }
        ));
    }

    #[tokio::test]
    async fn every_byte_of_a_large_nar_counts_for_its_hash() {
        let nar = [NAR.repeat(400_000), REFERENCED_HASH_PART.into()].concat();
        let bytes = zstd_compress_nar_bytes(&nar);
        let file_hash = file_hash_sri(&bytes);
        let references = [format!("/nix/store/{REFERENCED_HASH_PART}-dep")];
        let verify = async |nar_hash: &str| {
            let claimed = ClientClaimedNarUploadHashesAndSizes {
                file_hash: &file_hash,
                file_size: bytes.len() as u64,
                nar_hash,
                nar_size: nar.len() as u64,
                claimed_store_path_references: &references,
                uploaded_nar_with_stated_content_address_to_check: None,
            };
            let check = start_check(std::io::Cursor::new(bytes.clone()), nar.len() as u64);
            (
                verify_zstd_nar_stream_sha256_and_sizes_against_claims(&bytes[..], &claimed).await,
                check.wait_for_verified_digest(&claimed).await.is_some(),
            )
        };

        let (verified, proven) = verify(&file_hash_sri(&nar)).await;
        assert_eq!(
            verified.unwrap().nar_hash(),
            normalize_nar_hash(&file_hash_sri(&nar))
        );
        assert!(proven);

        for changed in [0, nar.len() / 2, nar.len() - 1] {
            let mut other = nar.clone();
            other[changed] ^= 1;
            let (verified, proven) = verify(&file_hash_sri(&other)).await;
            assert!(matches!(
                verified,
                Err(VerifyError::DecodedNarHashMismatch { .. })
            ));
            assert!(!proven);
        }
    }

    #[tokio::test]
    async fn read_aborts_when_decoded_bytes_exceed_claimed_nar_size() {
        let bomb = vec![0u8; 8 * 1024 * 1024];
        let bytes = zstd_compress_nar_bytes(&bomb);
        let (file_hash, nar_hash) =
            expected_sri_sha256_hashes_for_compressed_file_and_nar(&bytes, &bomb);
        assert!(matches!(
            run_zstd_nar_verifier_with_claimed_hashes_and_sizes(
                &bytes,
                &file_hash,
                bytes.len() as u64,
                &nar_hash,
                1024
            )
            .await
            .unwrap_err(),
            VerifyError::DecodedNarLargerThanClaimedNarSize { limit: 1024 }
        ));
    }

    #[tokio::test]
    async fn compressed_bytes_over_claimed_file_size_aborts_read() {
        let bytes = zstd_compress_nar_bytes(NAR);
        let (file_hash, nar_hash) =
            expected_sri_sha256_hashes_for_compressed_file_and_nar(&bytes, NAR);
        assert!(matches!(
            run_zstd_nar_verifier_with_claimed_hashes_and_sizes(
                &bytes,
                &file_hash,
                4,
                &nar_hash,
                NAR.len() as u64
            )
            .await
            .unwrap_err(),
            VerifyError::CompressedUploadExceedsClaimedFileSize { limit: 4 }
        ));
    }

    #[tokio::test]
    async fn test_compressed_bytes_with_trailing_garbage_are_refused_as_uploader_error() {
        let bytes = zstd_compress_nar_bytes(NAR);
        let (file_hash, nar_hash) =
            expected_sri_sha256_hashes_for_compressed_file_and_nar(&bytes, NAR);
        let mut tampered = bytes.clone();
        tampered.push(0);
        let err = run_zstd_nar_verifier_with_claimed_hashes_and_sizes(
            &tampered,
            &file_hash,
            tampered.len() as u64,
            &nar_hash,
            NAR.len() as u64,
        )
        .await
        .unwrap_err();
        assert!(err.is_caused_by_uploader(), "{err}");
    }

    #[tokio::test]
    async fn rejects_non_zstd_bytes() {
        let (file_hash, nar_hash) =
            expected_sri_sha256_hashes_for_compressed_file_and_nar(NAR, NAR);
        assert!(matches!(
            run_zstd_nar_verifier_with_claimed_hashes_and_sizes(
                NAR,
                &file_hash,
                NAR.len() as u64,
                &nar_hash,
                NAR.len() as u64
            )
            .await
            .unwrap_err(),
            VerifyError::UploadedFileIsNotValidZstd(_)
        ));
    }

    #[tokio::test]
    async fn claimed_hash_other_than_sha256_is_refused() {
        let bytes = zstd_compress_nar_bytes(NAR);
        let (file_hash, nar_hash) =
            expected_sri_sha256_hashes_for_compressed_file_and_nar(&bytes, NAR);
        for (file, nar) in [(BLAKE3, nar_hash.as_str()), (file_hash.as_str(), BLAKE3)] {
            assert!(matches!(
                run_zstd_nar_verifier_with_claimed_hashes_and_sizes(
                    &bytes,
                    file,
                    bytes.len() as u64,
                    nar,
                    NAR.len() as u64
                )
                .await
                .unwrap_err(),
                VerifyError::HashAlgorithmIsNotSha256 { .. }
            ));
        }
    }

    fn start_check(
        compressed: impl AsyncRead + Unpin + Send + 'static,
        nar_size_limit: u64,
    ) -> CompressedNarCheck {
        let slot = Arc::new(tokio::sync::Semaphore::new(1)).try_acquire_owned();
        CompressedNarCheck::start(compressed, nar_size_limit, slot.unwrap())
    }

    #[tokio::test]
    async fn a_check_keeps_its_slot_until_it_ends() {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let slot = Arc::clone(&slots).try_acquire_owned().unwrap();
        let (mut upload, compressed) = tokio::io::duplex(1024);
        let nar = zstd_compress_nar_bytes(NAR);
        let _check = CompressedNarCheck::start(compressed, NAR.len() as u64, slot);
        tokio::io::AsyncWriteExt::write_all(&mut upload, &nar)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(slots.available_permits(), 0);

        drop(upload);

        let freed = tokio::time::timeout(std::time::Duration::from_secs(5), slots.acquire());
        assert!(freed.await.is_ok());
    }

    struct ReceivedNar {
        compressed: Vec<u8>,
        file_hash: String,
        nar_hash: String,
        nar_size: u64,
        references: Vec<String>,
    }

    impl ReceivedNar {
        fn of(nar: &[u8]) -> Self {
            let compressed = zstd_compress_nar_bytes(nar);
            let (file_hash, nar_hash) =
                expected_sri_sha256_hashes_for_compressed_file_and_nar(&compressed, nar);
            Self {
                compressed,
                file_hash,
                nar_hash,
                nar_size: nar.len() as u64,
                references: Vec::new(),
            }
        }

        fn claims(&self) -> ClientClaimedNarUploadHashesAndSizes<'_> {
            ClientClaimedNarUploadHashesAndSizes {
                file_hash: &self.file_hash,
                file_size: self.compressed.len() as u64,
                nar_hash: &self.nar_hash,
                nar_size: self.nar_size,
                claimed_store_path_references: &self.references,
                uploaded_nar_with_stated_content_address_to_check: None,
            }
        }

        fn check(&self) -> CompressedNarCheck {
            start_check(std::io::Cursor::new(self.compressed.clone()), self.nar_size)
        }

        async fn check_proves_its_claims(&self) -> bool {
            self.check()
                .wait_for_verified_digest(&self.claims())
                .await
                .is_some()
        }

        async fn verify_file(
            &self,
            file: &[u8],
        ) -> Result<ServerComputedNarAndCompressedFileHashesAndSizes, VerifyError> {
            let received = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(received.path(), file).unwrap();
            verify_received_nar_file_against_claims(
                Some(self.check()),
                received.path(),
                &self.claims(),
            )
            .await
        }
    }

    #[tokio::test]
    async fn the_check_during_the_upload_proves_honest_claims() {
        let mut received = ReceivedNar::of(
            format!("lib /nix/store/{REFERENCED_HASH_PART}-dep/lib {SELF_HASH_PART}").as_bytes(),
        );
        received.references = vec![format!("{REFERENCED_HASH_PART}-dep")];
        assert!(received.check_proves_its_claims().await);
        let after_the_upload = verify_zstd_nar_stream_sha256_and_sizes_against_claims(
            received.compressed.as_slice(),
            &received.claims(),
        )
        .await
        .unwrap();
        assert_eq!(
            received.verify_file(&received.compressed).await.unwrap(),
            after_the_upload
        );
    }

    #[tokio::test]
    async fn the_check_during_the_upload_proves_no_wrong_claim() {
        let other_hash = file_hash_sri(b"other");
        let wrong_claims: [fn(&mut ReceivedNar, String); 5] = [
            |received, other_hash| received.nar_hash = other_hash,
            |received, other_hash| received.file_hash = other_hash,
            |received, _| received.nar_size += 1,
            |received, _| received.nar_size -= 1,
            |received, _| received.references = vec![format!("{REFERENCED_HASH_PART}-dep")],
        ];
        for (index, claim_wrongly) in wrong_claims.into_iter().enumerate() {
            let mut received = ReceivedNar::of(NAR);
            claim_wrongly(&mut received, other_hash.clone());
            assert!(!received.check_proves_its_claims().await, "claim {index}");
            let error = received
                .verify_file(&received.compressed)
                .await
                .expect_err("a wrong claim is refused");
            assert!(error.is_caused_by_uploader(), "claim {index}: {error}");
        }
    }

    #[tokio::test]
    async fn a_file_changed_after_its_check_is_refused() {
        let received = ReceivedNar::of(NAR);
        let changed = zstd_compress_nar_bytes(b"gradient nar integrity CHECK");
        let cut_off = &received.compressed[..received.compressed.len() - 1];
        for file in [changed.as_slice(), cut_off, &[]] {
            assert!(received.verify_file(file).await.is_err());
        }
    }

    #[tokio::test]
    async fn a_cut_off_upload_proves_nothing() {
        let received = ReceivedNar::of(NAR);
        let cut_off = received.compressed[..received.compressed.len() - 1].to_vec();
        let check = start_check(std::io::Cursor::new(cut_off), received.nar_size);
        assert!(
            check
                .wait_for_verified_digest(&received.claims())
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_stated_content_address_needs_the_complete_verification() {
        let nar = build_regular_file_nar_bytes_with_contents(b"tarball bytes").await;
        let received = ReceivedNar::of(&nar);
        let wrong = ContentAddress::NixArchive(Hash::SHA256(Sha256::digest(b"other")));
        let store_path =
            test_store_path_from_name_content_address_and_references("source", &wrong, &[]);
        let claims = ClientClaimedNarUploadHashesAndSizes {
            uploaded_nar_with_stated_content_address_to_check: Some(
                UploadedStorePathAndContentAddress {
                    store_path: &store_path,
                    content_address: Some(wrong),
                },
            ),
            ..received.claims()
        };
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &received.compressed).unwrap();
        assert!(matches!(
            verify_received_nar_file_against_claims(Some(received.check()), file.path(), &claims)
                .await,
            Err(VerifyError::ContentAddressHashMismatch { .. })
        ));
    }

    #[tokio::test]
    async fn the_check_remembers_a_limited_number_of_hash_parts() {
        let hash_parts: String = (0..=MAX_REMEMBERED_HASH_PARTS)
            .map(|number| format!("{number:032} "))
            .collect();
        let mut received = ReceivedNar::of(hash_parts.as_bytes());
        received.references = vec![format!("{MAX_REMEMBERED_HASH_PARTS:032}-dep")];
        assert!(!received.check_proves_its_claims().await);
        received
            .verify_file(&received.compressed)
            .await
            .expect("the complete verification has no such limit");
    }

    #[tokio::test]
    async fn the_check_stops_once_the_nar_is_larger_than_claimed() {
        let compressed_zeros = zstd_compress_nar_bytes(&vec![0u8; 1 << 20]);
        let compressed_zeros = bytes::Bytes::from(compressed_zeros);
        let endless = futures::StreamExt::map(
            futures::stream::repeat(compressed_zeros),
            Ok::<_, std::io::Error>,
        );
        let received = ReceivedNar::of(NAR);
        let endless = tokio_util::io::StreamReader::new(endless);
        let check = start_check(endless, received.nar_size);
        let digest = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            check.wait_for_verified_digest(&received.claims()),
        )
        .await
        .expect("the check ends");
        assert!(digest.is_none());
    }

    async fn build_regular_file_nar_bytes_with_contents(contents: &[u8]) -> Vec<u8> {
        use futures::TryStreamExt as _;
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), contents).unwrap();
        let chunks: Vec<_> = harmonia_file_nar::NarByteStream::new(file.path().to_path_buf())
            .try_collect()
            .await
            .unwrap();
        chunks.concat()
    }

    async fn run_nar_verifier_on_bytes_with_uploaded_path_and_optional_stated_content_address(
        nar: &[u8],
        store_path: &str,
        content_address: Option<ContentAddress>,
        references: &[String],
    ) -> Result<ServerComputedNarAndCompressedFileHashesAndSizes, VerifyError> {
        let compressed = zstd_compress_nar_bytes(nar);
        verify_zstd_nar_stream_sha256_and_sizes_against_claims(
            compressed.as_slice(),
            &ClientClaimedNarUploadHashesAndSizes {
                file_hash: &file_hash_sri(&compressed),
                file_size: compressed.len() as u64,
                nar_hash: &file_hash_sri(nar),
                nar_size: nar.len() as u64,
                claimed_store_path_references: references,
                uploaded_nar_with_stated_content_address_to_check: Some(
                    UploadedStorePathAndContentAddress {
                        store_path,
                        content_address,
                    },
                ),
            },
        )
        .await
    }

    fn test_store_path_from_name_content_address_and_references(
        name: &str,
        ca: &ContentAddress,
        references: &[String],
    ) -> String {
        let references = references
            .iter()
            .map(|r| StorePath::from_base_path(r.trim_start_matches("/nix/store/")).unwrap())
            .collect();
        format!("/nix/store/{}", path_for(name, ca, &references).unwrap())
    }

    fn sample_derivation_text_with_one_reference_path_and_reference_paths() -> (Vec<u8>, Vec<String>)
    {
        let reference = format!("/nix/store/{REFERENCED_HASH_PART}-builder.sh");
        let text = format!(
            "Derive([(\"out\",\"\",\"\",\"\")],[],[\"{reference}\"],\"x86_64-linux\",\"/bin/sh\",[],[])"
        );
        (text.into_bytes(), vec![reference])
    }

    #[tokio::test]
    async fn an_inline_derivation_nar_is_compressed_like_a_worker_push_and_proves_its_store_path() {
        let (text, references) =
            sample_derivation_text_with_one_reference_path_and_reference_paths();
        let nar = build_regular_file_nar_bytes_with_contents(&text).await;
        let ca = ContentAddress::Text(Sha256::digest(&text));
        let store_path =
            test_store_path_from_name_content_address_and_references("hello.drv", &ca, &references);

        let (compressed, hashes) = compress_nar_and_compute_hashes_and_sizes(
            &nar,
            &references,
            UploadedStorePathAndContentAddress {
                store_path: &store_path,
                content_address: Some(ca),
            },
        )
        .unwrap();

        assert_eq!(
            compressed,
            zstd::encode_all(nar.as_slice(), NAR_ZSTD_LEVEL).unwrap()
        );
        assert!(hashes.server_computed_store_path());
    }

    #[tokio::test]
    async fn content_address_of_a_nix_built_path_that_refers_to_itself_is_verified() {
        let store_path = "/nix/store/6hq42kcs3m6a9cv31m6mkfz0iql1r9zm-self";
        let content_address = "fixed:r:sha256:1wammgn07x6zn9hkbr1lx86smlkabr2vbvai16cp69ywlp0ia1wh"
            .parse::<ContentAddress>()
            .unwrap();
        let references = [store_path.to_owned()];
        let own_text = format!("{store_path}\n");
        let changed_text = format!("{store_path}!");
        for (text, valid) in [(own_text, true), (changed_text, false)] {
            let nar = build_regular_file_nar_bytes_with_contents(text.as_bytes()).await;
            let result =
                run_nar_verifier_on_bytes_with_uploaded_path_and_optional_stated_content_address(
                    &nar,
                    store_path,
                    Some(content_address),
                    &references,
                )
                .await;
            match result {
                Ok(hashes) => assert!(valid && hashes.server_computed_store_path()),
                Err(error) => assert!(
                    !valid && matches!(error, VerifyError::ContentAddressHashMismatch { .. }),
                    "{error}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn derivation_text_that_does_not_give_its_store_path_is_refused() {
        let (text, references) =
            sample_derivation_text_with_one_reference_path_and_reference_paths();
        let nar = build_regular_file_nar_bytes_with_contents(&text).await;
        let other = ContentAddress::Text(Sha256::digest(b"other derivation text"));
        let store_path = test_store_path_from_name_content_address_and_references(
            "hello.drv",
            &other,
            &references,
        );
        for stated in [None, Some(other)] {
            let error =
                run_nar_verifier_on_bytes_with_uploaded_path_and_optional_stated_content_address(
                    &nar,
                    &store_path,
                    stated,
                    &references,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(
                    error,
                    VerifyError::ComputedStorePathDiffersFromUploadedStorePath { .. }
                        | VerifyError::ContentAddressHashMismatch { .. }
                ),
                "{error}"
            );
            assert!(error.is_caused_by_uploader());
        }
    }

    #[tokio::test]
    async fn derivation_store_path_matching_derivation_text_and_references_passes_with_and_without_text_content_address()
     {
        let (text, references) =
            sample_derivation_text_with_one_reference_path_and_reference_paths();
        let nar = build_regular_file_nar_bytes_with_contents(&text).await;
        let ca = ContentAddress::Text(Sha256::digest(&text));
        let store_path =
            test_store_path_from_name_content_address_and_references("hello.drv", &ca, &references);
        for stated in [None, Some(ca)] {
            run_nar_verifier_on_bytes_with_uploaded_path_and_optional_stated_content_address(
                &nar,
                &store_path,
                stated,
                &references,
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn refuses_derivation_stating_fixed_non_text_content_address() {
        let (text, _) = sample_derivation_text_with_one_reference_path_and_reference_paths();
        let nar = build_regular_file_nar_bytes_with_contents(&text).await;
        let ca = ContentAddress::Flat(Hash::SHA256(Sha256::digest(&text)));
        let store_path =
            test_store_path_from_name_content_address_and_references("hello.drv", &ca, &[]);
        let error =
            run_nar_verifier_on_bytes_with_uploaded_path_and_optional_stated_content_address(
                &nar,
                &store_path,
                Some(ca),
                &[],
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, VerifyError::DrvPathHasNonTextContentAddress { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn rejects_fixed_output_path_with_mismatched_content_address_hash() {
        let nar = build_regular_file_nar_bytes_with_contents(b"tarball bytes").await;
        let claimed = Sha256::digest(b"the tarball the hash was taken from");
        for ca in [
            ContentAddress::Flat(Hash::SHA256(claimed)),
            ContentAddress::NixArchive(Hash::SHA256(claimed)),
            ContentAddress::Git(Hash::SHA256(claimed)),
        ] {
            let store_path =
                test_store_path_from_name_content_address_and_references("source.tar.gz", &ca, &[]);
            let error =
                run_nar_verifier_on_bytes_with_uploaded_path_and_optional_stated_content_address(
                    &nar,
                    &store_path,
                    Some(ca),
                    &[],
                )
                .await
                .unwrap_err();
            assert!(
                matches!(error, VerifyError::ContentAddressHashMismatch { .. }),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn honest_flat_recursive_and_git_fixed_output_uploads_pass_content_address_check() {
        let contents = b"tarball bytes";
        let nar = build_regular_file_nar_bytes_with_contents(contents).await;
        for ca in [
            ContentAddress::Flat(Hash::SHA256(Sha256::digest(contents))),
            ContentAddress::NixArchive(Hash::SHA256(Sha256::digest(&nar))),
            ContentAddress::Git(Algorithm::SHA1.digest(b"blob 13\0tarball bytes")),
        ] {
            let store_path =
                test_store_path_from_name_content_address_and_references("source.tar.gz", &ca, &[]);
            run_nar_verifier_on_bytes_with_uploaded_path_and_optional_stated_content_address(
                &nar,
                &store_path,
                Some(ca),
                &[],
            )
            .await
            .unwrap_or_else(|error| panic!("{ca}: {error}"));
        }
    }

    #[tokio::test]
    async fn refuses_text_content_address_for_nar_without_single_regular_file() {
        use futures::TryStreamExt as _;
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("a"), b"a").unwrap();
        let chunks: Vec<_> = harmonia_file_nar::NarByteStream::new(directory.path().to_path_buf())
            .try_collect()
            .await
            .unwrap();
        let nar = chunks.concat();
        let ca = ContentAddress::Text(Sha256::digest(b"a"));
        let store_path =
            test_store_path_from_name_content_address_and_references("hello.drv", &ca, &[]);
        let error =
            run_nar_verifier_on_bytes_with_uploaded_path_and_optional_stated_content_address(
                &nar,
                &store_path,
                None,
                &[],
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, VerifyError::NarCannotHaveContentAddressMethod { .. }),
            "{error}"
        );
    }
}
