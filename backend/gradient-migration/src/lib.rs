/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::disallowed_methods,
    reason = "migrations are not independently executable"
)]

pub use sea_orm_migration::prelude::*;

mod m20270113_000000_baseline;
mod m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently;
mod m20270115_000000_add_waiting_input_and_cached_path_size_indexes_concurrently;
mod m20270116_000000_fill_project_and_worker_credential_of_old_derivation_metrics;
mod m20270117_000000_set_derivation_fillfactor_and_drop_unused_phase_event_subject_index_concurrently;
mod m20270118_000000_drop_build_attempt_build_job_foreign_key_and_index_concurrently;
mod m20270119_000000_add_exec_job_waits_for_entry_points;
mod m20270120_000000_keep_derivation_metric_rows_after_derivation_deletion;
mod m20270121_000000_move_open_pr_git_host_connection_to_task;
mod m20270122_000000_add_evaluation_base_repository_and_commit_hash;
mod m20270123_000000_add_never_copy_to_cache_and_upstream_narinfo;
mod m20270124_000000_add_project_nix_channels;
mod m20270125_000000_add_evaluation_flake_branch_head_and_channel_pin;
mod m20270126_000000_create_channel_trigger_version;
mod m20270127_000000_add_task_kind_and_channel_branch;
mod m20270128_000000_create_channel_update_and_queue_trigger;
mod m20270129_000000_add_server_instance_and_worker_connection;
mod m20270130_000000_deduplicate_open_worker_connection_and_add_unique_index_concurrently;
mod m20270131_000000_create_fleet_pass_run;
mod m20270201_000000_add_pending_delivery_claimed_by_and_notify_trigger;
mod m20270202_000000_create_fleet_settings;
mod m20270203_000000_create_instance_event_batch;
mod m20270204_000000_create_evaluation_hold;
mod m20270205_000000_add_stop_request_reauthorization_request_create_worker_drain;
mod m20270206_000000_add_live_state_to_worker_connection;
mod m20270207_000000_create_chunked_uploads;
mod m20270208_000000_create_multipart_upload;
mod m20270209_000000_add_different_key_fingerprint_to_project_ssh_host_key;
mod m20270210_000000_create_notice;
mod m20270211_000000_add_nar_awaiting_store_path;
mod m20270212_000000_add_cached_path_server_computed_store_path;
mod m20270213_000000_add_git_host_connection_auto_add_project_id;
mod m20270214_000000_add_build_job_saved_status;
mod m20270215_000000_add_git_host_connection_auto_add_task_defaults;
mod m20270216_000000_add_signature_signing_recheck_queue;
mod m20270217_000000_add_task_trigger_rate_limit_reset_at;
mod m20270218_000000_add_cache_upstream_want_mass_query;
mod m20270219_000000_add_outputs_reported_at_to_build_attempt;
mod m20270220_000000_add_last_unblocked_parent_id_to_derivation_build;
mod m20270221_000000_add_cpu_ram_phases_to_derivation_metric;
mod m20270222_000000_add_transient_failed_updated_at_index_to_derivation_build;
mod m20270223_000000_add_not_probed_derivation_index_to_derivation_build;
mod m20270224_000000_add_git_host_connection_allowed_repository_hosts;
mod m20270225_000000_add_sign_outputs_to_task;
mod m20270226_000000_add_exec_job_abort_after_phase;
mod m20270227_000000_add_full_cache_to_build_failure_index;
mod m20270228_000000_add_api_key_permissions_ssh_keys_and_evaluation_start_key;
mod m20270228_000001_add_evaluation_aborted_by_api_key;
mod m20270301_000000_add_run_exec_job_permission_to_trigger_evaluation_roles_and_api_keys;
mod m20270302_000000_rename_derivation_input_names;
mod m20270303_000000_store_path_closure;
mod m20270304_000000_add_gitlab_pipeline_id_to_evaluation;
mod m20270305_000000_add_git_host_connection_oauth2_sign_in;
mod m20270306_000000_add_dispatched_job_index_to_derivation_metric;
mod m20270307_000000_count_incomplete_runtime_shared_builds;
mod m20270308_000000_add_wanted_finished_build_missing_runtime_store_path_index_to_derivation_build;
mod m20270309_000000_nix_add_host_name_and_state_file_hash;
mod m20270310_000000_nix_add_event_owner_id_to_pending_delivery;
mod m20270311_000000_nix_add_report_indexes_to_dispatched_job_and_phase_event;
mod m20270312_000000_worker_limit_phase_name_length;
mod m20270313_000000_git_hosts_add_taken_address_remove_url_logins;
mod m20270314_000000_git_hosts_add_skipped_tasks_to_webhook_delivery;
mod m20270315_000000_git_hosts_add_evaluation_excluded_from_task_status;
mod m20270316_000000_git_hosts_add_token_refresh_and_webhook_test_times;
mod m20270317_000000_git_hosts_add_automatic_start_count;
mod m20270318_000000_git_hosts_add_base_branch_and_drop_open_pr_state;
mod m20270319_000000_git_hosts_add_git_credential_hosts_to_project;
mod m20270320_000000_git_hosts_add_pending_approval_and_installer_github_user_id;
mod m20270321_000000_git_hosts_add_first_failed_at_to_pending_delivery;
mod m20270322_000000_git_hosts_add_and_fill_evaluation_is_from_fork_pull_request;
mod m20270323_000000_storage_create_nar_storage_id;
mod m20270324_000000_storage_add_signing_allowed_at;
mod m20270325_000000_storage_create_unapproved_fork_store_paths;
mod m20270326_000000_storage_add_storage_limit_user;
mod m20270327_000000_storage_create_cache_subscription_request_mail_time;
mod m20270328_000000_storage_one_open_attempt_per_job;
mod m20270329_000000_accounts_add_team_roles_to_access_views;
mod m20270329_000001_accounts_created_by_null_on_user_delete;
mod m20270329_000002_accounts_add_created_by_to_api_and_ssh_keys;
mod m20270329_000003_accounts_drop_team_source_rewrite_trigger;
mod m20270329_000004_accounts_add_use_secrets_to_full_roles_and_api_keys;
mod m20270329_000005_accounts_add_is_expiry_fixed_to_session;
mod m20270329_000006_accounts_add_pending_email_and_password_reset_to_user;
mod m20270329_000007_accounts_add_failed_undelivered_index_to_pending_delivery;
mod m20270329_000008_accounts_add_can_use_superuser_to_session_and_cli_device_authorization;
mod m20270329_000009_accounts_reserve_old_project_and_cache_names;
mod m20270402_000000_jobs_and_workers_add_attempts_before_run;
mod m20270403_000000_protocol_message_duplicate_index;
mod m20270404_000000_graph_end_missing_runtime_deps_recount_on_reference_cycles;
mod m20270404_000001_graph_add_evaluation_abort_pending;
mod m20270404_000002_graph_add_save_tries_to_exec_job_continuation;
mod m20270404_000003_create_first_key_hash;
mod m20270405_000000_web_data_create_metric_aggregation_end_time;
mod m20270406_000000_isolated_projects_create_worker_project;
mod m20270407_000000_add_exec_job_attempt_to_build_log_chunk;
mod m20270407_000001_dispatched_job_add_keep_vm_running_send_requested_at;
mod m20270407_000002_server_instance_add_shared_database_settings;
mod m20270407_000003_cluster_job_add_creator_server_instance;
mod m20270408_000000_create_nar_extra_hash_and_nar_file_hash;
mod m20270409_000000_rename_phase_build_series_to_compute;
mod m20270410_000000_chunked_uploads_add_chunk_offsets_and_delete_uploads;
mod m20270411_000000_create_proxy_added_workers;
mod m20270412_000000_create_project_git_repository;
mod m20270413_000000_create_attribute_build_learning;
mod m20270414_000000_add_skip_path_rules_to_task;
mod m20270415_000000_replace_skip_rules_with_path_wildcards;
mod m20270416_000000_create_eval_task_cost;
mod m20270417_000000_create_derivation_text_tables;
mod m20270418_000000_disable_vacuum_truncate_on_churn_tables;
mod m20270420_000000_create_sbom_facts;
mod m20270420_000001_create_products_and_releases;
mod m20270420_000002_grant_edit_products;
mod m20270420_000003_task_and_project_add_deleting_server_instance;
mod m20270421_000000_add_worker_count_to_eval_split;
mod m20270422_000000_add_compile_cache_columns;
mod m20270422_000001_create_exec_job_comment_and_exec_app_comment;
mod m20270423_000000_create_task_attribute_missed_failures;
mod m20270424_000000_recompute_missing_runtime_deps_for_path_array;
mod m20270425_000000_make_git_credential_hosts_nullable;
pub mod sql_on_one_connection;

pub struct UpgradeFloor {
    pub release: &'static str,
    pub last_migration: &'static str,
    pub storage_migrations: &'static [&'static str],
}

pub const UPGRADE_FLOOR: UpgradeFloor = UpgradeFloor {
    release: "v2.1.0",
    last_migration: "m20270112_000000_add_derivation_build_pending_missing_runtime_deps_recheck",
    storage_migrations: &[
        "m20261019_000000_eval_cache_per_cache",
        "m20261025_000000_eval_cache_segments",
        "m20261230_000000_delete_eval_cache_segments_modified_before_project_column",
    ],
};

const BASELINE_MIGRATION_SQL: &str = include_str!("m20270113_000000_baseline.sql");

/// The function SQL is the text that the latest migration left after it created or replaced the function. Tests compare it to SQL built in Rust.
pub fn function_sql(name: &str) -> &'static str {
    [
        m20270307_000000_count_incomplete_runtime_shared_builds::EVALUATION_SHARED_BUILD_COUNTS_SQL,
        m20270303_000000_store_path_closure::ADJUST_UNRECORDED_INPUT_COUNTS_SQL,
        m20270302_000000_rename_derivation_input_names::ADJUST_UNRECORDED_INPUT_COUNTS_SQL,
        m20270404_000000_graph_end_missing_runtime_deps_recount_on_reference_cycles::RECOMPUTE_MISSING_RUNTIME_DEPS_SQL,
        m20270303_000000_store_path_closure::RECOMPUTE_MISSING_RUNTIME_DEPS_SQL,
        m20270123_000000_add_never_copy_to_cache_and_upstream_narinfo::RIPPLE_MISSING_RUNTIME_DEPS_SQL,
        BASELINE_MIGRATION_SQL,
    ]
    .into_iter()
    .find_map(|sql| find_function_statement(sql, name))
    .expect("the function in a migration")
}

fn find_function_statement(sql: &'static str, name: &str) -> Option<&'static str> {
    let start = [
        format!("CREATE OR REPLACE FUNCTION public.{name}("),
        format!("CREATE FUNCTION public.{name}("),
    ]
    .iter()
    .find_map(|marker| sql.find(marker.as_str()))?;
    let end = start + sql[start..].find("$$;").expect("the function end") + 3;
    Some(&sql[start..end])
}

pub fn index_sql(name: &str) -> String {
    use m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently as indexes;
    let (name, definition) = indexes::INDEXES
        .iter()
        .chain(
            m20270115_000000_add_waiting_input_and_cached_path_size_indexes_concurrently::INDEXES
                .iter(),
        )
        .chain(std::iter::once(
            &m20270308_000000_add_wanted_finished_build_missing_runtime_store_path_index_to_derivation_build::INDEX,
        ))
        .find(|(index, _)| *index == name)
        .expect("the index in a migration");
    indexes::create_index_sql(name, definition)
}

pub const FILL_PROJECT_AND_WORKER_CREDENTIAL_OF_OLD_DERIVATION_METRICS_SQL: &str =
    m20270116_000000_fill_project_and_worker_credential_of_old_derivation_metrics::FILL_SQL;

pub const COPY_DERIVATION_TRAITS_TO_OLD_DERIVATION_METRICS_SQL: &str =
    m20270120_000000_keep_derivation_metric_rows_after_derivation_deletion::COPY_SQL;

pub const COPY_OPEN_PR_CONNECTION_TO_TASKS_SQL: &str =
    m20270121_000000_move_open_pr_git_host_connection_to_task::MOVE_SQL;

pub use m20270303_000000_store_path_closure::{
    FILL_REFERENCES_FROM_STORED_REFERENCES_SQL, INSERT_MISSING_PATH_CLOSURE_ROWS_SQL,
    RECOUNT_PATH_CLOSURE_COMPLETENESS_SQL,
};

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20270113_000000_baseline::Migration),
            Box::new(
                m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::Migration,
            ),
            Box::new(
                m20270115_000000_add_waiting_input_and_cached_path_size_indexes_concurrently::Migration,
            ),
            Box::new(
                m20270116_000000_fill_project_and_worker_credential_of_old_derivation_metrics::Migration,
            ),
            Box::new(
                m20270117_000000_set_derivation_fillfactor_and_drop_unused_phase_event_subject_index_concurrently::Migration,
            ),
            Box::new(
                m20270118_000000_drop_build_attempt_build_job_foreign_key_and_index_concurrently::Migration,
            ),
            Box::new(m20270119_000000_add_exec_job_waits_for_entry_points::Migration),
            Box::new(m20270120_000000_keep_derivation_metric_rows_after_derivation_deletion::Migration),
            Box::new(m20270121_000000_move_open_pr_git_host_connection_to_task::Migration),
            Box::new(m20270122_000000_add_evaluation_base_repository_and_commit_hash::Migration),
            Box::new(m20270123_000000_add_never_copy_to_cache_and_upstream_narinfo::Migration),
            Box::new(m20270124_000000_add_project_nix_channels::Migration),
            Box::new(m20270125_000000_add_evaluation_flake_branch_head_and_channel_pin::Migration),
            Box::new(m20270126_000000_create_channel_trigger_version::Migration),
            Box::new(m20270127_000000_add_task_kind_and_channel_branch::Migration),
            Box::new(m20270128_000000_create_channel_update_and_queue_trigger::Migration),
            Box::new(m20270129_000000_add_server_instance_and_worker_connection::Migration),
            Box::new(
                m20270130_000000_deduplicate_open_worker_connection_and_add_unique_index_concurrently::Migration,
            ),
            Box::new(m20270131_000000_create_fleet_pass_run::Migration),
            Box::new(m20270201_000000_add_pending_delivery_claimed_by_and_notify_trigger::Migration),
            Box::new(m20270202_000000_create_fleet_settings::Migration),
            Box::new(m20270203_000000_create_instance_event_batch::Migration),
            Box::new(m20270204_000000_create_evaluation_hold::Migration),
            Box::new(m20270205_000000_add_stop_request_reauthorization_request_create_worker_drain::Migration),
            Box::new(m20270206_000000_add_live_state_to_worker_connection::Migration),
            Box::new(m20270207_000000_create_chunked_uploads::Migration),
            Box::new(m20270208_000000_create_multipart_upload::Migration),
            Box::new(m20270209_000000_add_different_key_fingerprint_to_project_ssh_host_key::Migration),
            Box::new(m20270210_000000_create_notice::Migration),
            Box::new(m20270211_000000_add_nar_awaiting_store_path::Migration),
            Box::new(m20270212_000000_add_cached_path_server_computed_store_path::Migration),
            Box::new(m20270213_000000_add_git_host_connection_auto_add_project_id::Migration),
            Box::new(m20270214_000000_add_build_job_saved_status::Migration),
            Box::new(m20270215_000000_add_git_host_connection_auto_add_task_defaults::Migration),
            Box::new(m20270216_000000_add_signature_signing_recheck_queue::Migration),
            Box::new(m20270217_000000_add_task_trigger_rate_limit_reset_at::Migration),
            Box::new(m20270218_000000_add_cache_upstream_want_mass_query::Migration),
            Box::new(m20270219_000000_add_outputs_reported_at_to_build_attempt::Migration),
            Box::new(m20270220_000000_add_last_unblocked_parent_id_to_derivation_build::Migration),
            Box::new(m20270221_000000_add_cpu_ram_phases_to_derivation_metric::Migration),
            Box::new(m20270222_000000_add_transient_failed_updated_at_index_to_derivation_build::Migration),
            Box::new(m20270223_000000_add_not_probed_derivation_index_to_derivation_build::Migration),
            Box::new(m20270224_000000_add_git_host_connection_allowed_repository_hosts::Migration),
            Box::new(m20270225_000000_add_sign_outputs_to_task::Migration),
            Box::new(m20270226_000000_add_exec_job_abort_after_phase::Migration),
            Box::new(m20270227_000000_add_full_cache_to_build_failure_index::Migration),
            Box::new(m20270228_000000_add_api_key_permissions_ssh_keys_and_evaluation_start_key::Migration),
            Box::new(m20270228_000001_add_evaluation_aborted_by_api_key::Migration),
            Box::new(
                m20270301_000000_add_run_exec_job_permission_to_trigger_evaluation_roles_and_api_keys::Migration,
            ),
            Box::new(m20270302_000000_rename_derivation_input_names::Migration),
            Box::new(m20270303_000000_store_path_closure::Migration),
            Box::new(m20270304_000000_add_gitlab_pipeline_id_to_evaluation::Migration),
            Box::new(m20270305_000000_add_git_host_connection_oauth2_sign_in::Migration),
            Box::new(m20270306_000000_add_dispatched_job_index_to_derivation_metric::Migration),
            Box::new(m20270307_000000_count_incomplete_runtime_shared_builds::Migration),
            Box::new(
                m20270308_000000_add_wanted_finished_build_missing_runtime_store_path_index_to_derivation_build::Migration,
            ),
            Box::new(m20270309_000000_nix_add_host_name_and_state_file_hash::Migration),
            Box::new(m20270310_000000_nix_add_event_owner_id_to_pending_delivery::Migration),
            Box::new(m20270311_000000_nix_add_report_indexes_to_dispatched_job_and_phase_event::Migration),
            Box::new(m20270312_000000_worker_limit_phase_name_length::Migration),
            Box::new(m20270313_000000_git_hosts_add_taken_address_remove_url_logins::Migration),
            Box::new(m20270314_000000_git_hosts_add_skipped_tasks_to_webhook_delivery::Migration),
            Box::new(m20270315_000000_git_hosts_add_evaluation_excluded_from_task_status::Migration),
            Box::new(m20270316_000000_git_hosts_add_token_refresh_and_webhook_test_times::Migration),
            Box::new(m20270317_000000_git_hosts_add_automatic_start_count::Migration),
            Box::new(m20270318_000000_git_hosts_add_base_branch_and_drop_open_pr_state::Migration),
            Box::new(m20270319_000000_git_hosts_add_git_credential_hosts_to_project::Migration),
            Box::new(m20270320_000000_git_hosts_add_pending_approval_and_installer_github_user_id::Migration),
            Box::new(m20270321_000000_git_hosts_add_first_failed_at_to_pending_delivery::Migration),
            Box::new(m20270322_000000_git_hosts_add_and_fill_evaluation_is_from_fork_pull_request::Migration),
            Box::new(m20270323_000000_storage_create_nar_storage_id::Migration),
            Box::new(m20270324_000000_storage_add_signing_allowed_at::Migration),
            Box::new(m20270325_000000_storage_create_unapproved_fork_store_paths::Migration),
            Box::new(m20270326_000000_storage_add_storage_limit_user::Migration),
            Box::new(
                m20270327_000000_storage_create_cache_subscription_request_mail_time::Migration,
            ),
            Box::new(m20270328_000000_storage_one_open_attempt_per_job::Migration),
            Box::new(m20270329_000000_accounts_add_team_roles_to_access_views::Migration),
            Box::new(m20270329_000001_accounts_created_by_null_on_user_delete::Migration),
            Box::new(m20270329_000002_accounts_add_created_by_to_api_and_ssh_keys::Migration),
            Box::new(m20270329_000003_accounts_drop_team_source_rewrite_trigger::Migration),
            Box::new(m20270329_000004_accounts_add_use_secrets_to_full_roles_and_api_keys::Migration),
            Box::new(m20270329_000005_accounts_add_is_expiry_fixed_to_session::Migration),
            Box::new(m20270329_000006_accounts_add_pending_email_and_password_reset_to_user::Migration),
            Box::new(m20270329_000007_accounts_add_failed_undelivered_index_to_pending_delivery::Migration),
            Box::new(m20270329_000008_accounts_add_can_use_superuser_to_session_and_cli_device_authorization::Migration),
            Box::new(m20270329_000009_accounts_reserve_old_project_and_cache_names::Migration),
            Box::new(m20270402_000000_jobs_and_workers_add_attempts_before_run::Migration),
            Box::new(m20270403_000000_protocol_message_duplicate_index::Migration),
            Box::new(
                m20270404_000000_graph_end_missing_runtime_deps_recount_on_reference_cycles::Migration,
            ),
            Box::new(m20270404_000001_graph_add_evaluation_abort_pending::Migration),
            Box::new(m20270404_000002_graph_add_save_tries_to_exec_job_continuation::Migration),
            Box::new(m20270404_000003_create_first_key_hash::Migration),
            Box::new(m20270405_000000_web_data_create_metric_aggregation_end_time::Migration),
            Box::new(m20270406_000000_isolated_projects_create_worker_project::Migration),
            Box::new(m20270407_000000_add_exec_job_attempt_to_build_log_chunk::Migration),
            Box::new(m20270407_000001_dispatched_job_add_keep_vm_running_send_requested_at::Migration),
            Box::new(m20270407_000002_server_instance_add_shared_database_settings::Migration),
            Box::new(m20270407_000003_cluster_job_add_creator_server_instance::Migration),
            Box::new(m20270408_000000_create_nar_extra_hash_and_nar_file_hash::Migration),
            Box::new(m20270409_000000_rename_phase_build_series_to_compute::Migration),
            Box::new(
                m20270410_000000_chunked_uploads_add_chunk_offsets_and_delete_uploads::Migration,
            ),
            Box::new(m20270411_000000_create_proxy_added_workers::Migration),
            Box::new(m20270412_000000_create_project_git_repository::Migration),
            Box::new(m20270413_000000_create_attribute_build_learning::Migration),
            Box::new(m20270414_000000_add_skip_path_rules_to_task::Migration),
            Box::new(m20270415_000000_replace_skip_rules_with_path_wildcards::Migration),
            Box::new(m20270416_000000_create_eval_task_cost::Migration),
            Box::new(m20270417_000000_create_derivation_text_tables::Migration),
            Box::new(m20270418_000000_disable_vacuum_truncate_on_churn_tables::Migration),
            Box::new(m20270420_000000_create_sbom_facts::Migration),
            Box::new(m20270420_000001_create_products_and_releases::Migration),
            Box::new(m20270420_000002_grant_edit_products::Migration),
            Box::new(m20270420_000003_task_and_project_add_deleting_server_instance::Migration),
            Box::new(m20270421_000000_add_worker_count_to_eval_split::Migration),
            Box::new(m20270422_000000_add_compile_cache_columns::Migration),
            Box::new(m20270422_000001_create_exec_job_comment_and_exec_app_comment::Migration),
            Box::new(m20270423_000000_create_task_attribute_missed_failures::Migration),
            Box::new(m20270424_000000_recompute_missing_runtime_deps_for_path_array::Migration),
            Box::new(m20270425_000000_make_git_credential_hosts_nullable::Migration),
        ]
    }
}
