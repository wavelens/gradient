/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod access;
pub mod actions;
pub mod advisory_locks;
pub mod api_keys;
pub mod attribute_build_learning;
pub mod audit_log;
pub mod build_jobs;
pub mod build_log_chunks;
pub mod build_products;
pub mod build_request_blobs;
pub mod build_request_task;
pub mod cache_paths;
pub mod cache_subscription_requests;
pub mod cached_paths;
pub mod caches;
pub mod channel_trigger_versions;
pub mod channel_updates;
pub mod chunked;
pub mod chunked_upload_queries;
pub mod cli_device_authorizations;
pub mod commits;
pub mod connection;
pub mod context;
pub mod cross_instance_worker_commands;
pub mod dashboard;
pub mod default_task_triggers;
pub mod deliveries;
pub mod derivation_builds;
pub mod derivation_dependencies;
pub mod derivation_outputs;
pub mod derivation_texts;
pub mod derivations;
pub mod entry_points;
pub mod error;
pub mod eval_cache;
pub mod eval_costs;
pub mod eval_reports;
pub mod eval_shards;
pub mod evaluation_channel_pins;
pub mod evaluation_hold_queries;
pub mod evaluations;
pub mod exec_app_comments;
pub mod exec_jobs;
pub mod flake_input_overrides;
pub mod flake_input_sources;
pub mod flake_output_nodes;
pub mod fleet_pass;
pub mod fork_pull_request_approvals;
pub mod get_or_insert;
pub mod git_host_connection_repository_grants;
pub mod git_host_connections;
pub mod graph;
pub mod incoming_deliveries;
pub mod instance_event_batches;
pub mod invitations;
pub mod isolated_worker;
pub mod lookup;
pub mod lookup_batching;
pub mod maintenance;
pub mod memberships;
pub mod metrics;
pub mod notices;
pub mod notifications;
pub mod open_multipart_upload_queries;
pub mod planner_statistics;
pub mod pool;
pub mod product_releases;
pub mod products;
pub mod project_git_https_credentials;
pub mod project_git_repository;
pub mod project_nix_channels;
pub mod project_secrets;
pub mod project_ssh_host_keys;
pub mod projects;
pub mod proxy_added_workers;
pub mod pull_request_summaries;
pub mod reserved_names;
pub mod roles;
pub mod rows;
#[cfg(feature = "sbom-reader")]
pub mod sbom;
pub mod scheduling;
pub mod server_instance;
pub mod sessions;
pub mod sql;
pub mod ssh_keys;
pub mod state_file_lock;
pub mod state_file_takeover;
pub mod status;
pub mod store_path_content_variant_reader_choice;
pub mod store_path_content_variant_trust;
pub mod task_board;
pub mod tasks;
pub mod teams;
pub mod triggers;
pub mod unapproved_fork_store_paths;
pub mod upload_reference_check;
pub mod upload_sessions;
pub mod user_identities;
pub mod users;
pub mod webhooks;
pub mod worker_connection;
pub mod worker_names;
pub mod worker_registrations;
pub mod yearly_instance_summary;

#[cfg(test)]
pub(crate) mod test_ctx;

pub use self::chunked::{IN_CHUNK_SIZE, fetch_in_chunks, for_each_chunk};
pub use self::context::{
    AlreadyStoredPushCacheQueryStorePathHashesByProject, DbContext, DbMemory,
    DependencyOutputPublishRequests, DependencyOutputSigningRequest, HeldEvaluations, Hold,
    ProbeRequests, StepIsolation, Wakeups,
};
pub use self::error::{
    MissingRow, database_error_kind_text_and_sqlstate_for_warning_log,
    is_retryable_connection_failure,
};
pub use self::graph::walks::HasOpenTransaction;
pub use self::pool::{CacheDb, WebDb, WorkerDb};
