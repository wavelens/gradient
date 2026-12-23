/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::NON_PR;
use super::stars::user_value;
use super::tasks::eval_status;
use crate::evaluations::current_evaluation::task_current_evaluation_subquery_sql;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DbErr, QueryResult};

const EVALUATION_STATUS_BY_SEVERITY: [EvaluationStatus; 9] = [
    EvaluationStatus::Failed,
    EvaluationStatus::Aborted,
    EvaluationStatus::Building,
    EvaluationStatus::EvaluatingDerivation,
    EvaluationStatus::EvaluatingFlake,
    EvaluationStatus::Fetching,
    EvaluationStatus::Waiting,
    EvaluationStatus::Queued,
    EvaluationStatus::Completed,
];

fn severity_rank_sql(column: &str) -> String {
    let ranks: String = EVALUATION_STATUS_BY_SEVERITY
        .iter()
        .enumerate()
        .map(|(rank, status)| format!("WHEN {} THEN {rank} ", *status as i32))
        .collect();
    format!("CASE {column} {ranks}END")
}

fn rail_projects_sql() -> String {
    let severity = severity_rank_sql("latest.status");
    let current = task_current_evaluation_subquery_sql("t.id");
    format!(
        "WITH viewer AS (SELECT project FROM project_access WHERE \"user\" = $1 \
            UNION SELECT s.project FROM user_project_star s JOIN project sp ON sp.id = s.project \
            WHERE s.\"user\" = $1 AND sp.public) \
        SELECT p.id, p.name, p.display_name, \
            EXISTS (SELECT 1 FROM user_project_star s WHERE s.\"user\" = $1 AND s.project = p.id) AS starred, \
            EXISTS (SELECT 1 FROM project_access pu WHERE pu.\"user\" = $1 AND pu.project = p.id) AS member, \
            EXISTS (SELECT 1 FROM project_access ta WHERE ta.project = p.id AND ta.\"user\" = $1 AND ta.via_team) AS team, \
            (SELECT count(*) FROM evaluation e JOIN task t ON t.id = e.task LEFT JOIN task_trigger tt ON tt.id = e.\"trigger\" \
                WHERE t.project = p.id AND {NON_PR} AND e.created_at > now() - interval '14 days')::bigint AS recent_14d, \
            (SELECT latest.status FROM task t CROSS JOIN LATERAL ({current}) latest \
                WHERE t.project = p.id ORDER BY {severity} LIMIT 1) AS status, \
            (SELECT count(*) FROM task t WHERE t.project = p.id)::bigint AS task_count \
        FROM viewer v JOIN project p ON p.id = v.project ORDER BY lower(p.display_name), p.name"
    )
}

fn rail_tasks_sql() -> String {
    let current = task_current_evaluation_subquery_sql("t.id");
    format!(
        "SELECT t.project, t.name, t.display_name, latest.status \
        FROM task t LEFT JOIN LATERAL ({current}) latest ON true WHERE t.project IN (SELECT s.project FROM user_project_star s JOIN project p ON p.id = s.project \
            WHERE s.\"user\" = $1 AND (p.public OR EXISTS (SELECT 1 FROM project_access pu \
            WHERE pu.project = p.id AND pu.\"user\" = $1))) ORDER BY lower(t.display_name), t.name"
    )
}

crate::sql_fn! {
    RAIL_PROJECTS = rail_projects_sql,
        params = [UserId],
        tier = Bulk;

    RAIL_TASKS = rail_tasks_sql,
        params = [UserId],
        tier = Bulk;
}

crate::sql! {
    RAIL_CACHES = concat!("SELECT c.name, c.display_name, \
            EXISTS (SELECT 1 FROM user_cache_star s WHERE s.\"user\" = $1 AND s.cache = c.id) AS starred, \
            (SELECT count(*) FROM cached_path_signature cs WHERE cs.cache = c.id)::bigint AS nar_count \
        FROM cache c WHERE ", cache_readable!("false"), " \
        ORDER BY starred DESC, lower(c.display_name), c.name"),
        params = [UserId],
        tier = Bulk;
}

#[derive(Clone, Debug, PartialEq)]
pub struct RailProjectRow {
    pub id: ProjectId,
    pub name: String,
    pub display_name: String,
    pub starred: bool,
    pub member: bool,
    pub team: bool,
    pub recent_14d: i64,
    pub status: Option<EvaluationStatus>,
    pub task_count: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RailTaskRow {
    pub project: ProjectId,
    pub name: String,
    pub display_name: String,
    pub status: Option<EvaluationStatus>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RailCacheRow {
    pub name: String,
    pub display_name: String,
    pub starred: bool,
    pub nar_count: i64,
}

fn optional_status(r: &QueryResult) -> Result<Option<EvaluationStatus>, DbErr> {
    r.try_get::<Option<i32>>("", "status")?
        .map(eval_status)
        .transpose()
}

fn rail_project_row(r: &QueryResult) -> Result<RailProjectRow, DbErr> {
    Ok(RailProjectRow {
        id: ProjectId::new(r.try_get("", "id")?),
        name: r.try_get("", "name")?,
        display_name: r.try_get("", "display_name")?,
        starred: r.try_get("", "starred")?,
        member: r.try_get("", "member")?,
        team: r.try_get("", "team")?,
        recent_14d: r.try_get("", "recent_14d")?,
        status: optional_status(r)?,
        task_count: r.try_get("", "task_count")?,
    })
}

fn rail_task_row(r: &QueryResult) -> Result<RailTaskRow, DbErr> {
    Ok(RailTaskRow {
        project: ProjectId::new(r.try_get("", "project")?),
        name: r.try_get("", "name")?,
        display_name: r.try_get("", "display_name")?,
        status: optional_status(r)?,
    })
}

fn rail_cache_row(r: &QueryResult) -> Result<RailCacheRow, DbErr> {
    Ok(RailCacheRow {
        name: r.try_get("", "name")?,
        display_name: r.try_get("", "display_name")?,
        starred: r.try_get("", "starred")?,
        nar_count: r.try_get("", "nar_count")?,
    })
}

pub async fn rail_projects<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<Vec<RailProjectRow>, DbErr> {
    db.query_all_raw(RAIL_PROJECTS.bind([user_value(user)]))
        .await?
        .iter()
        .map(rail_project_row)
        .collect()
}

pub async fn rail_tasks<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<Vec<RailTaskRow>, DbErr> {
    db.query_all_raw(RAIL_TASKS.bind([user_value(user)]))
        .await?
        .iter()
        .map(rail_task_row)
        .collect()
}

pub async fn rail_caches<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<Vec<RailCacheRow>, DbErr> {
    db.query_all_raw(RAIL_CACHES.bind([user_value(user)]))
        .await?
        .iter()
        .map(rail_cache_row)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severity_ranks_failed_first_and_completed_last() {
        assert_eq!(
            severity_rank_sql("s"),
            "CASE s WHEN 6 THEN 0 WHEN 7 THEN 1 WHEN 3 THEN 2 WHEN 2 THEN 3 WHEN 1 THEN 4 \
             WHEN 8 THEN 5 WHEN 4 THEN 6 WHEN 0 THEN 7 WHEN 5 THEN 8 END"
        );
    }

    #[test]
    fn severity_covers_every_status() {
        use sea_orm::Iterable;
        for status in EvaluationStatus::iter() {
            assert!(
                EVALUATION_STATUS_BY_SEVERITY.contains(&status),
                "{status:?}"
            );
        }
    }

    #[tokio::test]
    async fn status_reads_the_branch_head_and_not_a_later_rerun_of_an_older_commit() {
        use sea_orm::{ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, sea_query::Expr};

        let [old, head, rerun] = [(); 3].map(|()| EvaluationId::now_v7());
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

        gradient_entity::user_project_star::Entity::insert(
            gradient_entity::user_project_star::Model {
                user: member.user,
                project,
                created_at: gradient_types::now(),
            }
            .into_active_model(),
        )
        .exec_without_returning(&conn)
        .await
        .expect("the star is written");

        let projects = rail_projects(&conn, member.user)
            .await
            .expect("the project query answers");
        let tasks = rail_tasks(&conn, member.user)
            .await
            .expect("the task query answers");

        assert_eq!(
            projects.iter().map(|row| row.status).collect::<Vec<_>>(),
            [Some(EvaluationStatus::Completed)]
        );
        assert_eq!(
            tasks.iter().map(|row| row.status).collect::<Vec<_>>(),
            [Some(EvaluationStatus::Completed)]
        );
        db.finish().await;
    }
}
