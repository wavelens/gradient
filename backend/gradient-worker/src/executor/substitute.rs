/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The NARs of the outputs go straight from an upstream cache into ours. Uploads of large NARs
//! start while their download is still in progress. The hash and size from the narinfo cover the
//! whole NAR before an upload can complete. Nothing can enter the local store and no fetch can
//! reach anything below an output.

use std::collections::HashSet;

use std::sync::Arc;

use anyhow::Result;
use gradient_util::nix_hash::normalize_nar_hash;
use gradient_wire::messages::{CachedPath, JobPhase};
use tokio::task::JoinSet;
use tracing::Instrument as _;

use crate::count::clamp_to_u32;
use crate::proto::job::JobUpdater;
use crate::proto::nar_daemon_import::StreamingNarReader;
use crate::proto::prefetch::{
    MissingInputs, Staging, SubstituteNotOnUpstream, UpstreamNarInfoMissingNarHash, download_size,
    stage_one_presigned,
};
use crate::proto::progress::{Progress, ProgressSink};
use gradient_worker_client::download_reader::{
    DownloadStateSender, RunningDownload, SharedDownloadError, create_download_pair,
};
use gradient_worker_client::nar::NarReader;
use gradient_worker_client::nar_recv::NarPayload;

pub(crate) struct RawNar {
    pub nar: Arc<dyn NarReader>,
    pub nar_size: u64,
    pub nar_hash: String,
    pub references: Vec<String>,
    pub deriver: Option<String>,
    pub ca: Option<String>,
}

impl std::fmt::Debug for RawNar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawNar")
            .field("nar_size", &self.nar_size)
            .field("nar_hash", &self.nar_hash)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub(crate) struct FetchedOutput {
    pub name: String,
    pub store_path: String,
    pub nar: Option<RawNar>,
}

pub(crate) trait UpstreamIo: Send {
    fn have(&mut self, paths: Vec<String>) -> impl Future<Output = Result<HashSet<String>>> + Send;
    fn locate(&mut self, path: &str) -> impl Future<Output = Result<Option<CachedPath>>> + Send;
    fn download(
        &mut self,
        upstream: &CachedPath,
        sender: &DownloadStateSender,
        progress: &mut Progress<impl ProgressSink + Send>,
    ) -> impl Future<Output = Result<Option<NarPayload>>> + Send;
}

pub(crate) async fn substitute_outputs(
    mut io: impl UpstreamIo + 'static,
    outputs: &[(String, String)],
    mut progress: Progress<impl ProgressSink + Send + 'static>,
    download_tasks: &mut JoinSet<()>,
) -> Result<Vec<FetchedOutput>> {
    let mut downloads = Vec::new();
    let mut fetched = Vec::with_capacity(outputs.len());
    for (name, store_path, upstream) in locate_missing(&mut io, outputs).await? {
        let nar = match upstream {
            Some(upstream) => {
                let (sender, running_download) = create_download_pair();
                let nar = RawNar::streaming(&upstream, running_download)?;
                downloads.push((upstream, sender));
                Some(nar)
            }
            None => None,
        };
        fetched.push(FetchedOutput {
            name,
            store_path,
            nar,
        });
    }
    progress.set_total(
        download_size(downloads.iter().map(|(upstream, _)| upstream)),
        clamp_to_u32(downloads.len()),
    );

    if let Some(first) = fetched.iter().find_map(|output| output.nar.as_ref()) {
        download_tasks.spawn(download_output_nars(io, downloads, progress).in_current_span());
        first.nar.wait_until_upload_can_start().await?;
    }
    Ok(fetched)
}

async fn download_output_nars(
    mut io: impl UpstreamIo,
    downloads: Vec<(CachedPath, DownloadStateSender)>,
    mut progress: Progress<impl ProgressSink + Send>,
) {
    let mut failure: Option<SharedDownloadError> = None;
    let mut remaining = downloads.len();
    for (upstream, sender) in downloads {
        remaining -= 1;
        let result = match &failure {
            Some(failure) => Err(failure.clone()),
            None => fetch_one(&mut io, &upstream, &sender, &mut progress)
                .await
                .map_err(SharedDownloadError::from),
        };
        if remaining == 0 && result.is_ok() {
            progress.finish().await;
        }
        failure = result.as_ref().err().cloned();
        sender.publish_final_result(result);
    }
}

async fn locate_missing(
    io: &mut impl UpstreamIo,
    outputs: &[(String, String)],
) -> Result<Vec<(String, String, Option<CachedPath>)>> {
    let have = io
        .have(outputs.iter().map(|(_, path)| path.clone()).collect())
        .await?;
    let mut located = Vec::with_capacity(outputs.len());
    for (name, path) in outputs {
        let upstream = if have.contains(path) {
            None
        } else {
            Some(
                io.locate(path)
                    .await?
                    .ok_or_else(|| anyhow::Error::new(SubstituteNotOnUpstream(path.clone())))?,
            )
        };
        located.push((name.clone(), path.clone(), upstream));
    }

    Ok(located)
}

async fn fetch_one(
    io: &mut impl UpstreamIo,
    upstream: &CachedPath,
    sender: &DownloadStateSender,
    progress: &mut Progress<impl ProgressSink + Send>,
) -> Result<NarPayload> {
    let compressed = io
        .download(upstream, sender, progress)
        .await?
        .ok_or_else(|| anyhow::Error::new(MissingInputs(vec![upstream.path.clone()])))?;
    progress.transfer_done();
    Ok(compressed)
}

impl RawNar {
    fn streaming(upstream: &CachedPath, running_download: RunningDownload) -> Result<Self> {
        let (Some(nar_hash), Some(nar_size)) = (upstream.nar_hash.as_deref(), upstream.nar_size)
        else {
            return Err(UpstreamNarInfoMissingNarHash(upstream.path.clone()).into());
        };
        let references = upstream
            .references
            .iter()
            .flatten()
            .map(|r| r.trim_start_matches("/nix/store/").to_owned())
            .collect();

        Ok(Self {
            nar: Arc::new(StreamingNarReader {
                running_download,
                upstream: upstream.clone(),
            }),
            nar_size,
            nar_hash: normalize_nar_hash(nar_hash),
            references,
            deriver: upstream.deriver.clone(),
            ca: upstream.ca.clone(),
        })
    }
}

pub(crate) struct JobUpdaterIo(pub JobUpdater);

impl UpstreamIo for JobUpdaterIo {
    async fn have(&mut self, paths: Vec<String>) -> Result<HashSet<String>> {
        let sizes = vec![None; paths.len()];
        Ok(self
            .0
            .query_push(paths, sizes)
            .await?
            .into_iter()
            .filter(|cp| cp.cached)
            .map(|cp| cp.path)
            .collect())
    }

    async fn locate(&mut self, path: &str) -> Result<Option<CachedPath>> {
        self.0.query_upstream(path.to_owned()).await
    }

    async fn download(
        &mut self,
        upstream: &CachedPath,
        sender: &DownloadStateSender,
        progress: &mut Progress<impl ProgressSink + Send>,
    ) -> Result<Option<NarPayload>> {
        let mut fetch = self.0.phase(JobPhase::SubstituteFetch);
        let transfer = gradient_worker_client::throughput::DOWNLOAD.start_transfer();
        let staging = Staging::from(&self.0).report_to_sender(sender);
        let (_, body) = stage_one_presigned(upstream.clone(), staging, progress).await?;
        let Some((nar, _)) = body else {
            return Ok(None);
        };

        transfer.finish(nar.byte_len().await);
        if let Some(nar_size) = upstream.nar_size {
            fetch.record(1, nar_size);
        }
        Ok(Some(nar))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::progress::{Recorded, transferred};
    use gradient_util::sync::Mutex;
    use gradient_worker_client::nar::sha256_nix32;
    use std::collections::BTreeMap;

    struct Fake {
        have: HashSet<String>,
        upstream: BTreeMap<String, CachedPath>,
        bodies: BTreeMap<String, Vec<u8>>,
        downloads: Arc<Mutex<Vec<String>>>,
    }

    impl UpstreamIo for Fake {
        async fn have(&mut self, paths: Vec<String>) -> Result<HashSet<String>> {
            Ok(paths
                .into_iter()
                .filter(|p| self.have.contains(p))
                .collect())
        }

        async fn locate(&mut self, path: &str) -> Result<Option<CachedPath>> {
            Ok(self.upstream.get(path).cloned())
        }

        async fn download(
            &mut self,
            upstream: &CachedPath,
            _: &DownloadStateSender,
            progress: &mut Progress<impl ProgressSink + Send>,
        ) -> Result<Option<NarPayload>> {
            self.downloads.lock().push(upstream.path.clone());
            let body = self.bodies.get(&upstream.path).cloned();
            if let Some(body) = &body {
                progress.at(body.len() as u64);
            }
            Ok(body.map(NarPayload::from))
        }
    }

    fn nar() -> Vec<u8> {
        b"\x0d\x00\x00\x00\x00\x00\x00\x00nix-archive-1\x00\x00\x00".to_vec()
    }

    fn upstream(path: &str, nar_hash: &str, references: &[&str]) -> CachedPath {
        CachedPath {
            path: path.to_owned(),
            cached: true,
            file_size: None,
            nar_size: Some(nar().len() as u64),
            url: Some(format!("https://cache.example/{path}.nar.zst").into()),
            nar_hash: Some(nar_hash.to_owned()),
            file_hash: None,
            references: Some(references.iter().map(|r| (*r).to_owned()).collect()),
            signatures: None,
            deriver: Some("aaaa-x.drv".to_owned()),
            ca: None,
        }
    }

    fn fake(path: &str, nar_hash: &str, references: &[&str]) -> Fake {
        Fake {
            have: HashSet::new(),
            upstream: BTreeMap::from([(path.to_owned(), upstream(path, nar_hash, references))]),
            bodies: BTreeMap::from([(
                path.to_owned(),
                zstd::encode_all(nar().as_slice(), 3).unwrap(),
            )]),
            downloads: Arc::default(),
        }
    }

    async fn fetch_outputs_from_fake_cache(
        io: Fake,
        outputs: &[(String, String)],
        progress: Progress<impl ProgressSink + Send + 'static>,
    ) -> Result<Vec<FetchedOutput>> {
        let mut download_tasks = JoinSet::new();
        let fetched = substitute_outputs(io, outputs, progress, &mut download_tasks).await?;
        download_tasks.join_all().await;
        Ok(fetched)
    }

    const OUT: &str = "/nix/store/oooooooooooooooooooooooooooooooo-out";

    #[tokio::test]
    async fn an_output_already_in_our_cache_is_neither_located_nor_fetched() {
        let mut io = fake(OUT, &sha256_nix32(&nar()), &[]);
        io.have.insert(OUT.to_owned());

        let downloads = Arc::clone(&io.downloads);
        let fetched = fetch_outputs_from_fake_cache(
            io,
            &[("out".to_owned(), OUT.to_owned())],
            Progress::silent(),
        )
        .await
        .unwrap();

        assert!(fetched[0].nar.is_none());
        assert!(downloads.lock().is_empty());
    }

    #[tokio::test]
    async fn progress_counts_only_what_is_fetched_against_the_declared_sizes() {
        const CACHED: &str = "/nix/store/cccccccccccccccccccccccccccccccc-dev";
        let mut io = fake(OUT, &sha256_nix32(&nar()), &[]);
        io.have.insert(CACHED.to_owned());
        let body_len = io.bodies[OUT].len() as u64;
        io.upstream.get_mut(OUT).unwrap().file_size = Some(body_len);
        let sent = Arc::new(Mutex::new(Recorded::default()));

        fetch_outputs_from_fake_cache(
            io,
            &[
                ("out".to_owned(), OUT.to_owned()),
                ("dev".to_owned(), CACHED.to_owned()),
            ],
            Progress::new(Arc::clone(&sent)),
        )
        .await
        .unwrap();

        assert_eq!(
            sent.lock().0,
            vec![transferred(body_len, Some(body_len), 1, Some(1))]
        );
    }

    #[test]
    fn one_undeclared_size_leaves_the_total_unknown() {
        let sized = |size| CachedPath {
            file_size: size,
            ..upstream(OUT, "", &[])
        };

        assert_eq!(
            download_size([sized(Some(3)), sized(Some(4))].iter()),
            Some(7)
        );
        assert_eq!(download_size([sized(Some(3)), sized(None)].iter()), None);
    }

    #[tokio::test]
    async fn an_output_no_upstream_serves_is_a_substitute_miss() {
        let mut io = fake(OUT, &sha256_nix32(&nar()), &[]);
        io.upstream.clear();

        let err = fetch_outputs_from_fake_cache(
            io,
            &[("out".to_owned(), OUT.to_owned())],
            Progress::silent(),
        )
        .await
        .unwrap_err();

        assert!(
            err.downcast_ref::<SubstituteNotOnUpstream>().is_some(),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_vanished_upstream_object_is_a_missing_input() {
        let mut io = fake(OUT, &sha256_nix32(&nar()), &[]);
        io.bodies.clear();

        let err = fetch_outputs_from_fake_cache(
            io,
            &[("out".to_owned(), OUT.to_owned())],
            Progress::silent(),
        )
        .await
        .unwrap_err();

        assert!(err.chain().any(|e| e.is::<MissingInputs>()), "{err:#}");
    }

    #[tokio::test]
    async fn an_upstream_answer_without_a_nar_hash_is_refused_before_download_as_substitute_unavailable()
     {
        let mut io = fake(OUT, &sha256_nix32(&nar()), &[]);
        io.upstream.get_mut(OUT).unwrap().nar_hash = None;

        let downloads = Arc::clone(&io.downloads);
        let err = fetch_outputs_from_fake_cache(
            io,
            &[("out".to_owned(), OUT.to_owned())],
            Progress::silent(),
        )
        .await
        .unwrap_err();

        assert!(downloads.lock().is_empty());
        assert_eq!(
            crate::executor::failure::classify_substitute_failure("b", err).kind,
            gradient_wire::messages::BuildFailureKind::SubstituteUnavailable
        );
    }

    #[tokio::test]
    async fn references_travel_as_base_names_and_are_not_fetched() {
        let dep = "/nix/store/dddddddddddddddddddddddddddddddd-dep";
        let io = fake(
            OUT,
            &sha256_nix32(&nar()),
            &[dep, "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-bare"],
        );

        let downloads = Arc::clone(&io.downloads);
        let fetched = fetch_outputs_from_fake_cache(
            io,
            &[("out".to_owned(), OUT.to_owned())],
            Progress::silent(),
        )
        .await
        .unwrap();

        let raw = fetched[0].nar.as_ref().unwrap();
        assert_eq!(
            raw.references,
            vec![
                "dddddddddddddddddddddddddddddddd-dep".to_owned(),
                "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-bare".to_owned()
            ]
        );
        let mut streamed = Vec::new();
        std::io::Read::read_to_end(&mut raw.nar.open().unwrap(), &mut streamed).unwrap();
        assert_eq!(streamed, nar());
        assert_eq!(raw.nar_size, nar().len() as u64);
        assert_eq!(raw.nar_hash, sha256_nix32(&nar()));
        assert_eq!(*downloads.lock(), vec![OUT.to_owned()]);
    }
}
