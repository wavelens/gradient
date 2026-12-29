/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod drv_recovery;
mod flake_snapshot;
mod input_update;
mod new_evaluation;
mod restart;

use thiserror::Error;

pub use drv_recovery::trigger_drv_recovery;
pub use input_update::{
    InputUpdateOutcome, InputUpdateStart, fan_out_expansion, maybe_trigger_input_update,
};
pub use new_evaluation::{PullRequestContext, StartedBy, trigger_evaluation};
pub use restart::trigger_evaluation_retry;

#[derive(Debug, Error)]
pub enum TriggerError {
    #[error("evaluation already in progress for this task")]
    AlreadyInProgress,
    #[error("database error: {0}")]
    Db(#[from] sea_orm::DbErr),
}

#[cfg(test)]
mod tests;
