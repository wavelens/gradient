/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::io;
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use bytes::Bytes;
use futures::{Stream, TryStreamExt as _};
use gradient_wire::PROTO_VERSIONS;
use gradient_wire::codec::Proto as _;
use gradient_wire::messages::{BuildProgressPhase, chunk_by_encoded_size};
use gradient_wire::types::{FileHash, HashAlgorithm, HashValue, OutputPathHashes};
use harmonia_file_nar::{NarByteStream, NarEvent, parse_nar_stream};
use sha2::Digest as _;
use tokio::io::AsyncBufReadExt as _;

use crate::proto::prefetch::pull_cached;

use super::compute::{RunningComputeJob, Step};
use super::failure::{self, BuildError};
use super::named_outputs;

enum RunningHash {
    Blake3(Box<blake3::Hasher>),
    Sha512(sha2::Sha512),
    Md5(md5::Md5),
    Sha1(sha1::Sha1),
    Sha384(sha2::Sha384),
}

impl RunningHash {
    fn new(algorithm: HashAlgorithm) -> Self {
        match algorithm {
            HashAlgorithm::Blake3 => Self::Blake3(Box::default()),
            HashAlgorithm::Sha512 => Self::Sha512(sha2::Sha512::new()),
            HashAlgorithm::Md5 => Self::Md5(md5::Md5::new()),
            HashAlgorithm::Sha1 => Self::Sha1(sha1::Sha1::new()),
            HashAlgorithm::Sha384 => Self::Sha384(sha2::Sha384::new()),
        }
    }

    fn start_all(algorithms: &[HashAlgorithm]) -> Vec<Self> {
        algorithms.iter().copied().map(Self::new).collect()
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Blake3(hasher) => {
                hasher.update(data);
            }
            Self::Sha512(hasher) => hasher.update(data),
            Self::Md5(hasher) => hasher.update(data),
            Self::Sha1(hasher) => hasher.update(data),
            Self::Sha384(hasher) => hasher.update(data),
        }
    }

    fn finish(self) -> HashValue {
        let (algorithm, hex) = match self {
            Self::Blake3(hasher) => (
                HashAlgorithm::Blake3,
                hasher.finalize().to_hex().to_string(),
            ),
            Self::Sha512(hasher) => (HashAlgorithm::Sha512, hex::encode(hasher.finalize())),
            Self::Md5(hasher) => (HashAlgorithm::Md5, hex::encode(hasher.finalize())),
            Self::Sha1(hasher) => (HashAlgorithm::Sha1, hex::encode(hasher.finalize())),
            Self::Sha384(hasher) => (HashAlgorithm::Sha384, hex::encode(hasher.finalize())),
        };
        HashValue { algorithm, hex }
    }
}

fn update_all(hashers: &mut [RunningHash], data: &[u8]) {
    for hasher in hashers {
        hasher.update(data);
    }
}

fn finish_all(hashers: Vec<RunningHash>) -> Vec<HashValue> {
    hashers.into_iter().map(RunningHash::finish).collect()
}

fn join_relative_path(directories: &[Option<String>], name: &[u8]) -> Option<String> {
    let mut parts = Vec::with_capacity(directories.len());
    for directory in directories.iter().skip(1) {
        parts.push(directory.as_deref()?);
    }
    let name = std::str::from_utf8(name).ok()?;
    if !name.is_empty() {
        parts.push(name);
    }
    Some(parts.join("/"))
}

pub(crate) async fn hash_nar_stream<S>(
    nar: S,
    nar_algorithms: &[HashAlgorithm],
    file_algorithms: &[HashAlgorithm],
) -> io::Result<OutputPathHashes>
where
    S: Stream<Item = io::Result<Bytes>> + Unpin,
{
    let mut nar_sha256 = sha2::Sha256::new();
    let mut nar_hashers = RunningHash::start_all(nar_algorithms);
    let mut files = Vec::new();
    let mut skipped_non_utf8_files = 0u32;
    {
        let tapped = nar.inspect_ok(|chunk| {
            nar_sha256.update(chunk);
            update_all(&mut nar_hashers, chunk);
        });
        let mut events = std::pin::pin!(parse_nar_stream(tapped));
        let mut directories: Vec<Option<String>> = Vec::new();
        while let Some(event) = events.try_next().await? {
            match event {
                NarEvent::StartDirectory { name } => {
                    directories.push(std::str::from_utf8(&name).ok().map(str::to_owned));
                }
                NarEvent::EndDirectory => {
                    directories.pop();
                }
                NarEvent::Symlink { .. } => {}
                NarEvent::File { name, reader, .. } => {
                    if file_algorithms.is_empty() {
                        continue;
                    }
                    let Some(path) = join_relative_path(&directories, &name) else {
                        skipped_non_utf8_files = skipped_non_utf8_files.saturating_add(1);
                        continue;
                    };
                    let mut reader = std::pin::pin!(reader);
                    let mut hashers = RunningHash::start_all(file_algorithms);
                    loop {
                        let chunk = reader.fill_buf().await?;
                        if chunk.is_empty() {
                            break;
                        }
                        update_all(&mut hashers, chunk);
                        let read = chunk.len();
                        reader.consume(read);
                    }
                    files.push(FileHash {
                        path,
                        hashes: finish_all(hashers),
                    });
                }
            }
        }
    }
    Ok(OutputPathHashes {
        store_path: String::new(),
        nar_hash: gradient_worker_client::nar::sha256_digest_nix32(&nar_sha256.finalize()),
        nar: finish_all(nar_hashers),
        files,
        complete_file_algorithms: file_algorithms.to_vec(),
        skipped_non_utf8_files,
    })
}

pub(crate) async fn hash_store_path(
    store_path: String,
    nar_algorithms: Vec<HashAlgorithm>,
    file_algorithms: Vec<HashAlgorithm>,
) -> Result<OutputPathHashes> {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let nar = NarByteStream::new(PathBuf::from(&store_path));
        let mut hashes = runtime
            .block_on(hash_nar_stream(nar, &nar_algorithms, &file_algorithms))
            .with_context(|| format!("hash the NAR of {store_path}"))?;
        hashes.store_path = store_path;
        Ok(hashes)
    })
    .await?
}

fn report_size(report: &OutputPathHashes) -> usize {
    report
        .encoded_size(*PROTO_VERSIONS.end())
        .unwrap_or(usize::MAX)
}

fn split_hash_report_by_file_budget(
    report: OutputPathHashes,
    file_budget: usize,
) -> Vec<OutputPathHashes> {
    let OutputPathHashes {
        store_path,
        nar_hash,
        nar,
        files,
        complete_file_algorithms,
        skipped_non_utf8_files,
    } = report;
    let mut file_groups = chunk_by_encoded_size(files, file_budget, |file| {
        file.encoded_size(*PROTO_VERSIONS.end())
            .unwrap_or(usize::MAX)
    });
    if file_groups.is_empty() {
        file_groups.push(Vec::new());
    }
    let last = file_groups.len() - 1;
    let mut nar = Some(nar);
    file_groups
        .into_iter()
        .enumerate()
        .map(|(index, files)| {
            let is_last = index == last;
            OutputPathHashes {
                store_path: store_path.clone(),
                nar_hash: nar_hash.clone(),
                nar: nar.take().unwrap_or_default(),
                files,
                complete_file_algorithms: if is_last {
                    complete_file_algorithms.clone()
                } else {
                    Vec::new()
                },
                skipped_non_utf8_files: if is_last { skipped_non_utf8_files } else { 0 },
            }
        })
        .collect()
}

pub(crate) fn split_hash_reports_by_size(
    reports: Vec<OutputPathHashes>,
    budget: usize,
) -> Vec<Vec<OutputPathHashes>> {
    let pieces = reports
        .into_iter()
        .flat_map(|report| split_hash_report_by_file_budget(report, budget / 2))
        .collect();
    chunk_by_encoded_size(pieces, budget, report_size)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Hash {
    pub(super) nar: Vec<HashAlgorithm>,
    pub(super) files: Vec<HashAlgorithm>,
}

#[async_trait]
impl Step for Hash {
    async fn before_first_step(&self, job: &mut RunningComputeJob<'_>) -> Result<()> {
        let pending = job.pending_hash.get_or_insert_default();
        for (algorithms, requested) in [
            (&mut pending.nar, &self.nar),
            (&mut pending.files, &self.files),
        ] {
            algorithms.extend(requested);
            algorithms.sort_unstable();
            algorithms.dedup();
        }
        Ok(())
    }

    async fn run(&self, job: &mut RunningComputeJob<'_>) -> Result<()> {
        let Some(Hash { nar, files }) = job.pending_hash.take() else {
            return Ok(());
        };
        let store_paths = job.output_store_paths.clone().unwrap_or_else(|| {
            named_outputs(job.build)
                .into_iter()
                .map(|(_, path)| path)
                .collect()
        });
        if store_paths.is_empty() || (nar.is_empty() && files.is_empty()) {
            return Ok(());
        }
        let executor = job.executor;
        let updater = &*job.updater;
        let mut progress =
            updater.build_progress(job.build.build_id.clone(), BuildProgressPhase::Download);
        pull_cached(&executor.store, store_paths.clone(), updater, &mut progress)
            .await
            .map_err(|e| failure::classify_prefetch_error(&job.build.build_id, e))?;
        let mut reports = Vec::with_capacity(store_paths.len());
        for store_path in store_paths {
            job.gc_handles.push(executor.gcroots.add(&store_path).await);
            reports.push(
                hash_store_path(store_path, nar.clone(), files.clone())
                    .await
                    .map_err(BuildError::transient)?,
            );
        }
        updater.report_output_hashes(reports).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt as _;

    const NAR_DIGESTS: [(HashAlgorithm, &str); 5] = [
        (
            HashAlgorithm::Blake3,
            "7250dc8e21f4657e8738195f5c49114c264671aa46ede92bc649edcd99c96e72",
        ),
        (
            HashAlgorithm::Sha512,
            "86385a369665684378c8d1db94b840f1feda39657f09417e1e4961d05239b81627168ae73bb93094b727ce422f641b78c9f12c8fd375cca28559f5f7a38a4d3a",
        ),
        (HashAlgorithm::Md5, "599603a2bf95af812a454999027ebdee"),
        (
            HashAlgorithm::Sha1,
            "7c0d5563ce3ee9eea3262aa46393b83f4cd22799",
        ),
        (
            HashAlgorithm::Sha384,
            "41e447042c8199b492733ff2876853ba616e4f5d928ef80d59dde8c52ad84d7c8c74d0a7909a6b7abbf983e73e78efe7",
        ),
    ];

    const HELLO_DIGESTS: [(HashAlgorithm, &str); 5] = [
        (
            HashAlgorithm::Blake3,
            "8e4c7c1b99dbfd50e7a95185fead5ee1448fa904a2fdd778eaf5f2dbfd629a99",
        ),
        (
            HashAlgorithm::Sha512,
            "e7c22b994c59d9cf2b48e549b1e24666636045930d3da7c1acb299d1c3b7f931f94aae41edda2c2b207a36e10f8bcb8d45223e54878f5b316e7ce3b6bc019629",
        ),
        (HashAlgorithm::Md5, "b1946ac92492d2347c6235b4d2611184"),
        (
            HashAlgorithm::Sha1,
            "f572d396fae9206628714fb2ce00f72e94f2258f",
        ),
        (
            HashAlgorithm::Sha384,
            "1d0f284efe3edea4b9ca3bd514fa134b17eae361ccc7a1eefeff801b9bd6604e01f21f6bf249ef030599f0c218f2ba8c",
        ),
    ];

    const RUN_DIGESTS: [(HashAlgorithm, &str); 5] = [
        (
            HashAlgorithm::Blake3,
            "bc1f407a11c9377c8b9b13f956b279c8462775105eb958fc9ae3c40de87cc96e",
        ),
        (
            HashAlgorithm::Sha512,
            "543f39af1ae7a2382ed869cbd1ee1ac598a88eb4e213cd64487c54b5c37722c6207ee6db4fa7e2ed53064259a44115c6da7bbc8c068378bb52a25e7088eeebd6",
        ),
        (HashAlgorithm::Md5, "3e2b31c72181b87149ff995e7202c0e3"),
        (
            HashAlgorithm::Sha1,
            "bd971bec88149956458a10fc9c5ecb3eb99dd452",
        ),
        (
            HashAlgorithm::Sha384,
            "1d4a4eec431e4bc659eb8bc055f06493aade00c5a9b6e3c18ee6ac888b8a12804f11f3b6891d668a42c9efebe900c674",
        ),
    ];

    const FIXTURE_NAR_HASH: &str = "sha256:17s988j711dwxfgqmvy6kim08cw61v9piq9zf363mkqhacbnz76r";

    fn values(digests: &[(HashAlgorithm, &str)]) -> Vec<HashValue> {
        digests
            .iter()
            .map(|(algorithm, hex)| HashValue {
                algorithm: *algorithm,
                hex: (*hex).to_owned(),
            })
            .collect()
    }

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello"), "hello\n").unwrap();
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        let run = dir.path().join("bin/run");
        std::fs::write(&run, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&run, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        std::os::unix::fs::symlink("hello", dir.path().join("link")).unwrap();
        dir
    }

    async fn nar_bytes(path: &std::path::Path) -> Vec<u8> {
        let chunks: Vec<Bytes> = NarByteStream::new(path.to_path_buf())
            .try_collect()
            .await
            .unwrap();
        chunks.concat()
    }

    fn chunked(nar: &[u8], size: usize) -> impl Stream<Item = io::Result<Bytes>> + Unpin {
        let chunks: Vec<io::Result<Bytes>> = nar
            .chunks(size)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        futures::stream::iter(chunks)
    }

    #[tokio::test]
    async fn known_answer_per_algorithm() {
        let dir = fixture();
        let hashes = hash_nar_stream(
            NarByteStream::new(dir.path().to_path_buf()),
            &HashAlgorithm::ALL,
            &HashAlgorithm::ALL,
        )
        .await
        .unwrap();

        assert_eq!(hashes.nar_hash, FIXTURE_NAR_HASH);
        assert_eq!(hashes.nar, values(&NAR_DIGESTS));
        assert_eq!(
            hashes.files,
            vec![
                FileHash {
                    path: "bin/run".to_owned(),
                    hashes: values(&RUN_DIGESTS),
                },
                FileHash {
                    path: "hello".to_owned(),
                    hashes: values(&HELLO_DIGESTS),
                },
            ]
        );
        assert_eq!(hashes.complete_file_algorithms, HashAlgorithm::ALL.to_vec());
        assert_eq!(hashes.skipped_non_utf8_files, 0);
    }

    #[tokio::test]
    async fn symlinks_and_directories_get_no_file_hash() {
        let dir = fixture();
        let hashes = hash_nar_stream(
            NarByteStream::new(dir.path().to_path_buf()),
            &[],
            &[HashAlgorithm::Md5],
        )
        .await
        .unwrap();

        let paths: Vec<&str> = hashes.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["bin/run", "hello"]);
    }

    #[tokio::test]
    async fn a_single_file_output_is_hashed_under_the_empty_path() {
        let dir = fixture();
        let hashes = hash_nar_stream(
            NarByteStream::new(dir.path().join("hello")),
            &[],
            &[HashAlgorithm::Md5],
        )
        .await
        .unwrap();

        assert_eq!(
            hashes.files,
            vec![FileHash {
                path: String::new(),
                hashes: values(&HELLO_DIGESTS[2..3]),
            }]
        );
    }

    #[tokio::test]
    async fn only_nar_step_reports_no_file_hashes() {
        let dir = fixture();
        let hashes = hash_nar_stream(
            NarByteStream::new(dir.path().to_path_buf()),
            &[HashAlgorithm::Sha1],
            &[],
        )
        .await
        .unwrap();

        assert_eq!(hashes.nar, values(&NAR_DIGESTS[3..4]));
        assert!(hashes.files.is_empty());
        assert!(hashes.complete_file_algorithms.is_empty());
    }

    #[tokio::test]
    async fn only_file_step_reports_no_nar_hashes() {
        let dir = fixture();
        let hashes = hash_nar_stream(
            NarByteStream::new(dir.path().to_path_buf()),
            &[],
            &[HashAlgorithm::Sha1],
        )
        .await
        .unwrap();

        assert!(hashes.nar.is_empty());
        assert_eq!(hashes.nar_hash, FIXTURE_NAR_HASH);
        assert_eq!(hashes.files.len(), 2);
    }

    #[tokio::test]
    async fn non_utf8_names_are_skipped_and_counted() {
        let dir = fixture();
        let odd = dir.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
        std::fs::create_dir(&odd).unwrap();
        std::fs::write(odd.join("inside"), "x").unwrap();
        std::fs::write(dir.path().join(std::ffi::OsStr::from_bytes(b"\xff")), "y").unwrap();

        let hashes = hash_nar_stream(
            NarByteStream::new(dir.path().to_path_buf()),
            &[],
            &[HashAlgorithm::Md5],
        )
        .await
        .unwrap();

        assert_eq!(hashes.skipped_non_utf8_files, 2);
        let paths: Vec<&str> = hashes.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["bin/run", "hello"]);
    }

    #[tokio::test]
    async fn truncated_nar_fails() {
        let dir = fixture();
        let nar = nar_bytes(dir.path()).await;
        let truncated = &nar[..nar.len() - 9];

        let result = hash_nar_stream(chunked(truncated, 64), &[HashAlgorithm::Md5], &[]).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn chunk_boundaries_do_not_change_results() {
        let dir = fixture();
        let nar = nar_bytes(dir.path()).await;
        let whole = hash_nar_stream(
            chunked(&nar, nar.len()),
            &HashAlgorithm::ALL,
            &HashAlgorithm::ALL,
        )
        .await
        .unwrap();

        for size in [1, 7, 4096] {
            let split = hash_nar_stream(
                chunked(&nar, size),
                &HashAlgorithm::ALL,
                &HashAlgorithm::ALL,
            )
            .await
            .unwrap();
            assert_eq!(split, whole, "chunk size {size}");
        }
    }

    #[tokio::test]
    async fn a_store_path_is_hashed_from_disk() {
        let dir = fixture();
        let store_path = dir.path().to_str().unwrap().to_owned();

        let hashes = hash_store_path(store_path.clone(), vec![HashAlgorithm::Md5], vec![])
            .await
            .unwrap();

        assert_eq!(hashes.store_path, store_path);
        assert_eq!(hashes.nar, values(&NAR_DIGESTS[2..3]));
    }

    fn report_with_files(store_path: &str, count: usize) -> OutputPathHashes {
        OutputPathHashes {
            store_path: store_path.to_owned(),
            nar_hash: FIXTURE_NAR_HASH.to_owned(),
            nar: values(&NAR_DIGESTS),
            files: (0..count)
                .map(|index| FileHash {
                    path: format!("share/doc/file-{index}"),
                    hashes: values(&HELLO_DIGESTS),
                })
                .collect(),
            complete_file_algorithms: HashAlgorithm::ALL.to_vec(),
            skipped_non_utf8_files: 3,
        }
    }

    #[test]
    fn large_file_lists_are_split_under_batch_limit_with_marker_on_last_chunk() {
        let budget = 4096;
        let reports = vec![
            report_with_files("/nix/store/a", 200),
            report_with_files("/nix/store/b", 1),
        ];

        let messages = split_hash_reports_by_size(reports, budget);

        assert!(messages.len() > 2);
        for message in &messages {
            let size: usize = message.iter().map(report_size).sum();
            assert!(size <= budget, "message of {size} bytes");
        }
        let pieces: Vec<&OutputPathHashes> = messages.iter().flatten().collect();
        let of_a: Vec<_> = pieces
            .iter()
            .filter(|p| p.store_path == "/nix/store/a")
            .collect();
        assert_eq!(of_a.iter().map(|p| p.files.len()).sum::<usize>(), 200);
        assert!(of_a.iter().all(|p| p.nar_hash == FIXTURE_NAR_HASH));
        assert_eq!(of_a[0].nar, values(&NAR_DIGESTS));
        assert!(of_a[1..].iter().all(|p| p.nar.is_empty()));
        let (last, earlier) = of_a.split_last().unwrap();
        assert_eq!(last.complete_file_algorithms, HashAlgorithm::ALL.to_vec());
        assert_eq!(last.skipped_non_utf8_files, 3);
        assert!(
            earlier
                .iter()
                .all(|p| p.complete_file_algorithms.is_empty() && p.skipped_non_utf8_files == 0)
        );
    }

    #[test]
    fn a_report_without_files_stays_one_piece() {
        let messages = split_hash_reports_by_size(vec![report_with_files("/nix/store/a", 0)], 4096);

        assert_eq!(messages, vec![vec![report_with_files("/nix/store/a", 0)]]);
    }
}
