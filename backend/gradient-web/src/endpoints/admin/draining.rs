/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Context;
use std::sync::Arc;

use crate::audit::Audit;
use crate::extractors::JsonBody;
use axum::{Extension, Json, extract::State};
use gradient_core::ServerState;
use gradient_scheduler::Scheduler;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::{BaseResponse, MUser};
use tracing::info;

use crate::error::{WebError, WebResult};
use crate::helpers::ok_json;
pub use gradient_api_types::{DrainingResponse, SetDrainingRequest};

#[utoipa::path(
    post,
    path = "/draining",
    operation_id = "setDraining",
    tag = "admin",
    summary = "Toggle fleet draining",
    description = "Enable or disable draining for all server instances that share a database. Instances don't distribute queued evaluations, builds, or exec jobs while draining. All evaluations in progress wait (`Waiting`, reason `draining`). Server shutdown is safe during draining. Evaluations that completed the walk return to `Building` at the end of draining. Other evaluations return to `Queued`.\n\nServer instances keep the draining state in the database. Server restarts don't clear the draining state. A superuser can turn draining off.\n\n`superuser` is mandatory.",
    request_body = SetDrainingRequest,
    responses((status = OK, description = "Draining state applied", body = DrainingResponse), WebError)
)]
pub async fn set_draining(
    State(state): State<Arc<ServerState>>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Extension(user): Extension<MUser>,
    audit: Audit,
    JsonBody(req): JsonBody<SetDrainingRequest>,
) -> WebResult<Json<BaseResponse<DrainingResponse>>> {
    let evaluations = gradient_db::evaluations::draining::set_draining(
        &state.worker_db,
        req.enabled,
        Some(user.id),
    )
    .await
    .context("apply the draining transition")?;
    scheduler.draining.set(req.enabled).await;

    info!(enabled = req.enabled, evaluations, "draining toggled");
    audit
        .write(
            Action::InstanceDrainingChange,
            EventOwner::default(),
            serde_json::json!({ "draining": req.enabled }),
        )
        .await;

    Ok(ok_json(DrainingResponse {
        draining: req.enabled,
    }))
}
