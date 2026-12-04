/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gradient_entity::build_log_chunk::{ActiveModel, Column, Entity, Model};
use gradient_entity::ids::{BuildAttemptId, BuildLogChunkId};
use gradient_storage::LogStorage;
use gradient_storage::log_chunk::{chunk_log_from, compress_chunks, read_chunk_text, read_chunks};
use gradient_storage::sgr::SgrState;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, IntoActiveModel, QueryFilter,
    QueryOrder, TransactionTrait,
};
use tracing::warn;

const STORE_INTERVAL: Duration = Duration::from_secs(10);

struct StoredLogEnd {
    chunk_index: i32,
    byte_end: u64,
    line_end: u64,
    sgr: SgrState,
    local_stored: u64,
    unstored: u64,
    stored_at: Instant,
}

/// Writers add chunk rows in the same transaction before the object write. A second writer with the
/// same chunk index can wait, then give up. That writer can never overwrite the object.
pub struct BuildLogChunkWriter {
    chunk_bytes: usize,
    open: HashMap<BuildAttemptId, StoredLogEnd>,
}

impl BuildLogChunkWriter {
    pub fn new(chunk_bytes: usize) -> Self {
        Self {
            chunk_bytes,
            open: HashMap::new(),
        }
    }

    pub async fn append_and_store_chunks<
        C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
    >(
        &mut self,
        db: &C,
        logs: &dyn LogStorage,
        attempt: BuildAttemptId,
        text: &str,
    ) -> Result<()> {
        if let Entry::Vacant(slot) = self.open.entry(attempt) {
            slot.insert(load_stored_log_end(db, logs, attempt, true).await?);
        }
        logs.append(attempt, text).await?;
        let Some(end) = self.open.get_mut(&attempt) else {
            return Ok(());
        };
        end.unstored += text.len() as u64;
        let due = end.unstored >= self.chunk_bytes as u64
            || (end.unstored > 0 && end.stored_at.elapsed() >= STORE_INTERVAL);
        if due {
            self.store(db, logs, attempt, false).await?;
        }
        Ok(())
    }

    pub async fn begin_attempt_from_stored_chunks<C: ConnectionTrait>(
        &mut self,
        db: &C,
        logs: &dyn LogStorage,
        attempt: BuildAttemptId,
    ) -> Result<()> {
        let end = load_stored_log_end(db, logs, attempt, false).await?;
        self.open.insert(attempt, end);
        Ok(())
    }

    pub async fn store_remaining_log_bytes<
        C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
    >(
        &mut self,
        db: &C,
        logs: &dyn LogStorage,
    ) -> Result<()> {
        let attempts: Vec<BuildAttemptId> = self.open.keys().copied().collect();
        let mut failure = Ok(());
        for attempt in attempts {
            if let Err(error) = self.store(db, logs, attempt, true).await {
                warn!(%attempt, error = format!("{error:#}"), "build log chunk store failed");
                failure = Err(error);
            }
        }
        failure
    }

    pub async fn save_and_delete_logs<
        C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
    >(
        &mut self,
        db: &C,
        logs: &dyn LogStorage,
    ) -> Result<()> {
        let stored = self.store_remaining_log_bytes(db, logs).await;
        for (attempt, end) in self.open.drain() {
            if end.unstored > 0 {
                continue;
            }
            if let Err(error) = logs.delete_inline_log(attempt).await {
                warn!(%attempt, %error, "local build log delete failed");
            }
        }
        stored
    }

    async fn store<C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>>(
        &mut self,
        db: &C,
        logs: &dyn LogStorage,
        attempt: BuildAttemptId,
        everything: bool,
    ) -> Result<()> {
        for _ in 0..2 {
            let Some(end) = self.open.get_mut(&attempt) else {
                return Ok(());
            };
            let bytes = logs
                .read_inline_from(attempt, end.local_stored)
                .await?
                .unwrap_or_default();
            let take = if everything {
                bytes.len()
            } else {
                bytes
                    .iter()
                    .rposition(|b| *b == b'\n')
                    .map_or(0, |newline| newline + 1)
            };
            let text = String::from_utf8_lossy(&bytes[..take]);
            if take == 0
                || insert_and_write_chunks(db, logs, attempt, end, &text, self.chunk_bytes).await?
            {
                end.local_stored += take as u64;
                end.unstored = (bytes.len() - take) as u64;
                end.stored_at = Instant::now();
                return Ok(());
            }
            *end = load_stored_log_end(db, logs, attempt, false).await?;
        }
        Ok(())
    }
}

async fn insert_and_write_chunks<
    C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
>(
    db: &C,
    logs: &dyn LogStorage,
    attempt: BuildAttemptId,
    end: &mut StoredLogEnd,
    text: &str,
    chunk_bytes: usize,
) -> Result<bool> {
    let chunks = compress_chunks(chunk_log_from(
        text,
        chunk_bytes,
        end.byte_end,
        end.line_end,
        end.sgr.clone(),
    ))?;
    let rows: Vec<ActiveModel> = chunks
        .iter()
        .zip(end.chunk_index..)
        .map(|((desc, _), chunk_index)| {
            Model {
                id: BuildLogChunkId::now_v7(),
                build_attempt: attempt,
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
    let transaction = db.begin().await?;
    let inserted = Entity::insert_many(rows)
        .on_conflict(
            OnConflict::columns([Column::BuildAttempt, Column::ChunkIndex])
                .do_nothing()
                .to_owned(),
        )
        .exec_without_returning(&transaction)
        .await
        .with_context(|| format!("insert the log chunk rows of attempt {attempt}"))?;
    if inserted != count {
        transaction.rollback().await?;
        return Ok(false);
    }
    for ((_, compressed), chunk_index) in chunks.iter().zip(end.chunk_index..) {
        logs.write_chunk(attempt, chunk_index as u32, compressed)
            .await?;
    }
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
    attempt: BuildAttemptId,
    seed_local_log: bool,
) -> Result<StoredLogEnd> {
    let rows = Entity::find()
        .filter(Column::BuildAttempt.eq(attempt))
        .order_by_asc(Column::ChunkIndex)
        .all(db)
        .await
        .with_context(|| format!("read the log chunk rows of attempt {attempt}"))?;
    let mut end = StoredLogEnd {
        chunk_index: 0,
        byte_end: 0,
        line_end: 0,
        sgr: SgrState::default(),
        local_stored: 0,
        unstored: 0,
        stored_at: Instant::now(),
    };
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
        return Ok(end);
    };
    end.chunk_index = last.chunk_index + 1;
    end.byte_end = (last.byte_start + i64::from(last.byte_len)) as u64;
    end.line_end = (last.line_start + i64::from(last.line_count)) as u64;
    end.sgr.apply_text(&last.color_prefix);
    end.sgr.apply_text(
        &read_chunk_text(
            logs,
            attempt,
            last.chunk_index as u32,
            last.line_count as u32,
        )
        .await?,
    );

    let local = logs.read_inline(attempt).await?;
    let first_text = read_chunk_text(
        logs,
        attempt,
        first.chunk_index as u32,
        first.line_count as u32,
    )
    .await?;
    if local.len() as u64 >= end.byte_end && local.starts_with(&first_text) {
        end.local_stored = end.byte_end;
    } else if local.is_empty() && seed_local_log {
        let stored = read_chunks(logs, attempt, end.chunk_index as u32).await?;
        logs.append(attempt, &stored).await?;
        end.local_stored = stored.len() as u64;
    }
    end.unstored = (local.len() as u64).saturating_sub(end.local_stored);
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::log_tail::LogTail;
    use gradient_entity::build_attempt::AttemptOutcome;
    use gradient_storage::{FileLogStorage, S3LogStorage};
    use std::sync::Arc;

    const LOGGED: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-logged.drv";

    async fn log_storage_of_instance(
        shared: &Arc<object_store::memory::InMemory>,
        base_dir: &tempfile::TempDir,
    ) -> S3LogStorage {
        S3LogStorage::new(
            FileLogStorage::new(base_dir.path()).await.unwrap(),
            Arc::clone(shared) as Arc<dyn object_store::ObjectStore>,
            "",
        )
    }

    #[tokio::test]
    async fn build_log_read_on_other_instance() {
        let db = gradient_fixtures::shape::shape()
            .derivation(LOGGED)
            .attempt(AttemptOutcome::Running, None)
            .into_database()
            .await;
        let [attempt] = db.attempts(LOGGED).await.try_into().expect("one attempt");
        let shared = Arc::new(object_store::memory::InMemory::new());
        let base_dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let writing = log_storage_of_instance(&shared, &base_dirs[0]).await;
        let reading = log_storage_of_instance(&shared, &base_dirs[1]).await;
        let mut writer = BuildLogChunkWriter::new(16);
        let mut tail = LogTail::default();

        for text in ["first line\n", "second line\n", "third"] {
            writer
                .append_and_store_chunks(&db.connection(), &writing, attempt.id, text)
                .await
                .unwrap();
        }
        let during_build = tail
            .appended(&db.connection(), &reading, attempt.id)
            .await
            .unwrap();
        writer
            .save_and_delete_logs(&db.connection(), &writing)
            .await
            .unwrap();
        let after_build = tail
            .appended(&db.connection(), &reading, attempt.id)
            .await
            .unwrap();

        assert_eq!(
            (
                during_build,
                after_build,
                reading.read(attempt.id).await.unwrap(),
                writing.read_inline(attempt.id).await.unwrap(),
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
}
