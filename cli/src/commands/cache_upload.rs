/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::completion;
use crate::error::CliError;
use crate::input::client_from_config;
use crate::narinfo::Narinfo;
use crate::output::{ExitKind, Output};
use bytes::{Buf as _, Bytes};
use clap_complete::engine::ArgValueCompleter;
use connector::api::NarinfoPart;
use connector::api::nix_cache::from_str_lenient;
use futures::future::{self, FutureExt as _};
use futures::stream::{self, Stream, StreamExt as _, TryStreamExt as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::Instant;
use uuid::Uuid;

#[derive(clap::Args, Debug)]
pub struct UploadArgs {
    /// Cache name to upload into.
    #[arg(add = ArgValueCompleter::new(completion::complete_caches))]
    pub cache: String,
    /// Store paths to upload (requires the CLI built with the `nix` feature).
    pub paths: Vec<String>,
    /// Upload a pre-dumped NAR file without any local nix (needs --narinfo).
    #[arg(long, requires = "narinfo", conflicts_with = "paths")]
    pub nar_file: Option<PathBuf>,
    /// Narinfo metadata file describing `--nar-file`. A Compression line, if present, names zstd.
    #[arg(long)]
    pub narinfo: Option<PathBuf>,
    /// Upload only the given store paths, skipping their runtime closure
    /// (nix feature only). By default the full runtime closure is uploaded.
    #[arg(long)]
    pub no_closure: bool,
}

pub async fn handle(args: UploadArgs, out: Output) {
    if let (Some(nar_file), Some(narinfo_path)) = (&args.nar_file, &args.narinfo) {
        let narinfo_text = std::fs::read_to_string(narinfo_path)
            .unwrap_or_else(|e| out.err(ExitKind::Usage, format!("cannot read narinfo: {e}")));
        let ni = from_str_lenient::<Narinfo>(&narinfo_text)
            .unwrap_or_else(|e| out.err(ExitKind::Usage, format!("bad narinfo: {e}")));
        check_narinfo_compression_is_zstd(&ni).unwrap_or_else(|e| out.err(ExitKind::Usage, e));
        let bytes = std::fs::read(nar_file)
            .unwrap_or_else(|e| out.err(ExitKind::Usage, format!("cannot read nar: {e}")));
        let client = client_from_config(out);
        let store_path = ni.store_path.clone();
        upload_nar_file(client, args.cache, ni, bytes.into())
            .await
            .unwrap_or_else(|e| out.fail(e));
        out.ok(&serde_json::json!({"uploaded": [store_path], "already_in_cache": []}));
        out.human(format!("Uploaded {store_path}"));
        return;
    }

    if args.paths.is_empty() {
        out.err(
            ExitKind::Usage,
            "provide store path(s) or --nar-file/--narinfo",
        );
    }

    #[cfg(not(feature = "nix"))]
    out.err(
        ExitKind::Usage,
        "store-path upload requires a CLI built with the `nix` feature; use --nar-file/--narinfo instead",
    );

    #[cfg(feature = "nix")]
    crate::commands::cache_upload_nix::upload_paths(&args, out).await;
}

fn check_narinfo_compression_is_zstd(ni: &Narinfo) -> Result<(), String> {
    match ni.compression.as_deref() {
        None | Some("zstd") => Ok(()),
        Some(value) => Err(format!(
            "The narinfo has `Compression: {value}`. The cache upload command accepts only NAR files compressed with zstd."
        )),
    }
}

/// The server can keep a NAR of this size in memory and store it in one request. Keep each request
/// below the 100 MiB body limit of the bundled reverse proxy.
pub(crate) const NAR_CHUNK_SIZE: usize = 8 * 1024 * 1024;

const MAX_CONCURRENT_UPLOADS: usize = 32;
const INITIAL_UPLOAD_LIMIT: usize = 8;
const FAST_UPLOAD_DURATION: Duration = Duration::from_secs(5);
const SLOW_UPLOAD_DURATION: Duration = Duration::from_secs(10);

/// The 32-char store hash is URL-safe lowercase base32. Full store names can carry `+`, `?` or `=`.
pub(crate) fn store_hash_of(store_path: &str) -> &str {
    let base = store_path.rsplit('/').next().unwrap_or(store_path);
    base.split('-').next().unwrap_or(base)
}

pub(crate) struct UploadTarget {
    client: connector::Client,
    cache: String,
    accepts_parallel_chunks: bool,
    upload_limit: AdaptiveUploadLimit,
}

struct UploadLimitCounts {
    allowed: usize,
    permits: usize,
}

struct AdaptiveUploadLimit {
    free: Arc<Semaphore>,
    counts: Mutex<UploadLimitCounts>,
}

impl AdaptiveUploadLimit {
    fn new() -> Self {
        Self {
            free: Arc::new(Semaphore::new(INITIAL_UPLOAD_LIMIT)),
            counts: Mutex::new(UploadLimitCounts {
                allowed: INITIAL_UPLOAD_LIMIT,
                permits: INITIAL_UPLOAD_LIMIT,
            }),
        }
    }

    fn counts(&self) -> MutexGuard<'_, UploadLimitCounts> {
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn acquire(&self) -> impl Future<Output = Option<OwnedSemaphorePermit>> + use<> {
        Arc::clone(&self.free).acquire_owned().map(Result::ok)
    }

    fn release(&self, permit: Option<OwnedSemaphorePermit>, upload_duration: Duration) {
        let mut counts = self.counts();
        if upload_duration < FAST_UPLOAD_DURATION {
            counts.allowed = (counts.allowed + 1).min(MAX_CONCURRENT_UPLOADS);
        } else if upload_duration > SLOW_UPLOAD_DURATION {
            counts.allowed = (counts.allowed - 1).max(1);
        }
        if counts.permits > counts.allowed {
            permit.into_iter().for_each(OwnedSemaphorePermit::forget);
            counts.permits -= 1;
        } else {
            self.free.add_permits(counts.allowed - counts.permits);
            counts.permits = counts.allowed;
        }
    }
}

impl UploadTarget {
    pub(crate) fn new(
        client: connector::Client,
        cache: String,
        accepts_parallel_chunks: bool,
    ) -> Self {
        Self {
            client,
            cache,
            accepts_parallel_chunks,
            upload_limit: AdaptiveUploadLimit::new(),
        }
    }

    pub(crate) async fn upload_compressed_nar(
        &self,
        store_path: &str,
        mut nar_pieces: mpsc::Receiver<Bytes>,
        narinfo: impl Future<Output = Result<NarinfoPart, CliError>>,
        referenced_uploads: impl Future<Output = ()>,
    ) -> Result<(), CliError> {
        let first = nar_pieces.recv().await.unwrap_or_default();
        let Some(second) = nar_pieces.recv().await else {
            let narinfo = narinfo.await?;
            referenced_uploads.await;
            let permit = self.upload_limit.acquire().await;
            let started = Instant::now();
            let uploaded = self
                .client
                .caches()
                .nar_upload_with_narinfo(&self.cache, &narinfo, first)
                .await;
            self.upload_limit.release(permit, started.elapsed());
            return Ok(uploaded?);
        };

        let store_hash = store_hash_of(store_path);
        let rest = stream::poll_fn(move |cx| nar_pieces.poll_recv(cx));
        let chunks = stream::iter([first, second]).chain(rest);
        let client_upload_id = self.accepts_parallel_chunks.then(Uuid::new_v4);
        match client_upload_id {
            Some(id) => self.send_chunks_in_parallel(store_hash, id, chunks).await?,
            None => {
                self.send_nar_pieces_from_server_offset(store_path, chunks)
                    .await?;
            }
        }
        let narinfo = narinfo.await?;
        if let Some(id) = client_upload_id {
            self.client
                .caches()
                .nar_upload_verify(&self.cache, store_hash, id, &narinfo)
                .await?;
        }
        referenced_uploads.await;
        self.client
            .caches()
            .nar_upload_finalize(&self.cache, store_hash, client_upload_id, &narinfo)
            .await?;
        Ok(())
    }

    async fn upload_nar_chunk(
        &self,
        store_hash: &str,
        client_upload_id: Option<Uuid>,
        offset: u64,
        chunk: Bytes,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Result<u64, CliError> {
        let started = Instant::now();
        let received = self
            .client
            .caches()
            .nar_upload_chunk(&self.cache, store_hash, client_upload_id, offset, chunk)
            .await;
        self.upload_limit.release(permit, started.elapsed());
        Ok(received?)
    }

    async fn send_chunks_in_parallel(
        &self,
        store_hash: &str,
        client_upload_id: Uuid,
        chunks: impl Stream<Item = Bytes> + Unpin,
    ) -> Result<(), CliError> {
        stream::unfold((chunks, 0), |(mut chunks, offset)| {
            let permit = self.upload_limit.acquire();
            async move {
                let chunk = chunks.next().await?;
                let permit = permit.await;
                let next_offset = offset + chunk.len() as u64;
                Some(((offset, chunk, permit), (chunks, next_offset)))
            }
        })
        .map(|(offset, chunk, permit)| {
            self.upload_nar_chunk(store_hash, Some(client_upload_id), offset, chunk, permit)
        })
        .buffer_unordered(MAX_CONCURRENT_UPLOADS)
        .try_for_each(|_| future::ok(()))
        .await
    }

    async fn send_nar_pieces_from_server_offset(
        &self,
        store_path: &str,
        mut chunks: impl Stream<Item = Bytes> + Unpin,
    ) -> Result<(), CliError> {
        let mut offset = 0;
        while let Some(mut chunk) = chunks.next().await {
            while !chunk.is_empty() {
                let permit = self.upload_limit.acquire().await;
                let store_hash = store_hash_of(store_path);
                let received = self
                    .upload_nar_chunk(store_hash, None, offset, chunk.clone(), permit)
                    .await?;
                let stored = received
                    .checked_sub(offset)
                    .and_then(|stored| usize::try_from(stored).ok())
                    .filter(|stored| (1..=chunk.len()).contains(stored))
                    .ok_or_else(|| CliError::UploadStalled {
                        store_path: store_path.to_owned(),
                        received,
                    })?;
                chunk.advance(stored);
                offset = received;
            }
        }
        Ok(())
    }
}

async fn upload_nar_file(
    client: connector::Client,
    cache: String,
    ni: Narinfo,
    nar: Bytes,
) -> Result<(), CliError> {
    let store_path = ni.store_path.clone();
    let accepts_parallel_chunks = nar.len() > NAR_CHUNK_SIZE
        && client
            .caches()
            .find_missing_nars(&cache, &[store_hash_of(&store_path).to_owned()])
            .await?
            .accepts_parallel_chunks;
    let (nar_piece_sender, nar_pieces) = mpsc::channel(1);
    tokio::spawn(async move {
        for start in (0..nar.len()).step_by(NAR_CHUNK_SIZE) {
            let end = (start + NAR_CHUNK_SIZE).min(nar.len());
            if nar_piece_sender.send(nar.slice(start..end)).await.is_err() {
                break;
            }
        }
    });
    UploadTarget::new(client, cache, accepts_parallel_chunks)
        .upload_compressed_nar(
            &store_path,
            nar_pieces,
            future::ok(ni.into()),
            future::ready(()),
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::{
        AdaptiveUploadLimit, INITIAL_UPLOAD_LIMIT, MAX_CONCURRENT_UPLOADS, UploadTarget,
        store_hash_of,
    };
    use crate::error::CliError;
    use bytes::Bytes;
    use connector::api::NarinfoPart;
    use futures::future;
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot};
    use wiremock::matchers::{method, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const STORE_PATH: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x";

    async fn start_chunk_upload_mock_server() -> MockServer {
        let server = MockServer::start().await;
        mount_successful_upload_answers(&server).await;
        server
    }

    async fn mount_successful_upload_answers(server: &MockServer) {
        for (verb, path, status, message) in [
            ("PUT", "/chunk$", 200, serde_json::json!({"received": 1})),
            ("POST", "/verify$", 204, serde_json::Value::Null),
            (
                "POST",
                "/finalize$",
                201,
                serde_json::json!({"store_path": STORE_PATH, "created": true}),
            ),
        ] {
            let response = ResponseTemplate::new(status);
            let response = match status {
                204 => response,
                _ => {
                    response.set_body_json(serde_json::json!({"error": false, "message": message}))
                }
            };
            Mock::given(method(verb))
                .and(path_regex(path))
                .respond_with(response)
                .mount(server)
                .await;
        }
    }

    async fn count_requests_to(server: &MockServer, suffix: &str) -> usize {
        let requests = server.received_requests().await.unwrap();
        requests
            .iter()
            .filter(|request| request.url.path().ends_with(suffix))
            .count()
    }

    async fn upload_two_chunk_nar(server: &MockServer, referenced: impl Future<Output = ()>) {
        try_upload_two_chunk_nar(server, referenced).await.unwrap();
    }

    async fn try_upload_two_chunk_nar(
        server: &MockServer,
        referenced: impl Future<Output = ()>,
    ) -> Result<(), CliError> {
        let client = connector::Client::builder()
            .base_url(server.uri())
            .token("test-token")
            .build()
            .unwrap();
        let (sender, nar_pieces) = mpsc::channel(2);
        for piece in ["first", "second"] {
            sender
                .send(Bytes::from_static(piece.as_bytes()))
                .await
                .unwrap();
        }
        drop(sender);
        let narinfo = NarinfoPart {
            store_path: STORE_PATH.into(),
            file_hash: "sha256:a".into(),
            file_size: 11,
            nar_size: 11,
            nar_hash: "sha256:b".into(),
            references: Vec::new(),
            deriver: None,
            ca: None,
        };
        UploadTarget::new(client, "main".into(), true)
            .upload_compressed_nar(
                STORE_PATH,
                nar_pieces,
                future::ready(Ok(narinfo)),
                referenced,
            )
            .await
    }

    #[tokio::test]
    async fn verifies_while_a_referenced_upload_runs_and_finalizes_after_it() {
        let server = start_chunk_upload_mock_server().await;
        let (finish_referenced, referenced) = oneshot::channel::<()>();

        let finish = async {
            while count_requests_to(&server, "/verify").await == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert_eq!(count_requests_to(&server, "/finalize").await, 0);
            finish_referenced.send(()).unwrap();
        };
        let upload = upload_two_chunk_nar(&server, async { drop(referenced.await) });
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            future::join(upload, finish),
        )
        .await
        .unwrap();

        assert_eq!(count_requests_to(&server, "/finalize").await, 1);
    }

    #[tokio::test]
    async fn verifies_before_a_finalize_that_waits_for_no_other_upload() {
        let server = start_chunk_upload_mock_server().await;

        upload_two_chunk_nar(&server, future::ready(())).await;

        assert_eq!(count_requests_to(&server, "/verify").await, 1);
        assert_eq!(count_requests_to(&server, "/finalize").await, 1);
    }

    async fn upload_with_first_chunk_answer(answer: ResponseTemplate) -> (bool, usize) {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(answer)
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mount_successful_upload_answers(&server).await;
        let uploaded = try_upload_two_chunk_nar(&server, future::ready(())).await;
        (uploaded.is_ok(), count_requests_to(&server, "/chunk").await)
    }

    #[tokio::test]
    async fn a_chunk_is_sent_again_after_a_temporary_failure_only() {
        let refusal = |status, code| {
            ResponseTemplate::new(status).set_body_json(
                serde_json::json!({"error": true, "code": code, "message": "refused"}),
            )
        };
        let (bad_gateway, too_slow, wrong_content) = tokio::join!(
            upload_with_first_chunk_answer(ResponseTemplate::new(502)),
            upload_with_first_chunk_answer(refusal(400, "upload_too_slow")),
            upload_with_first_chunk_answer(refusal(400, "invalid_nar")),
        );

        assert_eq!(bad_gateway, (true, 3));
        assert_eq!(too_slow, (true, 3));
        assert!(!wrong_content.0);
        assert!(wrong_content.1 <= 2);
    }

    async fn run_requests(limit: &AdaptiveUploadLimit, count: usize, seconds: u64) {
        for _ in 0..count {
            let permit = limit.acquire().await;
            limit.release(permit, Duration::from_secs(seconds));
        }
    }

    #[tokio::test]
    async fn fast_requests_raise_and_slow_requests_lower_the_number_of_parallel_requests() {
        let limit = AdaptiveUploadLimit::new();
        assert_eq!(limit.free.available_permits(), INITIAL_UPLOAD_LIMIT);

        run_requests(&limit, 3, 7).await;
        assert_eq!(limit.free.available_permits(), INITIAL_UPLOAD_LIMIT);

        run_requests(&limit, 100, 1).await;
        assert_eq!(limit.free.available_permits(), MAX_CONCURRENT_UPLOADS);

        run_requests(&limit, 100, 11).await;
        assert_eq!(limit.free.available_permits(), 1);
    }

    #[test]
    fn extracts_hash_from_full_path_and_name_with_specials() {
        assert_eq!(
            store_hash_of("/nix/store/bnq5n76hrfr50l5s2hbbg9vw32fvcrbc-linux-rpi-6.12.75-1+rpt1"),
            "bnq5n76hrfr50l5s2hbbg9vw32fvcrbc"
        );
        assert_eq!(
            store_hash_of("bnq5n76hrfr50l5s2hbbg9vw32fvcrbc-hello"),
            "bnq5n76hrfr50l5s2hbbg9vw32fvcrbc"
        );
    }
}
