/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::config::{ConfigKey, read_login_config_file, saved_login_for_shell_completion};
use clap_complete::CompletionCandidate;
use connector::Client;
use std::ffi::OsStr;
use std::future::Future;
use std::time::Duration;

const COMPLETION_TIMEOUT: Duration = Duration::from_secs(2);

pub fn complete_projects(current: &OsStr) -> Vec<CompletionCandidate> {
    run(current, |client, prefix| async move {
        project_names(&client, &prefix).await
    })
}

pub fn complete_accounts(current: &OsStr) -> Vec<CompletionCandidate> {
    let prefix = current.to_string_lossy();
    read_login_config_file()
        .unwrap_or_default()
        .accounts
        .into_keys()
        .filter(|name| name.starts_with(prefix.as_ref()))
        .map(CompletionCandidate::new)
        .collect()
}

pub fn complete_tasks(current: &OsStr) -> Vec<CompletionCandidate> {
    run(current, |client, prefix| async move {
        let Some(project) = selected_project() else {
            return Vec::new();
        };
        task_names(&client, &project, &prefix).await
    })
}

pub fn complete_workers(current: &OsStr) -> Vec<CompletionCandidate> {
    run(current, |client, prefix| async move {
        let Some(project) = selected_project() else {
            return Vec::new();
        };
        worker_ids(&client, &project, &prefix).await
    })
}

pub fn complete_caches(current: &OsStr) -> Vec<CompletionCandidate> {
    run(current, |client, prefix| async move {
        cache_names(&client, &prefix).await
    })
}

pub fn complete_subscribed_caches(current: &OsStr) -> Vec<CompletionCandidate> {
    run(current, |client, prefix| async move {
        let Some(project) = selected_project() else {
            return Vec::new();
        };
        subscribed_cache_names(&client, &project, &prefix).await
    })
}

pub fn complete_project_users(current: &OsStr) -> Vec<CompletionCandidate> {
    run(current, |client, prefix| async move {
        let Some(project) = selected_project() else {
            return Vec::new();
        };
        project_user_names(&client, &project, &prefix).await
    })
}

pub fn project_channel_names(current: &OsStr) -> Vec<CompletionCandidate> {
    run(current, |client, prefix| async move {
        let Some(project) = selected_project() else {
            return Vec::new();
        };
        match client.projects().list_project_nix_channels(&project).await {
            Ok(channels) => matching(channels.into_iter().map(|c| c.name), &prefix),
            Err(_) => Vec::new(),
        }
    })
}

pub fn project_task_repo_urls(current: &OsStr) -> Vec<CompletionCandidate> {
    run(current, |client, prefix| async move {
        let Some(project) = selected_project() else {
            return Vec::new();
        };
        match client
            .projects()
            .list_project_task_repositories(&project)
            .await
        {
            Ok(entries) => matching(entries.into_iter().map(|e| e.repository), &prefix),
            Err(_) => Vec::new(),
        }
    })
}

async fn project_names(client: &Client, prefix: &str) -> Vec<String> {
    match client.projects().list().await {
        Ok(res) => matching(res.items.into_iter().map(|i| i.name), prefix),
        Err(_) => Vec::new(),
    }
}

async fn task_names(client: &Client, project: &str, prefix: &str) -> Vec<String> {
    match client.tasks().list(project).await {
        Ok(res) => matching(res.items.into_iter().map(|i| i.name), prefix),
        Err(_) => Vec::new(),
    }
}

async fn worker_ids(client: &Client, project: &str, prefix: &str) -> Vec<String> {
    match client.workers().list(project).await {
        Ok(workers) => matching(workers.into_iter().map(|w| w.worker_id), prefix),
        Err(_) => Vec::new(),
    }
}

async fn cache_names(client: &Client, prefix: &str) -> Vec<String> {
    match client.caches().list().await {
        Ok(res) => matching(res.items.into_iter().map(|c| c.name), prefix),
        Err(_) => Vec::new(),
    }
}

async fn subscribed_cache_names(client: &Client, project: &str, prefix: &str) -> Vec<String> {
    match client.projects().subscriptions(project).await {
        Ok(caches) => matching(caches.into_iter().map(|c| c.name), prefix),
        Err(_) => Vec::new(),
    }
}

async fn project_user_names(client: &Client, project: &str, prefix: &str) -> Vec<String> {
    match client.projects().users(project).await {
        Ok(users) => matching(users.into_iter().map(|u| u.name), prefix),
        Err(_) => Vec::new(),
    }
}

fn matching(values: impl Iterator<Item = String>, prefix: &str) -> Vec<String> {
    values.filter(|v| v.starts_with(prefix)).collect()
}

fn selected_project() -> Option<String> {
    saved_login_for_shell_completion().get(ConfigKey::SelectedProject)
}

fn client_quiet() -> Option<Client> {
    let login = saved_login_for_shell_completion();
    let mut builder = Client::builder()
        .base_url(login.server()?)
        .timeout(COMPLETION_TIMEOUT);
    if let Some(token) = login.token() {
        builder = builder.token(token);
    }
    builder.build().ok()
}

fn run<F, Fut>(current: &OsStr, core: F) -> Vec<CompletionCandidate>
where
    F: FnOnce(Client, String) -> Fut,
    Fut: Future<Output = Vec<String>>,
{
    let Some(prefix) = current.to_str().map(str::to_owned) else {
        return Vec::new();
    };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Vec::new();
    };
    rt.block_on(async move {
        let Some(client) = client_quiet() else {
            return Vec::new();
        };
        tokio::time::timeout(COMPLETION_TIMEOUT, core(client, prefix))
            .await
            .unwrap_or_default()
    })
    .into_iter()
    .map(CompletionCandidate::new)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use connector::Client;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(base_url: &str) -> Client {
        Client::builder()
            .base_url(base_url)
            .token("test-token")
            .build()
            .unwrap()
    }

    async fn mount_json(server: &MockServer, endpoint: &str, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn cache_names_returns_names_and_respects_prefix() {
        let server = MockServer::start().await;
        mount_json(
            &server,
            "/api/v1/caches",
            serde_json::json!({
                "error": false,
                "message": {
                    "items": [
                        {"id": "00000000-0000-0000-0000-000000000001", "name": "alpha", "display_name": "alpha",
                         "description": "", "active": true, "priority": 50,
                         "max_storage_gb": 0, "public_key": "", "public": false,
                         "pull_through": false, "created_by": "00000000-0000-0000-0000-000000000002",
                         "created_at": "2026-05-21T08:53:21", "managed": true},
                        {"id": "00000000-0000-0000-0000-000000000003", "name": "beta", "display_name": "beta",
                         "description": "", "active": true, "priority": 50,
                         "max_storage_gb": 0, "public_key": "", "public": false,
                         "pull_through": false, "created_by": "00000000-0000-0000-0000-000000000002",
                         "created_at": "2026-05-21T08:53:21", "managed": true},
                        {"id": "00000000-0000-0000-0000-000000000004", "name": "alfa", "display_name": "alfa",
                         "description": "", "active": true, "priority": 50,
                         "max_storage_gb": 0, "public_key": "", "public": false,
                         "pull_through": false, "created_by": "00000000-0000-0000-0000-000000000002",
                         "created_at": "2026-05-21T08:53:21", "managed": true}
                    ],
                    "total": 3, "page": 1, "per_page": 50
                }
            }),
        )
        .await;
        let client = client(&server.uri());

        let all = cache_names(&client, "").await;
        assert_eq!(all, vec!["alpha", "beta", "alfa"]);

        let filtered = cache_names(&client, "al").await;
        assert_eq!(filtered, vec!["alpha", "alfa"]);
    }

    #[tokio::test]
    async fn project_names_reads_paginated_items() {
        let server = MockServer::start().await;
        mount_json(
            &server,
            "/api/v1/projects",
            serde_json::json!({
                "error": false,
                "message": {
                    "items": [
                        {"id": "00000000-0000-0000-0000-000000000005", "name": "acme", "display_name": "acme",
                         "description": "", "allow_exec_in_build_requests": false, "enable_nix_channels": false, "hide_build_requests": false, "managed": true,
                         "public": false, "running_evaluations": 0, "waiting_evaluations": 0, "permissions": [],
                         "created_by": "00000000-0000-0000-0000-000000000006", "created_at": "2026-05-21T08:53:21"},
                        {"id": "00000000-0000-0000-0000-000000000007", "name": "acorn", "display_name": "acorn",
                         "description": "", "allow_exec_in_build_requests": false, "enable_nix_channels": false, "hide_build_requests": false, "managed": true,
                         "public": false, "running_evaluations": 0, "waiting_evaluations": 0, "permissions": [],
                         "created_by": "00000000-0000-0000-0000-000000000006", "created_at": "2026-05-21T08:53:21"}
                    ],
                    "total": 2, "page": 1, "per_page": 50
                }
            }),
        )
        .await;
        let client = client(&server.uri());

        assert_eq!(project_names(&client, "ac").await, vec!["acme", "acorn"]);
        assert_eq!(project_names(&client, "aco").await, vec!["acorn"]);
    }

    #[tokio::test]
    async fn task_names_uses_selected_project() {
        let server = MockServer::start().await;
        mount_json(
            &server,
            "/api/v1/tasks/acme",
            serde_json::json!({
                "error": false,
                "message": {
                    "items": [{
                        "id": "00000000-0000-0000-0000-000000000008", "name": "web", "display_name": "web",
                        "description": "", "active": true, "can_edit": true,
                        "can_trigger": true, "permissions": ["editTask", "triggerEvaluation"], "concurrency": "skip",
                        "created_at": "2026-05-21T08:53:21", "created_by": "00000000-0000-0000-0000-000000000009",
                        "force_evaluation": false, "keep_evaluations": 0, "managed": true,
                        "project": "00000000-0000-0000-0000-000000000010", "repository": "https://example.com/repo.git",
                        "retry_failed_builds": false, "sign_outputs": true, "multi_node_evaluation": false, "exec_enabled": false, "only_evaluate": false, "restrict_evaluation_fetches": false, "extra_allowed_uri_prefixes": [], "branches": [],
                        "wait_for_workers": false, "wildcard": "*", "recent_evaluations": []
                    }],
                    "total": 1, "page": 1, "per_page": 50
                }
            }),
        )
        .await;
        let client = client(&server.uri());

        assert_eq!(task_names(&client, "acme", "").await, vec!["web"]);
    }

    #[tokio::test]
    async fn worker_ids_returns_ids() {
        let server = MockServer::start().await;
        mount_json(
            &server,
            "/api/v1/projects/acme/workers",
            serde_json::json!({
                "error": false,
                "message": [
                    {
                        "worker_id": "builder-1", "display_name": "Builder One",
                        "registered_at": "2026-11-09T00:00:00", "active": true, "connected": true,
                        "gradient_ci": false, "url": null,
                        "created_by": null, "enable_network": true, "enable_secrets": true,
                        "enable_exec": false, "enable_eval": true,
                        "enable_build": true, "live": null,
                        "can_manage_workers": false, "max_added_workers": 50,
                        "requested_by_admin": false
                    }
                ]
            }),
        )
        .await;
        let client = client(&server.uri());

        assert_eq!(
            worker_ids(&client, "acme", "build").await,
            vec!["builder-1"]
        );
        assert!(worker_ids(&client, "acme", "zzz").await.is_empty());
    }

    #[tokio::test]
    async fn errors_yield_no_candidates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/caches"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let client = client(&server.uri());

        assert!(cache_names(&client, "").await.is_empty());
    }
}
