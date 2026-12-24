/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::dispatched_job::{DispatchedJobKind, DispatchedJobOutcome};
use gradient_entity::evaluation::{AbortReason, EvaluationKind, EvaluationStatus};
use gradient_types::EvaluationId;
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LostCompletion {
    pub evaluation: EvaluationId,
    pub status: EvaluationStatus,
    pub outcome: DispatchedJobOutcome,
    pub fetching: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, FromQueryResult)]
pub struct UnstoppedAbortedEvaluation {
    pub evaluation: EvaluationId,
    pub superseded: bool,
}

/// Two times matter for the grace. One is `evaluation.updated_at`, which status writes update.
/// The other is the close time of the latest row of eval dispatch. Keep the grace above the RPC
/// timeout of the graph writer. Otherwise a transition in flight or a requeued transition can look
/// lost.
fn lost_eval_completions_sql(grace_secs: i64) -> String {
    format!(
        "SELECT ev.id AS evaluation, ev.status AS status, dj.outcome AS outcome \
         FROM evaluation ev \
         JOIN LATERAL ( \
           SELECT outcome, finished_at FROM dispatched_job \
           WHERE evaluation_id = ev.id AND kind = {eval_kind} \
           ORDER BY dispatched_at DESC LIMIT 1 \
         ) dj ON TRUE \
         WHERE ev.status IN ({evaluating}, {fetching}) \
           AND dj.finished_at < (now() AT TIME ZONE 'UTC') - make_interval(secs => {grace_secs}) \
           AND dj.outcome IS NOT NULL \
           AND ev.updated_at < (now() AT TIME ZONE 'UTC') - make_interval(secs => {grace_secs})",
        eval_kind = i16::from(DispatchedJobKind::Eval),
        evaluating = crate::sql::status::eval_in(&EvaluationStatus::EVALUATING),
        fetching = i32::from(EvaluationStatus::Fetching),
    )
}

fn ssh_evaluations_without_process_sql(grace_secs: i64) -> String {
    format!(
        "SELECT ev.id AS evaluation FROM evaluation ev \
         WHERE ev.kind = {ssh} AND ev.status = {evaluating} \
           AND ev.updated_at < (now() AT TIME ZONE 'UTC') - make_interval(secs => {grace_secs}) \
           AND NOT EXISTS (SELECT 1 FROM evaluation_hold h WHERE h.evaluation = ev.id)",
        ssh = i32::from(EvaluationKind::Ssh),
        evaluating = i32::from(EvaluationStatus::EvaluatingDerivation),
    )
}

fn aborted_evaluations_with_unstopped_jobs_sql(grace_secs: i64) -> String {
    format!(
        "SELECT ev.id AS evaluation, \
                COALESCE(ev.abort_reason = {superseded}, false) AS superseded \
         FROM evaluation ev \
         WHERE ev.abort_pending AND ev.status = {aborted} \
           AND ev.finished_at < (now() AT TIME ZONE 'UTC') - make_interval(secs => {grace_secs}) \
         ORDER BY ev.id",
        superseded = i32::from(AbortReason::Superseded),
        aborted = i32::from(EvaluationStatus::Aborted),
    )
}

crate::sql_fn! {
    LOST_EVAL_COMPLETIONS = || lost_eval_completions_sql(900),
        params = [],
        tier = Sweep;

    SSH_EVALUATIONS_WITHOUT_PROCESS = || ssh_evaluations_without_process_sql(900),
        params = [],
        tier = Sweep;

    ABORTED_EVALUATIONS_WITH_UNSTOPPED_JOBS = || aborted_evaluations_with_unstopped_jobs_sql(60),
        params = [],
        tier = Sweep;
}

pub async fn lost_eval_completions<C: ConnectionTrait>(
    db: &C,
    grace_secs: i64,
) -> Result<Vec<LostCompletion>, DbErr> {
    // `grace_secs` is baked into the text instead of bound.
    // The exemplar above is then the shape the plan gate is checking.
    let rows = db
        .query_all_raw(LOST_EVAL_COMPLETIONS.bind_built(lost_eval_completions_sql(grace_secs), []))
        .await?;

    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let evaluation = r.try_get::<uuid::Uuid>("", "evaluation").ok()?;
            let outcome =
                DispatchedJobOutcome::try_from(r.try_get::<i16>("", "outcome").ok()?).ok()?;
            let status = EvaluationStatus::try_from(r.try_get::<i32>("", "status").ok()?).ok()?;
            Some(LostCompletion {
                evaluation: EvaluationId::new(evaluation),
                status,
                outcome,
                fetching: r.try_get("", "fetching").ok()?,
            })
        })
        .collect())
}

pub async fn find_ssh_evaluations_without_process<C: ConnectionTrait>(
    db: &C,
    grace_secs: i64,
) -> Result<Vec<EvaluationId>, DbErr> {
    let query = SSH_EVALUATIONS_WITHOUT_PROCESS
        .bind_built(ssh_evaluations_without_process_sql(grace_secs), []);
    db.query_all_raw(query)
        .await?
        .into_iter()
        .map(|row| {
            row.try_get::<uuid::Uuid>("", "evaluation")
                .map(EvaluationId::new)
        })
        .collect()
}

pub async fn find_aborted_evaluations_with_unstopped_jobs<C: ConnectionTrait>(
    db: &C,
    grace_secs: i64,
) -> Result<Vec<UnstoppedAbortedEvaluation>, DbErr> {
    let query = ABORTED_EVALUATIONS_WITH_UNSTOPPED_JOBS
        .bind_built(aborted_evaluations_with_unstopped_jobs_sql(grace_secs), []);
    UnstoppedAbortedEvaluation::find_by_statement(query)
        .all(db)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::shape::shape;

    #[tokio::test]
    async fn a_closed_dispatch_counts_while_fetching_and_while_evaluating() {
        let long_ago = gradient_types::now() - chrono::Duration::hours(1);
        let ids: Vec<EvaluationId> = (0..4).map(|_| EvaluationId::now_v7()).collect();
        let [
            fetching_abandoned,
            fetching_completed,
            evaluating_abandoned,
            evaluating_failed,
        ] = ids[..]
        else {
            unreachable!()
        };
        let cases = [
            (
                fetching_abandoned,
                EvaluationStatus::Fetching,
                DispatchedJobOutcome::Abandoned,
            ),
            (
                fetching_completed,
                EvaluationStatus::Fetching,
                DispatchedJobOutcome::Completed,
            ),
            (
                evaluating_abandoned,
                EvaluationStatus::EvaluatingFlake,
                DispatchedJobOutcome::Abandoned,
            ),
            (
                evaluating_failed,
                EvaluationStatus::EvaluatingDerivation,
                DispatchedJobOutcome::Failed,
            ),
        ];
        let db = cases
            .into_iter()
            .fold(shape(), |shape, (evaluation, status, outcome)| {
                shape
                    .evaluation(evaluation)
                    .evaluation_status(status)
                    .updated_at(long_ago)
                    .eval_assignment()
                    .assignment_option(|a| {
                        a.finished_at = Some(long_ago);
                        a.outcome = Some(outcome);
                    })
            })
            .into_database()
            .await;

        let mut lost = lost_eval_completions(&db.connection(), 900)
            .await
            .expect("the watchdog query runs");

        db.finish().await;
        lost.sort_by_key(|l| l.evaluation);
        let mut expected = vec![
            LostCompletion {
                evaluation: fetching_abandoned,
                status: EvaluationStatus::Fetching,
                outcome: DispatchedJobOutcome::Abandoned,
                fetching: true,
            },
            LostCompletion {
                evaluation: fetching_completed,
                outcome: DispatchedJobOutcome::Completed,
                fetching: true,
            },
            LostCompletion {
                evaluation: fetching_completed,
                status: EvaluationStatus::Fetching,
                outcome: DispatchedJobOutcome::Completed,
            },
            LostCompletion {
                evaluation: evaluating_abandoned,
                status: EvaluationStatus::EvaluatingFlake,
                outcome: DispatchedJobOutcome::Abandoned,
                fetching: false,
            },
            LostCompletion {
                evaluation: evaluating_failed,
                status: EvaluationStatus::EvaluatingDerivation,
                outcome: DispatchedJobOutcome::Failed,
                fetching: false,
            },
        ];
        expected.sort_by_key(|l| l.evaluation);
        assert_eq!(lost, expected);
    }

    #[tokio::test]
    async fn only_an_old_pending_abort_has_unstopped_jobs() {
        let long_ago = gradient_types::now() - chrono::Duration::hours(1);
        let [by_user, superseded, recent, stopped] =
            std::array::from_fn(|_| EvaluationId::now_v7());
        let db = [
            (by_user, AbortReason::User, long_ago, true),
            (superseded, AbortReason::Superseded, long_ago, true),
            (recent, AbortReason::User, gradient_types::now(), true),
            (stopped, AbortReason::User, long_ago, false),
        ]
        .into_iter()
        .fold(shape(), |shape, (evaluation, reason, finished, pending)| {
            shape
                .evaluation(evaluation)
                .evaluation_status(EvaluationStatus::Aborted)
                .evaluation_option(|e| {
                    e.abort_reason = Some(reason);
                    e.finished_at = Some(finished);
                    e.abort_pending = pending;
                })
        })
        .into_database()
        .await;

        let found = find_aborted_evaluations_with_unstopped_jobs(&db.connection(), 60)
            .await
            .expect("the query runs");

        db.finish().await;
        let mut expected = vec![
            UnstoppedAbortedEvaluation {
                evaluation: by_user,
                superseded: false,
            },
            UnstoppedAbortedEvaluation {
                evaluation: superseded,
                superseded: true,
            },
        ];
        expected.sort_by_key(|row| row.evaluation);
        assert_eq!(found, expected);
    }

    #[tokio::test]
    async fn only_an_old_ssh_evaluation_without_a_hold_has_no_process() {
        let long_ago = gradient_types::now() - chrono::Duration::hours(1);
        let [stopped, held, recent, building, other_kind] =
            std::array::from_fn(|_| EvaluationId::now_v7());
        let db = [
            (
                stopped,
                EvaluationKind::Ssh,
                EvaluationStatus::EvaluatingDerivation,
                long_ago,
            ),
            (
                held,
                EvaluationKind::Ssh,
                EvaluationStatus::EvaluatingDerivation,
                long_ago,
            ),
            (
                recent,
                EvaluationKind::Ssh,
                EvaluationStatus::EvaluatingDerivation,
                gradient_types::now(),
            ),
            (
                building,
                EvaluationKind::Ssh,
                EvaluationStatus::Building,
                long_ago,
            ),
            (
                other_kind,
                EvaluationKind::Normal,
                EvaluationStatus::EvaluatingDerivation,
                long_ago,
            ),
        ]
        .into_iter()
        .fold(shape(), |shape, (evaluation, kind, status, updated_at)| {
            shape
                .evaluation(evaluation)
                .evaluation_kind(kind)
                .evaluation_status(status)
                .updated_at(updated_at)
        })
        .into_database()
        .await;
        db.execute(&format!(
            "INSERT INTO evaluation_hold (evaluation, server_instance, created_at) \
             VALUES ('{held}', '{held}', now() AT TIME ZONE 'UTC')"
        ))
        .await;

        let found = find_ssh_evaluations_without_process(&db.connection(), 900)
            .await
            .expect("the query runs");

        db.finish().await;
        assert_eq!(found, [stopped]);
    }
}
