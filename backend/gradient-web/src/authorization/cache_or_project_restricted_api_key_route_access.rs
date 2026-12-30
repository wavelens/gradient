/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::AccessRefusal;
use axum::extract::MatchedPath;
use axum::http::request::Parts;

use super::api_key::ApiKeyContext;

const CACHE_KEY_ROUTES: &[&str] = &["/caches", "/user/keys/permissions"];
const CACHE_KEY_PREFIXES: &[&str] = &["/caches/{cache}", "/cache/{cache}"];
const ALLOWED_PROJECT_ROUTE_PREFIXES: &[&str] = &[
    "/admin",
    "/build-requests",
    "/builds",
    "/cache",
    "/cache-name-available",
    "/caches",
    "/commits",
    "/evals",
    "/events/catalog",
    "/exec",
    "/gradient-ci",
    "/metrics/tasks",
    "/notices",
    "/products",
    "/project-name-available",
    "/projects",
    "/releases",
    "/tasks",
    "/team-name-available",
    "/teams",
    "/user/keys",
    "/user/search",
    "/user/stars/caches",
    "/user/stars/projects",
    "/user/stars/tasks",
    "/user/whats-new",
    "/users",
];

/// Routes that carry this marker accept API keys for a project or a cache. These keys have no user. All other routes reject them.
#[derive(Clone, Copy)]
pub struct AllowProjectOrCacheKey;

fn api_route(matched_path: &str) -> &str {
    matched_path.strip_prefix("/api/v1").unwrap_or(matched_path)
}

fn is_under(route: &str, prefix: &str) -> bool {
    route
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn is_under_any(route: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|prefix| is_under(route, prefix))
}

pub(crate) fn api_key_cache_scope_allows_route(matched_path: &str) -> Result<(), AccessRefusal> {
    let route = api_route(matched_path);
    if is_under_any(route, CACHE_KEY_PREFIXES) || CACHE_KEY_ROUTES.contains(&route) {
        Ok(())
    } else {
        Err(AccessRefusal::CacheOnlyKeyOnProject)
    }
}

pub(crate) fn reject_api_key_for_route_reading_all_projects(
    matched_path: &str,
) -> Result<(), AccessRefusal> {
    let route = api_route(matched_path);
    if route == "/user" || is_under_any(route, ALLOWED_PROJECT_ROUTE_PREFIXES) {
        Ok(())
    } else {
        Err(AccessRefusal::KeyLimitedToProjectsOnAllProjectsEndpoint)
    }
}

pub(crate) fn refuse_request_outside_api_key_scope(
    parts: &Parts,
    api_key: Option<&ApiKeyContext>,
) -> Result<(), AccessRefusal> {
    let Some(key) = api_key else {
        return Ok(());
    };
    let matched_path = parts
        .extensions
        .get::<MatchedPath>()
        .map(MatchedPath::as_str);
    if key.project_or_cache_key_id.is_some()
        && parts.extensions.get::<AllowProjectOrCacheKey>().is_none()
    {
        return Err(AccessRefusal::KeyHasNoUser);
    }
    if key.only_cache_permissions() {
        api_key_cache_scope_allows_route(
            matched_path.ok_or(AccessRefusal::CacheOnlyKeyOnProject)?,
        )?;
    }
    if !key.reaches_all_projects() {
        reject_api_key_for_route_reading_all_projects(
            matched_path.ok_or(AccessRefusal::KeyLimitedToProjectsOnAllProjectsEndpoint)?,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cache_key_reaches_its_cache_routes() {
        for path in [
            "/api/v1/caches",
            "/api/v1/caches/{cache}",
            "/api/v1/caches/{cache}/nars/{hash}/chunk",
            "/api/v1/caches/{cache}/webhooks/{webhook}",
            "/cache/{cache}/proto",
            "/api/v1/user/keys/permissions",
        ] {
            assert!(api_key_cache_scope_allows_route(path).is_ok(), "{path}");
        }
    }

    #[test]
    fn a_cache_key_is_refused_outside_cache_routes() {
        for path in [
            "/api/v1/projects",
            "/api/v1/projects/{project}",
            "/api/v1/dashboard/tasks",
            "/api/v1/tasks/{project}/{task}/live",
            "/api/v1/user/stars/caches/{cache}",
            "/api/v1/caches-overview",
            "/api/v1/products/{product}/releases",
            "/api/v1/releases/{release}",
            "/api/v1/user",
        ] {
            assert!(
                matches!(
                    api_key_cache_scope_allows_route(path),
                    Err(AccessRefusal::CacheOnlyKeyOnProject)
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn a_project_key_is_refused_on_routes_reading_all_projects() {
        for path in [
            "/api/v1/dashboard/tasks",
            "/api/v1/dashboard/rail",
            "/api/v1/search",
            "/api/v1/board/jobs/pending",
            "/api/v1/board/jobs/counts",
            "/api/v1/board/jobs/{id}/abort",
            "/api/v1/metrics/catalog",
            "/api/v1/metrics/query",
            "/api/v1/metrics/events",
            "/api/v1/user/access",
            "/api/v1/user/stars",
            "/api/v1/a-route-added-later",
        ] {
            assert!(
                matches!(
                    reject_api_key_for_route_reading_all_projects(path),
                    Err(AccessRefusal::KeyLimitedToProjectsOnAllProjectsEndpoint)
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn a_project_key_reaches_project_routes() {
        for path in [
            "/api/v1/projects",
            "/api/v1/projects/{project}",
            "/api/v1/metrics/tasks/{project}/{task}/evaluations",
            "/api/v1/tasks/{project}/{task}/live",
            "/api/v1/cache-name-available",
            "/api/v1/project-name-available",
            "/api/v1/projects/{project}/task-name-available",
            "/api/v1/team-name-available",
            "/api/v1/commits/{commit}",
            "/api/v1/products/{product}/releases",
            "/api/v1/releases/{release}",
            "/api/v1/user",
            "/api/v1/user/search",
            "/api/v1/user/stars/projects/{project}",
            "/cache/{cache}/proto",
        ] {
            assert!(
                reject_api_key_for_route_reading_all_projects(path).is_ok(),
                "{path}"
            );
        }
    }
}
