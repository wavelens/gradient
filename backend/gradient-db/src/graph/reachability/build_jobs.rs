/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::evaluations::EvaluationItemFailureAndAbortFlags;
use gradient_entity::build::BuildStatus;
use gradient_types::*;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, JoinType, QueryFilter, QueryOrder,
    QuerySelect, RelationTrait,
};
use std::sync::LazyLock;

static EVAL_BLOCKED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS (SELECT 1 FROM build_job bj \
         JOIN derivation_build db ON db.id = bj.derivation_build \
         WHERE bj.evaluation = $1 AND {blocks}) \
         OR EXISTS (SELECT 1 FROM build_job bj \
         JOIN derivation_build db ON db.id = bj.derivation_build \
         WHERE bj.evaluation = $1 AND {incomplete}) AS blocked",
        blocks = crate::graph::predicates::blocks_evaluation_predicate("db"),
        incomplete = crate::graph::predicates::wanted_settled_incomplete_predicate("db"),
    )
});

crate::sql_lazy! {
    EVAL_BLOCKED = || EVAL_BLOCKED_SQL.as_str(),
        params = [EvaluationId],
        tier = Bulk;
}

/// Only failed entry points can fail an evaluation. A failed build does not fail the evaluation when the parent can now come from the cache. That parent can leave the failed build unused and the entry point can stay green. A shared build with a user abort set can make the evaluation Aborted, not Failed. A build that depends on an aborted build gets DependencyFailed status. Entry points with DependencyFailed fail the evaluation if there are no aborted builds in the evaluation. They fail the evaluation if a build in the evaluation failed for real. Either condition is enough. Aborted companions of a completed cluster job match neither condition.
static SELECT_SHARED_BUILD_FAILED_AND_ABORTED_FLAGS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH outcome AS (SELECT \
           COALESCE(bool_or(db.status IN ({failed})), false) AS failed, \
           COALESCE(bool_or(db.status IN ({terminal_failure}) AND EXISTS (SELECT 1 FROM entry_point ep \
              WHERE ep.evaluation = bj.evaluation AND ep.derivation = bj.derivation)), false) \
              AS entry_point_failed, \
           COALESCE(bool_or(db.status = {aborted} AND NOT EXISTS (SELECT 1 FROM cluster_member cm \
              JOIN cluster_job cj ON cj.id = cm.cluster_job \
              WHERE cm.derivation_build = db.id AND cj.status = {completed})), false) AS aborted \
         FROM build_job bj \
         JOIN derivation_build db ON db.id = bj.derivation_build \
         WHERE bj.evaluation = $1 AND db.status IN ({unfinished})) \
         SELECT entry_point_failed AND (failed OR NOT aborted) AS failed, aborted FROM outcome",
        failed = crate::sql::status::build_in(&[
            BuildStatus::FailedPermanent,
            BuildStatus::FailedTimeout,
        ]),
        terminal_failure = crate::sql::status::build_in(&BuildStatus::TERMINAL_FAILURE),
        aborted = crate::sql::status::build(BuildStatus::Aborted),
        unfinished = crate::sql::status::build_in(&BuildStatus::REQUEUEABLE),
        completed = i16::from(gradient_entity::cluster_job::ClusterJobStatus::Completed),
    )
});

crate::sql_lazy! {
    SELECT_SHARED_BUILD_FAILED_AND_ABORTED_FLAGS =
        || SELECT_SHARED_BUILD_FAILED_AND_ABORTED_FLAGS_SQL.as_str(),
        params = [EvaluationId],
        tier = Bulk;
}

pub async fn eval_blocked<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<bool, DbErr> {
    EVAL_BLOCKED
        .scalar(db, [evaluation.into()], "blocked")
        .await
}

pub async fn read_shared_build_failure_and_abort_flags<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<EvaluationItemFailureAndAbortFlags, DbErr> {
    EvaluationItemFailureAndAbortFlags::read(
        db,
        &SELECT_SHARED_BUILD_FAILED_AND_ABORTED_FLAGS,
        evaluation,
    )
    .await
}

pub async fn shared_build_status<C: ConnectionTrait>(
    db: &C,
    shared_build: DerivationBuildId,
) -> Result<Option<BuildStatus>, DbErr> {
    Ok(EDerivationBuild::find_by_id(shared_build)
        .one(db)
        .await?
        .map(|a| a.status))
}

pub async fn evals_referencing_derivation<C: ConnectionTrait>(
    db: &C,
    derivation: DerivationId,
) -> Result<Vec<EvaluationId>, DbErr> {
    EBuildJob::find()
        .select_only()
        .column(CBuildJob::Evaluation)
        .distinct()
        .filter(CBuildJob::Derivation.eq(derivation))
        .into_tuple::<EvaluationId>()
        .all(db)
        .await
}

pub async fn evals_referencing_derivations<C: ConnectionTrait>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<Vec<EvaluationId>, DbErr> {
    let mut all = crate::fetch_in_chunks(derivations, |chunk| async move {
        EBuildJob::find()
            .select_only()
            .column(CBuildJob::Evaluation)
            .distinct()
            .filter(CBuildJob::Derivation.is_in(chunk))
            .into_tuple::<EvaluationId>()
            .all(db)
            .await
    })
    .await?;
    all.sort_unstable();
    all.dedup();

    Ok(all)
}

crate::sql_fn! {
    PROJECTS_WITH_BUILD_JOB = || format!(
        "SELECT DISTINCT t.project FROM build_job bj \
         JOIN evaluation e ON e.id = bj.evaluation \
         JOIN task t ON t.id = e.task \
         WHERE bj.derivation = $1 AND NOT {isolated}",
        isolated = crate::store_path_content_variant_trust::project_isolation_enabled_sql(),
    ),
        params = [DerivationId];
}

pub async fn projects_with_build_job<C: ConnectionTrait>(
    db: &C,
    derivation: DerivationId,
) -> Result<Vec<ProjectId>, DbErr> {
    db.query_all_raw(PROJECTS_WITH_BUILD_JOB.bind([derivation.into()]))
        .await?
        .iter()
        .map(|row| row.try_get::<uuid::Uuid>("", "project").map(ProjectId::new))
        .collect()
}

pub async fn build_jobs_for_derivation<C: ConnectionTrait>(
    db: &C,
    derivation: DerivationId,
) -> Result<Vec<MBuildJob>, DbErr> {
    EBuildJob::find()
        .filter(CBuildJob::Derivation.eq(derivation))
        .all(db)
        .await
}

pub async fn build_jobs_for_derivations<C: ConnectionTrait>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<std::collections::HashMap<DerivationId, Vec<MBuildJob>>, DbErr> {
    Ok(crate::fetch_in_chunks(derivations, |chunk| async move {
        EBuildJob::find()
            .join(
                JoinType::InnerJoin,
                gradient_entity::build_job::Relation::Evaluation.def(),
            )
            .filter(CBuildJob::Derivation.is_in(chunk))
            .order_by_asc(CEvaluation::CreatedAt)
            .order_by_asc(CEvaluation::Id)
            .all(db)
            .await
    })
    .await?
    .into_iter()
    .fold(std::collections::HashMap::new(), |mut m, j| {
        m.entry(j.derivation).or_default().push(j);
        m
    }))
}

pub async fn derivations_by_id<C: ConnectionTrait>(
    db: &C,
    ids: &[DerivationId],
) -> Result<std::collections::HashMap<DerivationId, MDerivation>, DbErr> {
    Ok(crate::fetch_in_chunks(ids, |chunk| async move {
        EDerivation::find()
            .filter(CDerivation::Id.is_in(chunk))
            .all(db)
            .await
    })
    .await?
    .into_iter()
    .map(|derivation| (derivation.id, derivation))
    .collect())
}

pub async fn shared_builds_by_derivation<C: ConnectionTrait>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<std::collections::HashMap<DerivationId, MDerivationBuild>, DbErr> {
    Ok(crate::fetch_in_chunks(derivations, |chunk| async move {
        EDerivationBuild::find()
            .filter(CDerivationBuild::Derivation.is_in(chunk))
            .all(db)
            .await
    })
    .await?
    .into_iter()
    .map(|shared_build| (shared_build.derivation, shared_build))
    .collect())
}

pub async fn derivation_is_reachable<C: ConnectionTrait>(
    db: &C,
    derivation: DerivationId,
) -> Result<bool, DbErr> {
    Ok(EBuildJob::find()
        .filter(CBuildJob::Derivation.eq(derivation))
        .limit(1)
        .one(db)
        .await?
        .is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::cluster_job::ClusterJobStatus;
    use gradient_fixtures::shape::{Shape, shape};

    const A: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv";
    const B: &str = "/nix/store/2wqmwdy80dwdmip2pfysbb0b5np0dq62-b.drv";

    async fn flags_of(
        evaluation: EvaluationId,
        given: Shape,
    ) -> EvaluationItemFailureAndAbortFlags {
        let db = given.into_database().await;
        let flags = read_shared_build_failure_and_abort_flags(&db.connection(), evaluation)
            .await
            .expect("the flags are read");
        db.finish().await;
        flags
    }

    fn one_build(evaluation: EvaluationId, status: BuildStatus) -> Shape {
        shape()
            .evaluation(evaluation)
            .derivation(A)
            .entry_point("a")
            .job()
            .build_status(status)
    }

    #[tokio::test]
    async fn aborted_shared_build_ends_evaluation_aborted_and_sql_reads_aborted_separately_from_failed()
     {
        let e = EvaluationId::now_v7();
        let aborted_with_dependent = one_build(e, BuildStatus::Aborted)
            .derivation(B)
            .job()
            .build_status(BuildStatus::DependencyFailed);
        let only_dependent = one_build(e, BuildStatus::DependencyFailed);

        let read = [
            flags_of(e, aborted_with_dependent).await,
            flags_of(e, only_dependent).await,
            flags_of(e, one_build(e, BuildStatus::FailedPermanent)).await,
            flags_of(e, one_build(e, BuildStatus::Completed)).await,
        ]
        .map(|f| (f.failed, f.aborted));

        assert_eq!(
            read,
            [(false, true), (true, false), (true, false), (false, false)]
        );
    }

    #[tokio::test]
    async fn non_entry_build_failure_does_not_mark_evaluation_failed() {
        let e = EvaluationId::now_v7();
        let shape_entry_passed_non_entry_failed = one_build(e, BuildStatus::Substituted)
            .derivation(B)
            .job()
            .build_status(BuildStatus::FailedPermanent);

        let flags = flags_of(e, shape_entry_passed_non_entry_failed).await;

        assert_eq!((flags.failed, flags.aborted), (false, false));
    }

    #[tokio::test]
    async fn aborted_cluster_companion_is_neither_aborted_nor_failed() {
        let e = EvaluationId::now_v7();
        let companion = |status| {
            let cluster = ClusterJobId::now_v7();
            one_build(e, BuildStatus::Aborted)
                .build_member_of(cluster, "node", false, None)
                .cluster(cluster, false, 2, status, 1, gradient_fixtures::test_date())
        };

        let completed = flags_of(e, companion(ClusterJobStatus::Completed)).await;
        let running = flags_of(e, companion(ClusterJobStatus::Running)).await;

        assert_eq!((completed.failed, completed.aborted), (false, false));
        assert_eq!((running.failed, running.aborted), (false, true));
    }

    #[tokio::test]
    async fn build_jobs_return_oldest_live_evaluation_first_for_both_insert_orders() {
        let (older, newer) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        for inserted in [[older, newer], [newer, older]] {
            let given = inserted.into_iter().fold(shape(), |given, evaluation| {
                let minutes = if evaluation == older { 0 } else { 5 };
                given
                    .evaluation(evaluation)
                    .evaluation_option(|e| {
                        e.created_at =
                            gradient_fixtures::test_date() + chrono::Duration::minutes(minutes)
                    })
                    .derivation(A)
                    .job()
            });
            let db = given.into_database().await;
            let derivation = EDerivation::find()
                .one(&db.connection())
                .await
                .unwrap()
                .expect("the derivation is stored")
                .id;
            for _ in 0..3 {
                let jobs = build_jobs_for_derivations(&db.connection(), &[derivation])
                    .await
                    .unwrap();
                let order: Vec<EvaluationId> =
                    jobs[&derivation].iter().map(|j| j.evaluation).collect();
                assert_eq!(order, [older, newer], "inserted as {inserted:?}");
            }
            db.finish().await;
        }
    }

    #[tokio::test]
    async fn projects_that_share_a_build_are_only_listed_without_isolation() {
        use crate::store_path_content_variant_trust::ISOLATE_PROJECTS_SETTING_NAME;
        let (first, second) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        for (isolated, listed) in [(false, 2), (true, 0)] {
            let db = gradient_fixtures::database::TestDatabase::create_on(
                sea_orm::sqlx::postgres::PgConnectOptions::new()
                    .options([(ISOLATE_PROJECTS_SETTING_NAME, isolated)]),
            )
            .await;
            let given = [first, second]
                .into_iter()
                .fold(shape(), |given, e| given.evaluation(e).derivation(A).job());
            given.insert_into(&db.connection()).await;
            let derivation = db.derivation(A).await.id;

            let projects = projects_with_build_job(&db.connection(), derivation)
                .await
                .expect("projects");

            assert_eq!(projects.len(), listed, "isolated = {isolated}");
            db.finish().await;
        }
    }
}
