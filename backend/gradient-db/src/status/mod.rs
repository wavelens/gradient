/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod abort;
mod build_completion;
pub mod build_log_upload;
mod derivation_build_status;
mod effects;
mod eval_finalize;
mod evaluation_build;
mod evaluation_message;
mod evaluation_status;
pub mod log_tail;
pub mod logging;

pub use abort::{
    abort_eval_shared_builds, abort_evaluation_build_jobs, clear_abort_marker,
    release_evaluation_need,
};
pub use build_completion::{
    CompletedDerivationsStatusChangesAndSubstituteLogs, CompletionCheckBuildSet, SubstituteLog,
    building_derivations_for_output_path_hashes, complete_builds,
    find_needed_output_paths_missing_from_store_by_build,
};
pub use derivation_build_status::{
    announce_entry_point_statuses, build_change, notify_build_status_for_derivations,
    update_derivation_build_status,
};
pub use effects::{TransitionChange, collapse_transitions, emit_transition_effects};
pub use eval_finalize::{
    check_evaluation_done, count_evaluation_errors, finalize_evals_for_derivations,
    settle_without_builds,
};
pub use evaluation_build::{
    BuildRefusal, abort_build_for_all_evaluations, abort_evaluation_build, retry_evaluation_build,
    wanted_again,
};
pub use evaluation_message::{EvaluationFailure, EvaluationWarning};
pub use evaluation_status::{
    EvaluationAbortReasonWithUserIdAndReplacementId, EvaluationAborter,
    abort_waiting_evaluation_if_unchanged, change_evaluation_status, evaluation_change,
    load_running_evaluations_with_job_can_finish, mark_evaluation_aborted,
    publish_evaluation_status, reopen_evaluation_for_exec_job, report_evaluation_status,
    set_evaluation_waiting_without_open_dispatch, stamp_superseded_by_on_aborted_evaluations,
    store_status_event, update_evaluation_status, update_evaluation_status_with_error,
};
pub use logging::{
    PhaseSubjectKind, enqueue_log_finalize, finalize_build_log, insert_evaluation_messages,
    insert_worker_message, record_phase_event, record_phase_events, report_worker_message,
};
