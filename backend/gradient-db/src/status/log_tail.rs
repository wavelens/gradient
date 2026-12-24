/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_entity::build_log_chunk::{Column, Entity, Model};
use gradient_entity::ids::BuildAttemptId;
use gradient_storage::LogStorage;
use gradient_storage::log_chunk::read_chunk_text;
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};

/// The stored chunks are the log itself. The live reader can add bytes from the local file only
/// after the end of the last stored chunk. The local file must hold the same bytes at the same
/// position as that chunk.
#[derive(Default)]
pub struct LogTail {
    attempt: Option<BuildAttemptId>,
    offset: u64,
    stored_end: u64,
    last_compared_chunk: Option<(i32, bool)>,
}

impl LogTail {
    pub fn read_position(&self, attempt: BuildAttemptId) -> u64 {
        if self.attempt == Some(attempt) {
            self.offset
        } else {
            0
        }
    }

    pub fn stored_end(&self) -> u64 {
        self.stored_end
    }

    pub fn set_read_position(&mut self, attempt: BuildAttemptId, position: u64) {
        self.start_new_attempt(attempt);
        self.offset = position;
    }

    fn start_new_attempt(&mut self, attempt: BuildAttemptId) {
        if self.attempt != Some(attempt) {
            *self = Self {
                attempt: Some(attempt),
                ..Self::default()
            };
        }
    }

    pub async fn seek_to_last_chunk_end(
        &mut self,
        db: &impl ConnectionTrait,
        attempt: BuildAttemptId,
    ) -> Result<()> {
        let end = last_chunk(db, attempt)
            .await?
            .map_or(0, |last| chunk_end(&last));
        self.set_read_position(attempt, end);
        Ok(())
    }

    pub async fn read_next_chunk(
        &mut self,
        db: &impl ConnectionTrait,
        logs: &dyn LogStorage,
        attempt: BuildAttemptId,
    ) -> Result<Option<String>> {
        self.start_new_attempt(attempt);
        let Some(chunk) = Entity::find()
            .filter(Column::BuildAttempt.eq(attempt))
            .filter(
                Expr::col(Column::ByteStart)
                    .add(Expr::col(Column::ByteLen))
                    .gt(self.offset as i64),
            )
            .order_by_asc(Column::ChunkIndex)
            .one(db)
            .await?
        else {
            return Ok(None);
        };
        let stored = stored_text(logs, attempt, &chunk).await?;
        let read = self.offset.saturating_sub(chunk.byte_start as u64);
        let text = stored
            .get(usize::try_from(read).unwrap_or(usize::MAX)..)
            .unwrap_or_default()
            .to_owned();
        self.offset = chunk_end(&chunk);
        self.stored_end = Ord::max(self.stored_end, self.offset);
        Ok(Some(text))
    }

    pub async fn appended(
        &mut self,
        db: &impl ConnectionTrait,
        logs: &dyn LogStorage,
        attempt: BuildAttemptId,
    ) -> Result<Option<String>> {
        if let Some(text) = self.read_next_chunk(db, logs, attempt).await? {
            return Ok(Some(text));
        }

        let last = last_chunk(db, attempt).await?;
        let local_from = last.as_ref().map_or(0, |last| last.byte_start as u64);
        self.stored_end = last.as_ref().map_or(0, chunk_end);
        let Some(local) = logs.read_inline_from(attempt, local_from).await? else {
            return Ok(None);
        };
        if let Some(last) = &last
            && !self
                .local_file_matches_stored_chunk(logs, attempt, last, &local)
                .await?
        {
            return Ok(None);
        }

        let unread_local =
            usize::try_from(self.offset.saturating_sub(local_from)).unwrap_or(usize::MAX);
        let (text, consumed) = complete_utf8(local.get(unread_local..).unwrap_or_default());
        self.offset += consumed as u64;
        Ok((consumed > 0).then_some(text))
    }

    async fn local_file_matches_stored_chunk(
        &mut self,
        logs: &dyn LogStorage,
        attempt: BuildAttemptId,
        chunk: &Model,
        local_from_chunk_start: &[u8],
    ) -> Result<bool> {
        if let Some((index, matches)) = self.last_compared_chunk
            && index == chunk.chunk_index
        {
            return Ok(matches);
        }
        let stored = stored_text(logs, attempt, chunk).await?;
        let matches = local_from_chunk_start.starts_with(stored.as_bytes());
        self.last_compared_chunk = Some((chunk.chunk_index, matches));
        Ok(matches)
    }
}

async fn last_chunk(
    db: &impl ConnectionTrait,
    attempt: BuildAttemptId,
) -> Result<Option<Model>, DbErr> {
    Entity::find()
        .filter(Column::BuildAttempt.eq(attempt))
        .order_by_desc(Column::ChunkIndex)
        .one(db)
        .await
}

async fn stored_text(
    logs: &dyn LogStorage,
    attempt: BuildAttemptId,
    chunk: &Model,
) -> Result<String> {
    read_chunk_text(
        logs,
        attempt,
        chunk.chunk_index as u32,
        u32::try_from(chunk.line_count).unwrap_or(0),
    )
    .await
}

fn chunk_end(chunk: &Model) -> u64 {
    chunk.byte_start as u64 + chunk.byte_len as u64
}

pub fn complete_utf8(bytes: &[u8]) -> (String, usize) {
    let complete = match std::str::from_utf8(bytes) {
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        _ => bytes.len(),
    };

    (
        String::from_utf8_lossy(&bytes[..complete]).into_owned(),
        complete,
    )
}

#[cfg(test)]
mod tests {
    use super::complete_utf8;

    #[test]
    fn complete_utf8_holds_back_a_split_character() {
        let cases: [(&str, &[u8], (&str, usize)); 4] = [
            ("whole text", "ok\n".as_bytes(), ("ok\n", 3)),
            ("split last character", &[b'a', 0xC3], ("a", 1)),
            ("invalid byte", &[b'a', 0xFF, b'b'], ("a\u{FFFD}b", 3)),
            ("nothing", &[], ("", 0)),
        ];

        for (case, bytes, (text, consumed)) in cases {
            assert_eq!(complete_utf8(bytes), (text.to_owned(), consumed), "{case}");
        }
    }
}
