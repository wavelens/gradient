/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::permissions::Permission;
use crate::refusal::{Refusal, RefusalStatus};

#[derive(Debug, thiserror::Error)]
pub(crate) enum EvaluationRefusal {
    #[error("The evaluation is still running")]
    StillRunning,
    #[error("The evaluation has already finished")]
    EvaluationAlreadyFinished,
    #[error("The evaluation belongs to no task")]
    WithoutTask,
    #[error("Another evaluation of the task is running")]
    TaskAlreadyEvaluating,
    #[error("The build for this SBOM evaluation no longer exists. A restart is impossible.")]
    BuildEvaluationDeleted,
    #[error("Instance context requires the ManageWorkers permission")]
    ManageWorkersRequired,
    #[error("Too many reports are in progress. Try again in a few minutes.")]
    ReportLimitReached,
}

impl Refusal for EvaluationRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::StillRunning
            | Self::EvaluationAlreadyFinished
            | Self::WithoutTask
            | Self::TaskAlreadyEvaluating
            | Self::BuildEvaluationDeleted => RefusalStatus::Conflict,
            Self::ManageWorkersRequired => RefusalStatus::Forbidden,
            Self::ReportLimitReached => RefusalStatus::TooManyRequests,
        }
    }

    fn missing_permission_wire_names(&self) -> Vec<&'static str> {
        match self {
            Self::ManageWorkersRequired => vec![Permission::ManageWorkers.as_wire_name()],
            Self::StillRunning
            | Self::EvaluationAlreadyFinished
            | Self::WithoutTask
            | Self::TaskAlreadyEvaluating
            | Self::BuildEvaluationDeleted
            | Self::ReportLimitReached => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::EvaluationRefusal;
    use crate::error::WebError;

    #[test]
    fn a_restart_without_the_build_is_a_conflict_that_names_the_restart() {
        let message = EvaluationRefusal::BuildEvaluationDeleted.to_string();
        let answer = WebError::from(EvaluationRefusal::BuildEvaluationDeleted);

        assert_eq!(answer.status(), StatusCode::CONFLICT);
        assert!(message.contains("restart"), "{message}");
    }
}
