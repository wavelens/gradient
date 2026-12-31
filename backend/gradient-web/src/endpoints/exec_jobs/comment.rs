/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::{WebError, WebResult};
use crate::extractors::{JsonBody, Path};
use crate::helpers::ok_json;
use crate::scope::WorkCaller;
use axum::Json;
use axum::extract::State;
use gradient_api_types::exec_jobs::CommentJobRequest;
use gradient_ci::exec_job_comment::{MAX_EXEC_JOB_COMMENT_BYTES, save_and_queue_comment};
use gradient_core::ServerState;
use gradient_types::*;
use std::sync::Arc;

use super::{ExecJobAccessContext, ExecJobRefusal};

#[utoipa::path(
    put,
    path = "/exec/{job}/comment",
    operation_id = "setExecJobComment",
    tag = "exec-jobs",
    summary = "Set comment of an exec job",
    description = "Replace the comment text of an exec job. Pull request jobs show that text as one comment on the pull request and later updates edit that comment. The text is Markdown up to 40000 bytes. The task needs a connection to the Git host for the comment.\n\n**Access:** The job token of this exec job.",
    params(("job" = ExecJobId, Path)),
    request_body = CommentJobRequest,
    responses((status = OK, description = "Success", body = String, content_type = "application/json"), WebError)
)]
pub async fn put_exec_job_comment(
    State(state): State<Arc<ServerState>>,
    caller: WorkCaller,
    Path(job): Path<ExecJobId>,
    JsonBody(body): JsonBody<CommentJobRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let token_job = caller.job_id().ok_or(ExecJobRefusal::WrongJobToken)?;
    let ctx = ExecJobAccessContext::load_unguarded(&state.web_db, token_job).await?;
    if !ctx.detail.nodes.iter().any(|node| node.job.id == job) {
        return Err(ExecJobRefusal::WrongJobToken.into());
    }
    if body.text.trim().is_empty() || body.text.len() > MAX_EXEC_JOB_COMMENT_BYTES {
        return Err(ExecJobRefusal::TextSizeOutOfRange.into());
    }
    save_and_queue_comment(&state.ci(), &ctx.detail, &body.text).await?;

    Ok(ok_json("Success".to_string()))
}
