/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::ApplyInput;
use gradient_db::evaluations::branch::is_superseded_by_active_evaluation;
use gradient_db::lookup::by_id;
use gradient_types::*;
use sea_orm::ConnectionTrait;

pub(super) async fn skip_for_same_commit<C: ConnectionTrait>(
    db: &C,
    task: &MTask,
    input: &ApplyInput,
    in_flight: Option<&MEvaluation>,
    newest: Option<&MEvaluation>,
) -> Result<bool, sea_orm::DbErr> {
    let dedup_applies = !input.manual
        && !task.force_evaluation
        && !input.trigger_type.starts_evaluation_on_evaluated_head();
    if !dedup_applies {
        return Ok(false);
    }

    for evaluation in [in_flight, newest].into_iter().flatten() {
        if let Some(commit) = by_id::<ECommit, _>(db, evaluation.commit).await?
            && commit.hash == input.commit_hash
        {
            return Ok(true);
        }
    }

    is_superseded_by_active_evaluation(db, task.id, &input.branch, &input.commit_hash).await
}
