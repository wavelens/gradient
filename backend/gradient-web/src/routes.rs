/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::NAR_UPLOAD_CHUNK_LIMIT;
use crate::api_spec::{
    BEARER, CACHE_BASIC, METRICS, SCIM, enveloped, limited, optionally_secured, secured, unsecured,
    wildcard,
};
use crate::endpoints::webhooks::WebhookMount;
use crate::endpoints::{self, admin, *};
use crate::scim;
use axum::routing::get;
use gradient_api_types::NoticeScope;
use gradient_core::ServerState;
use gradient_proto::proto_router;
use gradient_types::RuntimeConfig;
use std::sync::Arc;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

pub(crate) struct BodyLimits {
    pub source_upload: usize,
    pub nar_upload: usize,
}

impl BodyLimits {
    pub(crate) fn from_config(config: &RuntimeConfig) -> Self {
        Self {
            source_upload: config.http.max_source_upload_size.get(),
            nar_upload: config.nar.max_upload_size.get(),
        }
    }

    pub(crate) fn for_spec() -> Self {
        Self {
            source_upload: 0,
            nar_upload: 0,
        }
    }
}

fn product_sbom_routes() -> OpenApiRouter<Arc<ServerState>> {
    OpenApiRouter::new()
        .routes(routes!(sbom_settings::update_project_manufacturer))
        .routes(routes!(
            sbom_settings::custom_licenses::create_custom_license
        ))
        .routes(routes!(
            sbom_settings::custom_licenses::change_custom_license,
            sbom_settings::custom_licenses::delete_custom_license
        ))
        .routes(limited(
            routes!(sbom_settings::lock_file_readers::create_lock_file_reader),
            sbom_settings::lock_file_readers::MAX_UPLOAD_REQUEST_BYTES,
        ))
        .routes(limited(
            routes!(sbom_settings::lock_file_readers::check_lock_file_readers),
            sbom_settings::lock_file_readers::MAX_UPLOAD_REQUEST_BYTES,
        ))
        .routes(limited(
            routes!(
                sbom_settings::lock_file_readers::change_lock_file_reader,
                sbom_settings::lock_file_readers::delete_lock_file_reader
            ),
            sbom_settings::lock_file_readers::MAX_UPLOAD_REQUEST_BYTES,
        ))
        .routes(routes!(sbom_settings::file_patterns::create_file_pattern))
        .routes(routes!(
            sbom_settings::file_patterns::change_file_pattern,
            sbom_settings::file_patterns::delete_file_pattern
        ))
        .routes(limited(
            routes!(releases::lock_file_preview::preview_sample_lock_file),
            releases::lock_file_preview::MAX_SAMPLE_FORM_BYTES,
        ))
        .routes(routes!(
            products::patch_task_product,
            products::delete_product
        ))
        .routes(routes!(products::get_tag_build_triggers))
        .routes(routes!(products::reread_product_packages))
        .routes(routes!(
            releases::change_release_build,
            releases::delete_release_without_sbom
        ))
        .routes(routes!(releases::set_release_unlisted_reason))
        .routes(routes!(releases::collect_release_packages))
        .routes(routes!(releases::answers::save_release_answers))
        .routes(routes!(releases::answers::undo_saved_answers))
        .routes(routes!(releases::answers::lookup_release_licenses))
        .routes(limited(
            routes!(releases::answers::save_supplier_sbom_answer),
            releases::multipart_upload::MAX_FORM_BYTES,
        ))
        .routes(limited(
            routes!(releases::answers::read_supplier_sbom_summary),
            releases::multipart_upload::MAX_FORM_BYTES,
        ))
        .routes(routes!(releases::lock_file_preview::preview_lock_file))
        .routes(routes!(releases::published::attach_published_files))
        .routes(routes!(releases::published::publish_sbom_for_releases))
}

pub(crate) fn auth_api(limits: &BodyLimits) -> OpenApiRouter<Arc<ServerState>> {
    secured(
        enveloped(
            OpenApiRouter::new()
                .merge(product_sbom_routes())
                .routes(routes!(
                    projects::management::get,
                    projects::management::put
                ))
                .routes(routes!(projects::management::get_project_name_available))
                .routes(routes!(board_metrics::get_board_health))
                .routes(routes!(board_storage::get_board_storage))
                .routes(routes!(board::get_top_projects_by_buildtime))
                .routes(routes!(board::get_assign_decisions))
                .routes(routes!(board::get_scoring_summary))
                .routes(routes!(board_abort::post_board_job_abort))
                .routes(routes!(
                    projects::management::patch_project,
                    projects::management::delete_project
                ))
                .routes(routes!(
                    projects::settings::post_project_public,
                    projects::settings::delete_project_public
                ))
                .routes(routes!(
                    membership::endpoints::project::list_members,
                    membership::endpoints::project::add_member,
                    membership::endpoints::project::change_role,
                    membership::endpoints::project::remove_member
                ))
                .routes(routes!(
                    membership::endpoints::project::list_invitations,
                    membership::endpoints::project::revoke_invitation
                ))
                .routes(routes!(
                    membership::endpoints::project::list_roles,
                    membership::endpoints::project::create_role
                ))
                .routes(routes!(
                    membership::endpoints::project::show_role,
                    membership::endpoints::project::update_role,
                    membership::endpoints::project::delete_role
                ))
                .routes(routes!(
                    teams::management::get_teams,
                    teams::management::put_team
                ))
                .routes(routes!(teams::management::get_team_name_available))
                .routes(routes!(teams::management::get_all_teams))
                .routes(routes!(
                    teams::management::get_team,
                    teams::management::patch_team,
                    teams::management::delete_team
                ))
                .routes(routes!(
                    teams::members::get_team_members,
                    teams::members::post_team_members,
                    teams::members::patch_team_members,
                    teams::members::delete_team_members
                ))
                .routes(routes!(
                    teams::invitations::get_team_invitations,
                    teams::invitations::delete_team_invitation
                ))
                .routes(routes!(
                    teams::workers::get_team_workers,
                    teams::workers::post_team_worker
                ))
                .routes(routes!(teams::demand::get_team_worker_demand))
                .routes(routes!(
                    teams::workers::patch_team_worker,
                    teams::workers::delete_team_worker
                ))
                .routes(routes!(
                    teams::grants::get_project_teams,
                    teams::grants::post_project_team
                ))
                .routes(routes!(
                    teams::grants::patch_project_team,
                    teams::grants::delete_project_team
                ))
                .routes(routes!(
                    teams::grants::get_cache_teams,
                    teams::grants::post_cache_team
                ))
                .routes(routes!(
                    teams::grants::patch_cache_team,
                    teams::grants::delete_cache_team
                ))
                .routes(routes!(teams::requests::get_team_grants))
                .routes(routes!(teams::requests::get_team_requests))
                .routes(routes!(
                    teams::requests::post_approve_team_request,
                    teams::requests::delete_team_request
                ))
                .routes(routes!(
                    projects::ssh::get_project_ssh,
                    projects::ssh::post_project_ssh
                ))
                .routes(routes!(projects::project_ssh_keys::get_project_ssh_keys))
                .routes(routes!(
                    projects::project_git_ssh_host_keys::list_project_git_ssh_host_keys,
                    projects::project_git_ssh_host_keys::save_project_ssh_host_key_and_clear_changed_flag
                ))
                .routes(routes!(
                    projects::project_git_ssh_host_keys::connect_to_saved_host_and_get_current_key_with_fingerprint
                ))
                .routes(routes!(
                    projects::project_git_ssh_host_keys::delete_project_ssh_host_key_by_id
                ))
                .routes(routes!(
                    projects::project_git_https_credentials::list_project_git_https_credentials,
                    projects::project_git_https_credentials::save_project_git_https_credential_for_host
                ))
                .routes(routes!(
                    projects::project_git_https_credentials::delete_project_git_https_credential_by_id
                ))
                .routes(routes!(projects::secrets::list_project_secrets))
                .routes(routes!(
                    projects::secrets::get_project_secret,
                    projects::secrets::put_project_secret,
                    projects::secrets::delete_project_secret
                ))
                .routes(routes!(projects::secrets::get_project_sops_recipient))
                .routes(routes!(
                    projects::nix_channels::list_project_nix_channels,
                    projects::nix_channels::add_project_nix_channel
                ))
                .routes(routes!(
                    projects::nix_channels::update_project_nix_channel_url,
                    projects::nix_channels::delete_project_nix_channel
                ))
                .routes(routes!(
                    projects::project_git_repositories::list_project_git_repositories,
                    projects::project_git_repositories::add_project_git_repository
                ))
                .routes(routes!(
                    projects::project_git_repositories::update_project_git_repository_git_host_connection,
                    projects::project_git_repositories::remove_project_git_repository
                ))
                .routes(routes!(
                    projects::project_git_repositories::apply_gradient_toml_to_tasks
                ))
                .routes(routes!(projects::settings::get_project_subscribe))
                .routes(routes!(projects::settings::get_subscribable_caches))
                .routes(routes!(projects::readiness::get_project_readiness))
                .routes(routes!(
                    projects::settings::post_project_subscribe_cache,
                    projects::settings::delete_project_subscribe_cache,
                    projects::settings::patch_project_subscribe_cache
                ))
                .routes(routes!(
                    projects::workers::get_project_workers,
                    projects::workers::post_project_worker
                ))
                .routes(routes!(
                    projects::workers::patch_project_worker,
                    projects::workers::delete_project_worker
                ))
                .routes(routes!(projects::workers::get_project_worker_metrics))
                .routes(routes!(projects::workers::post_project_worker_test))
                .routes(routes!(gradient_ci_connections::post_connection))
                .routes(routes!(
                    git_host_connections::project::list_project_git_host_connections,
                    git_host_connections::project::create_project_git_host_connection
                ))
                .routes(routes!(
                    git_host_connections::project::get_project_git_host_connection,
                    git_host_connections::project::patch_project_git_host_connection,
                    git_host_connections::project::delete_project_git_host_connection
                ))
                .routes(routes!(
                    git_host_connections::project::list_project_git_host_connection_deliveries
                ))
                .routes(routes!(
                    git_host_connections::project::list_project_git_host_connection_tasks
                ))
                .routes(routes!(
                    git_host_connections::project::test_project_git_host_connection
                ))
                .routes(routes!(
                    git_host_connections::github_app_installation_approval::list_installations_awaiting_approval
                ))
                .routes(routes!(
                    git_host_connections::github_app_installation_approval::approve_installation
                ))
                .routes(routes!(
                    git_host_connections::project_gitea_oauth2_connection::redirect_signed_in_browser_to_git_host_for_project_oauth_approval
                ))
                .routes(routes!(
                    git_host_connections::project_gitea_oauth2_connection::complete_project_git_host_oauth_connection_and_clear_connect_cookie
                ))
                .routes(routes!(
                    git_host_connections::project_gitea_oauth2_connection::redirect_signed_in_browser_to_existing_connection_oauth_approval
                ))
                .routes(routes!(
                    git_host_connections::team::list_team_git_host_connections,
                    git_host_connections::team::create_team_git_host_connection
                ))
                .routes(routes!(
                    git_host_connections::team::get_team_git_host_connection,
                    git_host_connections::team::patch_team_git_host_connection,
                    git_host_connections::team::delete_team_git_host_connection
                ))
                .routes(routes!(
                    git_host_connections::team::list_team_git_host_connection_deliveries
                ))
                .routes(routes!(
                    git_host_connections::team::list_team_git_host_connection_tasks
                ))
                .routes(routes!(
                    git_host_connections::team::test_team_git_host_connection
                ))
                .routes(routes!(
                    git_host_connections::team::list_team_git_host_connection_repository_grants,
                    git_host_connections::team::create_team_git_host_connection_repository_grant_for_project
                ))
                .routes(routes!(
                    git_host_connections::team::delete_team_git_host_connection_repository_grant
                ))
                .routes(routes!(
                    tasks::repository::get_task_repository,
                    tasks::repository::save_task_repository_connection_and_commit_status
                ))
                .routes(routes!(
                    tasks::repository::post_successful_test_status_to_head_commit
                ))
                .routes(routes!(tasks::repository::requeue_failed_status_report))
                .routes(routes!(tasks::provision::post_install_webhook))
                .routes(routes!(tasks::provision::post_install_deploy_key))
                .routes(routes!(tasks::management::put))
                .routes(routes!(tasks::management::get_task_name_available))
                .routes(routes!(
                    tasks::management::patch_task,
                    tasks::management::delete_task
                ))
                .routes(routes!(tasks::management::post_task_transfer))
                .routes(routes!(tasks::management::post_task_check_repository))
                .routes(routes!(tasks::management::duplicate_task))
                .routes(routes!(
                    tasks::management::check_project_repository_can_be_cloned
                ))
                .routes(routes!(
                    tasks::triggers::get_project_repository_trigger_suggestions
                ))
                .routes(routes!(
                    tasks::evaluations::delete_finished_evaluations_before_date
                ))
                .routes(routes!(
                    tasks::pull_request_approvals::list_commits_waiting_for_approval
                ))
                .routes(routes!(
                    tasks::pull_request_approvals::approve_pull_request_commit
                ))
                .routes(limited(
                    routes!(tasks::pull_requests::post_task_pull_request),
                    gradient_ci::pull_requests::MAX_PULL_REQUEST_PATCH_BYTES,
                ))
                .routes(routes!(
                    tasks::management::post_task_active,
                    tasks::management::delete_task_active
                ))
                .routes(routes!(evals::log::post_evaluation_builds))
                .routes(routes!(evals::report::get_evaluation_report))
                .routes(routes!(evals::actions::post_evaluation_prioritize))
                .routes(routes!(evals::actions::post_evaluation_retry))
                .routes(routes!(builds::actions::post_build_prioritize))
                .routes(routes!(builds::actions::post_build_retry))
                .routes(routes!(exec_jobs::actions::post_exec_job_abort))
                .routes(routes!(exec_jobs::actions::post_exec_job_run))
                .routes(routes!(exec_jobs::comment::put_exec_job_comment))
                .routes(routes!(
                    exec_jobs::actions::post_exec_job_keep_vm_running,
                    exec_jobs::actions::delete_exec_job_keep_vm_running
                ))
                .routes(routes!(exec_jobs::terminal::get_exec_job_console))
                .routes(routes!(exec_jobs::terminal::get_exec_job_shell))
                .routes(routes!(exec_jobs::terminal::get_exec_job_forward))
                .routes(routes!(builds::downloads::get_build_download_token))
                .routes(routes!(build_requests::manifest::post_manifest))
                .routes(limited(
                    routes!(build_requests::blobs::post_blobs),
                    gradient_types::constants::MAX_BUILD_REQUEST_SIZE,
                ))
                .routes(routes!(build_requests::dispatch::post_dispatch))
                .routes(routes!(build_requests::url::post_url))
                .routes(limited(
                    routes!(build_requests::source::post_source),
                    limits.source_upload,
                ))
                .routes(limited(
                    routes!(build_requests::source::source_chunk),
                    NAR_UPLOAD_CHUNK_LIMIT,
                ))
                .routes(routes!(build_requests::source::source_finalize))
                .routes(routes!(caches::management::get, caches::management::put))
                .routes(routes!(caches::management::get_cache_name_available))
                .routes(routes!(
                    caches::management::patch_cache,
                    caches::management::delete_cache
                ))
                .routes(routes!(caches::nars::delete))
                .routes(routes!(
                    caches::nars::pin,
                    caches::nars::remove_cache_nar_pin
                ))
                .routes(routes!(
                    caches::management::post_cache_active,
                    caches::management::delete_cache_active
                ))
                .routes(routes!(
                    caches::management::post_cache_public,
                    caches::management::delete_cache_public
                ))
                .routes(routes!(caches::keys::get_cache_key))
                .routes(routes!(caches::keys::rotate_cache_signing_key))
                .routes(routes!(caches::upstream_caches::put_cache_upstream))
                .routes(routes!(
                    caches::upstream_caches::patch_cache_upstream,
                    caches::upstream_caches::delete_cache_upstream
                ))
                .routes(routes!(caches::upstream_caches::post_cache_upstream_test))
                .routes(routes!(caches::upstream_caches::post_cache_upstream_gradient_check))
                .routes(routes!(
                    membership::endpoints::cache::list_roles,
                    membership::endpoints::cache::create_role
                ))
                .routes(routes!(
                    membership::endpoints::cache::show_role,
                    membership::endpoints::cache::update_role,
                    membership::endpoints::cache::delete_role
                ))
                .routes(routes!(
                    membership::endpoints::cache::list_members,
                    membership::endpoints::cache::add_member,
                    membership::endpoints::cache::change_role,
                    membership::endpoints::cache::remove_member
                ))
                .routes(routes!(
                    membership::endpoints::cache::list_invitations,
                    membership::endpoints::cache::revoke_invitation
                ))
                .routes(routes!(
                    caches::subscriptions::get_cache_subscription_requests
                ))
                .routes(routes!(
                    caches::subscriptions::post_approve_subscription_request,
                    caches::subscriptions::delete_subscription_request
                ))
                .routes(routes!(user::get_search))
                .routes(routes!(access::get_own_access))
                .routes(routes!(access::get_user_access))
                .routes(routes!(access::set_user_active))
                .routes(routes!(access::post_revoke_user_access))
                .routes(routes!(access::get_cache_access))
                .routes(routes!(access::get_project_access))
                .routes(routes!(access::get_project_keys_and_workers))
                .routes(routes!(access::get_cache_keys_with_access))
                .routes(routes!(dashboard::tasks::get_tasks))
                .routes(routes!(dashboard::stats::get_stats))
                .routes(routes!(dashboard::activity::get_activity))
                .routes(routes!(dashboard::rail::get_rail))
                .routes(routes!(search::get_search))
                .routes(routes!(stars::get_stars))
                .routes(routes!(stars::put_project_star, stars::delete_project_star))
                .routes(routes!(stars::put_task_star, stars::delete_task_star))
                .routes(routes!(stars::put_cache_star, stars::delete_cache_star))
                .routes(routes!(user::get_key_permissions))
                .routes(routes!(user::put_seen_version))
                .routes(routes!(
                    yearly_instance_summary::get_current_year_recap,
                    yearly_instance_summary::put_mark_current_yearly_recap_opened
                ))
                .routes(routes!(
                    tasks::attribute_rules::get_task_attribute_rules,
                    tasks::attribute_rules::put_attribute_rule
                ))
                .routes(routes!(tasks::attribute_rules::get_attribute_rule))
                .routes(routes!(events::firehose_ws))
                .routes(routes!(events::get_catalog))
                .routes(routes!(notices::handlers::list_visible_server_notices))
                .nest(
                    "/tasks/{project}/{task}/flake-inputs",
                    tasks::flake_inputs::router(),
                )
                .nest(
                    "/tasks/{project}/{task}/triggers",
                    tasks::triggers::router(),
                )
                .nest("/tasks/{project}/{task}/actions", tasks::actions::router())
                .nest(
                    "/projects/{project}/webhooks",
                    webhooks::router(WebhookMount::Project),
                )
                .nest(
                    "/caches/{cache}/webhooks",
                    webhooks::router(WebhookMount::Cache),
                )
                .nest(
                    "/projects/{project}/notices",
                    notices::router(NoticeScope::Project),
                )
                .nest(
                    "/caches/{cache}/notices",
                    notices::router(NoticeScope::Cache),
                )
                .nest(
                    "/teams/{team}/webhooks",
                    webhooks::router(WebhookMount::Team),
                )
                .nest("/admin", admin::admin_router()),
        ),
        BEARER,
    )
}

pub(crate) fn account_api() -> OpenApiRouter<Arc<ServerState>> {
    secured(
        enveloped(
            OpenApiRouter::new()
                .routes(routes!(user::get_keys))
                .routes(routes!(projects::api_keys::list_project_keys))
                .routes(routes!(caches::api_keys::list_cache_keys))
                .routes(routes!(
                    user::get_key_visible_projects_and_caches_with_permissions
                ))
                .routes(routes!(user_ssh_keys::get_ssh_keys))
                .routes(routes!(invites::get_user_requests))
                .routes(routes!(invites::post_accept_invite))
                .routes(routes!(invites::post_decline_invite))
                .routes(routes!(user::get_sessions))
                .routes(routes!(user::delete_session))
                .routes(routes!(auth::post_session_renew))
                .routes(routes!(user::get_audit_log))
                .routes(routes!(user::get_settings)),
        ),
        BEARER,
    )
}

pub(crate) fn browser_session_account_api() -> OpenApiRouter<Arc<ServerState>> {
    secured(
        enveloped(
            OpenApiRouter::new()
                .routes(routes!(user::delete))
                .routes(routes!(user::post_keys, user::delete_keys))
                .routes(routes!(user::patch_key))
                .routes(routes!(user::post_key_revoke))
                .routes(routes!(user::post_key_regenerate))
                .routes(routes!(projects::api_keys::create_project_api_key))
                .routes(routes!(
                    projects::api_keys::update_api_key,
                    projects::api_keys::delete_project_api_key
                ))
                .routes(routes!(projects::api_keys::revoke_api_key))
                .routes(routes!(projects::api_keys::regenerate_key))
                .routes(routes!(caches::api_keys::create_cache_key))
                .routes(routes!(
                    caches::api_keys::update_api_key,
                    caches::api_keys::delete_api_key
                ))
                .routes(routes!(caches::api_keys::revoke_api_key))
                .routes(routes!(caches::api_keys::regenerate_api_key))
                .routes(routes!(user_ssh_keys::post_ssh_key))
                .routes(routes!(user_ssh_keys::delete_ssh_key))
                .routes(routes!(projects::project_ssh_keys::add_project_ssh_key))
                .routes(routes!(projects::project_ssh_keys::delete_project_ssh_key))
                .routes(routes!(user::patch_settings))
                .routes(routes!(password::put_user_password))
                .routes(routes!(
                    membership::endpoints::project::remove_own_membership
                ))
                .routes(routes!(membership::endpoints::cache::remove_own_membership))
                .routes(routes!(teams::members::remove_own_membership))
                .routes(routes!(login_providers::get_provider_connect))
                .routes(routes!(login_providers::delete_provider_identity))
                .routes(routes!(auth::get_cli_device_info))
                .routes(routes!(auth::post_cli_device_authorize))
                .routes(routes!(auth::post_cli_device_deny)),
        ),
        BEARER,
    )
}

pub(crate) fn optional_api() -> OpenApiRouter<Arc<ServerState>> {
    optionally_secured(
        enveloped(wildcard(
            OpenApiRouter::new()
                .routes(routes!(user::get))
                .routes(routes!(notices::handlers::list_visible_project_notices))
                .routes(routes!(tasks::management::get))
                .routes(routes!(tasks::evaluations::get_task_details))
                .routes(routes!(tasks::channel::get_task_channel))
                .routes(routes!(
                    projects::published_channels::list_published_nix_channels
                ))
                .routes(routes!(
                    tasks::deployable_output::get_latest_deployable_output
                ))
                .routes(routes!(tasks::evaluations::get_task_entry_points))
                .routes(routes!(products::list_changed_releases))
                .routes(routes!(releases::list_evaluation_releases))
                .routes(routes!(releases::list_releases_for_build))
                .routes(routes!(releases::sbom::package_values))
                .routes(routes!(releases::answers::list_release_answers))
                .routes(routes!(sbom_settings::get_project_manufacturer))
                .routes(routes!(
                    sbom_settings::custom_licenses::list_custom_licenses
                ))
                .routes(routes!(
                    sbom_settings::lock_file_readers::list_lock_file_readers
                ))
                .routes(routes!(sbom_settings::file_patterns::list_file_patterns))
                .routes(routes!(tasks::metrics::get_task_metrics))
                .routes(routes!(tasks::metrics::get_entry_point_metrics))
                .routes(routes!(evals::summary::get_evaluation_summary))
                .routes(routes!(evals::artefacts::get_artefacts))
                .routes(routes!(builds::closure::get_eval_closure))
                .routes(routes!(board::get_eval_flake_graph))
                .routes(routes!(builds::closure::get_eval_runtime_closure))
                .routes(routes!(builds::log::post_build_log))
                .routes(routes!(builds::attempts::list_build_attempts))
                .routes(routes!(builds::graph::get_build_graph))
                .routes(routes!(builds::closure::get_build_closure))
                .routes(routes!(builds::closure::get_build_runtime_closure))
                .routes(routes!(builds::sbom::get_build_sbom))
                .routes(routes!(builds::downloads::get_build_downloads))
                .routes(routes!(builds::downloads::get_build_download))
                .routes(routes!(exec_jobs::query::get_exec_job))
                .routes(routes!(exec_jobs::log::get_exec_job_log))
                .routes(routes!(exec_jobs::metrics::get_exec_job_metrics))
                .routes(routes!(exec_jobs::outputs::list_exec_job_outputs))
                .routes(routes!(
                    exec_jobs::pull_requests::list_exec_job_pull_requests
                ))
                .routes(routes!(exec_jobs::query::list_evaluation_exec_jobs))
                .routes(routes!(commits::get_commit))
                .routes(routes!(notices::handlers::list_visible_cache_notices))
                .routes(routes!(caches::keys::get_cache_public_key))
                .routes(routes!(
                    caches::keys::get_cache_public_keys_with_retirement_dates
                ))
                .routes(routes!(caches::upstream_caches::get_upstream_caches))
                .routes(routes!(caches::subscriptions::get_cache_subscribers))
                .routes(routes!(stats::get_cache_stats))
                .routes(routes!(caches::nars::list))
                .routes(routes!(caches::nars::stats))
                .routes(routes!(caches::nars::available))
                .routes(routes!(caches::nars::show))
                .routes(routes!(metrics_query::get_metrics_catalog))
                .routes(routes!(metrics_query::get_metrics_query))
                .routes(routes!(tasks::metrics::task_evaluation_metrics))
                .routes(routes!(tasks::metrics::task_entry_point_metrics))
                .routes(routes!(board::get_dispatched_jobs))
                .routes(routes!(board::get_pending_jobs))
                .routes(routes!(board::get_job_counts))
                .routes(routes!(
                    board::get_latest_dispatched_job_for_pending_job_page
                ))
                .routes(routes!(board::get_expensive_jobs))
                .routes(routes!(board::get_expensive_by_resource))
                .routes(routes!(board::get_expensive_evals_by_resource))
                .routes(routes!(board::get_dispatched_job))
                .routes(routes!(board_clusters::get_cluster_job))
                .routes(routes!(board::get_scoring_rules))
                .routes(routes!(board_cache::get_board_cache))
                .routes(routes!(board_cache::get_board_upstream_caches))
                .routes(routes!(board_metrics::get_board_network))
                .routes(routes!(board_metrics::get_board_fleet))
                .routes(routes!(board_metrics::get_board_durations_heatmap))
                .routes(routes!(board::get_board_workers))
                .routes(routes!(board::get_board_worker_load))
                .routes(routes!(board_metrics::get_board_worker_load_average))
                .routes(routes!(board::board_live_ws))
                .routes(routes!(board_cache::cache_live_ws))
                .routes(routes!(live::task_live_ws))
                .routes(routes!(live::evaluation_live_ws))
                .routes(routes!(live::build_live_ws)),
            routes!(exec_jobs::outputs::get_exec_job_output),
        )),
        BEARER,
    )
}

pub(crate) fn optional_sign_in_read_routes() -> OpenApiRouter<Arc<ServerState>> {
    optionally_secured(
        enveloped(
            OpenApiRouter::new()
                .routes(routes!(projects::management::get_project))
                .routes(routes!(tasks::management::get_task))
                .routes(routes!(tasks::evaluations::get_task_evaluations))
                .routes(routes!(evals::query::get_evaluation))
                .routes(routes!(evals::query::get_evaluation_messages))
                .routes(routes!(evals::query::get_evaluation_builds))
                .routes(routes!(builds::query::get_build))
                .routes(routes!(builds::log::get_build_log))
                .routes(routes!(builds::log_chunks::get_build_log_chunks))
                .routes(routes!(builds::log_chunks::get_build_log_chunk))
                .routes(routes!(builds::log_chunks::get_build_log_lines))
                .routes(routes!(builds::log_chunks::get_build_log_search))
                .routes(routes!(products::list_project_products))
                .routes(routes!(products::list_task_products))
                .routes(routes!(products::older_releases))
                .routes(routes!(releases::get_release_summary))
                .routes(routes!(releases::sbom::get_release_sbom_page))
                .routes(routes!(releases::sbom::get_sbom_diff))
                .routes(routes!(releases::sbom::get_draft_sbom))
                .routes(routes!(releases::published::list_published_sboms))
                .routes(routes!(releases::published::list_product_published_sboms))
                .routes(routes!(releases::published::get_published_sbom_diff))
                .routes(routes!(releases::published::download_file_or_signature))
                .routes(routes!(caches::management::get_cache)),
        ),
        BEARER,
    )
}

pub(crate) fn required_signin_action_api_routes() -> OpenApiRouter<Arc<ServerState>> {
    secured(
        enveloped(
            OpenApiRouter::new()
                .routes(routes!(tasks::evaluations::post_task_evaluate))
                .routes(routes!(evals::actions::post_evaluation))
                .routes(routes!(releases::create_product_release))
                .routes(routes!(releases::published::publish_sbom))
                .routes(routes!(builds::actions::post_build_abort)),
        ),
        BEARER,
    )
}

pub(crate) fn router_of_routes_accepting_token_query_credential() -> OpenApiRouter<Arc<ServerState>>
{
    optionally_secured(
        enveloped(
            OpenApiRouter::new()
                .routes(routes!(tasks::evaluations::get_entry_point_download))
                .routes(routes!(badges::get_task_badge)),
        ),
        BEARER,
    )
}

pub(crate) fn auth_sensitive() -> OpenApiRouter<Arc<ServerState>> {
    unsecured(enveloped(
        OpenApiRouter::new()
            .routes(routes!(auth::post_basic_login))
            .routes(routes!(auth::post_basic_register))
            .routes(routes!(auth::get_verify_email))
            .routes(routes!(auth::post_resend_verification))
            .routes(routes!(password::post_password_reset_request))
            .routes(routes!(password::post_password_reset))
            .routes(routes!(
                auth::get_oauth_authorize,
                auth::post_oauth_authorize
            ))
            .routes(routes!(auth::get_oidc_login))
            .routes(routes!(login_providers::get_provider_login))
            .routes(routes!(auth::post_cli_device_start)),
    ))
}

pub(crate) fn provider_callback_routes() -> OpenApiRouter<Arc<ServerState>> {
    unsecured(enveloped(
        OpenApiRouter::new()
            .routes(routes!(auth::get_oidc_callback))
            .routes(routes!(login_providers::get_provider_callback)),
    ))
}

pub(crate) fn cli_device_poll_routes() -> OpenApiRouter<Arc<ServerState>> {
    unsecured(enveloped(
        OpenApiRouter::new().routes(routes!(auth::post_cli_device_poll)),
    ))
}

pub(crate) fn username_availability_api() -> OpenApiRouter<Arc<ServerState>> {
    unsecured(enveloped(
        OpenApiRouter::new().routes(routes!(auth::post_check_username)),
    ))
}

pub(crate) fn webhook_routes() -> OpenApiRouter<Arc<ServerState>> {
    unsecured(enveloped(
        OpenApiRouter::new()
            .routes(routes!(git_host_hooks::github_app_webhook))
            .routes(routes!(git_host_hooks::git_host_webhook))
            .routes(routes!(git_host_hooks::git_host_connection_webhook))
            .routes(routes!(git_host_hooks::trigger_webhook)),
    ))
}

pub(crate) fn public_listing_api() -> OpenApiRouter<Arc<ServerState>> {
    unsecured(enveloped(
        OpenApiRouter::new()
            .routes(routes!(projects::management::get_public_projects))
            .routes(routes!(caches::management::get_public_caches)),
    ))
}

pub(crate) fn open_api() -> OpenApiRouter<Arc<ServerState>> {
    unsecured(enveloped(
        OpenApiRouter::new()
            .routes(routes!(auth::post_logout))
            .routes(routes!(endpoints::get_health))
            .routes(routes!(endpoints::get_config))
            .routes(routes!(published_sboms::get_public_sbom_page))
            .routes(routes!(published_sboms::download_published_sbom))
            .routes(routes!(admin::github_app::callback))
            .routes(routes!(
                git_host_connections::project_gitea_oauth2_connection::get_git_host_oauth_callback
            )),
    ))
}

pub(crate) fn cache_upload_api(limits: &BodyLimits) -> OpenApiRouter<Arc<ServerState>> {
    secured(
        enveloped(
            OpenApiRouter::new()
                .routes(limited(
                    routes!(caches::upload::nars_upload),
                    limits.nar_upload,
                ))
                .routes(limited(
                    routes!(caches::upload::nar_chunk),
                    NAR_UPLOAD_CHUNK_LIMIT,
                ))
                .routes(routes!(caches::upload::nar_verify))
                .routes(routes!(caches::upload::nar_finalize))
                .routes(routes!(caches::nars::find_missing_nars)),
        ),
        BEARER,
    )
}

pub(crate) fn metrics_api() -> OpenApiRouter<Arc<ServerState>> {
    secured(
        OpenApiRouter::new().routes(routes!(metrics::get_metrics)),
        METRICS,
    )
}

pub(crate) fn cache_metadata_routes() -> OpenApiRouter<Arc<ServerState>> {
    optionally_secured(
        OpenApiRouter::new()
            .routes(routes!(caches::narinfo::cache_root))
            .route("/cache/{cache}/", get(caches::narinfo::cache_root))
            .routes(routes!(caches::narinfo::gradient_cache_info))
            .routes(routes!(caches::narinfo::nix_cache_info)),
        CACHE_BASIC,
    )
}

pub(crate) fn narinfo_routes() -> OpenApiRouter<Arc<ServerState>> {
    optionally_secured(
        OpenApiRouter::new().routes(routes!(caches::narinfo::path)),
        CACHE_BASIC,
    )
}

pub(crate) fn cache_routes() -> OpenApiRouter<Arc<ServerState>> {
    let router = OpenApiRouter::new()
        .routes(routes!(caches::debuginfo::debuginfo))
        .routes(routes!(caches::realisation::realisation))
        .routes(routes!(caches::nar::nar));
    optionally_secured(
        wildcard(router, routes!(caches::nar::upstream_nar)),
        CACHE_BASIC,
    )
}

pub(crate) fn cache_nar_file_listing_route() -> OpenApiRouter<Arc<ServerState>> {
    optionally_secured(
        OpenApiRouter::new().routes(routes!(caches::narlist::ls)),
        CACHE_BASIC,
    )
}

pub(crate) fn cache_inspect() -> OpenApiRouter<Arc<ServerState>> {
    optionally_secured(
        wildcard(OpenApiRouter::new(), routes!(caches::serve::serve)),
        CACHE_BASIC,
    )
}

pub(crate) fn cache_log() -> OpenApiRouter<Arc<ServerState>> {
    optionally_secured(
        OpenApiRouter::new().routes(routes!(caches::build_log::log)),
        CACHE_BASIC,
    )
}

pub(crate) fn cache_proto_route() -> OpenApiRouter<Arc<ServerState>> {
    optionally_secured(
        OpenApiRouter::new().routes(routes!(caches::proto::cache_proto)),
        CACHE_BASIC,
    )
}

pub(crate) fn channel_routes() -> OpenApiRouter<Arc<ServerState>> {
    optionally_secured(
        OpenApiRouter::new()
            .routes(routes!(channels::get_channel_task_state))
            .routes(routes!(channels::redirect_to_current_tarball))
            .routes(routes!(channels::get_channel_git_revision))
            .routes(routes!(channels::stream_channel_update_tarball)),
        CACHE_BASIC,
    )
}

pub(crate) fn scim_routes() -> OpenApiRouter<Arc<ServerState>> {
    secured(
        OpenApiRouter::new()
            .routes(routes!(scim::discovery::service_provider_config))
            .routes(routes!(scim::discovery::resource_types))
            .routes(routes!(scim::discovery::schemas))
            .routes(routes!(scim::users::list, scim::users::create))
            .routes(routes!(
                scim::users::get,
                scim::users::replace,
                scim::users::patch,
                scim::users::delete
            ))
            .routes(routes!(scim::groups::list))
            .routes(routes!(scim::groups::get, scim::groups::patch)),
        SCIM,
    )
}

pub(crate) fn proto_api() -> OpenApiRouter<Arc<ServerState>> {
    unsecured(proto_router())
}
