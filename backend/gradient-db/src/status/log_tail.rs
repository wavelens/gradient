/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_entity::build_log_chunk::{Column, Entity, Model};
use gradient_entity::ids::BuildAttemptId;
use gradient_storage::LogStorage;
use gradient_storage::log::MAX_CONCURRENT_CHUNK_READS;
use gradient_storage::log_chunk::{ChunkSpan, read_chunk_text, read_chunks_from};
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};

/// The stored chunks are the log itself. The live reader can add bytes from the local file only
/// after the end of the last stored chunk. The local file must hold the same bytes at the same
/// position as that chunk.
#[derive(Default)]
pub struct LogTail {
    attempt: Option<BuildAttemptId>,
    offset: u64,
    last_chunk_index: i32,
    last_compared_chunk: Option<(i32, bool)>,
}

impl LogTail {
    pub async fn appended(
        &mut self,
        db: &impl ConnectionTrait,
        logs: &dyn LogStorage,
        attempt: BuildAttemptId,
    ) -> Result<String> {
        let mut text = String::new();
        loop {
            let (part, more_stored) = self.read_part(db, logs, attempt).await?;
            text.push_str(&part);
            if !more_stored {
                return Ok(text);
            }
        }
    }

    pub async fn read_next_part(
        &mut self,
        db: &impl ConnectionTrait,
        logs: &dyn LogStorage,
        attempt: BuildAttemptId,
    ) -> Result<String> {
        loop {
            let (part, more_stored) = self.read_part(db, logs, attempt).await?;
            if !part.is_empty() || !more_stored {
                return Ok(part);
            }
        }
    }

    async fn read_part(
        &mut self,
        db: &impl ConnectionTrait,
        logs: &dyn LogStorage,
        attempt: BuildAttemptId,
    ) -> Result<(String, bool)> {
        if self.attempt != Some(attempt) {
            *self = Self {
                attempt: Some(attempt),
                ..Self::default()
            };
        }

        let offset = self.offset;
        let unread = Expr::col(Column::ByteStart)
            .add(Expr::col(Column::ByteLen))
            .gt(offset as i64);
        let mut chunks = Entity::find()
            .filter(Column::BuildAttempt.eq(attempt))
            .filter(unread.or(Column::ChunkIndex.gte(self.last_chunk_index)))
            .order_by_asc(Column::ChunkIndex)
            .limit(MAX_CONCURRENT_CHUNK_READS as u64)
            .all(db)
            .await?;
        let spans: Vec<ChunkSpan> = chunks
            .iter()
            .filter(|chunk| chunk.byte_start as u64 + chunk.byte_len as u64 > offset)
            .map(span)
            .collect();
        let (mut text, end) = read_chunks_from(logs, attempt, &spans, offset).await?;
        self.offset = end;

        let more_stored = chunks.len() == MAX_CONCURRENT_CHUNK_READS;
        let last = chunks.pop();
        if let Some(last) = &last {
            self.last_chunk_index = last.chunk_index;
        }
        if more_stored {
            return Ok((text, more_stored));
        }
        let local_from = last.as_ref().map_or(0, |last| last.byte_start as u64);
        let Some(local) = logs.read_inline_from(attempt, local_from).await? else {
            return Ok((text, more_stored));
        };
        if let Some(last) = &last
            && !self
                .local_file_matches_stored_chunk(logs, attempt, last, &local)
                .await?
        {
            return Ok((text, more_stored));
        }

        let unread_local =
            usize::try_from(self.offset.saturating_sub(local_from)).unwrap_or(usize::MAX);
        let (local_text, consumed) = complete_utf8(local.get(unread_local..).unwrap_or_default());
        text.push_str(&local_text);
        self.offset += consumed as u64;
        Ok((text, more_stored))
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
        let stored = read_chunk_text(
            logs,
            attempt,
            chunk.chunk_index as u32,
            u32::try_from(chunk.line_count).unwrap_or(0),
        )
        .await?;
        let matches = local_from_chunk_start.starts_with(stored.as_bytes());
        self.last_compared_chunk = Some((chunk.chunk_index, matches));
        Ok(matches)
    }
}

fn span(row: &Model) -> ChunkSpan {
    ChunkSpan {
        index: row.chunk_index as u32,
        byte_start: row.byte_start as u64,
        byte_len: row.byte_len as u32,
        line_count: u32::try_from(row.line_count).unwrap_or(0),
    }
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
