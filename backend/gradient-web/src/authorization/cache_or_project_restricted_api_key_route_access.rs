/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::AccessRefusal;
use axum::extract::MatchedPath;
use axum::http::Method;
use axum::http::request::Parts;

use super::api_key::ApiKeyContext;

const CACHE_KEY_ROUTES: &[&str] = &["/caches", "/user/keys/permissions"];
const CACHE_KEY_PREFIX: &str = "/caches/{cache}";
const ALL_PROJECTS_ROUTE_PREFIXES: &[&str] = &[
    "/dashboard",
    "/search",
    "/board",
    "/metrics/catalog",
    "/metrics/query",
    "/metrics/events",
];

/// API keys that belong to a project or a cache have no user. These keys can call only the routes below. List entries record each route as an HTTP method and a route path without the `/api/v1` prefix.
const ALLOWED_ROUTES: &[(Method, &str)] = &[
    (Method::GET, "/projects/{project}"),
    (Method::GET, "/tasks/{project}/{task}"),
    (Method::GET, "/tasks/{project}/{task}/evaluations"),
    (Method::POST, "/tasks/{project}/{task}/evaluate"),
    (Method::GET, "/evals/{evaluation}"),
    (Method::POST, "/evals/{evaluation}"),
    (Method::GET, "/evals/{evaluation}/builds"),
    (Method::GET, "/evals/{evaluation}/messages"),
    (Method::GET, "/builds/{build}"),
    (Method::POST, "/builds/{build}/abort"),
    (Method::GET, "/builds/{build}/log"),
    (Method::GET, "/builds/{build}/log/chunks"),
    (Method::GET, "/builds/{build}/log/chunk/{index}"),
    (Method::GET, "/builds/{build}/log/lines"),
    (Method::GET, "/builds/{build}/log/search"),
    (Method::GET, "/caches/{cache}"),
    (Method::POST, "/caches/{cache}/nars"),
    (Method::PUT, "/caches/{cache}/nars/{hash}/chunk"),
    (Method::POST, "/caches/{cache}/nars/{hash}/finalize"),
];

fn api_route(matched_path: &str) -> &str {
    matched_path.strip_prefix("/api/v1").unwrap_or(matched_path)
}

fn is_under(route: &str, prefix: &str) -> bool {
    route
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub(crate) fn api_key_cache_scope_allows_route(matched_path: &str) -> Result<(), AccessRefusal> {
    let route = api_route(matched_path);
    if is_under(route, CACHE_KEY_PREFIX) || CACHE_KEY_ROUTES.contains(&route) {
        Ok(())
    } else {
        Err(AccessRefusal::CacheOnlyKeyOnProject)
    }
}

pub(crate) fn reject_api_key_for_route_reading_all_projects(
    matched_path: &str,
) -> Result<(), AccessRefusal> {
    let route = api_route(matched_path);
    if ALL_PROJECTS_ROUTE_PREFIXES
        .iter()
        .any(|prefix| is_under(route, prefix))
    {
        Err(AccessRefusal::KeyLimitedToProjectsOnAllProjectsEndpoint)
    } else {
        Ok(())
    }
}

pub(crate) fn refuse_project_or_cache_key_on_disallowed_route(
    method: &Method,
    matched_path: &str,
) -> Result<(), AccessRefusal> {
    let route = api_route(matched_path);
    if ALLOWED_ROUTES
        .iter()
        .any(|(allowed_method, allowed_route)| allowed_method == method && *allowed_route == route)
    {
        Ok(())
    } else {
        Err(AccessRefusal::KeyHasNoUser)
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
    if key.project_or_cache_key_id.is_some() {
        refuse_project_or_cache_key_on_disallowed_route(
            &parts.method,
            matched_path.ok_or(AccessRefusal::KeyHasNoUser)?,
        )?;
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
            "/api/v1/board/jobs/{id}/abort",
            "/api/v1/metrics/catalog",
            "/api/v1/metrics/query",
            "/api/v1/metrics/events",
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
    fn a_key_without_user_reaches_only_allowed_routes() {
        for (method, path) in [
            (Method::GET, "/api/v1/projects/{project}"),
            (Method::POST, "/api/v1/tasks/{project}/{task}/evaluate"),
            (Method::PUT, "/api/v1/caches/{cache}/nars/{hash}/chunk"),
        ] {
            assert!(
                refuse_project_or_cache_key_on_disallowed_route(&method, path).is_ok(),
                "{method} {path}"
            );
        }
        for (method, path) in [
            (Method::DELETE, "/api/v1/projects/{project}"),
            (Method::GET, "/api/v1/user"),
            (Method::GET, "/api/v1/projects"),
            (Method::PATCH, "/api/v1/caches/{cache}"),
        ] {
            assert!(
                matches!(
                    refuse_project_or_cache_key_on_disallowed_route(&method, path),
                    Err(AccessRefusal::KeyHasNoUser)
                ),
                "{method} {path}"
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
            "/api/v1/user/search",
            "/api/v1/boards",
        ] {
            assert!(
                reject_api_key_for_route_reading_all_projects(path).is_ok(),
                "{path}"
            );
        }
    }
}
