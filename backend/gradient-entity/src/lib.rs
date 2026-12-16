/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod ids;
pub mod store_path;
pub mod store_path_mapping;
pub mod transition;

pub use store_path::{
    NIX32_ALPHABET, OriginalStorePath, STORE_DIR, StoreHash, StorePath, StorePathError,
};
#[cfg(feature = "testing")]
pub use store_path_mapping::{
    EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping, UnresolvableProjectMapping,
};
pub use store_path_mapping::{
    IdentityMapping, MappingContext, MappingError, StorePathMapper, StorePathMapping,
};

pub mod admin_task;
pub mod api;
pub mod api_key_project_cache_permission;
pub mod audit_log;
pub mod build;
pub mod build_attempt;
pub mod build_job;
pub mod build_log_chunk;
pub mod build_product;
pub mod build_request_blob;
pub mod cache;
pub mod cache_access;
pub mod cache_invitation;
pub mod cache_metric;
pub mod cache_role;
pub mod cache_subscription_request;
pub mod cache_upstream;
pub mod cache_user;
pub mod cached_path;
pub mod cached_path_signature;
pub mod channel_trigger_version;
pub mod channel_update;
pub mod cli_device_authorization;
pub mod commit;
pub mod debug_info;
pub mod derivation;
pub mod derivation_build;
pub mod derivation_dependency;
pub mod derivation_feature;
pub mod derivation_input_source;
pub mod derivation_metric;
pub mod derivation_output;
pub mod entry_point;
pub mod entry_point_dep_count;
pub mod entry_point_message;
pub mod eval_cache_store;
pub mod eval_cost_report;
pub mod eval_set_cost;
pub mod eval_shard;
pub mod eval_split;
pub mod eval_subtree_cost;
pub mod evaluation;
pub mod evaluation_attr_cost;
pub mod evaluation_channel_pin;
pub mod evaluation_flake_input_override;
pub mod evaluation_hold;
pub mod evaluation_input_update;
pub mod evaluation_message;
pub mod evaluation_metric;
pub mod feature;
pub mod flake_output_node;
pub mod fleet_pass_run;
pub mod fleet_settings;
pub mod fork_pull_request_approval;
pub mod git_host_connection;
pub mod git_host_connection_repository_grant;
pub mod incoming_webhook_delivery;
pub mod notice;
pub mod open_pr_state;
pub mod pending_delivery;
pub mod project;
pub mod project_access;
pub mod project_cache;
pub mod project_git_https_credential;
pub mod project_invitation;
pub mod project_nix_channel;
pub mod project_secret;
pub mod project_ssh_host_key;
pub mod project_user;
pub mod pull_request_summary;
pub mod retired_cache_signing_key;
pub mod role;
pub mod server;
pub mod session;
pub mod storage_migration;
pub mod store_path_content_producer;
pub mod task;
pub mod task_action;
pub mod task_action_delivery;
pub mod task_commit_status_post_attempt;
pub mod task_flake_input_override;
pub mod task_flake_input_source;
pub mod task_trigger;
pub mod team;
pub mod team_cache;
pub mod team_cache_request;
pub mod team_invitation;
pub mod team_project;
pub mod team_project_request;
pub mod team_user;
pub mod team_worker;
pub mod upload_session;
pub mod upstream_metric;
pub mod upstream_narinfo;
pub mod user;
pub mod user_cache_star;
pub mod user_identity;
pub mod user_project_star;
pub mod user_ssh_key;
pub mod user_task_star;
pub mod worker_registration;

pub mod cluster_attempt;
pub mod cluster_job;
pub mod cluster_member;
pub mod dispatched_job;
pub mod dispatched_job_phase;
pub mod drained_worker;
pub mod exec_job;
pub mod exec_job_attempt;
pub mod exec_job_continuation;
pub mod exec_job_metric;
pub mod exec_job_output;
pub mod exec_job_phase;
pub mod exec_job_pull_request;
pub mod exec_job_token;
pub mod metric_rollup;
pub mod nar_awaiting_store_path;
pub mod phase_event;
pub mod server_instance;
pub mod webhook;
pub mod webhook_delivery;
pub mod worker_connection;
pub mod worker_sample;
pub mod yearly_build_resource_record;
pub mod yearly_instance_recap_snapshot;
