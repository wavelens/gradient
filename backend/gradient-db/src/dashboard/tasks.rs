/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::NON_PR;
use super::stars::user_value;
use chrono::NaiveDateTime;
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::exec_job::ExecJobStatus;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DbErr, QueryResult, Value};
use std::collections::HashMap;
use uuid::Uuid;

fn terminal() -> String {
    crate::sql::status::eval_in(&EvaluationStatus::TERMINAL)
}

fn task_facts_sql() -> String {
    format!(
        "WITH viewer_tasks AS ( \
            SELECT t.id FROM task t JOIN project_access pu ON pu.project = t.project WHERE pu.\"user\" = $1 \
            UNION SELECT s.task FROM user_task_star s JOIN task st ON st.id = s.task \
            JOIN project sproj ON sproj.id = st.project WHERE s.\"user\" = $1 AND sproj.public) \
        SELECT p.name AS project, p.display_name AS project_display_name, t.name AS task, t.display_name AS task_display_name, t.active, \
            EXISTS (SELECT 1 FROM user_task_star s WHERE s.\"user\" = $1 AND s.task = t.id) AS starred, \
            EXISTS (SELECT 1 FROM project_access ta WHERE ta.project = t.project AND ta.\"user\" = $1 AND ta.via_team) AS team, \
            l.id AS latest_id, l.status AS latest_status, encode(c.hash, 'hex') AS latest_commit, \
            l.created_at AS latest_created_at, l.waiting_reason AS latest_waiting_reason, l.graph_version AS latest_graph_version, pv.id AS previous_id, \
            coalesce(a.recent_14d, 0) AS recent_14d, sp.speed_ms \
        FROM viewer_tasks v JOIN task t ON t.id = v.id JOIN project p ON p.id = t.project \
        LEFT JOIN LATERAL ({current}) l ON true \
        LEFT JOIN commit c ON c.id = l.commit \
        LEFT JOIN LATERAL (SELECT e.id FROM evaluation e LEFT JOIN task_trigger tt ON tt.id = e.\"trigger\" \
            WHERE e.task = t.id AND {NON_PR} AND e.status IN ({term}) AND e.created_at < l.created_at \
            ORDER BY e.created_at DESC LIMIT 1) pv ON true \
        LEFT JOIN LATERAL (SELECT count(*) AS recent_14d \
            FROM evaluation e LEFT JOIN task_trigger tt ON tt.id = e.\"trigger\" \
            WHERE e.task = t.id AND {NON_PR} AND e.created_at > now() - interval '14 days') a ON true \
        LEFT JOIN LATERAL (SELECT (avg(extract(epoch FROM (r.finished_at - r.fetch_started_at))) * 1000)::bigint AS speed_ms \
            FROM (SELECT e.fetch_started_at, e.finished_at FROM evaluation e LEFT JOIN task_trigger tt ON tt.id = e.\"trigger\" \
                WHERE e.task = t.id AND {NON_PR} AND e.status IN ({run_time}) AND e.finished_at IS NOT NULL AND e.fetch_started_at IS NOT NULL \
                ORDER BY e.created_at DESC LIMIT 30) r) sp ON true",
        current =
            crate::evaluations::current_evaluation::task_current_evaluation_subquery_sql("t.id"),
        term = terminal(),
        run_time =
            crate::sql::status::eval_in(&EvaluationStatus::AVERAGE_RUN_TIME_EVALUATION_STATUSES),
    )
}

fn outcomes_sql() -> String {
    use BuildStatus::*;
    format!(
        "SELECT o.evaluation AS id, \
            count(*) FILTER (WHERE o.ok)::bigint AS ok, \
            count(*) FILTER (WHERE o.failing)::bigint AS failing, \
            count(*) FILTER (WHERE o.skipped)::bigint AS skipped, \
            count(*)::bigint AS total \
        FROM (SELECT ep.evaluation, coalesce(s.status IN ({ok}), false) AS ok, \
                coalesce(s.status IN ({failing}), false) AS failing, \
                coalesce(s.status = {skipped}, false) AS skipped \
            FROM entry_point ep \
            LEFT JOIN build_job bj ON bj.evaluation = ep.evaluation AND bj.derivation = ep.derivation \
            LEFT JOIN derivation_build db ON db.id = bj.derivation_build \
            CROSS JOIN LATERAL (SELECT COALESCE(bj.status_at_evaluation_end, db.status) AS status) s \
            WHERE ep.evaluation = ANY($1::uuid[]) \
            UNION ALL \
            SELECT x.evaluation, x.status = {exec_ok}, x.status = {exec_failing}, false \
            FROM exec_job x WHERE x.evaluation = ANY($1::uuid[])) o \
        GROUP BY o.evaluation",
        ok = crate::sql::status::build_in(&[Completed, Substituted]),
        failing = crate::sql::status::build_in(&[FailedPermanent, FailedTimeout]),
        skipped = i32::from(DependencyFailed),
        exec_ok = crate::sql::status::exec(ExecJobStatus::Completed),
        exec_failing = crate::sql::status::exec(ExecJobStatus::Failed),
    )
}

fn history_sql() -> String {
    format!(
        "SELECT l.id AS latest, h.id, h.status, h.created_at, h.fetch_started_at AS started_at, h.finished_at, \
            (extract(epoch FROM (h.finished_at - h.fetch_started_at)) * 1000)::bigint AS duration_ms \
        FROM evaluation l CROSS JOIN LATERAL (SELECT e.id, e.status, e.created_at, e.fetch_started_at, e.finished_at \
            FROM evaluation e LEFT JOIN task_trigger tt ON tt.id = e.\"trigger\" \
            WHERE e.task = l.task AND {NON_PR} AND e.created_at <= l.created_at \
            ORDER BY e.created_at DESC LIMIT $2) h \
        WHERE l.id = ANY($1::uuid[]) ORDER BY h.created_at"
    )
}

crate::sql_fn! {
    TASK_FACTS = task_facts_sql,
        params = [UserId],
        tier = Bulk;

    ENTRY_POINT_OUTCOMES = outcomes_sql,
        params = [EvaluationIds(64)],
        tier = Bulk;

    HISTORIES = history_sql,
        params = [EvaluationIds(64), Int(30)],
        tier = Bulk;
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskFactsRow {
    pub project: String,
    pub project_display_name: String,
    pub task: String,
    pub task_display_name: String,
    pub starred: bool,
    pub active: bool,
    pub latest: Option<LatestTaskEvaluationRow>,
    pub previous: Option<EvaluationId>,
    pub recent_14d: i64,
    pub team: bool,
    pub speed_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LatestTaskEvaluationRow {
    pub id: EvaluationId,
    pub status: EvaluationStatus,
    pub commit: String,
    pub created_at: NaiveDateTime,
    pub waiting_reason: Option<WaitingReason>,
    pub graph_version: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HistoryRow {
    pub id: EvaluationId,
    pub status: EvaluationStatus,
    pub created_at: NaiveDateTime,
    pub started_at: Option<NaiveDateTime>,
    pub finished_at: Option<NaiveDateTime>,
    pub duration_ms: Option<i64>,
}

pub(super) fn eval_status(raw: i32) -> Result<EvaluationStatus, DbErr> {
    EvaluationStatus::try_from(raw).map_err(|e| DbErr::Type(e.to_string()))
}

fn uuids(ids: &[EvaluationId]) -> Value {
    ids.iter()
        .map(|i| i.into_inner())
        .collect::<Vec<Uuid>>()
        .into()
}

fn latest(r: &QueryResult) -> Result<Option<LatestTaskEvaluationRow>, DbErr> {
    let Some(id) = r.try_get::<Option<Uuid>>("", "latest_id")? else {
        return Ok(None);
    };
    let status = eval_status(r.try_get("", "latest_status")?)?;
    let waiting_reason = r.try_get::<Option<serde_json::Value>>("", "latest_waiting_reason")?;
    Ok(Some(LatestTaskEvaluationRow {
        id: EvaluationId::new(id),
        status,
        commit: r
            .try_get::<Option<String>>("", "latest_commit")?
            .unwrap_or_default(),
        created_at: r.try_get("", "latest_created_at")?,
        waiting_reason: WaitingReason::from_status_and_json_if_waiting(
            status,
            waiting_reason.as_ref(),
        ),
        graph_version: r.try_get("", "latest_graph_version")?,
    }))
}

fn task_facts_row(r: &QueryResult) -> Result<TaskFactsRow, DbErr> {
    Ok(TaskFactsRow {
        project: r.try_get("", "project")?,
        project_display_name: r.try_get("", "project_display_name")?,
        task: r.try_get("", "task")?,
        task_display_name: r.try_get("", "task_display_name")?,
        starred: r.try_get("", "starred")?,
        active: r.try_get("", "active")?,
        team: r.try_get("", "team")?,
        latest: latest(r)?,
        previous: r
            .try_get::<Option<Uuid>>("", "previous_id")?
            .map(EvaluationId::new),
        recent_14d: r.try_get("", "recent_14d")?,
        speed_ms: r.try_get("", "speed_ms")?,
    })
}

pub async fn task_facts<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<Vec<TaskFactsRow>, DbErr> {
    db.query_all_raw(TASK_FACTS.bind([user_value(user)]))
        .await?
        .iter()
        .map(task_facts_row)
        .collect()
}

pub async fn entry_point_outcomes<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
) -> Result<HashMap<EvaluationId, (i64, i64, i64, i64)>, DbErr> {
    let mut out = HashMap::with_capacity(evaluations.len());
    for chunk in evaluations.chunks(crate::IN_CHUNK_SIZE) {
        for r in db
            .query_all_raw(ENTRY_POINT_OUTCOMES.bind([uuids(chunk)]))
            .await?
        {
            let id = EvaluationId::new(r.try_get("", "id")?);
            out.insert(
                id,
                (
                    r.try_get("", "ok")?,
                    r.try_get("", "failing")?,
                    r.try_get("", "skipped")?,
                    r.try_get("", "total")?,
                ),
            );
        }
    }
    Ok(out)
}

fn history_row(r: &QueryResult) -> Result<HistoryRow, DbErr> {
    Ok(HistoryRow {
        id: EvaluationId::new(r.try_get("", "id")?),
        status: eval_status(r.try_get("", "status")?)?,
        created_at: r.try_get("", "created_at")?,
        started_at: r.try_get("", "started_at")?,
        finished_at: r.try_get("", "finished_at")?,
        duration_ms: r.try_get("", "duration_ms")?,
    })
}

pub async fn histories<C: ConnectionTrait>(
    db: &C,
    latest: &[EvaluationId],
    n: u64,
) -> Result<HashMap<EvaluationId, Vec<HistoryRow>>, DbErr> {
    let mut out: HashMap<EvaluationId, Vec<HistoryRow>> = HashMap::new();
    for chunk in latest.chunks(crate::IN_CHUNK_SIZE) {
        let stmt = HISTORIES.bind([uuids(chunk), Value::BigInt(Some(n as i64))]);
        for r in db.query_all_raw(stmt).await? {
            out.entry(EvaluationId::new(r.try_get("", "latest")?))
                .or_default()
                .push(history_row(&r)?);
        }
    }
    Ok(out)
}

impl From<HistoryRow> for gradient_api_types::HistoryBar {
    fn from(h: HistoryRow) -> Self {
        Self {
            id: h.id,
            status: h.status,
            duration_ms: h.duration_ms,
            created_at: h.created_at,
            started_at: h.started_at,
            finished_at: h.finished_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};

    #[tokio::test]
    async fn task_card_latest_evaluation_stays_on_newest_commit_after_older_commit_rerun() {
        let (old, head, rerun) = (
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
        );
        let db = gradient_fixtures::shape::shape()
            .evaluation(old)
            .evaluation_status(EvaluationStatus::Failed)
            .evaluation(head)
            .same_task_as(old)
            .evaluation_status(EvaluationStatus::Completed)
            .evaluation(rerun)
            .same_task_as(old)
            .evaluation_status(EvaluationStatus::Failed)
            .into_database()
            .await;
        let conn = db.connection();
        for (evaluation, hours_ago) in [(old, 2), (head, 1)] {
            EEvaluation::update_many()
                .col_expr(
                    CEvaluation::CreatedAt,
                    Expr::cust(format!("created_at - interval '{hours_ago} hour'")),
                )
                .filter(CEvaluation::Id.eq(evaluation))
                .exec(&conn)
                .await
                .expect("the evaluation is moved back");
        }
        let old_commit = db
            .find::<EEvaluation>(old)
            .await
            .expect("the old run")
            .commit;
        EEvaluation::update_many()
            .col_expr(CEvaluation::Commit, Expr::value(old_commit))
            .filter(CEvaluation::Id.eq(rerun))
            .exec(&conn)
            .await
            .expect("the rerun points at the old commit");
        let project = db.rows::<EProject>().await[0].id;
        crate::rows::insert::<ERole, _>(&conn, gradient_fixtures::rows::admin_role())
            .await
            .expect("the role is written");
        let member = crate::rows::insert::<EProjectUser, _>(
            &conn,
            MProjectUser {
                project,
                ..gradient_fixtures::rows::project_member(
                    gradient_types::consts::BASE_ROLE_ADMIN_ID,
                )
            },
        )
        .await
        .expect("the member is written");

        let rows = task_facts(&conn, member.user)
            .await
            .expect("the task query runs");

        assert_eq!(
            rows.iter()
                .map(|row| row.latest.as_ref().map(|latest| latest.id))
                .collect::<Vec<_>>(),
            [Some(head)]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn entry_points_blocked_by_a_failed_dependency_count_as_skipped_and_not_as_failing() {
        let evaluation = EvaluationId::now_v7();
        let drv = |letter: &str| format!("{}-{letter}.drv", letter.repeat(32));
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .derivation(&drv("a"))
            .build_status(BuildStatus::Completed)
            .job()
            .entry_point("pkg.built")
            .derivation(&drv("b"))
            .build_status(BuildStatus::FailedPermanent)
            .job()
            .entry_point("pkg.broken")
            .derivation(&drv("c"))
            .build_status(BuildStatus::DependencyFailed)
            .job()
            .entry_point("pkg.blocked")
            .derivation(&drv("d"))
            .build_status(BuildStatus::DependencyFailed)
            .job()
            .entry_point("pkg.also-blocked")
            .into_database()
            .await;

        let outcomes = entry_point_outcomes(&db.connection(), &[evaluation])
            .await
            .expect("the outcomes are counted");
        db.finish().await;

        assert_eq!(outcomes.get(&evaluation), Some(&(1, 1, 2, 4)));
    }
}
