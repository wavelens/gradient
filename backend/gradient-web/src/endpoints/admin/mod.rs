/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod config;
pub mod draining;
pub mod github_app;
pub mod maintenance;
mod refusal;
pub mod state;
pub mod storage;
pub mod tasks;
pub mod workers;

use crate::endpoints::git_host_connections;
use crate::endpoints::notices;
use crate::endpoints::webhooks::{self, WebhookMount};
use crate::error::{WebResult, require_superuser};
use crate::permissions::superuser_permission_for_http_method;
use axum::Extension;
use axum::extract::Request;
use axum::middleware::{Next, from_fn};
use axum::response::Response;
use gradient_api_types::NoticeScope;
use gradient_core::ServerState;
use gradient_types::MUser;
use std::sync::Arc;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

async fn superuser_only(
    Extension(user): Extension<MUser>,
    req: Request,
    next: Next,
) -> WebResult<Response> {
    require_superuser(&user, superuser_permission_for_http_method(req.method()))?;

    Ok(next.run(req).await)
}

pub fn admin_router() -> OpenApiRouter<Arc<ServerState>> {
    OpenApiRouter::new()
        .routes(routes!(state::export_state))
        .routes(routes!(config::get_server_options_for_instance_admins))
        .routes(routes!(github_app::request_manifest))
        .routes(routes!(github_app::credentials))
        .routes(routes!(
            git_host_connections::admin::list_instance_git_host_connections,
            git_host_connections::admin::create_instance_git_host_connection
        ))
        .routes(routes!(
            git_host_connections::admin::get_instance_git_host_connection,
            git_host_connections::admin::patch_instance_git_host_connection,
            git_host_connections::admin::delete_instance_git_host_connection
        ))
        .routes(routes!(
            git_host_connections::admin::list_instance_git_host_connection_deliveries
        ))
        .routes(routes!(
            git_host_connections::admin::list_instance_git_host_connection_tasks
        ))
        .routes(routes!(
            git_host_connections::admin::test_instance_git_host_connection
        ))
        .routes(routes!(
            git_host_connections::admin::list_instance_git_host_connection_repository_grants,
            git_host_connections::admin::create_repository_grant_for_instance_git_host_connection
        ))
        .routes(routes!(
            git_host_connections::admin::delete_instance_git_host_connection_repository_grant
        ))
        .routes(routes!(maintenance::start_deep_gc))
        .routes(routes!(maintenance::start_gc_round_now))
        .routes(routes!(storage::get_storage))
        .routes(routes!(draining::set_draining))
        .routes(routes!(tasks::list_tasks))
        .routes(routes!(tasks::get_task))
        .routes(routes!(
            workers::get_workers,
            workers::set_all_workers_draining
        ))
        .routes(routes!(workers::get_worker, workers::update_worker))
        .nest("/webhooks", webhooks::router(WebhookMount::Instance))
        .nest("/notices", notices::router(NoticeScope::Server))
        .route_layer(from_fn(superuser_only))
}
