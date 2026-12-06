/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod handlers;
mod refusal;
mod scope;

use crate::api_spec::{CachePath, ProjectPath, operations_mut};
use gradient_api_types::NoticeScope;
use gradient_core::ServerState;
use std::sync::Arc;
use utoipa::IntoParams;
use utoipa::openapi::RefOr;
use utoipa::openapi::path::{Parameter, ParameterIn};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

fn owner_name(scope: NoticeScope) -> &'static str {
    match scope {
        NoticeScope::Project => "project",
        NoticeScope::Cache => "cache",
        NoticeScope::Server => "server",
    }
}

fn required_access(scope: NoticeScope) -> &'static str {
    match scope {
        NoticeScope::Project => "`manageNotices` on the project",
        NoticeScope::Cache => "`manageCacheNotices` on the cache",
        NoticeScope::Server => "superuser",
    }
}

fn path_parameters(scope: NoticeScope) -> Vec<Parameter> {
    let path = || Some(ParameterIn::Path);
    match scope {
        NoticeScope::Project => ProjectPath::into_params(path),
        NoticeScope::Cache => CachePath::into_params(path),
        NoticeScope::Server => Vec::new(),
    }
}

fn fill_placeholders(scope: NoticeScope, text: &str) -> String {
    let owner = owner_name(scope);
    let mut capitalized = owner.to_string();
    capitalized[..1].make_ascii_uppercase();
    text.replace("{owner}", owner)
        .replace("{Owner}", &capitalized)
        .replace("{requires}", required_access(scope))
}

pub fn router(scope: NoticeScope) -> OpenApiRouter<Arc<ServerState>> {
    let mut router = OpenApiRouter::new()
        .routes(routes!(handlers::list_notices, handlers::create_notice))
        .routes(routes!(handlers::update_notice, handlers::delete_notice));
    let fill = |text: String| fill_placeholders(scope, &text);
    for operation in operations_mut(router.get_openapi_mut()) {
        operation.operation_id = operation.operation_id.take().map(fill);
        operation.summary = operation.summary.take().map(fill);
        operation.description = operation.description.take().map(fill);
        operation
            .parameters
            .get_or_insert_default()
            .extend(path_parameters(scope).into_iter().map(RefOr::T));
    }
    router
}
