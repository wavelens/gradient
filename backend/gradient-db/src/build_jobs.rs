/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_types::*;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, JoinType, QueryFilter,
    QuerySelect, RelationTrait,
};
use std::collections::HashMap;

pub fn build_status(job: &MBuildJob, shared_build: &MDerivationBuild) -> BuildStatus {
    job.status_at_evaluation_end
        .unwrap_or(shared_build.status)
        .for_api()
}

pub async fn evaluation_build_statuses<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    derivations: &[DerivationId],
) -> Result<HashMap<DerivationId, BuildStatus>, DbErr> {
    let jobs = of_derivations_in_evaluation(db, evaluation, derivations).await?;
    let shared_build_ids: Vec<DerivationBuildId> =
        jobs.iter().map(|job| job.derivation_build).collect();
    let shared_builds = crate::lookup::by_ids::<EDerivationBuild, _>(db, &shared_build_ids).await?;
    Ok(jobs
        .iter()
        .filter_map(|job| {
            let shared_build = shared_builds.get(&job.derivation_build)?;
            Some((job.derivation, build_status(job, shared_build)))
        })
        .collect())
}

pub fn build_used_compile_cache(job: &MBuildJob, shared_build: &MDerivationBuild) -> bool {
    shared_build.used_compile_cache && build_status(job, shared_build) == BuildStatus::Completed
}

pub async fn clear_saved_build_statuses<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    derivations: &[DerivationId],
) -> Result<(), DbErr> {
    for chunk in derivations.chunks(crate::IN_CHUNK_SIZE) {
        EBuildJob::update_many()
            .col_expr(
                CBuildJob::StatusAtEvaluationEnd,
                sea_orm::sea_query::Expr::value(Option::<i32>::None),
            )
            .filter(CBuildJob::Evaluation.eq(evaluation))
            .filter(CBuildJob::Derivation.is_in(chunk.iter().copied()))
            .filter(CBuildJob::StatusAtEvaluationEnd.is_not_null())
            .exec(db)
            .await?;
    }
    Ok(())
}

pub async fn of_evaluations<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
) -> Result<Vec<MBuildJob>, DbErr> {
    EBuildJob::find()
        .filter(CBuildJob::Evaluation.is_in(evaluations.iter().copied()))
        .all(db)
        .await
}

pub async fn of_derivations_in_evaluations<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
    derivations: &[DerivationId],
) -> Result<Vec<MBuildJob>, DbErr> {
    EBuildJob::find()
        .filter(CBuildJob::Evaluation.is_in(evaluations.iter().copied()))
        .filter(CBuildJob::Derivation.is_in(derivations.iter().copied()))
        .all(db)
        .await
}

pub async fn of_derivations_in_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    derivations: &[DerivationId],
) -> Result<Vec<MBuildJob>, DbErr> {
    crate::fetch_in_chunks(derivations, |chunk| async move {
        EBuildJob::find()
            .filter(CBuildJob::Evaluation.eq(evaluation))
            .filter(CBuildJob::Derivation.is_in(chunk))
            .all(db)
            .await
    })
    .await
}

pub async fn of_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Vec<MBuildJob>, DbErr> {
    EBuildJob::find()
        .filter(CBuildJob::Evaluation.eq(evaluation))
        .all(db)
        .await
}

pub async fn by_id_in_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    id: BuildJobId,
) -> Result<Option<MBuildJob>, DbErr> {
    EBuildJob::find_by_id(id)
        .filter(CBuildJob::Evaluation.eq(evaluation))
        .one(db)
        .await
}

pub async fn newest_build_jobs_in_later_evaluations<C: ConnectionTrait>(
    db: &C,
    evaluation: &MEvaluation,
    derivation_builds: &[DerivationBuildId],
) -> Result<HashMap<DerivationBuildId, MBuildJob>, DbErr> {
    let still_running_after_end = match evaluation.finished_at {
        Some(end) => Condition::any()
            .add(CEvaluation::FinishedAt.is_null())
            .add(CEvaluation::FinishedAt.gt(end)),
        None => Condition::all(),
    };
    let jobs = crate::fetch_in_chunks(derivation_builds, |chunk| {
        let still_running_after_end = still_running_after_end.clone();
        async move {
            EBuildJob::find()
                .join(
                    JoinType::InnerJoin,
                    gradient_entity::build_job::Relation::Evaluation.def(),
                )
                .filter(CBuildJob::DerivationBuild.is_in(chunk))
                .filter(CBuildJob::Evaluation.ne(evaluation.id))
                .filter(CBuildJob::Aborted.eq(false))
                .filter(still_running_after_end)
                .all(db)
                .await
        }
    })
    .await?;
    let mut newest: HashMap<DerivationBuildId, MBuildJob> = HashMap::new();
    for job in jobs {
        match newest.get(&job.derivation_build) {
            Some(kept) if kept.created_at >= job.created_at => {}
            _ => {
                newest.insert(job.derivation_build, job);
            }
        }
    }
    Ok(newest)
}

pub async fn of_derivation_builds_in_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    derivation_builds: Vec<DerivationBuildId>,
) -> Result<Vec<MBuildJob>, DbErr> {
    EBuildJob::find()
        .filter(CBuildJob::Evaluation.eq(evaluation))
        .filter(CBuildJob::DerivationBuild.is_in(derivation_builds))
        .all(db)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::shape::shape;

    const A: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv";

    #[tokio::test]
    async fn the_shared_build_continues_in_an_evaluation_of_another_project() {
        let (failed, other_project, aborted_elsewhere) = (
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
        );
        let db = shape()
            .evaluation(failed)
            .evaluation_status(gradient_entity::evaluation::EvaluationStatus::Failed)
            .derivation(A)
            .job()
            .evaluation(other_project)
            .derivation(A)
            .job()
            .evaluation(aborted_elsewhere)
            .derivation(A)
            .job()
            .into_database()
            .await;
        let shared = db.shared_build(A).await.id;
        EBuildJob::update_many()
            .col_expr(CBuildJob::Aborted, true.into())
            .filter(CBuildJob::Evaluation.eq(aborted_elsewhere))
            .exec(&db.connection())
            .await
            .expect("the job is marked aborted");

        let failed_evaluation = EEvaluation::find_by_id(failed)
            .one(&db.connection())
            .await
            .expect("the evaluation loads")
            .expect("the evaluation exists");

        let continued =
            newest_build_jobs_in_later_evaluations(&db.connection(), &failed_evaluation, &[shared])
                .await
                .expect("the query runs");

        assert_eq!(
            continued.get(&shared).map(|job| job.evaluation),
            Some(other_project)
        );
        db.finish().await;
    }
}
