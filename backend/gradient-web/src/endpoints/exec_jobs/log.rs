/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{Caller, ProjectItemAccessRequirement};
use crate::authorization::{MaybeApiKey, MaybeUser};
use crate::error::{WebError, WebResult};
use crate::extractors::{Path, Query};
use crate::helpers::ok_json;
use crate::resource::Resource;
use axum::extract::State;
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_db::exec_jobs::log_key;
use gradient_db::status::log_tail::complete_utf8;
use gradient_storage::LogStorage;
use gradient_types::ids::BuildAttemptId;
use gradient_types::*;
use serde::Deserialize;
use std::sync::Arc;

use super::ExecJobAccessContext;
pub use gradient_api_types::ExecJobLog;

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ExecJobLogQuery {
    pub attempt: Option<i32>,
    pub node: Option<u32>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

#[utoipa::path(
    get,
    path = "/exec/{job}/log",
    operation_id = "getExecJobLog",
    tag = "exec-jobs",
    summary = "Get exec job log",
    description = "Returns the program output of one attempt, the latest attempt unless `attempt` names its number. `node` picks the node of a multi-node job by its index, node 0 by default. `offset` is the number of bytes the caller already holds: the answer then carries only the bytes after it and `offset` in the answer says where `log` starts (0 when the requested offset is past the end or inside a character, so the caller replaces its copy). `limit` is the maximum number of bytes of `log` in one answer, without it the answer holds everything after the offset. `next_offset` is the `offset` for the next request and `total_bytes` is the full log size: the caller has everything when both are equal. Empty log before the first attempt. Answers 404 for an attempt number the node does not have and for a node index the job does not have.\n\n**Access:** Public projects, or members of the project.",
    params(("job" = ExecJobId, Path), ExecJobLogQuery),
    responses((status = OK, description = "Exec job log", body = ExecJobLog), WebError)
)]
pub async fn get_exec_job_log(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(job): Path<ExecJobId>,
    Query(query): Query<ExecJobLogQuery>,
) -> WebResult<Json<BaseResponse<ExecJobLog>>> {
    let ctx = ExecJobAccessContext::load(
        &state.web_db,
        job,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let attempts = &ctx.node(query.node)?.attempts;
    let attempt = match query.attempt {
        Some(number) => Some(
            attempts
                .iter()
                .find(|a| a.number == number)
                .ok_or_else(|| WebError::not_found(Resource::Log))?,
        ),
        None => attempts.last(),
    };
    let log = match attempt {
        Some(attempt) => {
            read_exec_log(
                state.log_storage.as_ref(),
                log_key(attempt.id),
                query.offset.unwrap_or(0),
                query.limit.unwrap_or(usize::MAX),
            )
            .await?
        }
        None => EMPTY_LOG,
    };
    Ok(ok_json(log))
}

const EMPTY_LOG: ExecJobLog = ExecJobLog {
    offset: 0,
    log: String::new(),
    total_bytes: 0,
    next_offset: 0,
};

async fn read_exec_log(
    logs: &dyn LogStorage,
    attempt: BuildAttemptId,
    offset: usize,
    limit: usize,
) -> anyhow::Result<ExecJobLog> {
    let max_bytes = limit.max(char::MAX_LEN_UTF8) as u64;
    let from = |offset: usize| logs.read_local_file(attempt, offset as u64, max_bytes);
    let Some(mut read) = from(offset).await? else {
        return Ok(EMPTY_LOG);
    };

    let past_the_end = offset as u64 > read.total_bytes;
    let inside_a_character = read.bytes.first().is_some_and(|byte| byte & 0xC0 == 0x80);
    let offset = if past_the_end || inside_a_character {
        0
    } else {
        offset
    };
    if past_the_end || inside_a_character {
        let Some(from_the_start) = from(0).await? else {
            return Ok(EMPTY_LOG);
        };
        read = from_the_start;
    }

    let reached_the_end = (offset + read.bytes.len()) as u64 >= read.total_bytes;
    let (log, consumed) = complete_utf8(&read.bytes);
    let next_offset = offset + consumed;
    Ok(ExecJobLog {
        offset,
        log,
        total_bytes: if reached_the_end {
            next_offset
        } else {
            usize::try_from(read.total_bytes).unwrap_or(usize::MAX)
        },
        next_offset,
    })
}

#[cfg(test)]
mod tests {
    use super::{EMPTY_LOG, read_exec_log};
    use gradient_storage::{FileLogStorage, LogStorage};
    use gradient_types::ids::BuildAttemptId;

    async fn stored(text: &str) -> (tempfile::TempDir, FileLogStorage, BuildAttemptId) {
        let dir = tempfile::tempdir().unwrap();
        let logs = FileLogStorage::new(dir.path()).await.unwrap();
        let attempt = BuildAttemptId::new(uuid::Uuid::from_u128(7));
        logs.append(attempt, text).await.unwrap();
        (dir, logs, attempt)
    }

    async fn read(text: &str, offset: usize, limit: usize) -> (usize, String, usize, usize) {
        let (_dir, logs, attempt) = stored(text).await;
        let read = read_exec_log(&logs, attempt, offset, limit).await.unwrap();
        (read.offset, read.log, read.total_bytes, read.next_offset)
    }

    #[tokio::test]
    async fn offset_returns_only_the_new_bytes() {
        assert_eq!(read("abcdef", 4, usize::MAX).await, (4, "ef".into(), 6, 6));
        assert_eq!(
            read("abcdef", 6, usize::MAX).await,
            (6, String::new(), 6, 6)
        );
    }

    #[tokio::test]
    async fn missing_or_unusable_offset_returns_the_log_from_the_start() {
        assert_eq!(read("abc", 0, usize::MAX).await, (0, "abc".into(), 3, 3));
        assert_eq!(read("abc", 9, usize::MAX).await, (0, "abc".into(), 3, 3));
        assert_eq!(read("a×b", 2, usize::MAX).await, (0, "a×b".into(), 4, 4));
    }

    #[tokio::test]
    async fn limit_cuts_the_answer_between_two_characters() {
        assert_eq!(read("abcdefgh", 0, 5).await, (0, "abcde".into(), 8, 5));
        assert_eq!(read("abcdefgh", 5, 5).await, (5, "fgh".into(), 8, 8));
        assert_eq!(read("abcd×e", 0, 5).await, (0, "abcd".into(), 7, 4));
    }

    #[tokio::test]
    async fn an_attempt_without_output_has_an_empty_log() {
        let (_dir, logs, _) = stored("other").await;
        let attempt = BuildAttemptId::new(uuid::Uuid::from_u128(8));
        let read = read_exec_log(&logs, attempt, 3, 5).await.unwrap();
        assert_eq!(
            (read.offset, read.log, read.total_bytes),
            (0, EMPTY_LOG.log, 0)
        );
    }
}
