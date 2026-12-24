/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use gradient_entity::build_log_chunk::{ActiveModel, Column, Entity, Model};
use gradient_entity::ids::{BuildAttemptId, BuildLogChunkId};
use gradient_storage::LogStorage;
use gradient_storage::log::MAX_CONCURRENT_CHUNK_READS;
use gradient_storage::log_chunk::{
    StoredChunkDesc, chunk_log_from, compress_chunks, read_chunk_text, read_chunks,
};
use gradient_storage::sgr::SgrState;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ConnectionTrait, DatabaseTransaction, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder,
    TransactionTrait,
};
use tokio::sync::{OwnedMutexGuard, Semaphore};

use crate::build_log_chunks::LogAttempt;

const STORE_INTERVAL: Duration = Duration::from_secs(10);
const MAX_STORE_INTERVAL: Duration = Duration::from_secs(30);
const CHUNK_INDEX_RETRY_COUNT: usize = 3;
const MAX_LOG_BYTES: u64 = 128 * 1024 * 1024;
const LOG_LIMIT_NOTICE: &str =
    "\nThe log reached its size limit. Gradient left out all later output.\n";
const MAX_CONCURRENT_LOG_UPLOADS: usize = 4;
const LOG_CHUNK_UPLOAD_TIMEOUT: Duration = Duration::from_secs(20);

static LOG_UPLOAD_SLOTS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_LOG_UPLOADS);

#[derive(Clone)]
struct StoredLogEnd {
    chunk_index: i32,
    byte_end: u64,
    line_end: u64,
    sgr: SgrState,
}

struct LogWriteState {
    stored: StoredLogEnd,
    local_stored: u64,
    unstored: u64,
    stored_at: Instant,
    next_store_wait: Duration,
}

type WriteStateSlot = Arc<tokio::sync::Mutex<Option<LogWriteState>>>;

/// Local log files for build attempts hold the log from byte 0. Only the holder of the write state
/// for a build attempt can append to that attempt's local log file. All writers in one server
/// process share these states. The server can never take over a local file that doesn't start
/// with a stored chunk.
#[derive(Clone, Default)]
pub struct AttemptLogWriteStates(
    Arc<gradient_util::sync::Mutex<HashMap<BuildAttemptId, WriteStateSlot>>>,
);

impl std::fmt::Debug for AttemptLogWriteStates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttemptLogWriteStates")
            .field("open", &self.0.lock().len())
            .finish()
    }
}

impl AttemptLogWriteStates {
    async fn lock_write_state(
        &self,
        attempt: BuildAttemptId,
    ) -> OwnedMutexGuard<Option<LogWriteState>> {
        loop {
            let slot = Arc::clone(self.0.lock().entry(attempt).or_default());
            let state = Arc::clone(&slot).lock_owned().await;
            let current = self
                .0
                .lock()
                .get(&attempt)
                .is_some_and(|open| Arc::ptr_eq(open, &slot));
            if current {
                return state;
            }
        }
    }

    fn remove_attempt(
        &self,
        attempt: BuildAttemptId,
        state: OwnedMutexGuard<Option<LogWriteState>>,
    ) {
        if state.is_some() {
            return;
        }
        let mut open = self.0.lock();
        if open
            .get(&attempt)
            .is_some_and(|slot| Arc::ptr_eq(slot, OwnedMutexGuard::mutex(&state)))
        {
            open.remove(&attempt);
        }
    }

    pub fn len(&self) -> usize {
        self.0.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub struct BuildLogChunkWriter {
    chunk_bytes: usize,
    open: AttemptLogWriteStates,
}

impl BuildLogChunkWriter {
    pub fn new(chunk_bytes: usize, open: AttemptLogWriteStates) -> Self {
        Self { chunk_bytes, open }
    }

    pub async fn append_and_store_chunks<
        C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
    >(
        &self,
        db: &C,
        logs: &dyn LogStorage,
        attempt: impl Into<LogAttempt>,
        text: &str,
    ) -> Result<()> {
        let attempt = attempt.into();
        let log = attempt.log_storage_key();
        let mut state = self.open.lock_write_state(log).await;
        let appended = self
            .append_locked(db, logs, attempt, &mut state, text)
            .await;
        self.open.remove_attempt(log, state);
        appended
    }

    pub async fn finish_attempt_log<
        C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
    >(
        &self,
        db: &C,
        logs: &dyn LogStorage,
        attempt: impl Into<LogAttempt>,
    ) -> Result<()> {
        let attempt = attempt.into();
        let log = attempt.log_storage_key();
        let mut state = self.open.lock_write_state(log).await;
        let finished = self.finish_locked(db, logs, attempt, &mut state).await;
        self.open.remove_attempt(log, state);
        finished
    }

    pub async fn append_to_log_chunks<
        C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
    >(
        &self,
        db: &C,
        logs: &dyn LogStorage,
        attempt: impl Into<LogAttempt>,
        text: &str,
    ) -> Result<()> {
        let attempt = attempt.into();
        let log = attempt.log_storage_key();
        let mut state = self.open.lock_write_state(log).await;
        let appended = match state.as_mut() {
            Some(open) => logs.append(log, text).await.map(|()| {
                open.unstored += text.len() as u64;
            }),
            None => {
                self.insert_after_stored_chunks(db, logs, attempt, text)
                    .await
            }
        };
        self.open.remove_attempt(log, state);
        appended
    }

    async fn append_locked<
        C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
    >(
        &self,
        db: &C,
        logs: &dyn LogStorage,
        attempt: LogAttempt,
        state: &mut Option<LogWriteState>,
        text: &str,
    ) -> Result<()> {
        let log = attempt.log_storage_key();
        let open = match state {
            Some(open) => open,
            None => state.insert(open_write_state(db, logs, attempt).await?),
        };
        let text = text_within_log_limit(open.stored.byte_end + open.unstored, text);
        logs.append(log, &text).await?;
        open.unstored += text.len() as u64;
        let full_chunk = open.unstored >= self.chunk_bytes as u64;
        let waited = open.unstored > 0 && open.stored_at.elapsed() >= open.next_store_wait;
        if !full_chunk && !waited {
            return Ok(());
        }
        open.next_store_wait = if full_chunk {
            STORE_INTERVAL
        } else {
            (open.next_store_wait * 2).min(MAX_STORE_INTERVAL)
        };
        if !self.store(db, logs, attempt, open, false).await? {
            logs.delete_inline_log(log).await?;
            *state = None;
        }
        Ok(())
    }

    async fn finish_locked<
        C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
    >(
        &self,
        db: &C,
        logs: &dyn LogStorage,
        attempt: LogAttempt,
        state: &mut Option<LogWriteState>,
    ) -> Result<()> {
        let log = attempt.log_storage_key();
        let open = match state {
            Some(open) => open,
            None if logs.read_inline_from(log, 0).await?.is_none() => return Ok(()),
            None => state.insert(open_write_state(db, logs, attempt).await?),
        };
        self.store(db, logs, attempt, open, true).await?;
        logs.delete_inline_log(log).await?;
        *state = None;
        Ok(())
    }

    async fn store<C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>>(
        &self,
        db: &C,
        logs: &dyn LogStorage,
        attempt: LogAttempt,
        open: &mut LogWriteState,
        everything: bool,
    ) -> Result<bool> {
        let log = attempt.log_storage_key();
        let mut other_writer_added_chunks = false;
        for _ in 0..CHUNK_INDEX_RETRY_COUNT {
            let bytes = logs
                .read_inline_from(log, open.local_stored)
                .await?
                .unwrap_or_default();
            let take = if everything || other_writer_added_chunks {
                bytes.len()
            } else {
                bytes
                    .iter()
                    .rposition(|b| *b == b'\n')
                    .map_or(0, |newline| newline + 1)
            };
            let text = String::from_utf8_lossy(&bytes[..take]);
            if take == 0
                || insert_and_write_chunks(
                    db,
                    logs,
                    attempt,
                    &mut open.stored,
                    &text,
                    self.chunk_bytes,
                )
                .await?
            {
                open.local_stored += take as u64;
                open.unstored = (bytes.len() - take) as u64;
                open.stored_at = Instant::now();
                return Ok(!other_writer_added_chunks);
            }
            open.stored = load_stored_log_end(db, logs, attempt).await?;
            if log_starts_with_stored_chunks(logs, log, &open.stored).await? {
                open.local_stored = open.stored.byte_end;
            } else {
                other_writer_added_chunks = true;
            }
        }
        bail!(
            "Another writer kept appending log chunks to attempt {log}. Gave up after {CHUNK_INDEX_RETRY_COUNT} attempts."
        )
    }

    async fn insert_after_stored_chunks<
        C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
    >(
        &self,
        db: &C,
        logs: &dyn LogStorage,
        attempt: LogAttempt,
        text: &str,
    ) -> Result<()> {
        for _ in 0..CHUNK_INDEX_RETRY_COUNT {
            let mut stored = load_stored_log_end(db, logs, attempt).await?;
            if insert_and_write_chunks(db, logs, attempt, &mut stored, text, self.chunk_bytes)
                .await?
            {
                return Ok(());
            }
        }
        bail!(
            "Another writer kept appending log chunks to attempt {}. Gave up after {CHUNK_INDEX_RETRY_COUNT} attempts.",
            attempt.log_storage_key()
        )
    }
}

async fn open_write_state<C: ConnectionTrait>(
    db: &C,
    logs: &dyn LogStorage,
    attempt: LogAttempt,
) -> Result<LogWriteState> {
    let log = attempt.log_storage_key();
    let stored = load_stored_log_end(db, logs, attempt).await?;
    let local_stored = if log_starts_with_stored_chunks(logs, log, &stored).await? {
        stored.byte_end
    } else {
        logs.delete_inline_log(log).await?;
        let stored_text = read_chunks(logs, log, stored.chunk_index as u32).await?;
        logs.append(log, &stored_text).await?;
        stored_text.len() as u64
    };
    let unstored = logs
        .read_inline_from(log, local_stored)
        .await?
        .map_or(0, |bytes| bytes.len() as u64);
    Ok(LogWriteState {
        stored,
        local_stored,
        unstored,
        stored_at: Instant::now(),
        next_store_wait: STORE_INTERVAL,
    })
}

async fn log_starts_with_stored_chunks(
    logs: &dyn LogStorage,
    attempt: BuildAttemptId,
    stored: &StoredLogEnd,
) -> Result<bool> {
    let local = logs.read_inline(attempt).await?;
    if (local.len() as u64) < stored.byte_end {
        return Ok(false);
    }
    let stored_text = read_chunks(logs, attempt, stored.chunk_index as u32).await?;
    Ok(stored_text.len() as u64 == stored.byte_end && local.starts_with(&stored_text))
}

fn text_within_log_limit(written: u64, text: &str) -> Cow<'_, str> {
    let room = MAX_LOG_BYTES.saturating_sub(written);
    if text.len() as u64 <= room {
        return Cow::Borrowed(text);
    }
    if room == 0 {
        return Cow::Borrowed("");
    }
    let end = text.floor_char_boundary(usize::try_from(room).unwrap_or(text.len()));
    Cow::Owned(format!("{}{LOG_LIMIT_NOTICE}", &text[..end]))
}

async fn write_chunk_objects(
    logs: &dyn LogStorage,
    attempt: BuildAttemptId,
    first_index: u32,
    chunks: &[(StoredChunkDesc, Vec<u8>)],
) -> Result<()> {
    let first_indexes = (first_index..).step_by(MAX_CONCURRENT_CHUNK_READS);
    for (batch, first_index) in chunks.chunks(MAX_CONCURRENT_CHUNK_READS).zip(first_indexes) {
        let writes = batch
            .iter()
            .zip(first_index..)
            .map(|((_, compressed), index)| logs.write_chunk(attempt, index, compressed));
        futures::future::try_join_all(writes).await?;
    }
    Ok(())
}

async fn insert_and_write_chunks<
    C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
>(
    db: &C,
    logs: &dyn LogStorage,
    attempt: LogAttempt,
    end: &mut StoredLogEnd,
    text: &str,
    chunk_bytes: usize,
) -> Result<bool> {
    let log = attempt.log_storage_key();
    let chunks = compress_chunks(chunk_log_from(
        text,
        chunk_bytes,
        end.byte_end,
        end.line_end,
        end.sgr.clone(),
    ))?;
    let (build_attempt, exec_job_attempt) = match attempt {
        LogAttempt::BuildAttempt(attempt) => (Some(attempt), None),
        LogAttempt::ExecJobAttempt(attempt) => (None, Some(attempt)),
    };
    let rows: Vec<ActiveModel> = chunks
        .iter()
        .zip(end.chunk_index..)
        .map(|((desc, _), chunk_index)| {
            Model {
                id: BuildLogChunkId::now_v7(),
                build_attempt,
                exec_job_attempt,
                chunk_index,
                byte_start: desc.byte_start as i64,
                byte_len: desc.byte_len as i32,
                line_start: desc.line_start as i64,
                line_count: desc.line_count as i32,
                compressed_size: desc.compressed_size as i32,
                color_prefix: desc.color_prefix.clone(),
            }
            .into_active_model()
        })
        .collect();
    let count = rows.len() as u64;
    let _slot = LOG_UPLOAD_SLOTS.acquire().await?;
    let transaction = db.begin().await?;
    let inserted = Entity::insert_many(rows)
        .on_conflict(OnConflict::new().do_nothing().to_owned())
        .exec_without_returning(&transaction)
        .await
        .with_context(|| format!("insert the log chunk rows of attempt {log}"))?;
    if inserted != count {
        transaction.rollback().await?;
        return Ok(false);
    }
    tokio::time::timeout(
        LOG_CHUNK_UPLOAD_TIMEOUT,
        write_chunk_objects(logs, log, end.chunk_index as u32, &chunks),
    )
    .await
    .with_context(|| {
        format!("The object storage took too long to store new log chunks of attempt {log}.")
    })??;
    transaction.commit().await?;

    end.chunk_index += i32::try_from(chunks.len())?;
    end.byte_end += text.len() as u64;
    end.line_end += chunks
        .iter()
        .map(|(desc, _)| u64::from(desc.line_count))
        .sum::<u64>();
    end.sgr.apply_text(text);
    Ok(true)
}

async fn load_stored_log_end<C: ConnectionTrait>(
    db: &C,
    logs: &dyn LogStorage,
    attempt: LogAttempt,
) -> Result<StoredLogEnd> {
    let log = attempt.log_storage_key();
    let last = Entity::find()
        .filter(attempt.build_log_chunk_condition())
        .order_by_desc(Column::ChunkIndex)
        .one(db)
        .await
        .with_context(|| format!("read the log chunk rows of attempt {log}"))?;
    let mut end = StoredLogEnd {
        chunk_index: 0,
        byte_end: 0,
        line_end: 0,
        sgr: SgrState::default(),
    };
    let Some(last) = last else {
        return Ok(end);
    };
    end.chunk_index = last.chunk_index + 1;
    end.byte_end = (last.byte_start + i64::from(last.byte_len)) as u64;
    end.line_end = (last.line_start + i64::from(last.line_count)) as u64;
    end.sgr.apply_text(&last.color_prefix);
    end.sgr.apply_text(
        &read_chunk_text(logs, log, last.chunk_index as u32, last.line_count as u32).await?,
    );
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::log_tail::{LogTail, read_attempt_log_range};
    use gradient_entity::build_attempt::AttemptOutcome;
    use gradient_entity::ids::{DispatchedJobId, EvaluationId, ExecJobAttemptId, ExecJobId};
    use gradient_storage::{FileLogStorage, S3LogStorage};
    use sea_orm::{ActiveModelTrait, DatabaseConnection};

    const LOGGED: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-logged.drv";

    struct Instance {
        logs: S3LogStorage,
        writer: BuildLogChunkWriter,
        base_dir: tempfile::TempDir,
    }

    impl Instance {
        async fn start(shared: &Arc<object_store::memory::InMemory>) -> Self {
            let base_dir = tempfile::tempdir().unwrap();
            Self::restart(shared, base_dir).await
        }

        async fn restart(
            shared: &Arc<object_store::memory::InMemory>,
            base_dir: tempfile::TempDir,
        ) -> Self {
            Self {
                logs: S3LogStorage::new(
                    FileLogStorage::new(base_dir.path()).await.unwrap(),
                    Arc::clone(shared) as Arc<dyn object_store::ObjectStore>,
                    "",
                ),
                writer: BuildLogChunkWriter::new(16, AttemptLogWriteStates::default()),
                base_dir,
            }
        }

        async fn append(
            &self,
            db: &DatabaseConnection,
            attempt: impl Into<LogAttempt> + Copy,
            texts: &[&str],
        ) {
            for text in texts {
                self.writer
                    .append_and_store_chunks(db, &self.logs, attempt, text)
                    .await
                    .unwrap();
            }
        }

        async fn finish(&self, db: &DatabaseConnection, attempt: impl Into<LogAttempt>) {
            self.writer
                .finish_attempt_log(db, &self.logs, attempt)
                .await
                .unwrap();
        }
    }

    async fn all_appended(
        tail: &mut LogTail,
        db: &DatabaseConnection,
        logs: &S3LogStorage,
        attempt: BuildAttemptId,
    ) -> String {
        let mut text = String::new();
        while let Some(next) = tail.appended(db, logs, attempt).await.unwrap() {
            text.push_str(&next);
        }
        text
    }

    async fn running_attempt() -> (gradient_fixtures::database::TestDatabase, BuildAttemptId) {
        let db = gradient_fixtures::shape::shape()
            .derivation(LOGGED)
            .attempt(AttemptOutcome::Running, None)
            .into_database()
            .await;
        let [attempt] = db.attempts(LOGGED).await.try_into().expect("one attempt");
        (db, attempt.id)
    }

    async fn running_exec_attempt() -> (gradient_fixtures::database::TestDatabase, ExecJobAttemptId)
    {
        use gradient_entity::{dispatched_job, exec_job, exec_job_attempt, project};
        let evaluation = EvaluationId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .derivation(LOGGED)
            .entry_point("apps.x86_64-linux.logged")
            .attempt(AttemptOutcome::Running, None)
            .into_database()
            .await;
        let connection = db.connection();
        let job = exec_job::Model {
            id: ExecJobId::now_v7(),
            evaluation,
            entry_point: db.entry_points(evaluation).await[0].id,
            program_derivation: db.id_of(LOGGED).await,
            requirement: serde_json::json!({}),
            spec: serde_json::json!({}),
            ..Default::default()
        };
        let assignment = dispatched_job::Model {
            id: DispatchedJobId::now_v7(),
            kind: dispatched_job::DispatchedJobKind::Exec,
            evaluation_id: evaluation,
            project: db.rows::<project::Entity>().await[0].id,
            job_id: Some(job.id.to_string()),
            worker_id: "w".into(),
            ..Default::default()
        };
        let attempt = exec_job_attempt::Model {
            id: ExecJobAttemptId::now_v7(),
            exec_job: job.id,
            assignment_id: assignment.id,
            worker: "w".into(),
            number: 1,
            ..Default::default()
        };
        let id = attempt.id;
        job.into_active_model().insert(&connection).await.unwrap();
        assignment
            .into_active_model()
            .insert(&connection)
            .await
            .unwrap();
        attempt
            .into_active_model()
            .insert(&connection)
            .await
            .unwrap();
        (db, id)
    }

    #[tokio::test]
    async fn build_log_read_on_other_instance() {
        let (db, attempt) = running_attempt().await;
        let shared = Arc::new(object_store::memory::InMemory::new());
        let writing = Instance::start(&shared).await;
        let reading = Instance::start(&shared).await;
        let mut tail = LogTail::default();

        writing
            .append(
                &db.connection(),
                attempt,
                &["first line\n", "second line\n", "third"],
            )
            .await;
        let during_build = all_appended(&mut tail, &db.connection(), &reading.logs, attempt).await;
        writing.finish(&db.connection(), attempt).await;
        let after_build = all_appended(&mut tail, &db.connection(), &reading.logs, attempt).await;

        assert_eq!(
            (
                during_build,
                after_build,
                reading.logs.read(attempt).await.unwrap(),
                writing.logs.read_inline(attempt).await.unwrap(),
            ),
            (
                "first line\nsecond line\n".to_owned(),
                "third".to_owned(),
                "first line\nsecond line\nthird".to_owned(),
                String::new(),
            ),
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn exec_job_log_read_on_other_instance() {
        let (db, attempt) = running_exec_attempt().await;
        let shared = Arc::new(object_store::memory::InMemory::new());
        let writing = Instance::start(&shared).await;
        let reading = Instance::start(&shared).await;
        let connection = db.connection();
        let read = async |instance: &Instance, offset, max_bytes| {
            read_attempt_log_range(&connection, &instance.logs, attempt, offset, max_bytes)
                .await
                .unwrap()
                .map(|read| (String::from_utf8(read.bytes).unwrap(), read.total_bytes))
        };

        assert_eq!(read(&reading, 0, u64::MAX).await, None);
        writing
            .append(
                &connection,
                attempt,
                &["first line\n", "second line\n", "third"],
            )
            .await;
        assert_eq!(
            read(&reading, 6, u64::MAX).await,
            Some(("line\nsecond line\n".to_owned(), 23)),
        );
        assert_eq!(
            read(&writing, 6, u64::MAX).await,
            Some(("line\nsecond line\nthird".to_owned(), 28)),
        );

        writing.finish(&connection, attempt).await;
        for instance in [&reading, &writing] {
            assert_eq!(
                read(instance, 18, 8).await,
                Some(("line\nthi".to_owned(), 28)),
            );
            assert_eq!(read(instance, 40, 8).await, Some((String::new(), 28)));
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn killed_instance_restarts_with_stale_local_log() {
        let (db, attempt) = running_attempt().await;
        let shared = Arc::new(object_store::memory::InMemory::new());
        let killed = Instance::start(&shared).await;
        let other = Instance::start(&shared).await;
        killed
            .append(
                &db.connection(),
                attempt,
                &["first line\n", "second line\n", "third on a\n"],
            )
            .await;
        let restarted = Instance::restart(&shared, killed.base_dir).await;

        other
            .append(
                &db.connection(),
                attempt,
                &["fourth on b\n", "fifth on b\n"],
            )
            .await;
        let mut tail_on_restarted = LogTail::default();
        let first_poll = all_appended(
            &mut tail_on_restarted,
            &db.connection(),
            &restarted.logs,
            attempt,
        )
        .await;
        let second_poll = all_appended(
            &mut tail_on_restarted,
            &db.connection(),
            &restarted.logs,
            attempt,
        )
        .await;
        let read_on_restarted = restarted.logs.read(attempt).await.unwrap();
        other.finish(&db.connection(), attempt).await;
        restarted.finish(&db.connection(), attempt).await;

        let stored = "first line\nsecond line\nfourth on b\nfifth on b\n";
        assert_eq!(
            (
                first_poll.as_str(),
                second_poll.as_str(),
                read_on_restarted.as_str(),
                other.logs.read(attempt).await.unwrap().as_str(),
                restarted.logs.read_inline(attempt).await.unwrap().as_str(),
            ),
            (stored, "", stored, stored, ""),
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn old_session_flushes_after_worker_moved() {
        let (db, attempt) = running_attempt().await;
        let shared = Arc::new(object_store::memory::InMemory::new());
        let old = Instance::start(&shared).await;
        let new = Instance::start(&shared).await;
        old.append(
            &db.connection(),
            attempt,
            &["first line\n", "second line\n", "third on a\n"],
        )
        .await;
        new.append(
            &db.connection(),
            attempt,
            &["fourth on b\n", "fifth on b\n"],
        )
        .await;

        old.finish(&db.connection(), attempt).await;
        new.finish(&db.connection(), attempt).await;

        assert_eq!(
            new.logs.read(attempt).await.unwrap(),
            "first line\nsecond line\nfourth on b\nfifth on b\nthird on a\n",
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn finishing_an_attempt_forgets_only_that_attempt() {
        let db = gradient_fixtures::shape::shape()
            .derivation(LOGGED)
            .attempt(AttemptOutcome::Built, None)
            .attempt(AttemptOutcome::Running, None)
            .into_database()
            .await;
        let [finished, running] = db
            .attempts(LOGGED)
            .await
            .into_iter()
            .map(|attempt| attempt.id)
            .collect::<Vec<_>>()
            .try_into()
            .expect("two attempts");
        let shared = Arc::new(object_store::memory::InMemory::new());
        let instance = Instance::start(&shared).await;
        instance
            .append(&db.connection(), finished, &["done\n"])
            .await;
        instance
            .append(&db.connection(), running, &["still running\n"])
            .await;

        instance.finish(&db.connection(), finished).await;

        assert_eq!(
            (
                instance.writer.open.len(),
                instance.logs.read_inline(finished).await.unwrap(),
                instance.logs.read(finished).await.unwrap(),
                instance.logs.read_inline(running).await.unwrap(),
            ),
            (
                1,
                String::new(),
                "done\n".to_owned(),
                "still running\n".to_owned(),
            ),
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn appending_to_the_chunks_follows_the_stored_log() {
        let (db, attempt) = running_attempt().await;
        let shared = Arc::new(object_store::memory::InMemory::new());
        let writing = Instance::start(&shared).await;
        let other = Instance::start(&shared).await;
        writing
            .append(&db.connection(), attempt, &["build output\n"])
            .await;
        writing.finish(&db.connection(), attempt).await;

        other
            .writer
            .append_to_log_chunks(&db.connection(), &other.logs, attempt, "build failed\n")
            .await
            .unwrap();

        assert_eq!(
            (
                writing.logs.read(attempt).await.unwrap(),
                other.logs.read_inline(attempt).await.unwrap(),
            ),
            ("build output\nbuild failed\n".to_owned(), String::new()),
        );
        db.finish().await;
    }

    #[test]
    fn log_text_ends_with_one_notice_at_the_size_limit() {
        assert_eq!(text_within_log_limit(0, "short"), "short");
        assert_eq!(text_within_log_limit(MAX_LOG_BYTES - 2, "ab"), "ab");
        assert_eq!(
            text_within_log_limit(MAX_LOG_BYTES - 2, "aäb"),
            format!("a{LOG_LIMIT_NOTICE}")
        );
        assert_eq!(text_within_log_limit(MAX_LOG_BYTES, "more"), "");
        assert_eq!(text_within_log_limit(MAX_LOG_BYTES + 60, "more"), "");
    }

    #[tokio::test]
    async fn a_long_log_is_read_in_parts_of_limited_size() {
        let (db, attempt) = running_attempt().await;
        let shared = Arc::new(object_store::memory::InMemory::new());
        let instance = Instance::start(&shared).await;
        let log: String = (0..40)
            .map(|line| format!("output line {line:03}\n"))
            .collect();
        instance.append(&db.connection(), attempt, &[&log]).await;
        instance.finish(&db.connection(), attempt).await;

        let mut tail = LogTail::default();
        let mut parts = Vec::new();
        while let Some(part) = tail
            .appended(&db.connection(), &instance.logs, attempt)
            .await
            .unwrap()
        {
            parts.push(part);
        }

        assert!(parts.iter().all(|part| part.len() < log.len() / 10));
        assert_eq!(parts.concat(), log);
        db.finish().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_object_storage_ends_the_transaction() {
        let db = gradient_fixtures::mock::mock_db()
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let mut end = StoredLogEnd {
            chunk_index: 0,
            byte_end: 0,
            line_end: 0,
            sgr: SgrState::default(),
        };

        let slow = object_store::throttle::ThrottledStore::new(
            object_store::memory::InMemory::new(),
            object_store::throttle::ThrottleConfig {
                wait_put_per_call: Duration::from_secs(3600),
                ..Default::default()
            },
        );
        let base_dir = tempfile::tempdir().unwrap();
        let logs = S3LogStorage::new(
            FileLogStorage::new(base_dir.path()).await.unwrap(),
            Arc::new(slow),
            "",
        );

        let error = insert_and_write_chunks(
            &db,
            &logs,
            BuildAttemptId::now_v7().into(),
            &mut end,
            "line\n",
            16,
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("took too long"), "{error:#}");
        assert_eq!(end.chunk_index, 0);
    }
}
