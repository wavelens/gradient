/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::ApplyInput;
use crate::abort::{AbortKind, abort_evaluation};
use gradient_db::evaluations::branch::{active_on_branch, evaluation_for_commit_on_branch};
use gradient_db::status::EvaluationAbortReasonWithUserIdAndReplacementId;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::branch_key::NO_BRANCH;
use gradient_types::events::EventBus;
use gradient_types::triggers::ConcurrencyPolicy;
use gradient_types::*;
use sea_orm::{ConnectionTrait, TransactionTrait};

pub(super) struct ConcurrencyDecision {
    pub concurrent_flag: bool,
    pub aborted_evaluations: Vec<(EvaluationId, bool)>,
}

pub(super) async fn resolve_concurrency<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    bus: &EventBus,
    task: &MTask,
    input: &ApplyInput,
    mut in_flight: Option<MEvaluation>,
) -> Result<Option<ConcurrencyDecision>, sea_orm::DbErr> {
    let concurrency = task.concurrency;

    let mut aborted_evaluations = abort_superseded_queued_evaluations(db, bus, task, input).await?;
    if in_flight
        .as_ref()
        .is_some_and(|e| aborted_evaluations.iter().any(|(id, _)| *id == e.id))
    {
        in_flight = None;
    }

    let concurrent_flag = match concurrency {
        ConcurrencyPolicy::All => true,
        ConcurrencyPolicy::Auto => in_flight.is_some(),
        ConcurrencyPolicy::HardAbort | ConcurrencyPolicy::SoftAbort | ConcurrencyPolicy::Skip => {
            false
        }
    };

    if !concurrent_flag && let Some(running) = in_flight {
        let superseded = EvaluationAbortReasonWithUserIdAndReplacementId::superseded(None);
        match concurrency {
            ConcurrencyPolicy::Skip => return Ok(None),
            ConcurrencyPolicy::HardAbort => {
                let hard_abort =
                    abort_evaluation(db, bus, running.id, AbortKind::Hard, superseded).await?;
                aborted_evaluations.push((running.id, hard_abort));
            }
            ConcurrencyPolicy::SoftAbort => {
                abort_evaluation(db, bus, running.id, AbortKind::Soft, superseded).await?;
                aborted_evaluations.push((running.id, false));
            }
            ConcurrencyPolicy::All | ConcurrencyPolicy::Auto => {}
        }
    }

    Ok(Some(ConcurrencyDecision {
        concurrent_flag,
        aborted_evaluations,
    }))
}

/// Only auto triggers abort the queued evaluations of a branch and only for a commit without an
/// evaluation yet. Manual start never aborts a queued evaluation. A later push can abort a queued
/// manual run. Newer and older follow arrival order, same as `supersede.rs`. Git ancestry checks
/// need a network call while the lock on the task row is active. Push timestamps and the before
/// hash are missing or unreliable for polling, manual runs and force pushes.
async fn abort_superseded_queued_evaluations<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    bus: &EventBus,
    task: &MTask,
    input: &ApplyInput,
) -> Result<Vec<(EvaluationId, bool)>, sea_orm::DbErr> {
    if task.concurrency != ConcurrencyPolicy::Auto || input.branch == NO_BRANCH || input.manual {
        return Ok(Vec::new());
    }
    if evaluation_for_commit_on_branch(db, task.id, &input.branch, &input.commit_hash)
        .await?
        .is_some()
    {
        return Ok(Vec::new());
    }

    let mut aborted = Vec::new();
    for queued in active_on_branch(db, task.id, &input.branch)
        .await?
        .into_iter()
        .filter(|e| e.status == EvaluationStatus::Queued)
    {
        let superseded = EvaluationAbortReasonWithUserIdAndReplacementId::superseded(None);
        if abort_evaluation(db, bus, queued.id, AbortKind::Hard, superseded).await? {
            aborted.push((queued.id, true));
        }
    }
    Ok(aborted)
}

pub(super) fn find_newest_waiting_evaluation_that_newer_trigger_can_replace(
    newest: Option<&MEvaluation>,
) -> Option<EvaluationId> {
    let newest = newest?;
    let replaceable = newest.status == EvaluationStatus::Waiting
        && WaitingReason::from_status_and_json_if_waiting(
            newest.status,
            newest.waiting_reason.as_ref(),
        )
        .is_some_and(|reason| reason.can_be_replaced_by_newer_trigger());
    replaceable.then_some(newest.id)
}

pub(super) async fn abort_superseded_waiting_evaluation<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    bus: &EventBus,
    waiting: EvaluationId,
) -> Result<bool, sea_orm::DbErr> {
    let superseded = EvaluationAbortReasonWithUserIdAndReplacementId::superseded(None);
    abort_evaluation(db, bus, waiting, AbortKind::Hard, superseded).await
}
