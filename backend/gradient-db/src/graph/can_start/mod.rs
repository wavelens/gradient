/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! `blocking_deps` is moved and not derived.
//! Every ripple must be driven by a transition, never by a state.
//! A parent moved past zero is never satisfying `= 0` again.
//!
//! `blocking_deps` must not get a `CHECK (blocking_deps >= 0)` constraint.
//! A ripple is passing through intermediate values inside its own transaction.
//!
//! Fetchable dependencies still block every parent with an ID above `last_unblocked_parent_id`
//! and a single transaction can move that position by at most `MAX_PARENT_EDGES_PER_UNBLOCK` edges.

mod early;
mod fetchable;
mod later_builds;
mod lock;
mod need;
mod queue;
mod repair;
#[cfg(test)]
mod test_rows;

pub use early::{
    MAX_PARENT_BUILDS_PER_BATCH, ParentWithPendingInputs, find_startable_parent_builds,
};
#[cfg(test)]
pub(crate) use fetchable::tests::{
    db_with_unfetchable_cached_derivation, insert_dependent_parent_builds,
    mark_dependency_fetchable_once, parent_blocking_deps,
};
pub use fetchable::{
    FetchableStatusChangesAndNewlyMarkedDerivations, MAX_PARENT_EDGES_PER_UNBLOCK,
    advance_fetchable, became_fetchable, find_unblock_dependency_ids, lost_fetchability,
    queue_builds_for_stored_sources, seed_blocking_deps, unblock_parent_builds,
};
pub use later_builds::{
    MAX_LATER_BUILDS_PER_DERIVATION, WaitingBuildWithInputs, find_later_builds_with_status,
};
pub use lock::{
    SeedLock, SharedBuildLock, lock_seed_shared_builds, lock_shared_builds,
    lock_shared_builds_for_batch,
};
pub(crate) use lock::{ids, lock_unavailable};
pub use need::{
    BudgetedNeedUpdate, NeedMoved, SettledNeed, gain_and_settle_need,
    gain_and_update_and_settle_need, recheck_forgotten_need, recount_wanted,
    run_and_track_lost_need, settle_created, settle_need_with_open_dependency, settle_skipped,
    update_adopt_unchanged_and_settle_need, update_and_settle_need,
    update_and_settle_need_with_advisory_key_limit,
};
pub(crate) use need::{settle_need, update_need, wanted_by_its_evaluation};
pub use queue::{
    clear_inputs_recorded_of_derivations, promote, promote_closure, unpromote_ungated,
};
pub use repair::{
    RepairedFetchable, SWEEP_CHUNKS_PER_TRANSACTION, SWEEP_LOCK_CHUNK,
    UnpromotedAndPromotedStatusTransitions, can_start_scope,
    has_fetchable_dependency_awaiting_unblock, recount_blocking_deps_for_derivation_ids,
    repair_all_shared_build_start_gate_states, repair_fetchable,
};
