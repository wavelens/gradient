/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use gradient_db::metrics::cache_traffic::{StorePathReader, minute_bucket};
use gradient_db::store_path_content_variant_reader_choice::{
    StorePathContentVariantReader,
    get_trusted_content_variant_for_each_store_path_hash_for_project_shared_build_or_binary_cache,
};
use gradient_graph::Demotion;
use gradient_storage::NarSource;
use gradient_storage::passthrough::{
    PassthroughError, PassthroughLimits, PassthroughRequest, send_nar,
};
use gradient_types::cli::NarArgs;
use gradient_types::ids::{CacheId, CachedPathId, ProjectId};
use gradient_types::{MCachedPath, StorePath, StorePathMapper};
use gradient_util::telemetry::{GAUGES, Gauges};
use gradient_wire::messages::{CompressedNar, ServerMessage};
use gradient_wire::session::frame::{SendError, send_server_msg};
use gradient_wire::{MAX_NAR_SIZE_IN_MULTI_NAR, MAX_PROTO_BATCH_BYTES, chunk_by_encoded_size};
use sea_orm::DbErr;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, warn};

use super::SessionHandles;
use super::socket::ProtoWriter;

pub(super) struct ServeSlot {
    permits: Vec<OwnedSemaphorePermit>,
    gauges: &'static Gauges,
}

struct Waiting(&'static Gauges);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.serves_waiting.dec();
    }
}

impl ServeSlot {
    pub(super) async fn acquire<const N: usize>(limits: [Arc<Semaphore>; N]) -> Option<Self> {
        Self::acquire_with(limits, &GAUGES).await
    }

    /// The connection's own permit comes first. A connection queueing many paths must not hold
    /// server-wide permits while it waits for its own.
    pub(super) async fn acquire_with<const N: usize>(
        limits: [Arc<Semaphore>; N],
        gauges: &'static Gauges,
    ) -> Option<Self> {
        gauges.serves_waiting.inc();
        let waiting = Waiting(gauges);
        let mut permits = Vec::with_capacity(N);
        for limit in limits {
            permits.push(limit.acquire_owned().await.ok()?);
        }
        drop(waiting);
        gauges.serves_active.inc();

        Some(Self { permits, gauges })
    }

    fn release_server_permit(&mut self) {
        self.permits.truncate(1);
    }
}

impl Drop for ServeSlot {
    fn drop(&mut self) {
        self.gauges.serves_active.dec();
    }
}

/// Workers on slow connections hold permits for a long time. Large NARs and the evaluation cache
/// only release their server-wide permits after the final send. These limits leave permits
/// for other workers.
pub(super) struct ConnectionLimits {
    pub(super) nar_serve_semaphore: Arc<Semaphore>,
    pub(super) storage_download_semaphore: Arc<Semaphore>,
    eval_cache_download_semaphore: Arc<Semaphore>,
}

impl ConnectionLimits {
    pub(super) fn new(max_serves: usize, max_storage_downloads: usize) -> Self {
        Self {
            nar_serve_semaphore: Arc::new(Semaphore::new(max_serves)),
            storage_download_semaphore: Arc::new(Semaphore::new(max_storage_downloads)),
            eval_cache_download_semaphore: Arc::new(Semaphore::new(
                max_storage_downloads.div_ceil(4),
            )),
        }
    }

    pub(super) fn wait_for_serve_slot(
        &self,
        nar_downloads: &Arc<Semaphore>,
    ) -> impl Future<Output = Option<ServeSlot>> + use<> {
        ServeSlot::acquire([
            Arc::clone(&self.storage_download_semaphore),
            Arc::clone(&self.nar_serve_semaphore),
            Arc::clone(nar_downloads),
        ])
    }

    pub(super) fn wait_for_eval_slot_and_download_permit(
        &self,
        nar_downloads: &Arc<Semaphore>,
    ) -> impl Future<Output = Option<ServeSlot>> + use<> {
        ServeSlot::acquire([
            Arc::clone(&self.eval_cache_download_semaphore),
            Arc::clone(nar_downloads),
        ])
    }
}

impl From<&NarArgs> for ConnectionLimits {
    fn from(nar: &NarArgs) -> Self {
        Self::new(
            nar.max_concurrent_serves.get(),
            nar.max_concurrent_downloads.get().div_ceil(4),
        )
    }
}

pub(super) struct ServedNar {
    pub(super) bytes: u64,
    pub(super) content_variant: CachedPathId,
    pub(super) hash: String,
}

impl ServedNar {
    pub(super) fn record_worker_download(&self, handles: &SessionHandles, project: ProjectId) {
        handles.cache_traffic.record_worker_download(
            project,
            self.content_variant,
            minute_bucket(gradient_types::now()),
            i64::try_from(self.bytes).unwrap_or(i64::MAX),
        );
        handles
            .cache_traffic
            .record_path_read(StorePathReader::Project(project), &self.hash);
    }

    pub(super) fn record_cache_download(&self, handles: &SessionHandles, cache: CacheId) {
        handles.cache_traffic.record(
            cache,
            minute_bucket(gradient_types::now()),
            i64::try_from(self.bytes).unwrap_or(i64::MAX),
        );
        handles
            .cache_traffic
            .record_path_read(StorePathReader::Cache(cache), &self.hash);
    }
}

pub(super) struct NarStreamResume {
    pub(super) received_bytes: u64,
    pub(super) stream_token: String,
}

pub(super) async fn serve_nar_request(
    handles: &SessionHandles,
    writer: &ProtoWriter,
    mapper: &StorePathMapper,
    reader: StorePathContentVariantReader,
    job_id: &str,
    store_path: &str,
    resume: Option<NarStreamResume>,
) -> anyhow::Result<ServedNar> {
    let nar_cfg = &handles.db.config.nar;
    let limits = PassthroughLimits {
        open: Duration::from_secs(nar_cfg.storage_open_timeout_secs.get()),
        chunk_read: Duration::from_secs(nar_cfg.send_chunk_timeout_secs.get()),
        chunk_bytes: usize::try_from(nar_cfg.chunk_bytes).unwrap_or(usize::MAX),
    };
    let original = mapper
        .outbound_text(store_path)
        .unwrap_or_else(|_| store_path.to_owned());
    let Ok(path) = StorePath::parse_stored(store_path) else {
        let reason = format!("invalid store path: {original}");
        unavailable(writer, job_id, &original, &reason).await;
        return Err(anyhow::anyhow!(reason));
    };
    let selected = readable_content_variant_per_hash(handles, reader, &[path.hash().to_owned()])
        .await
        .map(|mut selected| selected.remove(path.hash()));
    let Ok(Some(content_variant)) = selected else {
        let reason = match selected {
            Err(e) => format!("content variant lookup failed for {original}: {e}"),
            Ok(_) => format!("no trusted content variant stored: {original}"),
        };
        unavailable(writer, job_id, &original, &reason).await;
        return Err(anyhow::anyhow!(reason));
    };
    let req = PassthroughRequest {
        job_id,
        store_path: &original,
        key: &content_variant.nar_object_storage_key,
        resume_from: resume.as_ref().map_or(0, |resume| resume.received_bytes),
        client_token: resume.as_ref().map(|resume| resume.stream_token.as_str()),
    };
    match send_nar(&handles.db.storage.nar_storage, writer, req, limits).await {
        Ok(bytes) => Ok(ServedNar {
            bytes,
            content_variant: content_variant.id,
            hash: content_variant.hash,
        }),
        Err(PassthroughError::NotFound(reason)) => {
            unavailable(writer, job_id, &original, &reason).await;
            invalidate_content_variant(handles, &content_variant, store_path).await;
            Err(anyhow::anyhow!(reason))
        }
        Err(e) => Err(e.into()),
    }
}

async fn readable_content_variant_per_hash(
    handles: &SessionHandles,
    reader: StorePathContentVariantReader,
    hashes: &[String],
) -> Result<HashMap<String, MCachedPath>, DbErr> {
    get_trusted_content_variant_for_each_store_path_hash_for_project_shared_build_or_binary_cache(
        &handles.db.worker_db,
        reader,
        hashes,
    )
    .await
}

pub(super) async fn serve_nar_batch_request(
    handles: &SessionHandles,
    writer: &ProtoWriter,
    mapper: &StorePathMapper,
    reader: StorePathContentVariantReader,
    (job_id, request_id): (&str, u64),
    paths: &[String],
    mut slot: ServeSlot,
) -> anyhow::Result<Vec<ServedNar>> {
    let reply = |nars| ServerMessage::NarBatch {
        job_id: job_id.to_owned(),
        nars,
        request_id,
    };
    let send_empty_reply = async || {
        while send_server_msg(writer, &reply(Vec::new())).await == Err(SendError::Stalled) {}
    };
    let Ok(batch_permit) = Arc::clone(&handles.nar_batch_permits).try_acquire_owned() else {
        drop(slot);
        debug!(%job_id, "too many small NAR groups in memory");
        send_empty_reply().await;
        return Ok(Vec::new());
    };
    let parsed: Vec<(&String, StorePath)> = paths
        .iter()
        .filter_map(|text| Some((text, StorePath::parse_stored(text).ok()?)))
        .collect();
    let hashes: Vec<String> = parsed
        .iter()
        .map(|(_, path)| path.hash().to_owned())
        .collect();
    let selected = readable_content_variant_per_hash(handles, reader, &hashes).await;
    let read = match &selected {
        Ok(selected) => read_small_readable_nars(handles, mapper, &parsed, selected).await,
        Err(_) => Vec::new(),
    };
    let (nars, served): (Vec<CompressedNar>, Vec<ServedNar>) =
        chunk_by_encoded_size(read, MAX_PROTO_BATCH_BYTES, |(nar, _)| {
            nar.data.len() + nar.store_path.len()
        })
        .into_iter()
        .next()
        .unwrap_or_default()
        .into_iter()
        .unzip();
    slot.release_server_permit();
    let frame = writer.encode(&reply(nars));
    let sent = match frame {
        Ok(frame) => writer.send_encoded(frame.attach(batch_permit)).await,
        Err(error) => Err(error),
    };
    if let Err(error) = sent {
        drop(slot);
        send_empty_reply().await;
        return Err(error.into());
    }
    selected?;
    Ok(served)
}

const BATCH_READ_CONCURRENCY: usize = 32;

async fn read_small_readable_nars(
    handles: &SessionHandles,
    mapper: &StorePathMapper,
    parsed: &[(&String, StorePath)],
    selected: &HashMap<String, MCachedPath>,
) -> Vec<(CompressedNar, ServedNar)> {
    let wanted = pick_variants_within_budget(mapper, parsed, selected);
    let remaining_read_bytes = AtomicUsize::new(MAX_PROTO_BATCH_BYTES);
    let remaining_read_bytes = &remaining_read_bytes;
    futures::stream::iter(wanted)
        .map(|(store_path, variant)| async move {
            let data = read_small_nar(
                handles,
                &variant.nar_object_storage_key,
                remaining_read_bytes,
            )
            .await?;
            let served = ServedNar {
                bytes: data.len() as u64,
                content_variant: variant.id,
                hash: variant.hash,
            };
            Some((CompressedNar { store_path, data }, served))
        })
        .buffered(BATCH_READ_CONCURRENCY)
        .filter_map(std::future::ready)
        .collect()
        .await
}

fn pick_variants_within_budget(
    mapper: &StorePathMapper,
    parsed: &[(&String, StorePath)],
    selected: &HashMap<String, MCachedPath>,
) -> Vec<(String, MCachedPath)> {
    let limit = i64::try_from(MAX_NAR_SIZE_IN_MULTI_NAR).unwrap_or(i64::MAX);
    let mut budget = MAX_PROTO_BATCH_BYTES;
    let mut wanted = Vec::new();
    for (text, path) in parsed {
        let Some(variant) = selected.get(path.hash()) else {
            continue;
        };
        if variant.nar_size > limit {
            continue;
        }
        let store_path = mapper
            .outbound_text(text)
            .unwrap_or_else(|_| text.to_string());
        let declared = variant.file_size.unwrap_or(variant.nar_size);
        let Some(left) = usize::try_from(declared)
            .ok()
            .and_then(|declared| budget.checked_sub(declared + store_path.len()))
        else {
            break;
        };
        budget = left;
        wanted.push((store_path, variant.clone()));
    }
    wanted
}

fn try_take_read_bytes(remaining_read_bytes: &AtomicUsize, bytes: usize) -> bool {
    remaining_read_bytes
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
            left.checked_sub(bytes)
        })
        .is_ok()
}

async fn read_small_nar(
    handles: &SessionHandles,
    key: &str,
    remaining_read_bytes: &AtomicUsize,
) -> Option<Bytes> {
    let nar_cfg = &handles.db.config.nar;
    let open_timeout = Duration::from_secs(nar_cfg.storage_open_timeout_secs.get());
    let chunk_timeout = Duration::from_secs(nar_cfg.send_chunk_timeout_secs.get());
    let limit = usize::try_from(MAX_NAR_SIZE_IN_MULTI_NAR).unwrap_or(usize::MAX);
    let opened = tokio::time::timeout(open_timeout, handles.db.storage.nar_storage.open(key, 0));
    match opened.await.ok()?.ok()?? {
        NarSource::Hot(bytes) => (bytes.len() <= limit
            && try_take_read_bytes(remaining_read_bytes, bytes.len()))
        .then_some(bytes),
        NarSource::Stream { size, mut stream } => {
            if size.is_some_and(|size| size > MAX_NAR_SIZE_IN_MULTI_NAR) {
                return None;
            }
            let mut buf = BytesMut::new();
            while let Some(chunk) = tokio::time::timeout(chunk_timeout, stream.next())
                .await
                .ok()?
            {
                let chunk = chunk.ok()?;
                if buf.len() + chunk.len() > limit
                    || !try_take_read_bytes(remaining_read_bytes, chunk.len())
                {
                    return None;
                }
                buf.extend_from_slice(&chunk);
            }
            Some(buf.freeze())
        }
    }
}

async fn unavailable(writer: &ProtoWriter, job_id: &str, store_path: &str, reason: &str) {
    let msg = ServerMessage::NarUnavailable {
        job_id: job_id.to_owned(),
        store_path: store_path.to_owned(),
        reason: reason.to_owned(),
    };
    let _ = send_server_msg(writer, &msg).await;
}

async fn invalidate_content_variant(
    handles: &SessionHandles,
    content_variant: &MCachedPath,
    store_path: &str,
) {
    let key = &content_variant.nar_object_storage_key;
    handles.db.storage.nar_storage.hot().invalidate(key);
    match handles
        .graph
        .demote(Demotion::MissingNarOfContentVariant {
            content_variant: content_variant.id,
        })
        .await
    {
        Ok(_) => warn!(
            %key,
            %store_path,
            "self-heal: NAR missing from storage; cached_path demoted so the path will be rebuilt"
        ),
        Err(e) => {
            warn!(%key, %store_path, error = %e, "self-heal: failed to demote cached output")
        }
    }
}

#[cfg(test)]
mod serve_nar_tests {
    use super::*;
    use bytes::Bytes;
    use gradient_fixtures::mock::{empty_db, mock_db};
    use gradient_storage::{NarStore, hot::HotNarCache};
    use gradient_test_support::state::TestState;
    use gradient_test_support::state::test_state;
    use gradient_wire::messages::ServerMessage;
    use tokio::sync::mpsc;

    fn identity() -> StorePathMapper {
        StorePathMapper::for_cache(
            Arc::new(gradient_types::IdentityMapping),
            gradient_types::ids::CacheId::nil(),
        )
    }

    fn spy_writer(timeout: Duration) -> (ProtoWriter, mpsc::Receiver<Bytes>) {
        ProtoWriter::spy(timeout)
    }

    fn decode(bytes: Bytes) -> ServerMessage {
        gradient_wire::codec::from_bytes::<ServerMessage>(
            bytes,
            *gradient_wire::PROTO_VERSIONS.end(),
        )
        .expect("deserialise ServerMessage")
    }

    const HASH: &str = "0123456789abcdfghijklmnpqrsvwxyz";
    const OBJECT_KEY: &str = "0123456789abcdfghijklmnpqrsvwxyz-variant";

    fn content_variant() -> MCachedPath {
        MCachedPath {
            hash: HASH.into(),
            nar_object_storage_key: OBJECT_KEY.into(),
            file_hash: Some("sha256:x".into()),
            created_at: gradient_types::now() - chrono::Duration::days(1),
            ..Default::default()
        }
    }

    fn db_selecting_one_content_variant() -> sea_orm::DatabaseConnection {
        mock_db()
            .append_query_results([vec![content_variant()]])
            .into_connection()
    }

    fn any_cache() -> StorePathContentVariantReader {
        StorePathContentVariantReader::Cache(gradient_types::ids::CacheId::nil())
    }

    #[tokio::test]
    async fn serve_streams_full_payload_in_chunks() {
        let state = test_state(db_selecting_one_content_variant());
        let mut payload = Vec::with_capacity(9 * 1024 * 1024);
        for i in 0..(9 * 1024 * 1024 / 4) {
            payload.extend_from_slice(&(i as u32).to_le_bytes());
        }
        let hash = HASH;
        state
            .nar_storage
            .put(OBJECT_KEY, payload.clone())
            .await
            .unwrap();

        let (writer, mut rx) = spy_writer(Duration::from_secs(5));
        let store_path = format!("/nix/store/{hash}-test-pkg");
        serve_nar_request(
            &SessionHandles::from_state(&state),
            &writer,
            &identity(),
            any_cache(),
            "job-1",
            &store_path,
            None,
        )
        .await
        .expect("serve must succeed");

        let mut assembled = Vec::with_capacity(payload.len());
        let mut nar_push_frames = 0u32;
        let mut saw_header = false;
        let mut saw_final = false;
        while let Ok(bytes) = rx.try_recv() {
            match decode(bytes) {
                ServerMessage::NarStreamHeader { total_bytes, .. } => {
                    saw_header = true;
                    assert!(!saw_final, "header must precede chunks");
                    assert_eq!(
                        usize::try_from(total_bytes).expect("total fits"),
                        payload.len()
                    );
                }
                ServerMessage::NarPush { data, is_final, .. } => {
                    assembled.extend_from_slice(&data);
                    if is_final {
                        saw_final = true;
                    }
                    nar_push_frames += 1;
                }
                other => panic!("unexpected frame: {}", other.variant_name()),
            }
        }
        assert!(saw_header, "a NarStreamHeader must precede the chunks");
        assert!(
            nar_push_frames >= 3,
            "9 MiB in 512 KiB chunks is at least 3 frames, got {nar_push_frames}"
        );
        assert!(saw_final, "the last frame must be is_final=true");
        assert_eq!(
            assembled, payload,
            "concatenated NarPush data must equal source"
        );
    }

    #[tokio::test]
    async fn serve_emits_nar_unavailable_when_missing() {
        let db = empty_db();
        let state = test_state(db);
        let (writer, mut rx) = spy_writer(Duration::from_secs(5));

        let res = serve_nar_request(
            &SessionHandles::from_state(&state),
            &writer,
            &identity(),
            any_cache(),
            "job-1",
            "/nix/store/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-missing",
            None,
        )
        .await;
        assert!(res.is_err(), "missing path must surface as Err");

        let bytes = rx.try_recv().expect("expect one frame");
        let msg = decode(bytes);
        assert_eq!(msg.variant_name(), "NarUnavailable");
        assert!(
            rx.try_recv().is_err(),
            "no further frames after NarUnavailable"
        );
    }

    #[tokio::test]
    async fn serve_answers_a_hot_entry_in_bulk_chunks() {
        let cli = gradient_test_support::prelude::test_cli();
        let storage = gradient_storage::NarStore::local(&cli.server.base_dir)
            .unwrap()
            .with_hot_cache(gradient_storage::HotNarCache::new(
                4 * 1024 * 1024,
                2 * 1024 * 1024,
            ));
        let state = TestState::new()
            .worker_db(db_selecting_one_content_variant())
            .nar_storage(storage)
            .build();
        let payload: Vec<u8> = (0..=u8::MAX).cycle().take(1024 * 1024 + 123).collect();
        let hash = HASH;
        state
            .nar_storage
            .hot()
            .insert(OBJECT_KEY, Bytes::from(payload.clone()));

        let (writer, mut rx) = spy_writer(Duration::from_secs(5));
        let store_path = format!("/nix/store/{hash}-test-pkg");
        serve_nar_request(
            &SessionHandles::from_state(&state),
            &writer,
            &identity(),
            any_cache(),
            "job-1",
            &store_path,
            None,
        )
        .await
        .expect("serve from RAM");

        let mut assembled = Vec::new();
        let mut frames = 0u32;
        while let Ok(bytes) = rx.try_recv() {
            match decode(bytes) {
                ServerMessage::NarStreamHeader { total_bytes, .. } => {
                    assert_eq!(
                        usize::try_from(total_bytes).expect("total fits"),
                        payload.len()
                    );
                }
                ServerMessage::NarPush { data, .. } => {
                    assembled.extend_from_slice(&data);
                    frames += 1;
                }
                other => panic!("unexpected frame: {}", other.variant_name()),
            }
        }
        assert_eq!(assembled, payload);
        assert!(
            frames >= 3,
            "1 MiB in 512 KiB chunks is at least three frames"
        );
        assert_eq!(state.nar_storage.hot().stats().hits, 1);
    }

    #[tokio::test]
    async fn an_invalid_store_path_is_unavailable() {
        let db = empty_db();
        let state = test_state(db);
        let (writer, mut rx) = spy_writer(Duration::from_secs(5));

        let res = serve_nar_request(
            &SessionHandles::from_state(&state),
            &writer,
            &identity(),
            any_cache(),
            "job-1",
            "not_a_store_path",
            None,
        )
        .await;

        assert!(res.is_err());
        let msg = decode(rx.try_recv().expect("one frame"));
        assert_eq!(msg.variant_name(), "NarUnavailable");
        assert!(rx.try_recv().is_err());
    }

    fn assembled_nar(rx: &mut mpsc::Receiver<Bytes>) -> Vec<u8> {
        let mut assembled = Vec::new();
        while let Ok(bytes) = rx.try_recv() {
            if let ServerMessage::NarPush { data, .. } = decode(bytes) {
                assembled.extend_from_slice(&data);
            }
        }
        assembled
    }

    #[tokio::test]
    async fn each_reader_receives_the_bytes_of_the_content_variant_it_trusts() {
        use gradient_fixtures::store_path_content_variants::{
            FIRST_KEY, SECOND_KEY, SHARED, two_variants_of_one_hash_and_one_untrusted_hash,
        };

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let state = TestState::new().worker_db(readers.db.connection()).build();
        state
            .nar_storage
            .put(FIRST_KEY, b"variant of project A".to_vec())
            .await
            .unwrap();
        state
            .nar_storage
            .put(SECOND_KEY, b"variant of project B".to_vec())
            .await
            .unwrap();
        let store_path = format!("/nix/store/{SHARED}-shared");

        let mut received = Vec::new();
        for project in [readers.project_a, readers.project_b] {
            let (writer, mut rx) = spy_writer(Duration::from_secs(5));
            serve_nar_request(
                &SessionHandles::from_state(&state),
                &writer,
                &identity(),
                StorePathContentVariantReader::Project(project),
                "job-1",
                &store_path,
                None,
            )
            .await
            .expect("serve the trusted variant");
            received.push(assembled_nar(&mut rx));
        }

        assert_eq!(
            received,
            vec![
                b"variant of project A".to_vec(),
                b"variant of project B".to_vec()
            ]
        );
        readers.db.finish().await;
    }

    struct WorkerAnswersOnSharedBuild {
        requested: Option<Vec<u8>>,
        resumed: Option<Vec<u8>>,
        pulled_nar_hashes: Vec<Option<String>>,
    }

    async fn answers_to_the_build_job_of_project_a_on_the_shared_build_of_project_b(
        readers: &gradient_fixtures::store_path_content_variants::Readers,
    ) -> WorkerAnswersOnSharedBuild {
        use super::super::cache::{CacheQueryJob, handle_cache_query};
        use super::super::inbound::{ActiveJob, ActiveJobs, fixture::pending_build};
        use gradient_fixtures::store_path_content_variants::{FIRST_KEY, SECOND_KEY, SHARED};
        use gradient_scheduler::jobs::PendingJob;

        let state = TestState::new()
            .worker_db(readers.db.connection())
            .web_db(readers.db.connection())
            .cache_db(readers.db.connection())
            .build();
        for (key, bytes) in [
            (FIRST_KEY, b"variant of project A"),
            (SECOND_KEY, b"variant of project B"),
        ] {
            state.nar_storage.put(key, bytes.to_vec()).await.unwrap();
        }
        let handles = SessionHandles::from_state(&state);
        let PendingJob::Compute(mut build_job) = pending_build(readers.build_b) else {
            unreachable!("build jobs come from the fixture");
        };
        build_job.project_id = readers.project_a;
        let active = ActiveJobs::from(std::collections::HashMap::from([(
            "j1".to_owned(),
            ActiveJob {
                assignment_id: gradient_types::ids::DispatchedJobId::now_v7(),
                pending: PendingJob::Compute(build_job),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        )]));
        let reader = active
            .store_path_content_variant_reader_for_job("j1", false)
            .expect("the build job is active");
        let store_path = format!("/nix/store/{SHARED}-shared");

        let mut served = Vec::new();
        for resume in [
            None,
            Some(NarStreamResume {
                received_bytes: 0,
                stream_token: "token-of-another-stream".into(),
            }),
        ] {
            let (writer, mut rx) = spy_writer(Duration::from_secs(5));
            let result = serve_nar_request(
                &handles,
                &writer,
                &identity(),
                reader.clone(),
                "j1",
                &store_path,
                resume,
            )
            .await;
            served.push(result.ok().map(|_| assembled_nar(&mut rx)));
        }
        let pulled = handle_cache_query(
            &handles,
            "w1",
            CacheQueryJob {
                project: readers.project_a,
                content_variant_reader: reader,
                mapper: None,
                upload_never_copy_paths: false,
                proxy_worker_id: None,
            },
            std::slice::from_ref(&store_path),
            &[],
            gradient_wire::types::QueryMode::Pull,
            false,
        )
        .await
        .expect("cache query ran");
        let resumed = served.pop().flatten();
        WorkerAnswersOnSharedBuild {
            requested: served.pop().flatten(),
            resumed,
            pulled_nar_hashes: pulled.into_iter().map(|entry| entry.nar_hash).collect(),
        }
    }

    #[tokio::test]
    async fn test_build_job_gets_stored_nar_variant_trusted_by_every_project_with_live_job_on_shared_derivation_build()
     {
        let readers = gradient_fixtures::store_path_content_variants::create_test_database_with_project_a_build_job_on_project_b_derivation_and_optional_upload_cache_read(true).await;

        let answers =
            answers_to_the_build_job_of_project_a_on_the_shared_build_of_project_b(&readers).await;

        let variant_of_b = Some(b"variant of project B".to_vec());
        assert_eq!(
            (
                answers.requested,
                answers.resumed,
                answers.pulled_nar_hashes
            ),
            (
                variant_of_b.clone(),
                variant_of_b,
                vec![Some("sha256:second".to_owned())]
            )
        );
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn build_job_on_shared_derivation_build_gets_no_nar_variant_when_no_variant_is_trusted_by_every_project_with_a_live_job()
     {
        let readers = gradient_fixtures::store_path_content_variants::create_test_database_with_project_a_build_job_on_project_b_derivation_and_optional_upload_cache_read(false).await;

        let answers =
            answers_to_the_build_job_of_project_a_on_the_shared_build_of_project_b(&readers).await;

        assert_eq!(
            (
                answers.requested,
                answers.resumed,
                answers.pulled_nar_hashes
            ),
            (None, None, vec![])
        );
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn build_job_gets_no_nar_variant_when_all_jobs_on_shared_derivation_build_are_aborted() {
        let readers = gradient_fixtures::store_path_content_variants::create_test_database_with_project_a_build_job_on_project_b_derivation_and_optional_upload_cache_read(true).await;
        readers
            .db
            .execute("UPDATE build_job SET aborted = true")
            .await;

        let answers =
            answers_to_the_build_job_of_project_a_on_the_shared_build_of_project_b(&readers).await;

        assert_eq!(
            (
                answers.requested,
                answers.resumed,
                answers.pulled_nar_hashes
            ),
            (None, None, vec![])
        );
        readers.db.finish().await;
    }

    const TEST_DIRECT_INPUT_UNSIGNED_STORE_PATH_HASH: &str = "88888888888888888888888888888888";
    const UNSIGNED_STORED_COPY_LISTED_REFERENCE_STORE_PATH_HASH: &str =
        "99999999999999999999999999999999";
    const UNSIGNED_STORED_COPY_STORE_PATH_HASH_NOT_IN_INPUT_CLOSURE: &str =
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const UNSIGNED_COPY_STORE_PATH_HASH_REFERENCED_AFTER_FIRST_REQUEST: &str =
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    struct ProjectWithoutSigningKeyLiveBuildOnSharedBuildFixture {
        db: gradient_fixtures::database::TestDatabase,
        handles: SessionHandles,
        project_without_signing_cache_id_with_job_on_shared_build: gradient_types::ids::ProjectId,
        shared_build_id: gradient_types::ids::DerivationBuildId,
    }

    async fn build_input_closure_reachability_fixture()
    -> ProjectWithoutSigningKeyLiveBuildOnSharedBuildFixture {
        use gradient_types::ids::EvaluationId;

        let (dependency_evaluation_id, parent_derivation_evaluation_id) =
            (EvaluationId::now_v7(), EvaluationId::now_v7());
        let dependency_derivation_store_path =
            format!("/nix/store/{}-dependency.drv", "p".repeat(32));
        let parent_derivation_store_path = format!("/nix/store/{}-parent.drv", "q".repeat(32));
        let db = gradient_fixtures::shape::shape()
            .evaluation(dependency_evaluation_id)
            .derivation(&dependency_derivation_store_path)
            .output(TEST_DIRECT_INPUT_UNSIGNED_STORE_PATH_HASH)
            .job()
            .shared_build_option(|b| b.fetchable = true)
            .cached_path(TEST_DIRECT_INPUT_UNSIGNED_STORE_PATH_HASH, "dependency")
            .references(&[(
                UNSIGNED_STORED_COPY_LISTED_REFERENCE_STORE_PATH_HASH,
                "reference",
            )])
            .cached_path(
                UNSIGNED_STORED_COPY_LISTED_REFERENCE_STORE_PATH_HASH,
                "reference",
            )
            .cached_path(
                UNSIGNED_STORED_COPY_STORE_PATH_HASH_NOT_IN_INPUT_CLOSURE,
                "outside",
            )
            .cached_path(
                UNSIGNED_COPY_STORE_PATH_HASH_REFERENCED_AFTER_FIRST_REQUEST,
                "late",
            )
            .evaluation(parent_derivation_evaluation_id)
            .derivation(&parent_derivation_store_path)
            .depends_on(&dependency_derivation_store_path)
            .job()
            .into_database()
            .await;
        let state = TestState::new()
            .worker_db(db.connection())
            .web_db(db.connection())
            .cache_db(db.connection())
            .build();
        for hash in [
            TEST_DIRECT_INPUT_UNSIGNED_STORE_PATH_HASH,
            UNSIGNED_STORED_COPY_LISTED_REFERENCE_STORE_PATH_HASH,
            UNSIGNED_STORED_COPY_STORE_PATH_HASH_NOT_IN_INPUT_CLOSURE,
            UNSIGNED_COPY_STORE_PATH_HASH_REFERENCED_AFTER_FIRST_REQUEST,
        ] {
            state
                .nar_storage
                .put(
                    &format!("{hash}-abc"),
                    format!("nar of {hash}").into_bytes(),
                )
                .await
                .unwrap();
        }
        ProjectWithoutSigningKeyLiveBuildOnSharedBuildFixture {
            handles: SessionHandles::from_state(&state),
            project_without_signing_cache_id_with_job_on_shared_build: db
                .project_of(parent_derivation_evaluation_id)
                .await,
            shared_build_id: db.shared_build(&parent_derivation_store_path).await.id,
            db,
        }
    }

    const EARLY_DOWNLOAD: &str = "early-inputs-1";
    const TEST_CHUNK_BYTES: usize = 4096;

    struct EarlyArchiveTransfer {
        db: gradient_fixtures::database::TestDatabase,
        state: Arc<gradient_core::ServerState>,
        session: super::super::inbound::fixture::TestSession,
        sent: mpsc::Receiver<Bytes>,
        store_path: String,
        received: Vec<u8>,
        stream_token: String,
    }

    impl EarlyArchiveTransfer {
        async fn start(archive: &[u8]) -> Self {
            use super::super::inbound::EarlyInputDownload;
            use super::super::inbound::fixture::{TestSession, pending_build};
            use gradient_scheduler::jobs::PendingJob;

            let fixture = build_input_closure_reachability_fixture().await;
            let state = TestState::new()
                .worker_db(fixture.db.connection())
                .web_db(fixture.db.connection())
                .cache_db(fixture.db.connection())
                .config(|config| config.nar.chunk_bytes = TEST_CHUNK_BYTES as u64)
                .build();
            let (mut session, sent, _admitted) = TestSession::new(&test_state(empty_db())).await;
            session.handles = SessionHandles::from_state(&state);
            let mut pending = pending_build(fixture.shared_build_id);
            if let PendingJob::Compute(build) = &mut pending {
                build.project_id =
                    fixture.project_without_signing_cache_id_with_job_on_shared_build;
            }
            session.active.insert_early_download(
                EARLY_DOWNLOAD.to_owned(),
                EarlyInputDownload {
                    pending,
                    input_closure_set: Default::default(),
                    downloaded_probe_words: Vec::new(),
                    transfer_stoppers: HashMap::new(),
                },
            );
            let hash = TEST_DIRECT_INPUT_UNSIGNED_STORE_PATH_HASH;
            let transfer = Self {
                db: fixture.db,
                state,
                session,
                sent,
                store_path: format!("/nix/store/{hash}-dependency"),
                received: Vec::new(),
                stream_token: String::new(),
            };
            transfer.store_archive(archive).await;
            transfer
        }

        fn storage_key() -> String {
            format!("{TEST_DIRECT_INPUT_UNSIGNED_STORE_PATH_HASH}-abc")
        }

        async fn store_archive(&self, archive: &[u8]) {
            let storage = &self.state.nar_storage;
            let stored = storage.put(&Self::storage_key(), archive.to_vec()).await;
            stored.unwrap();
        }

        async fn handle(&mut self, message: gradient_wire::messages::ClientMessage) {
            let (mut ctx, uploads) = self.session.split();
            assert!(ctx.handle(message, uploads).await);
        }

        async fn request(&mut self) {
            use gradient_wire::messages::ClientMessage;

            let (job_id, store_path) = (EARLY_DOWNLOAD.to_owned(), self.store_path.clone());
            let message = if self.received.is_empty() {
                ClientMessage::NarRequest {
                    job_id,
                    paths: vec![store_path],
                }
            } else {
                ClientMessage::NarRequestResume {
                    job_id,
                    store_path,
                    received_bytes: self.received.len() as u64,
                    stream_token: self.stream_token.clone(),
                }
            };
            self.handle(message).await;
        }

        async fn cancel(&mut self) {
            let message = gradient_wire::messages::ClientMessage::CancelNarTransfer {
                job_id: EARLY_DOWNLOAD.to_owned(),
                store_path: self.store_path.clone(),
            };
            self.handle(message).await;
        }

        async fn receive_up_to(&mut self, chunks: usize) -> Option<&'static str> {
            let mut received_chunks = 0;
            while received_chunks < chunks {
                let frame = tokio::time::timeout(Duration::from_secs(20), self.sent.recv())
                    .await
                    .expect("the transfer sends or ends");
                let message = decode(frame.expect("the session is open"));
                match message {
                    ServerMessage::NarStreamHeader { stream_token, .. } => {
                        self.stream_token = stream_token;
                    }
                    ServerMessage::NarPush {
                        data,
                        offset,
                        is_final,
                        ..
                    } => {
                        let offset = usize::try_from(offset).unwrap();
                        assert!(offset == 0 || offset == self.received.len());
                        self.received.truncate(offset);
                        self.received.extend_from_slice(&data);
                        received_chunks += 1;
                        if is_final {
                            return Some("NarPush");
                        }
                    }
                    end => return Some(end.variant_name()),
                }
            }
            None
        }

        async fn receive_until_end(&mut self) -> &'static str {
            let end = self.receive_up_to(usize::MAX).await;
            end.expect("only an end stops this")
        }

        async fn start_and_pause(&mut self) {
            self.request().await;
            assert_eq!(self.receive_up_to(20).await, None);
            self.cancel().await;
            assert_eq!(self.receive_until_end().await, "NarAbort");
        }

        async fn assert_slot_is_free(&self) {
            let slot = Arc::clone(&self.session.limits.nar_serve_semaphore).acquire_owned();
            let free = tokio::time::timeout(Duration::from_secs(20), slot).await;
            drop(free.expect("a stopped transfer frees its slot").unwrap());
        }
    }

    fn archive(chunks: usize, seed: u8) -> Vec<u8> {
        let bytes =
            (0..chunks * TEST_CHUNK_BYTES + 123).map(|i| u8::try_from(i / 7 % 251).unwrap() ^ seed);
        bytes.collect()
    }

    #[tokio::test]
    async fn a_transfer_with_several_pauses_continues_at_its_offset() {
        let archive = archive(600, 0);
        let mut transfer = EarlyArchiveTransfer::start(&archive).await;

        let mut received = 0;
        for _ in 0..3 {
            transfer.start_and_pause().await;
            transfer.assert_slot_is_free().await;
            assert!(transfer.received.len() > received);
            assert!(transfer.received.len() < archive.len());
            received = transfer.received.len();
        }
        transfer.request().await;
        assert_eq!(transfer.receive_up_to(1).await, None);
        assert_eq!(transfer.received.len(), received + TEST_CHUNK_BYTES);
        assert_eq!(transfer.receive_until_end().await, "NarPush");

        assert!(transfer.received == archive);
        transfer.db.finish().await;
    }

    #[tokio::test]
    async fn a_canceled_request_waiting_for_a_slot_ends_without_data() {
        let mut transfer = EarlyArchiveTransfer::start(&archive(4, 0)).await;
        let slot = Arc::clone(&transfer.session.limits.nar_serve_semaphore)
            .acquire_owned()
            .await
            .unwrap();

        transfer.request().await;
        transfer.cancel().await;

        assert_eq!(transfer.receive_until_end().await, "NarAbort");
        assert!(transfer.received.is_empty());
        drop(slot);
        transfer.db.finish().await;
    }

    #[tokio::test]
    async fn an_archive_replaced_during_a_pause_is_sent_from_the_start() {
        let mut transfer = EarlyArchiveTransfer::start(&archive(300, 0)).await;
        transfer.start_and_pause().await;

        let replacement = archive(250, 0xff);
        transfer.store_archive(&replacement).await;
        transfer.request().await;

        assert_eq!(transfer.receive_until_end().await, "NarPush");
        assert!(transfer.received == replacement);
        transfer.db.finish().await;
    }

    #[tokio::test]
    async fn an_archive_deleted_during_a_pause_is_unavailable() {
        let mut transfer = EarlyArchiveTransfer::start(&archive(300, 0)).await;
        transfer.start_and_pause().await;
        let received = transfer.received.len();

        let key = EarlyArchiveTransfer::storage_key();
        transfer.state.nar_storage.delete(&key).await.unwrap();
        transfer.request().await;

        assert_eq!(transfer.receive_until_end().await, "NarUnavailable");
        assert_eq!(transfer.received.len(), received);
        transfer.db.finish().await;
    }

    #[tokio::test]
    async fn a_worker_without_the_download_cannot_resume_it() {
        let mut transfer = EarlyArchiveTransfer::start(&archive(300, 0)).await;
        transfer.start_and_pause().await;
        let received = transfer.received.len();

        assert!(
            transfer
                .session
                .active
                .remove_early_download(EARLY_DOWNLOAD)
        );
        transfer.request().await;

        assert_eq!(transfer.receive_until_end().await, "NarUnavailable");
        assert_eq!(transfer.received.len(), received);
        transfer.db.finish().await;
    }

    #[tokio::test]
    async fn the_end_of_an_early_download_stops_its_transfer() {
        let archive = archive(600, 0);
        let mut transfer = EarlyArchiveTransfer::start(&archive).await;
        transfer.request().await;
        assert_eq!(transfer.receive_up_to(20).await, None);

        assert!(
            transfer
                .session
                .active
                .remove_early_download(EARLY_DOWNLOAD)
        );

        assert_eq!(transfer.receive_until_end().await, "NarAbort");
        assert!(transfer.received.len() < archive.len());
        transfer.assert_slot_is_free().await;
        transfer.db.finish().await;
    }

    fn active_jobs_map_with_shared_build_job_under_job_id(
        fixture: &ProjectWithoutSigningKeyLiveBuildOnSharedBuildFixture,
        job_ids: &[&str],
    ) -> super::super::inbound::ActiveJobs {
        use super::super::inbound::{ActiveJob, ActiveJobs, fixture::pending_build};
        use gradient_scheduler::jobs::PendingJob;

        ActiveJobs::from(
            job_ids
                .iter()
                .map(|job_id| {
                    let PendingJob::Compute(mut build_job) = pending_build(fixture.shared_build_id)
                    else {
                        unreachable!("build jobs come from the fixture");
                    };
                    build_job.project_id =
                        fixture.project_without_signing_cache_id_with_job_on_shared_build;
                    (
                        (*job_id).to_owned(),
                        ActiveJob {
                            assignment_id: gradient_types::ids::DispatchedJobId::now_v7(),
                            pending: PendingJob::Compute(build_job),
                            cluster: None,
                            input_closure_set: Default::default(),
                            drv_probe_words: Vec::new(),
                            cache_full_refusal: false,
                            early_build_result: None,
                        },
                    )
                })
                .collect::<std::collections::HashMap<_, _>>(),
        )
    }

    async fn request_nar_bytes_for_one_store_path_hash(
        fixture: &ProjectWithoutSigningKeyLiveBuildOnSharedBuildFixture,
        reader: StorePathContentVariantReader,
        hash: &str,
    ) -> Result<Vec<u8>, String> {
        let store_path = format!("/nix/store/{hash}-path");
        let (writer, mut rx) = spy_writer(Duration::from_secs(5));
        let result = serve_nar_request(
            &fixture.handles,
            &writer,
            &identity(),
            reader,
            "j1",
            &store_path,
            None,
        )
        .await;
        match result {
            Ok(_) => Ok(assembled_nar(&mut rx)),
            Err(_) => match decode(rx.try_recv().expect("one frame")) {
                ServerMessage::NarUnavailable { reason, .. } => {
                    Err(reason.replacen(&store_path, "", 1))
                }
                other => panic!("unexpected frame: {}", other.variant_name()),
            },
        }
    }

    async fn send_pull_path_info_cache_query_and_return_sorted_answered_store_paths(
        fixture: &ProjectWithoutSigningKeyLiveBuildOnSharedBuildFixture,
        reader: StorePathContentVariantReader,
        hashes: &[&str],
    ) -> Vec<String> {
        use super::super::cache::{CacheQueryJob, handle_cache_query};

        let requested_store_paths: Vec<String> = hashes
            .iter()
            .map(|hash| format!("/nix/store/{hash}-path"))
            .collect();
        let mut sorted_store_paths_answered_by_path_info_cache_query: Vec<String> =
            handle_cache_query(
                &fixture.handles,
                "w1",
                CacheQueryJob {
                    project: fixture.project_without_signing_cache_id_with_job_on_shared_build,
                    content_variant_reader: reader,
                    mapper: None,
                    upload_never_copy_paths: false,
                    proxy_worker_id: None,
                },
                &requested_store_paths,
                &[],
                gradient_wire::types::QueryMode::Pull,
                false,
            )
            .await
            .expect("cache query ran")
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        sorted_store_paths_answered_by_path_info_cache_query.sort();
        sorted_store_paths_answered_by_path_info_cache_query
    }

    #[tokio::test]
    async fn build_job_without_signing_cache_serves_direct_input_and_reference_and_refuses_path_outside_input_closure()
     {
        let test_database_sessions_and_shared_build_id_for_live_build_job =
            build_input_closure_reachability_fixture().await;
        let running_jobs_by_job_id = active_jobs_map_with_shared_build_job_under_job_id(
            &test_database_sessions_and_shared_build_id_for_live_build_job,
            &["j1"],
        );
        let content_variant_reader_for_job_j1 = running_jobs_by_job_id
            .store_path_content_variant_reader_for_job("j1", false)
            .expect("the build job is active");
        let requested_store_path_hashes = [
            TEST_DIRECT_INPUT_UNSIGNED_STORE_PATH_HASH,
            UNSIGNED_STORED_COPY_LISTED_REFERENCE_STORE_PATH_HASH,
            UNSIGNED_STORED_COPY_STORE_PATH_HASH_NOT_IN_INPUT_CLOSURE,
        ];

        let sorted_store_paths_answered_by_path_info_cache_query =
            send_pull_path_info_cache_query_and_return_sorted_answered_store_paths(
                &test_database_sessions_and_shared_build_id_for_live_build_job,
                content_variant_reader_for_job_j1.clone(),
                &requested_store_path_hashes,
            )
            .await;
        let mut nar_bytes_or_refusal_by_requested_hash = Vec::new();
        for hash in requested_store_path_hashes {
            nar_bytes_or_refusal_by_requested_hash.push(
                request_nar_bytes_for_one_store_path_hash(
                    &test_database_sessions_and_shared_build_id_for_live_build_job,
                    content_variant_reader_for_job_j1.clone(),
                    hash,
                )
                .await,
            );
        }
        let expected_nar_unavailable_for_store_path_without_stored_copy =
            request_nar_bytes_for_one_store_path_hash(
                &test_database_sessions_and_shared_build_id_for_live_build_job,
                content_variant_reader_for_job_j1,
                &"c".repeat(32),
            )
            .await;
        test_database_sessions_and_shared_build_id_for_live_build_job
            .db
            .finish()
            .await;

        assert_eq!(
            sorted_store_paths_answered_by_path_info_cache_query,
            vec![
                format!("/nix/store/{TEST_DIRECT_INPUT_UNSIGNED_STORE_PATH_HASH}-path"),
                format!("/nix/store/{UNSIGNED_STORED_COPY_LISTED_REFERENCE_STORE_PATH_HASH}-path"),
            ],
            "Path info can respond to direct inputs and their references for build jobs of projects without a signing cache. Paths outside the input closure of a shared build get no response."
        );
        assert!(expected_nar_unavailable_for_store_path_without_stored_copy.is_err());
        assert_eq!(
            nar_bytes_or_refusal_by_requested_hash,
            vec![
                Ok(format!("nar of {TEST_DIRECT_INPUT_UNSIGNED_STORE_PATH_HASH}").into_bytes()),
                Ok(
                    format!("nar of {UNSIGNED_STORED_COPY_LISTED_REFERENCE_STORE_PATH_HASH}")
                        .into_bytes()
                ),
                expected_nar_unavailable_for_store_path_without_stored_copy,
            ],
            "NAR requests serve the bytes of the direct inputs and their references. The server can reject a path outside the input closure with the same response as a path with no stored copy."
        );
    }

    #[tokio::test]
    async fn exec_job_gets_program_closure_nar_from_cache_project_does_not_read_and_refuses_path_outside_program_closure_same_as_no_stored_copy()
     {
        use super::super::inbound::{ActiveJob, ActiveJobs, fixture::pending_exec};
        use gradient_scheduler::jobs::PendingJob;
        use gradient_types::ids::{CacheId, EvaluationId, ExecJobAttemptId};

        let program_output = "d".repeat(32);
        let dependency_output = "f".repeat(32);
        let outside_closure = "g".repeat(32);
        let dependency_derivation = format!("/nix/store/{}-dependency.drv", "h".repeat(32));
        let (program_evaluation, uploader_evaluation) =
            (EvaluationId::now_v7(), EvaluationId::now_v7());
        let unread_cache = CacheId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(program_evaluation)
            .derivation(&dependency_derivation)
            .output(&dependency_output)
            .derivation(&format!("/nix/store/{}-program.drv", "j".repeat(32)))
            .output(&program_output)
            .runtime_depends_on(&dependency_derivation)
            .evaluation(uploader_evaluation)
            .into_cache(unread_cache)
            .cached_path(&dependency_output, "dependency")
            .cached_path(&outside_closure, "outside")
            .into_database()
            .await;
        db.execute("DELETE FROM store_path_content_producer").await;
        db.execute(&format!(
            "INSERT INTO cached_path_signature (id, cached_path, cache, created_at) \
             SELECT uuidv7(), c.id, '{unread_cache}', c.created_at FROM cached_path c"
        ))
        .await;
        let state = TestState::new()
            .worker_db(db.connection())
            .web_db(db.connection())
            .cache_db(db.connection())
            .build();
        for hash in [&dependency_output, &outside_closure] {
            state
                .nar_storage
                .put(
                    &format!("{hash}-abc"),
                    format!("nar of {hash}").into_bytes(),
                )
                .await
                .unwrap();
        }
        let PendingJob::Exec(mut exec_job) = pending_exec(ExecJobAttemptId::now_v7()) else {
            unreachable!("exec jobs come from the fixture");
        };
        exec_job.project_id = db.project_of(program_evaluation).await;
        exec_job.spec.program = format!("/nix/store/{program_output}-program/bin/program");
        let fixture = ProjectWithoutSigningKeyLiveBuildOnSharedBuildFixture {
            handles: SessionHandles::from_state(&state),
            project_without_signing_cache_id_with_job_on_shared_build: exec_job.project_id,
            shared_build_id: gradient_types::ids::DerivationBuildId::now_v7(),
            db,
        };
        let running_jobs_by_job_id = ActiveJobs::from(std::collections::HashMap::from([(
            "j1".to_owned(),
            ActiveJob {
                assignment_id: gradient_types::ids::DispatchedJobId::now_v7(),
                pending: PendingJob::Exec(exec_job),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        )]));
        let reader = running_jobs_by_job_id
            .store_path_content_variant_reader_for_job("j1", false)
            .expect("the exec job is active");

        let dependency_nar =
            request_nar_bytes_for_one_store_path_hash(&fixture, reader.clone(), &dependency_output)
                .await;
        let outside_nar =
            request_nar_bytes_for_one_store_path_hash(&fixture, reader.clone(), &outside_closure)
                .await;
        let no_stored_copy =
            request_nar_bytes_for_one_store_path_hash(&fixture, reader, &"c".repeat(32)).await;
        fixture.db.finish().await;

        assert_eq!(
            dependency_nar,
            Ok(format!("nar of {dependency_output}").into_bytes()),
            "Exec jobs read the paths in the program closure from a cache that the project doesn't read. That cache is the only place where those paths exist."
        );
        assert!(no_stored_copy.is_err());
        assert_eq!(
            outside_nar, no_stored_copy,
            "An exec job is refused a stored path outside its program closure with the same answer as a path without a stored copy."
        );
    }

    #[tokio::test]
    async fn same_job_requests_share_input_closure_set_computed_once_while_second_job_gets_own_set_without_removed_database_reference()
     {
        let test_database_sessions_and_shared_build_id_for_live_build_job =
            build_input_closure_reachability_fixture().await;
        let running_jobs_by_job_id = active_jobs_map_with_shared_build_job_under_job_id(
            &test_database_sessions_and_shared_build_id_for_live_build_job,
            &["j1", "j2"],
        );
        let content_variant_reader_for_active_job_id = |job_id: &str| {
            running_jobs_by_job_id
                .store_path_content_variant_reader_for_job(job_id, false)
                .expect("the build job is active")
        };

        let job1_first_query_paths_before_reference_removal =
            send_pull_path_info_cache_query_and_return_sorted_answered_store_paths(
                &test_database_sessions_and_shared_build_id_for_live_build_job,
                content_variant_reader_for_active_job_id("j1"),
                &[UNSIGNED_STORED_COPY_LISTED_REFERENCE_STORE_PATH_HASH],
            )
            .await;
        test_database_sessions_and_shared_build_id_for_live_build_job
            .db
            .execute(&format!(
                "UPDATE cached_path SET \"references\" = NULL \
                 WHERE hash = '{TEST_DIRECT_INPUT_UNSIGNED_STORE_PATH_HASH}'"
            ))
            .await;
        let same_job_nar_response_after_reference_removed_from_database =
            request_nar_bytes_for_one_store_path_hash(
                &test_database_sessions_and_shared_build_id_for_live_build_job,
                content_variant_reader_for_active_job_id("j1"),
                UNSIGNED_STORED_COPY_LISTED_REFERENCE_STORE_PATH_HASH,
            )
            .await;
        let removed_reference_request_result_for_second_job =
            request_nar_bytes_for_one_store_path_hash(
                &test_database_sessions_and_shared_build_id_for_live_build_job,
                content_variant_reader_for_active_job_id("j2"),
                UNSIGNED_STORED_COPY_LISTED_REFERENCE_STORE_PATH_HASH,
            )
            .await;
        test_database_sessions_and_shared_build_id_for_live_build_job
            .db
            .finish()
            .await;

        assert_eq!(
            (
                job1_first_query_paths_before_reference_removal.len(),
                same_job_nar_response_after_reference_removed_from_database.is_ok(),
                removed_reference_request_result_for_second_job.is_ok()
            ),
            (1, true, false),
            "One job request can use one input closure set. The worker can compute that set once. The database can remove the reference to the closure. The same job can still get that set. A second job on the same shared build can compute its own set. That job can get a rejection."
        );
    }

    #[tokio::test]
    async fn test_store_path_added_to_direct_input_after_first_request_is_served_by_path_info_and_nar_after_recompute_on_miss()
     {
        let test_database_sessions_and_shared_build_id_for_live_build_job =
            build_input_closure_reachability_fixture().await;
        let running_jobs_by_job_id = active_jobs_map_with_shared_build_job_under_job_id(
            &test_database_sessions_and_shared_build_id_for_live_build_job,
            &["j1"],
        );
        let content_variant_reader_for_job_j1 = running_jobs_by_job_id
            .store_path_content_variant_reader_for_job("j1", false)
            .expect("the build job is active");

        let store_paths_served_in_first_path_info_query =
            send_pull_path_info_cache_query_and_return_sorted_answered_store_paths(
                &test_database_sessions_and_shared_build_id_for_live_build_job,
                content_variant_reader_for_job_j1.clone(),
                &[TEST_DIRECT_INPUT_UNSIGNED_STORE_PATH_HASH],
            )
            .await;
        test_database_sessions_and_shared_build_id_for_live_build_job
            .db
            .execute(&format!(
                "UPDATE cached_path SET \"references\" = \"references\" || \
                 ' {UNSIGNED_COPY_STORE_PATH_HASH_REFERENCED_AFTER_FIRST_REQUEST}-late' \
                 WHERE hash = '{TEST_DIRECT_INPUT_UNSIGNED_STORE_PATH_HASH}'"
            ))
            .await;
        let later_referenced_store_paths =
            send_pull_path_info_cache_query_and_return_sorted_answered_store_paths(
                &test_database_sessions_and_shared_build_id_for_live_build_job,
                content_variant_reader_for_job_j1.clone(),
                &[UNSIGNED_COPY_STORE_PATH_HASH_REFERENCED_AFTER_FIRST_REQUEST],
            )
            .await;
        let nar_response_for_store_path_referenced_after_first_request =
            request_nar_bytes_for_one_store_path_hash(
                &test_database_sessions_and_shared_build_id_for_live_build_job,
                content_variant_reader_for_job_j1,
                UNSIGNED_COPY_STORE_PATH_HASH_REFERENCED_AFTER_FIRST_REQUEST,
            )
            .await;
        test_database_sessions_and_shared_build_id_for_live_build_job
            .db
            .finish()
            .await;

        assert_eq!(
            (
                store_paths_served_in_first_path_info_query.len(),
                later_referenced_store_paths,
                nar_response_for_store_path_referenced_after_first_request
            ),
            (
                1,
                vec![format!(
                    "/nix/store/{UNSIGNED_COPY_STORE_PATH_HASH_REFERENCED_AFTER_FIRST_REQUEST}-path"
                )],
                Ok(format!(
                    "nar of {UNSIGNED_COPY_STORE_PATH_HASH_REFERENCED_AFTER_FIRST_REQUEST}"
                )
                .into_bytes()),
            ),
            "The first stored copy that a direct input can reference after the first request of the job is a miss. A recompute of the set follows and path info and NAR requests provide that copy."
        );
    }

    #[tokio::test]
    async fn a_hash_with_only_an_untrusted_content_variant_is_unavailable_and_demotes_nothing() {
        use gradient_fixtures::store_path_content_variants::{
            UNTRUSTED, two_variants_of_one_hash_and_one_untrusted_hash,
        };

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let graph = gradient_graph::Graph::new();
        let state = TestState::new()
            .worker_db(readers.db.connection())
            .web_db(readers.db.connection())
            .cache_db(readers.db.connection())
            .graph(Arc::clone(&graph))
            .build();
        graph.spawn(state.db(), None, None).await.unwrap();
        let (writer, mut rx) = spy_writer(Duration::from_secs(5));

        let res = serve_nar_request(
            &SessionHandles::from_state(&state),
            &writer,
            &identity(),
            StorePathContentVariantReader::Project(readers.project_b),
            "job-1",
            &format!("/nix/store/{UNTRUSTED}-untrusted"),
            None,
        )
        .await;

        assert!(res.is_err());
        assert_eq!(
            decode(rx.try_recv().expect("one frame")).variant_name(),
            "NarUnavailable"
        );
        assert!(readers.db.cached_path(UNTRUSTED).await.is_some());
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn a_missing_object_retires_only_the_content_variant_the_reader_selected() {
        use gradient_fixtures::store_path_content_variants::{
            FIRST_KEY, SECOND_KEY, SHARED, two_variants_of_one_hash_and_one_untrusted_hash,
        };

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let graph = gradient_graph::Graph::new();
        let state = TestState::new()
            .worker_db(readers.db.connection())
            .web_db(readers.db.connection())
            .cache_db(readers.db.connection())
            .graph(Arc::clone(&graph))
            .build();
        graph.spawn(state.db(), None, None).await.unwrap();
        state
            .nar_storage
            .put(SECOND_KEY, b"variant of project B".to_vec())
            .await
            .unwrap();
        let (writer, _rx) = spy_writer(Duration::from_secs(5));

        let res = serve_nar_request(
            &SessionHandles::from_state(&state),
            &writer,
            &identity(),
            StorePathContentVariantReader::Project(readers.project_a),
            "job-1",
            &format!("/nix/store/{SHARED}-shared"),
            None,
        )
        .await;

        assert!(res.is_err());
        let remaining: Vec<String> = readers
            .db
            .stored_contents_for_store_path_hash_oldest_first(SHARED)
            .await
            .into_iter()
            .map(|row| row.nar_object_storage_key)
            .collect();
        assert_eq!(
            remaining,
            vec![SECOND_KEY.to_owned()],
            "{FIRST_KEY} retired"
        );
        readers.db.finish().await;
    }

    fn only_nar_batch(
        rx: &mut mpsc::Receiver<Bytes>,
    ) -> Vec<gradient_wire::messages::CompressedNar> {
        let ServerMessage::NarBatch {
            job_id,
            nars,
            request_id,
        } = decode(rx.try_recv().expect("one frame"))
        else {
            panic!("expected a NarBatch");
        };
        assert_eq!((job_id.as_str(), request_id), ("job-1", 7));
        assert!(rx.try_recv().is_err(), "a batch request has one reply");
        nars
    }

    async fn serve_slot() -> ServeSlot {
        let permit = || Arc::new(Semaphore::new(1));
        ServeSlot::acquire([permit(), permit()]).await.unwrap()
    }

    #[tokio::test]
    async fn a_nar_batch_that_could_not_be_sent_is_answered_without_nars() {
        let hash = "a".repeat(32);
        let row = MCachedPath {
            hash: hash.clone(),
            nar_object_storage_key: "object".into(),
            nar_size: 3,
            created_at: gradient_types::now() - chrono::Duration::days(1),
            ..Default::default()
        };
        let state = test_state(
            mock_db()
                .append_query_results([vec![row]])
                .into_connection(),
        );
        state
            .nar_storage
            .put("object", b"nar".to_vec())
            .await
            .unwrap();
        let (writer, mut rx) = spy_writer(Duration::from_millis(50));
        while send_server_msg(&writer, &ServerMessage::Draining)
            .await
            .is_ok()
        {}
        let (connection, server) = (Arc::new(Semaphore::new(1)), Arc::new(Semaphore::new(1)));
        let slot = ServeSlot::acquire([connection, Arc::clone(&server)])
            .await
            .unwrap();

        let handles = SessionHandles::from_state(&state);
        let mapper = identity();
        let paths = [format!("/nix/store/{hash}-pkg")];
        let request = ("job-1", 7);
        let serve = serve_nar_batch_request(
            &handles,
            &writer,
            &mapper,
            any_cache(),
            request,
            &paths,
            slot,
        );
        let worker = async {
            let _server_permit = server.acquire().await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            while let Some(frame) = rx.recv().await {
                if let ServerMessage::NarBatch {
                    nars, request_id, ..
                } = decode(frame)
                {
                    return (nars.len(), request_id);
                }
            }
            panic!("the worker never gets an answer");
        };
        let (served, answer) = tokio::join!(serve, worker);

        assert!(served.is_err());
        assert_eq!(answer, (0, 7));
    }

    async fn state_with_one_small_nar(nar: Bytes) -> (Arc<gradient_core::ServerState>, String) {
        let hash = "a".repeat(32);
        let row = MCachedPath {
            hash: hash.clone(),
            nar_object_storage_key: "object".into(),
            nar_size: 3,
            created_at: gradient_types::now() - chrono::Duration::days(1),
            ..Default::default()
        };
        let db = mock_db().append_query_results(vec![vec![row]; 3]);
        let dir = tempfile::TempDir::new().unwrap().keep();
        let store = NarStore::local(&dir).unwrap();
        let state = TestState::new()
            .worker_db(db.into_connection())
            .nar_storage(store.with_hot_cache(HotNarCache::new(1024, 1024)))
            .build();
        state.nar_storage.hot().insert("object", nar);
        (state, format!("/nix/store/{hash}-pkg"))
    }

    #[tokio::test]
    async fn a_waiting_nar_batch_keeps_only_its_encoded_reply_in_memory() {
        let nar = Bytes::from(b"nar".to_vec());
        let (state, path) = state_with_one_small_nar(nar.clone()).await;
        let (writer, _rx) = spy_writer(Duration::from_secs(5));
        for _ in 0..64 {
            let filler = ServerMessage::Draining;
            send_server_msg(&writer, &filler).await.unwrap();
        }
        let (handles, mapper) = (SessionHandles::from_state(&state), identity());
        let (paths, slot) = ([path], serve_slot().await);
        let request = ("job-1", 7);
        let serve = serve_nar_batch_request(
            &handles,
            &writer,
            &mapper,
            any_cache(),
            request,
            &paths,
            slot,
        );
        let waiting = tokio::time::timeout(Duration::from_millis(300), async {
            tokio::pin!(serve);
            tokio::select! {
                _ = &mut serve => panic!("the reply waits for the connection"),
                () = tokio::time::sleep(Duration::from_millis(200)) => {
                    state.nar_storage.hot().invalidate("object");
                    nar.is_unique()
                }
            }
        });

        assert!(waiting.await.unwrap());
    }

    #[tokio::test]
    async fn a_nar_batch_above_the_memory_limit_is_answered_without_nars() {
        let (state, path) = state_with_one_small_nar(Bytes::from(b"nar".to_vec())).await;
        let mut handles = SessionHandles::from_state(&state);
        handles.nar_batch_permits = Arc::new(Semaphore::new(1));
        let (writer, mut rx) = spy_writer(Duration::from_secs(5));
        let (mapper, paths) = (identity(), [path]);
        let serve = async || {
            let slot = serve_slot().await;
            let request = ("job-1", 7);
            serve_nar_batch_request(
                &handles,
                &writer,
                &mapper,
                any_cache(),
                request,
                &paths,
                slot,
            )
            .await
            .unwrap()
            .len()
        };

        let while_empty = serve().await;
        let above_limit = serve().await;
        drop(rx.recv().await);
        let after_write = serve().await;

        assert_eq!((while_empty, above_limit, after_write), (1, 0, 1));
        let ServerMessage::NarBatch { nars, .. } = decode(rx.recv().await.unwrap()) else {
            panic!("the request above the limit gets an answer");
        };
        assert!(nars.is_empty());
    }

    #[tokio::test]
    async fn a_nar_batch_serves_only_what_a_single_nar_request_may_read() {
        use gradient_fixtures::store_path_content_variants::{
            SECOND_KEY, SHARED, UNTRUSTED, two_variants_of_one_hash_and_one_untrusted_hash,
        };

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let state = TestState::new()
            .worker_db(readers.db.connection())
            .web_db(readers.db.connection())
            .cache_db(readers.db.connection())
            .build();
        state
            .nar_storage
            .put(SECOND_KEY, b"variant of project B".to_vec())
            .await
            .unwrap();
        let (writer, mut rx) = spy_writer(Duration::from_secs(5));
        let shared = format!("/nix/store/{SHARED}-shared");
        let paths = vec![
            shared.clone(),
            format!("/nix/store/{UNTRUSTED}-untrusted"),
            format!("/nix/store/{}-unknown", "f".repeat(32)),
        ];

        let served = serve_nar_batch_request(
            &SessionHandles::from_state(&state),
            &writer,
            &identity(),
            StorePathContentVariantReader::Project(readers.project_b),
            ("job-1", 7),
            &paths,
            serve_slot().await,
        )
        .await
        .unwrap();

        let nars = only_nar_batch(&mut rx);
        assert_eq!(served.len(), 1);
        assert_eq!(nars.len(), 1);
        assert_eq!(nars[0].store_path, shared);
        assert_eq!(&nars[0].data[..], b"variant of project B");
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn a_nar_batch_skips_large_nars_and_stops_at_the_message_budget() {
        use gradient_wire::{MAX_NAR_SIZE_IN_MULTI_NAR, MAX_PROTO_BATCH_BYTES};

        let limit = i64::try_from(MAX_NAR_SIZE_IN_MULTI_NAR).unwrap();
        let rows: Vec<MCachedPath> = ["a", "b", "c", "d", "f", "g"]
            .into_iter()
            .map(|letter| MCachedPath {
                hash: letter.repeat(32),
                nar_object_storage_key: format!("{letter}-object"),
                nar_size: if letter == "g" { limit + 1 } else { limit },
                created_at: gradient_types::now() - chrono::Duration::days(1),
                ..Default::default()
            })
            .collect();
        let state = test_state(
            mock_db()
                .append_query_results([rows.clone()])
                .into_connection(),
        );
        for row in &rows {
            let size = if row.hash.starts_with('g') {
                1
            } else {
                usize::try_from(MAX_NAR_SIZE_IN_MULTI_NAR).unwrap()
            };
            state
                .nar_storage
                .put(&row.nar_object_storage_key, vec![7; size])
                .await
                .unwrap();
        }
        let paths: Vec<String> = rows
            .iter()
            .map(|row| format!("/nix/store/{}-pkg", row.hash))
            .collect();
        let (writer, mut rx) = spy_writer(Duration::from_secs(5));

        serve_nar_batch_request(
            &SessionHandles::from_state(&state),
            &writer,
            &identity(),
            any_cache(),
            ("job-1", 7),
            &paths,
            serve_slot().await,
        )
        .await
        .unwrap();

        let nars = only_nar_batch(&mut rx);
        let carried: usize = nars.iter().map(|nar| nar.data.len()).sum();
        assert_eq!(nars.len(), 3);
        assert!(carried <= MAX_PROTO_BATCH_BYTES);
        assert!(
            nars.iter()
                .all(|nar| !nar.store_path.contains(&"g".repeat(32)))
        );
    }

    #[tokio::test]
    async fn a_nar_batch_reads_at_most_the_message_budget_from_storage() {
        use gradient_fixtures::shape::shape;
        use gradient_storage::{HotNarCache, NarStore};
        use gradient_types::ids::{CacheId, EvaluationId};
        use gradient_wire::{MAX_NAR_SIZE_IN_MULTI_NAR, MAX_PROTO_BATCH_BYTES};

        let cache = CacheId::now_v7();
        let hashes: Vec<String> = (1..=8).map(|digit| digit.to_string().repeat(32)).collect();
        let db = hashes
            .iter()
            .fold(
                shape().evaluation(EvaluationId::now_v7()).into_cache(cache),
                |shape, hash| shape.cached_path(hash, "pkg"),
            )
            .into_database()
            .await;
        let size = MAX_NAR_SIZE_IN_MULTI_NAR;
        db.execute(&format!(
            "UPDATE cached_path SET nar_size = {size}, file_size = {size}; \
             INSERT INTO cached_path_signature (id, cached_path, cache, signature, signing_allowed_at, fetch_count, created_at) \
             SELECT uuidv7(), id, '{cache}'::uuid, convert_to('signature', 'UTF8'), now(), 0, now() \
             FROM cached_path;"
        ))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let storage = NarStore::local(dir.path())
            .unwrap()
            .with_hot_cache(HotNarCache::new(64 << 20, 2 << 20));
        for hash in &hashes {
            storage
                .put(
                    &format!("{hash}-abc"),
                    vec![7; usize::try_from(size).unwrap()],
                )
                .await
                .unwrap();
        }
        let state = TestState::new()
            .worker_db(db.connection())
            .web_db(db.connection())
            .cache_db(db.connection())
            .nar_storage(storage)
            .build();
        let paths: Vec<String> = hashes
            .iter()
            .map(|hash| format!("/nix/store/{hash}-pkg"))
            .collect();
        let (writer, mut rx) = spy_writer(Duration::from_secs(5));

        serve_nar_batch_request(
            &SessionHandles::from_state(&state),
            &writer,
            &identity(),
            StorePathContentVariantReader::Cache(cache),
            ("job-1", 7),
            &paths,
            serve_slot().await,
        )
        .await
        .unwrap();

        let nars = only_nar_batch(&mut rx);
        let carried: usize = nars
            .iter()
            .map(|nar| nar.data.len() + nar.store_path.len())
            .sum();
        let read = state.nar_storage.hot().stats().bytes;
        assert!(!nars.is_empty());
        assert!(carried <= MAX_PROTO_BATCH_BYTES);
        assert!(
            read <= MAX_PROTO_BATCH_BYTES as u64,
            "read {read} bytes from storage for one batch"
        );
        db.finish().await;
    }
}

#[cfg(test)]
mod serve_slot_tests {
    use super::*;
    use gradient_util::telemetry::Gauges;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Semaphore;

    fn gauges() -> &'static Gauges {
        Box::leak(Box::new(Gauges::new()))
    }

    fn permits(n: usize) -> Arc<Semaphore> {
        Arc::new(Semaphore::new(n))
    }

    async fn take(
        connection: &Arc<Semaphore>,
        server: &Arc<Semaphore>,
        g: &'static Gauges,
    ) -> Option<ServeSlot> {
        ServeSlot::acquire_with([Arc::clone(connection), Arc::clone(server)], g).await
    }

    #[tokio::test]
    async fn a_slot_is_active_until_dropped() {
        let g = gauges();
        let slot = take(&permits(1), &permits(1), g).await.expect("slot");

        assert_eq!(g.serves_active.get(), 1);
        assert_eq!(g.serves_waiting.get(), 0);
        drop(slot);
        assert_eq!(g.serves_active.get(), 0);
    }

    #[tokio::test]
    async fn a_queued_serve_counts_as_waiting() {
        let g = gauges();
        let (sem, server) = (permits(1), permits(8));
        let held = take(&sem, &server, g).await.expect("slot");
        let mut queued = Box::pin(take(&sem, &server, g));
        let still_queued = tokio::time::timeout(Duration::from_millis(20), &mut queued).await;

        assert!(still_queued.is_err());
        assert_eq!(g.serves_waiting.get(), 1);
        drop(held);
        let slot = queued.await.expect("slot");
        assert_eq!(g.serves_waiting.get(), 0);
        assert_eq!(g.serves_active.get(), 1);
        drop(slot);
    }

    #[tokio::test]
    async fn the_server_wide_limit_holds_back_another_connection() {
        let g = gauges();
        let server = permits(1);
        let held = take(&permits(8), &server, g).await.expect("slot");
        let other_connection = permits(8);
        let mut other = Box::pin(take(&other_connection, &server, g));

        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut other)
                .await
                .is_err()
        );
        drop(held);
        assert!(other.await.is_some());
    }

    #[tokio::test]
    async fn cancelled_wait_releases_waiting() {
        let g = gauges();
        let (sem, server) = (permits(0), permits(1));
        let waiting = take(&sem, &server, g);
        let cancelled = tokio::time::timeout(Duration::from_millis(20), waiting).await;

        assert!(cancelled.is_err());
        assert_eq!(g.serves_waiting.get(), 0);
        assert_eq!(g.serves_active.get(), 0);
    }

    #[tokio::test]
    async fn a_closed_semaphore_yields_no_slot() {
        let g = gauges();
        let sem = permits(0);
        sem.close();

        assert!(take(&sem, &permits(1), g).await.is_none());
        assert_eq!(g.serves_waiting.get(), 0);
    }
}
