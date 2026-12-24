/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::audit::Audit;
use crate::error::{WebError, WebResult};
use crate::helpers::ok_json;
use anyhow::Context;
use axum::http::StatusCode;
use axum::{Extension, Json, extract::State};
pub use gradient_api_types::StartDeepGcResponse;
use gradient_core::ServerState;
use gradient_db::maintenance::admin_tasks::{self, InsertPendingError};
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::{AdminTaskKind, BaseResponse, MUser};
use std::sync::Arc;
use tracing::info;

#[utoipa::path(
    post,
    path = "/maintenance/gc",
    operation_id = "startGcRound",
    tag = "admin",
    summary = "Run a GC round now",
    description = "Start one normal GC round now, without waiting for the next interval. Delete evaluations that exceed the keep limit for each task. Delete orphaned derivations. Discard expired cached paths. Return `202` immediately. This round can run on the server instance for cache maintenance. Include `superuser` in the request.",
    responses((status = ACCEPTED, description = "A round request arrived."), WebError)
)]
pub async fn start_gc_round_now(State(state): State<Arc<ServerState>>, audit: Audit) -> StatusCode {
    state.wake.run_cache_maintenance_now.notify_one();
    info!("cache maintenance: round requested");
    audit
        .write(
            Action::ManualGarbageCollectionStart,
            EventOwner::default(),
            serde_json::json!({ "deep": false }),
        )
        .await;
    StatusCode::ACCEPTED
}

#[utoipa::path(
    post,
    path = "/maintenance/deep-gc",
    operation_id = "startDeepGc",
    tag = "admin",
    summary = "Request a deep GC round",
    description = "Requests a reconciliation between the database and every storage\nbackend (NAR files, build-request blobs, build logs, upload partials),\nrun without pausing between units. Returns `202` immediately with the\ntask id; poll `GET /admin/tasks/{task_id}` for progress and final state.\n\nWhen a `deep_gc` round is already `pending` or `running`, that round\nstarts over from its first unit and its id is returned.\n\nRequires `superuser`.",
    responses((status = ACCEPTED, description = "Round requested", body = StartDeepGcResponse), WebError)
)]
pub async fn start_deep_gc(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    audit: Audit,
) -> WebResult<(StatusCode, Json<BaseResponse<StartDeepGcResponse>>)> {
    let db = &state.worker_db;
    let task_id = match admin_tasks::insert_pending(db, AdminTaskKind::DeepGc, Some(user.id)).await
    {
        Ok(task) => task.id,
        Err(InsertPendingError::AlreadyActive(id)) => {
            admin_tasks::restart(db, id, Some(user.id))
                .await
                .context("restart admin_task")?;
            id
        }
        Err(InsertPendingError::Db(e)) => {
            return Err(anyhow::anyhow!("admin_task insert failed: {e}").into());
        }
    };

    state.wake.run_storage_maintenance_now.notify_one();
    info!(%task_id, "deep_gc: round requested");
    audit
        .write(
            Action::ManualGarbageCollectionStart,
            EventOwner::default(),
            serde_json::json!({ "deep": true, "admin_task_id": task_id }),
        )
        .await;
    Ok((
        StatusCode::ACCEPTED,
        ok_json(StartDeepGcResponse {
            task_id,
            status: "pending".to_string(),
        }),
    ))
}
