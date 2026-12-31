/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod abort;
pub mod action_crypto;
pub mod actions;
pub mod apply;
pub mod context;
pub mod error;
pub mod exec_job_comment;
pub mod git_host_connection_token_refresh;
pub mod github_app_connection;
pub mod github_app_manifest;
pub mod learned_results_update;
pub mod manifest_state;
pub mod product_releases;
pub(crate) mod pull_request_comment;
pub mod pull_request_summary;
pub mod pull_requests;
pub mod reactions;
pub mod reporter_restricted_to_granted_repository;
pub mod reporting;
pub mod task_commit_status_posting;
pub mod trigger;
pub mod unpark;
pub mod webhooks;

pub use self::abort::{AbortKind, abort_evaluation};
pub use self::apply::{
    ApplyError, ApplyInput, ApplyOutcome, EvaluationCodeTrust, PathFilterBaseCommit,
    PathFilterCommitComparison, PullRequestBranches, apply_trigger,
    lock_task_row_for_trigger_apply, park_storage_full, should_fire_trigger_for_path_filter,
    skipped_attributes_for_pull_request,
};
pub use self::context::CiContext;
pub use self::error::ActionError;
pub use self::github_app_connection::*;
pub use self::reporting::*;
pub use self::trigger::*;
pub use self::unpark::{
    unpark_no_cache_for_project, unpark_no_workers_for_project, unpark_storage_full_all,
    unpark_storage_full_for_project,
};
pub use gradient_git_host::github_app::*;
pub use gradient_git_host::reporter::*;

/// A linker is dropping an rlib that nothing mentions, registry entries included. This call is
/// pulling the crate in for its `gradient_db::sql!` statements to reach the plan gate's registry.
pub const fn link() {}
