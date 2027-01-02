/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::graph::repair::RepairScope;
use crate::graph::{
    predicates::{
        aborted_in_evaluation, failure_spreads_predicate, failure_spreads_via_reference_predicate,
        settled_incomplete_predicate,
    },
    walks::{
        ClosureDirection, bounded_dependency_closure_cte_body, dependency_closure_cte_body,
        eval_closure_cte, eval_closure_cte_body,
    },
};
use crate::sql::StatusWrite;
use crate::status::TransitionChange;

use super::transitions::returned_transitions;
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::{DerivationId, EvaluationId};
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait, Value};
use std::sync::LazyLock;

/// Automatic repair must not requeue a failure that had no change. The builder exited with a
/// non-zero status, the build reached its time limit, or a writable cache had no free output
/// space. Otherwise workers build again and repeat the same failure.
fn build_failure_repeats(alias: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM build_attempt ba WHERE ba.derivation_build = {alias}.id \
         AND ba.outcome = {outcome} \
         AND ba.reason IN ({builder_exit}, {cache_full}, {wall_clock}, {silent}))",
        outcome = crate::sql::status::attempt_outcome(AttemptOutcome::Failed),
        builder_exit = crate::sql::status::attempt_reason(AttemptFailureReason::BuilderNonzero),
        cache_full = crate::sql::status::attempt_reason(AttemptFailureReason::DiskFull),
        wall_clock = crate::sql::status::attempt_reason(AttemptFailureReason::WallClockTimeout),
        silent = crate::sql::status::attempt_reason(AttemptFailureReason::SilentTimeout),
    )
}

const FAILED_BY_BUILD_STATUSES: [BuildStatus; 2] =
    [BuildStatus::FailedPermanent, BuildStatus::FailedTimeout];

fn build_retry_limit_reached(alias: &str, max_attempts: &str) -> String {
    format!(
        "({alias}.status IN ({own}) AND {alias}.attempt + 1 >= {max_attempts})",
        own = crate::sql::status::build_in(&FAILED_BY_BUILD_STATUSES),
    )
}

/// Automatic requeues for a failure of the build itself consume one attempt, the same as a transient retry.
/// The repair pass can rebuild a failing build forever when the requeue does not consume an attempt.
fn automatic_requeue_attempt_sql() -> String {
    format!(
        "CASE WHEN db.status IN ({own}) THEN db.attempt + 1 ELSE db.attempt END",
        own = crate::sql::status::build_in(&FAILED_BY_BUILD_STATUSES),
    )
}

/// This statement must run inside [`crate::graph::walks::begin_walk`].
/// The plan gate is proving it with that `work_mem`.
/// A plain connection is planning against the default instead.
pub async fn requeue_failed_shared_builds<C>(
    db: &C,
    derivations: &[DerivationId],
    max_attempts: u32,
) -> Result<Vec<TransitionChange>, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let mut changes = Vec::new();
    for chunk in derivations.chunks(crate::IN_CHUNK_SIZE) {
        let ids: Vec<uuid::Uuid> = chunk.iter().map(|d| d.into_inner()).collect();
        let walk = crate::graph::walks::begin_walk(db, &REQUEUE_FAILED_SHARED_BUILDS).await?;
        let rows = walk
            .query_all_raw(
                REQUEUE_FAILED_SHARED_BUILDS.bind([ids.into(), i64::from(max_attempts).into()]),
            )
            .await?;
        walk.commit().await?;
        changes.extend(returned_transitions(rows));
    }

    Ok(changes)
}

fn requeue_ctes(closure_seed: &str, max_attempts: &str) -> String {
    let repeats = build_failure_repeats("dbf");
    let exhausted = build_retry_limit_reached("dbf", max_attempts);
    format!(
        "WITH RECURSIVE {closure},\n    {blocked}",
        closure =
            dependency_closure_cte_body("closure", closure_seed, ClosureDirection::Dependencies,),
        blocked = bounded_dependency_closure_cte_body(
            "requeue_skipped_rows",
            &format!(
                "SELECT dbf.derivation FROM derivation_build dbf \
                 WHERE dbf.derivation IN (SELECT derivation FROM closure) \
                 AND ({repeats} OR {exhausted})"
            ),
            ClosureDirection::WantedBy,
            &failure_spreads_predicate("e"),
            Some(&failure_spreads_via_reference_predicate("e")),
            Some("closure"),
        ),
    )
}

pub(super) fn requeue_failed_shared_builds_sql() -> String {
    let ctes = requeue_ctes("SELECT unnest($1::uuid[])", "$2");
    let attempt = automatic_requeue_attempt_sql();
    format!(
        r#"
        {ctes}
        UPDATE derivation_build db
        SET status = {created}, attempt = {attempt}{FORGET_STALE_UPSTREAM_MISS},
            updated_at = (now() AT TIME ZONE 'UTC')
        WHERE db.derivation = ANY($1) AND db.status IN ({requeueable}){SKIP_BLOCKED}
        RETURNING db.derivation, old.status AS from_status, db.status AS to_status
        "#,
        created = crate::sql::status::to(BuildStatus::REQUEUE),
        requeueable = crate::sql::status::from(BuildStatus::REQUEUE),
    )
}

crate::sql_fn! {
    REQUEUE_FAILED_SHARED_BUILDS = requeue_failed_shared_builds_sql,
        params = [DerivationIds(64), Int(3)],
        tier = Walk,
        flags = [Walk],
        status_write = StatusWrite::build(BuildStatus::REQUEUE);
}

#[tracing::instrument(level = "debug", skip_all)]
pub async fn requeue_failed_closure<C>(
    db: &C,
    scope: &RepairScope,
    max_attempts: u32,
) -> Result<Vec<TransitionChange>, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let evaluation = Value::Uuid(Some(scope.evaluation().into_inner()));
    let (query, values) = match scope {
        RepairScope::Eval(_) | RepairScope::RepairAfterContinuation { .. } => {
            (&REQUEUE_FAILED_CLOSURE_FRESH, vec![evaluation])
        }
        RepairScope::Unstick(_) => (
            &REQUEUE_FAILED_CLOSURE_BLOCKED,
            vec![evaluation, i64::from(max_attempts).into()],
        ),
        RepairScope::Retry(_) => (&REQUEUE_FAILED_CLOSURE_ALL, vec![evaluation]),
        RepairScope::RestartRequested { requested, .. } => {
            let requested: Vec<uuid::Uuid> = requested.iter().map(|d| d.into_inner()).collect();
            (
                &RESET_FAILED_IN_CLOSURE_SQL,
                vec![evaluation, requested.into()],
            )
        }
    };
    let walk = crate::graph::walks::begin_walk(db, query).await?;
    let rows = walk.query_all_raw(query.bind(values)).await?;
    walk.commit().await?;

    Ok(returned_transitions(rows))
}

const FORGET_STALE_UPSTREAM_MISS: &str = ", probed = (db.probed AND (db.cache_available \
     OR COALESCE(db.probed_at > (now() AT TIME ZONE 'UTC') - interval '1 hour', false)))";
const FORGET_UPSTREAM_MISS: &str = ", probed = (db.probed AND db.cache_available)";

/// Drive the write from every failed shared build. A probe per closure member is a second walk.
fn requeue_closure_update(blocked: &str, upstream_answer: &str, attempt: &str) -> String {
    format!(
        r#"
        UPDATE derivation_build db
        SET status = {created}, attempt = {attempt}{upstream_answer},
            updated_at = (now() AT TIME ZONE 'UTC')
        FROM (SELECT f.derivation FROM derivation_build f
              WHERE f.status IN ({requeueable})
                AND f.derivation IN (SELECT derivation FROM closure)) failed
        WHERE db.derivation = failed.derivation AND db.status IN ({requeueable}){blocked}
        RETURNING db.derivation, old.status AS from_status, db.status AS to_status
        "#,
        created = crate::sql::status::to(BuildStatus::REQUEUE),
        requeueable = crate::sql::status::from(BuildStatus::REQUEUE),
    )
}

/// Tasks with `retry_failed_builds` off keep permanent failures and timeouts until the user
/// retries.
fn kept_failed_cte_body() -> String {
    let kept_permanent = format!(
        "SELECT kf.derivation FROM derivation_build kf \
         WHERE kf.status IN ({own}) AND kf.derivation IN (SELECT derivation FROM closure) \
           AND EXISTS (SELECT 1 FROM evaluation e JOIN task t ON t.id = e.task \
                       WHERE e.id = $1 AND NOT t.retry_failed_builds)",
        own = crate::sql::status::build_in(&FAILED_BY_BUILD_STATUSES),
    );
    bounded_dependency_closure_cte_body(
        "kept_failed",
        &format!(
            "SELECT derivation FROM ({aborted} UNION {kept_permanent}) seed",
            aborted = aborted_in_evaluation("$1"),
        ),
        ClosureDirection::WantedBy,
        &failure_spreads_predicate("e"),
        Some(&failure_spreads_via_reference_predicate("e")),
        Some("closure"),
    )
}

const SKIP_KEPT: &str =
    "\n          AND NOT EXISTS (SELECT 1 FROM kept_failed x WHERE x.derivation = db.derivation)";
const SKIP_BLOCKED: &str = "\n          AND NOT EXISTS \
     (SELECT 1 FROM requeue_skipped_rows x WHERE x.derivation = db.derivation)";

/// The repair step can check the evaluation status before this update. Another server can abort the
/// evaluation and its builds in between. The condition can read both statuses inside the snapshot
/// of the update, so no row lock is necessary.
static SKIP_ABORTED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "\n          AND NOT EXISTS \
         (SELECT 1 FROM evaluation ended WHERE ended.id = $1 AND ended.status = {aborted})",
        aborted = crate::sql::status::eval(EvaluationStatus::Aborted),
    )
});

fn requeue_failed_closure_fresh_sql() -> String {
    format!(
        "{},\n    {}\n{}",
        eval_closure_cte(),
        kept_failed_cte_body(),
        requeue_closure_update(
            &format!("{SKIP_KEPT}{}", *SKIP_ABORTED),
            FORGET_STALE_UPSTREAM_MISS,
            "0",
        ),
    )
}

fn reset_failed_in_closure_sql() -> String {
    format!(
        "WITH RECURSIVE {},\n    {}\n{}",
        dependency_closure_cte_body(
            "closure",
            "SELECT unnest($2::uuid[])",
            ClosureDirection::Dependencies,
        ),
        kept_failed_cte_body(),
        requeue_closure_update(
            &format!("{SKIP_KEPT}{}", *SKIP_ABORTED),
            FORGET_STALE_UPSTREAM_MISS,
            "0",
        ),
    )
}

fn requeue_failed_closure_all_sql() -> String {
    format!(
        "{}\n{}",
        eval_closure_cte(),
        requeue_closure_update("", FORGET_UPSTREAM_MISS, "0")
    )
}

pub(super) fn requeue_failed_closure_blocked_sql() -> String {
    format!(
        "{},\n    {}\n{}",
        requeue_ctes(
            "SELECT bj.derivation FROM build_job bj WHERE bj.evaluation = $1",
            "$2"
        ),
        kept_failed_cte_body(),
        requeue_closure_update(
            &format!("{SKIP_BLOCKED}{SKIP_KEPT}"),
            FORGET_STALE_UPSTREAM_MISS,
            &automatic_requeue_attempt_sql(),
        ),
    )
}

/// Bypass the `build_failure_repeats` block: the user asked for the rebuild.
fn retry_build_closure_sql() -> String {
    let dependency_failed = crate::sql::status::build(BuildStatus::DependencyFailed);
    let retryable = crate::sql::status::build_in(&BuildStatus::RETRYABLE);
    let failed_step = |spreads: &str, side: &str, statuses: &str| {
        format!(
            "{spreads} AND EXISTS (SELECT 1 FROM derivation_build p \
             WHERE p.derivation = {side} AND (p.status IN ({statuses}) OR {incomplete}))",
            incomplete = settled_incomplete_predicate("p"),
        )
    };
    let (build_spreads, reference_spreads) = (
        failure_spreads_predicate("e"),
        failure_spreads_via_reference_predicate("e"),
    );
    let causes_statuses = format!("{dependency_failed}, {retryable}");
    let dependents_statuses = dependency_failed.to_string();
    let causes = bounded_dependency_closure_cte_body(
        "causes",
        "SELECT $2::uuid",
        ClosureDirection::Dependencies,
        &failed_step(&build_spreads, "e.dependency", &causes_statuses),
        Some(&failed_step(
            &reference_spreads,
            "e.dependency",
            &causes_statuses,
        )),
        Some("closure"),
    );
    let dependents = bounded_dependency_closure_cte_body(
        "dependents",
        "SELECT derivation FROM retried",
        ClosureDirection::WantedBy,
        &failed_step(&build_spreads, "e.derivation", &dependents_statuses),
        Some(&failed_step(
            &reference_spreads,
            "e.derivation",
            &dependents_statuses,
        )),
        Some("closure"),
    );
    format!(
        r#"
        WITH RECURSIVE {closure},
        {causes},
        retried AS (
            SELECT c.derivation FROM causes c
            JOIN derivation_build f ON f.derivation = c.derivation
            WHERE f.status IN ({retryable})
        ),
        {dependents}
        UPDATE derivation_build db
        SET status = {created}, attempt = 0{FORGET_UPSTREAM_MISS},
            updated_at = (now() AT TIME ZONE 'UTC')
        WHERE db.derivation IN (SELECT derivation FROM dependents)
          AND (db.status = {dependency_failed}
               OR (db.status IN ({retryable})
                   AND db.derivation IN (SELECT derivation FROM retried)))
        RETURNING db.derivation, old.status AS from_status, db.status AS to_status
        "#,
        closure = eval_closure_cte_body(),
        created = crate::sql::status::to(BuildStatus::REQUEUE),
    )
}

pub async fn retry_build_closure<C>(
    db: &C,
    evaluation: EvaluationId,
    derivation: DerivationId,
) -> Result<Vec<TransitionChange>, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let walk = crate::graph::walks::begin_walk(db, &RETRY_BUILD_CLOSURE).await?;
    let rows = walk
        .query_all_raw(RETRY_BUILD_CLOSURE.bind([
            Value::Uuid(Some(evaluation.into_inner())),
            Value::Uuid(Some(derivation.into_inner())),
        ]))
        .await?;
    walk.commit().await?;

    Ok(returned_transitions(rows))
}

pub(super) fn requeue_failed_import_closure_sql() -> String {
    format!(
        "{}\n{}",
        requeue_ctes("SELECT unnest($1::uuid[])", "$2"),
        requeue_closure_update(
            SKIP_BLOCKED,
            FORGET_STALE_UPSTREAM_MISS,
            &automatic_requeue_attempt_sql(),
        ),
    )
}

pub async fn requeue_failed_import_closure<C>(
    db: &C,
    derivations: &[DerivationId],
    max_attempts: u32,
) -> Result<Vec<TransitionChange>, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let mut changes = Vec::new();
    for chunk in derivations.chunks(crate::IN_CHUNK_SIZE) {
        let ids: Vec<uuid::Uuid> = chunk.iter().map(|d| d.into_inner()).collect();
        let walk = crate::graph::walks::begin_walk(db, &REQUEUE_FAILED_IMPORT_CLOSURE).await?;
        let rows = walk
            .query_all_raw(
                REQUEUE_FAILED_IMPORT_CLOSURE.bind([ids.into(), i64::from(max_attempts).into()]),
            )
            .await?;
        walk.commit().await?;
        changes.extend(returned_transitions(rows));
    }

    Ok(changes)
}

crate::sql_fn! {
    REQUEUE_FAILED_IMPORT_CLOSURE = requeue_failed_import_closure_sql,
        params = [DerivationIds(64), Int(3)],
        tier = Walk,
        flags = [Walk],
        status_write = StatusWrite::build(BuildStatus::REQUEUE);

    REQUEUE_FAILED_CLOSURE_FRESH = requeue_failed_closure_fresh_sql,
        params = [EvaluationId],
        tier = Walk,
        budget = crate::sql::Budget::walk().buffers(900_000)
            .because("the same whole-closure walk PROMOTE_CLOSURE_QUERY pays for, taken only \
                      while the closure holds a failed shared build"),
        flags = [Walk, WorkMem16Mb],
        status_write = StatusWrite::build(BuildStatus::REQUEUE);

    RESET_FAILED_IN_CLOSURE_SQL = reset_failed_in_closure_sql,
        params = [EvaluationId, DerivationIds(64)],
        tier = Walk,
        budget = crate::sql::Budget::walk().buffers(900_000)
            .because("the walk of REQUEUE_FAILED_CLOSURE_FRESH, started at the requested builds"),
        flags = [Walk],
        status_write = StatusWrite::build(BuildStatus::REQUEUE);

    REQUEUE_FAILED_CLOSURE_BLOCKED = requeue_failed_closure_blocked_sql,
        params = [EvaluationId, Int(3)],
        tier = Walk,
        budget = crate::sql::Budget::walk().buffers(900_000)
            .because("the same whole-closure walk PROMOTE_CLOSURE_QUERY pays for, taken only \
                      while the closure holds a failed shared build"),
        flags = [Walk],
        status_write = StatusWrite::build(BuildStatus::REQUEUE);

    REQUEUE_FAILED_CLOSURE_ALL = requeue_failed_closure_all_sql,
        params = [EvaluationId],
        tier = Walk,
        budget = crate::sql::Budget::walk().buffers(900_000)
            .because("the same whole-closure walk PROMOTE_CLOSURE_QUERY pays for, taken only \
                      while the closure holds a failed shared build"),
        flags = [Walk],
        status_write = StatusWrite::build(BuildStatus::REQUEUE);

    RETRY_BUILD_CLOSURE = retry_build_closure_sql,
        params = [EvaluationId, DerivationId],
        tier = Walk,
        flags = [Walk],
        status_write = StatusWrite::build(BuildStatus::REQUEUE);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn requeue_failed_shared_builds_restores_timed_out_and_dependency_failed_builds_but_keeps_reproducible_and_out_of_attempts_failures()
     {
        let path = |c: &str| format!("/nix/store/{}-requeue.drv", c.repeat(32));
        let [
            reproducible,
            above_reproducible,
            timed_out,
            above_timed_out,
            fresh_miss,
            stale_hit,
            out_of_attempts,
            failed_download,
        ] = ["1", "2", "3", "4", "5", "6", "7", "8"];
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&path(reproducible))
            .inputs_recorded()
            .job()
            .probed()
            .build_status(BuildStatus::FailedPermanent)
            .attempt(
                AttemptOutcome::Failed,
                Some(AttemptFailureReason::BuilderNonzero),
            )
            .derivation(&path(above_reproducible))
            .inputs_recorded()
            .job()
            .depends_on(&path(reproducible))
            .build_status(BuildStatus::DependencyFailed)
            .derivation(&path(timed_out))
            .inputs_recorded()
            .job()
            .probed()
            .build_status(BuildStatus::FailedTimeout)
            .attempt(
                AttemptOutcome::Failed,
                Some(AttemptFailureReason::WallClockTimeout),
            )
            .derivation(&path(above_timed_out))
            .inputs_recorded()
            .job()
            .depends_on(&path(timed_out))
            .build_status(BuildStatus::DependencyFailed)
            .derivation(&path(fresh_miss))
            .inputs_recorded()
            .job()
            .probed()
            .build_status(BuildStatus::Aborted)
            .derivation(&path(stale_hit))
            .inputs_recorded()
            .job()
            .probed()
            .cache_available()
            .build_status(BuildStatus::Aborted)
            .derivation(&path(out_of_attempts))
            .inputs_recorded()
            .job()
            .probed()
            .build_status(BuildStatus::FailedTimeout)
            .derivation(&path(failed_download))
            .inputs_recorded()
            .job()
            .probed()
            .build_status(BuildStatus::FailedPermanent)
            .into_database()
            .await;
        let keys = [
            reproducible,
            above_reproducible,
            timed_out,
            above_timed_out,
            fresh_miss,
            stale_hit,
            out_of_attempts,
            failed_download,
        ];
        let mut ids = Vec::new();
        for key in keys {
            ids.push(db.id_of(&path(key)).await);
        }
        db.execute(&format!(
            "UPDATE derivation_build SET attempt = CASE WHEN derivation = '{}' THEN 2 ELSE 1 END; \
             UPDATE derivation_build SET probed_at = (now() AT TIME ZONE 'UTC') - interval '2 hours' \
             WHERE derivation IN ('{}', '{}')",
            ids[6], ids[7], ids[5]
        ))
        .await;

        let changes = requeue_failed_shared_builds(&db.connection(), &ids, 3)
            .await
            .unwrap();
        let mut rows = Vec::new();
        for key in keys {
            let row = db.shared_build(&path(key)).await;
            rows.push((row.status, row.attempt, row.probed));
        }
        db.finish().await;

        assert_eq!(changes.len(), 3);
        assert_eq!(
            rows,
            [
                (BuildStatus::FailedPermanent, 1, true),
                (BuildStatus::DependencyFailed, 1, false),
                (BuildStatus::FailedTimeout, 1, true),
                (BuildStatus::DependencyFailed, 1, false),
                (BuildStatus::Created, 1, true),
                (BuildStatus::Created, 1, true),
                (BuildStatus::FailedTimeout, 2, true),
                (BuildStatus::Created, 2, false),
            ]
        );
    }

    #[tokio::test]
    async fn requeue_failed_evaluation_resets_dependency_failed_builds_keeps_above_aborted_and_other_evaluations()
     {
        let path = |c: &str| format!("/nix/store/{}-closure.drv", c.repeat(32));
        let [failed, above_failed, unnamed_timed_out] = ["1", "2", "3"];
        let [aborted, above_aborted, completed, other_failed] = ["4", "5", "6", "7"];
        let evaluation = gradient_types::EvaluationId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .derivation(&path(failed))
            .inputs_recorded()
            .job()
            .build_status(BuildStatus::FailedPermanent)
            .derivation(&path(above_failed))
            .inputs_recorded()
            .job()
            .depends_on(&path(failed))
            .depends_on(&path(unnamed_timed_out))
            .build_status(BuildStatus::DependencyFailed)
            .derivation(&path(unnamed_timed_out))
            .inputs_recorded()
            .build_status(BuildStatus::FailedTimeout)
            .derivation(&path(aborted))
            .inputs_recorded()
            .job()
            .build_status(BuildStatus::Aborted)
            .derivation(&path(above_aborted))
            .inputs_recorded()
            .job()
            .depends_on(&path(aborted))
            .build_status(BuildStatus::DependencyFailed)
            .derivation(&path(completed))
            .inputs_recorded()
            .job()
            .build_status(BuildStatus::Completed)
            .evaluation(gradient_types::EvaluationId::now_v7())
            .derivation(&path(other_failed))
            .inputs_recorded()
            .job()
            .build_status(BuildStatus::FailedPermanent)
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE build_job SET aborted = true WHERE derivation = '{}'; \
             UPDATE task SET retry_failed_builds = false",
            db.id_of(&path(aborted)).await
        ))
        .await;
        let scope = RepairScope::Eval(evaluation);

        let without_retry = requeue_failed_closure(&db.connection(), &scope, 3)
            .await
            .unwrap();
        db.execute("UPDATE task SET retry_failed_builds = true")
            .await;
        let status = db
            .find::<gradient_entity::evaluation::Entity>(evaluation)
            .await
            .unwrap()
            .status;
        let set_status = |status: EvaluationStatus| {
            format!(
                "UPDATE evaluation SET status = {} WHERE id = '{evaluation}'",
                i32::from(status)
            )
        };
        db.execute(&set_status(EvaluationStatus::Aborted)).await;
        let restart = RepairScope::RestartRequested {
            evaluation,
            requested: vec![db.id_of(&path(failed)).await],
        };
        let mut after_abort = Vec::new();
        for scope in [&scope, &restart] {
            after_abort.extend(
                requeue_failed_closure(&db.connection(), scope, 3)
                    .await
                    .unwrap(),
            );
        }
        db.execute(&set_status(status)).await;
        let changes = requeue_failed_closure(&db.connection(), &scope, 3)
            .await
            .unwrap();
        let mut statuses = Vec::new();
        for key in [
            failed,
            above_failed,
            unnamed_timed_out,
            aborted,
            above_aborted,
            completed,
            other_failed,
        ] {
            statuses.push(db.shared_build(&path(key)).await.status);
        }
        db.finish().await;

        assert!(without_retry.is_empty());
        assert!(after_abort.is_empty());
        assert_eq!(changes.len(), 3);
        assert_eq!(
            statuses,
            [
                BuildStatus::Created,
                BuildStatus::Created,
                BuildStatus::Created,
                BuildStatus::Aborted,
                BuildStatus::DependencyFailed,
                BuildStatus::Completed,
                BuildStatus::FailedPermanent,
            ]
        );
    }
}
