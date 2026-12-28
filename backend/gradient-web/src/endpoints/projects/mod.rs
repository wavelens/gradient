/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod api_keys;
pub(crate) mod gradient_task_sync;
pub mod management;
pub mod nix_channels;
pub(crate) mod project_creation;
pub mod project_git_https_credentials;
pub mod project_git_repositories;
pub mod project_git_ssh_host_keys;
pub mod project_ssh_keys;
pub mod published_channels;
pub mod readiness;
pub(crate) mod refusal;
pub mod secrets;
pub mod settings;
pub mod ssh;
pub(crate) mod task_parser;
pub mod workers;

pub use self::management::{
    MakeProjectRequest, PatchProjectRequest, ProjectResponse, ProjectSummary, delete_project, get,
    get_project, get_project_name_available, get_public_projects, patch_project, put,
};
pub use self::settings::{
    CacheSubscriptionItem, SubscribeCacheRequest, delete_project_public,
    delete_project_subscribe_cache, get_project_subscribe, post_project_public,
    post_project_subscribe_cache,
};
pub use self::ssh::{get_project_ssh, post_project_ssh};
pub use self::workers::{
    PatchWorkerRequest, ProjectWorkerEntry, RegisterWorkerRequest, WorkerLiveInfo,
    WorkerTestResponse, delete_project_worker, get_project_worker_metrics, get_project_workers,
    patch_project_worker, post_project_worker, post_project_worker_test,
};
