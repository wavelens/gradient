/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::nodes::{aggregate_status, nodes_of};
use super::tokens::JobTokenRow;
use crate::lookup::by_id;
use chrono::NaiveDateTime;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::exec_job::ExecJobStatus;
use gradient_entity::exec_job_attempt::AttemptEndReason;
use gradient_types::{
    CEvaluation, CExecJob, CExecJobAttempt, CExecJobPhase, DispatchedJobId, EEntryPoint,
    EEvaluation, EExecJob, EExecJobAttempt, EExecJobPhase, ETask, EntryPointId, EvaluationId,
    ExecJobAttemptId, ExecJobId, MEvaluation, MExecJob, MExecJobAttempt, ProjectId, TaskId,
};
use sea_orm::sea_query::LockType;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, JoinType, PaginatorTrait,
    QueryFilter, QueryOrder, QueryResult, QuerySelect, RelationTrait, Value,
};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct ExecJobRow {
    pub job: MExecJob,
    pub status: ExecJobStatus,
    pub entry_point: String,
    pub last_phase: Option<String>,
    pub last_dispatched_job: Option<DispatchedJobId>,
    pub last_end_reason: Option<AttemptEndReason>,
}

pub fn job_uses_secrets(job: &MExecJob) -> bool {
    job.spec["secrets"]
        .as_array()
        .is_some_and(|names| !names.is_empty())
}

#[derive(Debug, Clone)]
pub struct ExecNodeDetail {
    pub job: MExecJob,
    pub attempts: Vec<MExecJobAttempt>,
}

#[derive(Debug, Clone, PartialEq, FromQueryResult)]
pub struct ExecJobPhaseRow {
    pub attempt: ExecJobAttemptId,
    pub name: String,
    pub finish_on_abort: bool,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Clone)]
pub struct ExecJobDetail {
    pub job: MExecJob,
    pub status: ExecJobStatus,
    pub entry_point: String,
    pub task: Option<TaskId>,
    pub project: Option<ProjectId>,
    pub attempts: Vec<MExecJobAttempt>,
    pub phases: Vec<ExecJobPhaseRow>,
    pub tokens: Vec<JobTokenRow>,
    pub started_evaluations: Vec<StartedEvaluation>,
    pub nodes: Vec<ExecNodeDetail>,
}

impl ExecJobDetail {
    pub fn node(&self, index: u32) -> Option<&ExecNodeDetail> {
        self.nodes
            .iter()
            .find(|node| u32::try_from(node.job.node_index).ok() == Some(index))
    }
}

#[derive(Debug, Clone, PartialEq, FromQueryResult)]
pub struct StartedEvaluation {
    pub evaluation: EvaluationId,
    pub task: String,
    pub status: EvaluationStatus,
    pub created_at: NaiveDateTime,
}

crate::sql! {
    EXEC_JOBS_OF_EVALUATION = "SELECT r.*, e.eval AS entry_point_name, \
         (SELECT p.name FROM exec_job_phase p WHERE p.exec_job = r.id \
              ORDER BY p.created_at DESC, p.id DESC LIMIT 1) AS last_phase_name, \
         la.assignment_id AS last_assignment_id, la.end_reason AS last_end_reason \
         FROM exec_job r JOIN entry_point e ON e.id = r.entry_point \
         LEFT JOIN LATERAL (SELECT a.assignment_id, a.end_reason FROM exec_job_attempt a \
              WHERE a.exec_job = r.id ORDER BY a.number DESC LIMIT 1) la ON true \
         WHERE r.evaluation = $1 ORDER BY e.eval",
        params = [EvaluationId];
    EVALUATIONS_STARTED_BY_EXEC_JOB = "SELECT ev.id AS evaluation, t.name AS task, ev.status, \
         ev.created_at FROM evaluation ev JOIN task t ON t.id = ev.task \
         WHERE ev.parent_exec_job = $1 ORDER BY ev.created_at",
        params = [NewUuid];
    PARENT_JOB_LEVELS = "WITH RECURSIVE job_chain(id, level) AS ( \
         SELECT $1::uuid, 1 \
         UNION ALL SELECT ev.parent_exec_job, c.level + 1 FROM job_chain c \
         JOIN exec_job j ON j.id = c.id JOIN evaluation ev ON ev.id = j.evaluation \
         WHERE ev.parent_exec_job IS NOT NULL AND c.level < 100) \
         SELECT max(level)::int8 AS levels FROM job_chain",
        params = [NewUuid];
}

pub async fn count_parent_job_levels<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
) -> Result<u64, DbErr> {
    let row = db
        .query_one_raw(PARENT_JOB_LEVELS.bind([Value::Uuid(Some(job.into_inner()))]))
        .await?;
    let levels: i64 = row.map_or(Ok(0), |row| row.try_get("", "levels"))?;
    Ok(levels.unsigned_abs())
}

pub async fn count_unfinished_exec_job_evaluations<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
) -> Result<u64, DbErr> {
    EEvaluation::find()
        .filter(CEvaluation::ParentExecJob.eq(job))
        .filter(CEvaluation::Status.is_in(EvaluationStatus::ACTIVE))
        .count(db)
        .await
}

pub async fn open_of_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Vec<ExecJobId>, DbErr> {
    EExecJob::find()
        .select_only()
        .column(CExecJob::Id)
        .filter(CExecJob::Evaluation.eq(evaluation))
        .filter(CExecJob::Status.is_in(ExecJobStatus::OPEN))
        .into_tuple()
        .all(db)
        .await
}

pub async fn evaluation_of_job<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
) -> Result<Option<MEvaluation>, DbErr> {
    let Some(job) = by_id::<EExecJob, _>(db, job).await? else {
        return Ok(None);
    };
    by_id::<EEvaluation, _>(db, job.evaluation).await
}

pub async fn load_evaluation_with_job_lock<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
) -> Result<Option<MEvaluation>, DbErr> {
    let Some(job) = EExecJob::find_by_id(job)
        .lock(LockType::NoKeyUpdate)
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    by_id::<EEvaluation, _>(db, job.evaluation).await
}

pub async fn latest_running_of_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<Option<ExecJobId>, DbErr> {
    EExecJob::find()
        .select_only()
        .column(CExecJob::Id)
        .join(
            JoinType::InnerJoin,
            gradient_entity::exec_job::Relation::Evaluation.def(),
        )
        .filter(CEvaluation::Task.eq(task))
        .filter(CExecJob::Status.eq(ExecJobStatus::Running))
        .filter(CExecJob::NodeIndex.eq(0))
        .order_by_desc(CExecJob::StartedAt)
        .limit(1)
        .into_tuple()
        .one(db)
        .await
}

pub async fn of_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Vec<ExecJobRow>, DbErr> {
    let rows = db
        .query_all_raw(EXEC_JOBS_OF_EVALUATION.bind([Value::Uuid(Some(evaluation.into_inner()))]))
        .await?
        .iter()
        .map(job_row)
        .collect::<Result<Vec<_>, DbErr>>()?;
    Ok(one_per_job(rows))
}

fn job_row(row: &QueryResult) -> Result<ExecJobRow, DbErr> {
    let job = MExecJob::from_query_result(row, "")?;
    Ok(ExecJobRow {
        status: job.status,
        job,
        entry_point: row.try_get("", "entry_point_name")?,
        last_phase: row.try_get("", "last_phase_name")?,
        last_dispatched_job: row.try_get("", "last_assignment_id")?,
        last_end_reason: row.try_get("", "last_end_reason")?,
    })
}

fn one_per_job(rows: Vec<ExecJobRow>) -> Vec<ExecJobRow> {
    let mut by_entry_point: BTreeMap<EntryPointId, Vec<ExecJobRow>> = BTreeMap::new();
    for row in rows {
        by_entry_point
            .entry(row.job.entry_point)
            .or_default()
            .push(row);
    }
    let mut jobs: Vec<ExecJobRow> = by_entry_point
        .into_values()
        .filter_map(|mut nodes| {
            nodes.sort_by_key(|node| node.job.node_index);
            let statuses: Vec<ExecJobStatus> = nodes.iter().map(|node| node.job.status).collect();
            let mut master = nodes.into_iter().next()?;
            master.status = aggregate_status(&statuses);
            Some(master)
        })
        .collect();
    jobs.sort_by(|a, b| a.entry_point.cmp(&b.entry_point));
    jobs
}

pub async fn one<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
) -> Result<Option<ExecJobDetail>, DbErr> {
    let rows = nodes_of(db, job).await?;
    let Some(job) = rows.first().cloned() else {
        return Ok(None);
    };
    let entry_point = EEntryPoint::find_by_id(job.entry_point)
        .one(db)
        .await?
        .map(|e| e.eval)
        .unwrap_or_default();
    let task = EEvaluation::find_by_id(job.evaluation)
        .one(db)
        .await?
        .and_then(|e| e.task);
    let project = match task {
        Some(task) => ETask::find_by_id(task).one(db).await?.map(|t| t.project),
        None => None,
    };
    let node_ids: Vec<ExecJobId> = rows.iter().map(|row| row.id).collect();
    let all_attempts = EExecJobAttempt::find()
        .filter(CExecJobAttempt::ExecJob.is_in(node_ids))
        .order_by_asc(CExecJobAttempt::Number)
        .all(db)
        .await?;
    let nodes: Vec<ExecNodeDetail> = rows
        .into_iter()
        .map(|row| ExecNodeDetail {
            attempts: all_attempts
                .iter()
                .filter(|attempt| attempt.exec_job == row.id)
                .cloned()
                .collect(),
            job: row,
        })
        .collect();
    let statuses: Vec<ExecJobStatus> = nodes.iter().map(|node| node.job.status).collect();
    let attempts = nodes[0].attempts.clone();
    let phases = EExecJobPhase::find()
        .select_only()
        .column(CExecJobPhase::Attempt)
        .column(CExecJobPhase::Name)
        .column(CExecJobPhase::FinishOnAbort)
        .column(CExecJobPhase::CreatedAt)
        .filter(CExecJobPhase::ExecJob.eq(job.id))
        .order_by_asc(CExecJobPhase::CreatedAt)
        .order_by_asc(CExecJobPhase::Id)
        .into_model::<ExecJobPhaseRow>()
        .all(db)
        .await?;
    let tokens = super::tokens::of_job(db, job.id).await?;
    let started_evaluations = started_evaluations(db, job.id).await?;
    Ok(Some(ExecJobDetail {
        job,
        status: aggregate_status(&statuses),
        entry_point,
        task,
        project,
        attempts,
        phases,
        tokens,
        started_evaluations,
        nodes,
    }))
}

async fn started_evaluations<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
) -> Result<Vec<StartedEvaluation>, DbErr> {
    StartedEvaluation::find_by_statement(
        EVALUATIONS_STARTED_BY_EXEC_JOB.bind([Value::Uuid(Some(job.into_inner()))]),
    )
    .all(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(entry_point: EntryPointId, name: &str, node: i16, status: ExecJobStatus) -> ExecJobRow {
        let job = MExecJob {
            id: ExecJobId::now_v7(),
            entry_point,
            node_index: node,
            status,
            ..Default::default()
        };
        ExecJobRow {
            status,
            job,
            entry_point: name.into(),
            last_phase: None,
            last_dispatched_job: None,
            last_end_reason: None,
        }
    }

    #[test]
    fn an_evaluation_lists_a_multi_node_job_once() {
        let (pair, single) = (EntryPointId::now_v7(), EntryPointId::now_v7());
        let rows = vec![
            row(single, "apps.x86_64-linux.a", 0, ExecJobStatus::Queued),
            row(pair, "apps.x86_64-linux.pair", 1, ExecJobStatus::Running),
            row(pair, "apps.x86_64-linux.pair", 0, ExecJobStatus::Completed),
        ];
        let master = rows[2].job.id;

        let jobs = one_per_job(rows);

        assert_eq!(
            jobs.iter()
                .map(|job| (job.entry_point.as_str(), job.status))
                .collect::<Vec<_>>(),
            vec![
                ("apps.x86_64-linux.a", ExecJobStatus::Queued),
                ("apps.x86_64-linux.pair", ExecJobStatus::Running),
            ]
        );
        assert_eq!(jobs[1].job.id, master, "the pair is listed under node 0");
    }

    #[tokio::test]
    async fn nested_build_requests_and_unfinished_evaluations_of_a_job_are_counted() {
        let (outer, inner) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = gradient_fixtures::shape::shape()
            .evaluation(outer)
            .derivation(&format!("{}-outer.drv", "a".repeat(32)))
            .entry_point("outer")
            .evaluation(inner)
            .derivation(&format!("{}-inner.drv", "b".repeat(32)))
            .entry_point("inner")
            .into_database()
            .await;
        let conn = db.connection();
        let (outer_job, inner_job) = (ExecJobId::now_v7(), ExecJobId::now_v7());
        for (evaluation, job) in [(outer, outer_job), (inner, inner_job)] {
            db.execute(&format!(
                "INSERT INTO exec_job (id, evaluation, entry_point, program_derivation, \
                 requirement, spec, retries_left, status, created_at) \
                 SELECT '{job}', e.evaluation, e.id, e.derivation, '{{}}'::jsonb, '{{}}'::jsonb, \
                 3, 0, now() AT TIME ZONE 'UTC' FROM entry_point e \
                 WHERE e.evaluation = '{evaluation}'"
            ))
            .await;
        }
        let update = async |change: &str| {
            db.execute(&format!(
                "UPDATE evaluation SET {change} WHERE id = '{inner}'"
            ))
            .await
        };

        update(&format!("parent_exec_job = '{outer_job}', status = 0")).await;
        assert_eq!(count_parent_job_levels(&conn, outer_job).await.unwrap(), 1);
        assert_eq!(count_parent_job_levels(&conn, inner_job).await.unwrap(), 2);
        let unfinished = async |job| {
            count_unfinished_exec_job_evaluations(&conn, job)
                .await
                .unwrap()
        };
        assert_eq!(unfinished(outer_job).await, 1);
        assert_eq!(unfinished(inner_job).await, 0);

        update("status = 5").await;
        assert_eq!(unfinished(outer_job).await, 0);
        db.finish().await;
    }

    #[tokio::test]
    async fn an_evaluation_exec_job_listing_reports_the_latest_attempt_end_reason() {
        use gradient_fixtures::mock::mock_db;
        use sea_orm::{IdenStatic, Iterable, ModelTrait};

        let job = MExecJob {
            id: ExecJobId::now_v7(),
            status: ExecJobStatus::Failed,
            ..Default::default()
        };
        let mut values: BTreeMap<String, Value> = CExecJob::iter()
            .map(|column| (column.as_str().to_owned(), job.get(column)))
            .collect();
        values.insert("entry_point_name".into(), "apps.x86_64-linux.a".into());
        values.insert("last_phase_name".into(), Value::String(None));
        values.insert("last_assignment_id".into(), Value::Uuid(None));
        values.insert(
            "last_end_reason".into(),
            i16::from(AttemptEndReason::Timeout).into(),
        );
        let db = mock_db()
            .append_query_results([vec![values]])
            .into_connection();

        let jobs = of_evaluation(&db, EvaluationId::now_v7()).await.unwrap();

        assert_eq!(jobs[0].last_end_reason, Some(AttemptEndReason::Timeout));
    }
}
