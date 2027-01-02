/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod automatic_evaluations;
pub mod branch;
pub mod build_output_hash_pipeline;
pub mod compute_pipeline;
pub mod counters;
pub mod current_evaluation;
pub mod dependency_descriptions;
pub mod derivation_meta;
pub mod draining;
pub mod entry_point_comparison;
pub mod expected_duration;
pub mod expected_thunks;
pub mod failed_attributes;
pub mod flake_input_overrides;
pub mod imports;
pub mod messages;
pub mod newest_attribute_results;
pub mod newest_finished_build;
pub mod package_read_paths;
pub mod read_output_files_pipeline;
pub mod release_ready;
pub mod requested_commit_evaluations;
pub mod sbom;
pub mod sbom_store_paths;
pub mod streamed_builds;
pub mod watchdog;

pub use current_evaluation::{
    LatestEvaluation, latest_completed_evaluation_id_for_task, latest_evaluation_status_of_tasks,
};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::*;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, FromQueryResult,
    IntoActiveModel, JoinType, QueryFilter, QueryOrder, QuerySelect, RelationTrait,
};

pub async fn by_id_in_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    id: EvaluationId,
) -> Result<Option<MEvaluation>, DbErr> {
    EEvaluation::find_by_id(id)
        .filter(CEvaluation::Task.eq(task))
        .one(db)
        .await
}

#[derive(Clone, Debug, FromQueryResult)]
pub struct WaitingEvaluationListItem {
    pub id: EvaluationId,
    pub project: ProjectId,
    pub created_at: chrono::NaiveDateTime,
}

pub async fn list_waiting_evaluations_with_a_task<C: ConnectionTrait>(
    db: &C,
) -> Result<Vec<WaitingEvaluationListItem>, DbErr> {
    EEvaluation::find()
        .select_only()
        .column(CEvaluation::Id)
        .column(CEvaluation::CreatedAt)
        .column_as(CTask::Project, "project")
        .join(
            JoinType::InnerJoin,
            gradient_entity::evaluation::Relation::Task.def(),
        )
        .filter(CEvaluation::Status.eq(EvaluationStatus::Waiting))
        .order_by_asc(CEvaluation::CreatedAt)
        .into_model::<WaitingEvaluationListItem>()
        .all(db)
        .await
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvaluationItemFailureAndAbortFlags {
    pub failed: bool,
    pub aborted: bool,
}

impl EvaluationItemFailureAndAbortFlags {
    pub(crate) async fn read<C: ConnectionTrait>(
        db: &C,
        query: &crate::sql::Query,
        evaluation: EvaluationId,
    ) -> Result<Self, DbErr> {
        let row = db
            .query_one_raw(query.bind([evaluation.into()]))
            .await?
            .ok_or_else(|| DbErr::Custom(format!("{} returned no row", query.name)))?;
        Ok(Self {
            failed: row.try_get("", "failed")?,
            aborted: row.try_get("", "aborted")?,
        })
    }
}

#[derive(Default)]
pub struct TaskEvaluationFilter {
    pub older_than: Option<MEvaluation>,
    pub commits: Option<Vec<CommitId>>,
    pub statuses: Option<Vec<EvaluationStatus>>,
    pub evaluation_ids: Option<Vec<EvaluationId>>,
    pub only_release_ready: bool,
}

fn older_than(cursor: &MEvaluation) -> Condition {
    Condition::any()
        .add(CEvaluation::CreatedAt.lt(cursor.created_at))
        .add(
            Condition::all()
                .add(CEvaluation::CreatedAt.eq(cursor.created_at))
                .add(CEvaluation::Id.lt(cursor.id)),
        )
}

pub async fn page_of_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    filter: TaskEvaluationFilter,
    limit: u64,
) -> Result<Vec<MEvaluation>, DbErr> {
    let mut query = EEvaluation::find()
        .filter(CEvaluation::Task.eq(task))
        .filter(sbom::not_sbom());

    if let Some(cursor) = &filter.older_than {
        query = query.filter(older_than(cursor));
    }
    if let Some(commits) = filter.commits {
        query = query.filter(CEvaluation::Commit.is_in(commits));
    }
    if let Some(statuses) = filter.statuses {
        query = query.filter(CEvaluation::Status.is_in(statuses));
    }
    if let Some(ids) = filter.evaluation_ids {
        query = query.filter(CEvaluation::Id.is_in(ids));
    }
    if filter.only_release_ready {
        query = query.filter(release_ready::list_filter());
    }

    query
        .order_by_desc(CEvaluation::CreatedAt)
        .order_by_desc(CEvaluation::Id)
        .limit(limit)
        .all(db)
        .await
}

pub async fn latest_of_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    limit: u64,
) -> Result<Vec<MEvaluation>, DbErr> {
    EEvaluation::find()
        .filter(CEvaluation::Task.eq(task))
        .filter(sbom::not_sbom())
        .order_by_desc(CEvaluation::CreatedAt)
        .order_by_desc(CEvaluation::Id)
        .limit(limit)
        .all(db)
        .await
}

pub async fn get_newest_completed_or_failed_task_evaluations<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    limit: u64,
) -> Result<Vec<MEvaluation>, DbErr> {
    EEvaluation::find()
        .filter(CEvaluation::Task.eq(task))
        .filter(sbom::not_sbom())
        .filter(CEvaluation::Status.is_in(EvaluationStatus::AVERAGE_RUN_TIME_EVALUATION_STATUSES))
        .order_by_desc(CEvaluation::CreatedAt)
        .limit(limit)
        .all(db)
        .await
}

pub async fn with_ids<C: ConnectionTrait>(
    db: &C,
    ids: &[EvaluationId],
) -> Result<Vec<MEvaluation>, DbErr> {
    crate::fetch_in_chunks(ids, |chunk| async move {
        EEvaluation::find()
            .filter(CEvaluation::Id.is_in(chunk))
            .all(db)
            .await
    })
    .await
}

pub async fn ids_of_tasks<C: ConnectionTrait>(
    db: &C,
    tasks: &[TaskId],
) -> Result<Vec<EvaluationId>, DbErr> {
    crate::fetch_in_chunks(tasks, |chunk| async move {
        EEvaluation::find()
            .select_only()
            .column(CEvaluation::Id)
            .filter(CEvaluation::Task.is_in(chunk))
            .into_tuple()
            .all(db)
            .await
    })
    .await
}

pub async fn insert<C: ConnectionTrait>(
    db: &C,
    evaluation: MEvaluation,
) -> Result<MEvaluation, DbErr> {
    evaluation.into_active_model().insert(db).await
}

pub async fn of_commit<C: ConnectionTrait>(
    db: &C,
    commit: CommitId,
) -> Result<Vec<MEvaluation>, DbErr> {
    EEvaluation::find()
        .filter(CEvaluation::Commit.eq(commit))
        .all(db)
        .await
}

pub async fn task_of<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Option<TaskId>, DbErr> {
    let task = EEvaluation::find_by_id(evaluation)
        .select_only()
        .column(CEvaluation::Task)
        .into_tuple::<Option<TaskId>>()
        .one(db)
        .await?;

    Ok(task.flatten())
}

pub async fn repositories<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
) -> Result<Vec<(EvaluationId, String)>, DbErr> {
    crate::fetch_in_chunks(evaluations, |chunk| async move {
        EEvaluation::find()
            .select_only()
            .column(CEvaluation::Id)
            .column(CEvaluation::Repository)
            .filter(CEvaluation::Id.is_in(chunk))
            .into_tuple::<(EvaluationId, String)>()
            .all(db)
            .await
    })
    .await
}
