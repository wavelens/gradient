/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::*;
use sea_orm::sea_query::extension::postgres::PgExpr;
use sea_orm::sea_query::{Expr, Query};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, Order, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, Select,
};
use std::collections::HashMap;

fn built(evaluation: EvaluationId, search: Option<&str>) -> Select<EEntryPoint> {
    let has_build_job = Query::select()
        .column(CBuildJob::Derivation)
        .from(gradient_entity::build_job::Entity)
        .and_where(CBuildJob::Evaluation.eq(evaluation))
        .to_owned();
    let scope = EEntryPoint::find()
        .filter(CEntryPoint::Evaluation.eq(evaluation))
        .filter(CEntryPoint::Derivation.in_subquery(has_build_job));

    match search.map(str::trim).filter(|term| !term.is_empty()) {
        Some(term) => {
            scope.filter(Expr::col(CEntryPoint::Eval).ilike(crate::dashboard::ilike_contains(term)))
        }
        None => scope,
    }
}

/// Failed packages and packages with a failed dependency lead the list. Running builds follow. The rest come last. Items to fix appear on the first page.
fn failure_rank_sql() -> String {
    use gradient_entity::build::BuildStatus::*;
    format!(
        "(SELECT CASE WHEN s.status IN ({failed}) THEN 0 WHEN s.status = {dependency_failed} THEN 1 \
         WHEN s.status = {building} THEN 2 ELSE 3 END \
         FROM build_job bj JOIN derivation_build db ON db.id = bj.derivation_build \
         CROSS JOIN LATERAL (SELECT COALESCE(bj.status_at_evaluation_end, db.status) AS status) s \
         WHERE bj.evaluation = \"entry_point\".\"evaluation\" AND bj.derivation = \"entry_point\".\"derivation\")",
        failed = crate::sql::status::build_in(&[FailedPermanent, FailedTransient, FailedTimeout]),
        building = i32::from(Building),
        dependency_failed = i32::from(DependencyFailed),
    )
}

pub async fn count_built<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    search: Option<&str>,
) -> Result<u64, DbErr> {
    built(evaluation, search).count(db).await
}

pub async fn built_page<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    search: Option<&str>,
    offset: u64,
    limit: u64,
) -> Result<Vec<MEntryPoint>, DbErr> {
    built(evaluation, search)
        .order_by(Expr::cust(failure_rank_sql()), Order::Asc)
        .order_by_asc(CEntryPoint::Eval)
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
}

pub async fn of_evaluations<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
) -> Result<Vec<MEntryPoint>, DbErr> {
    EEntryPoint::find()
        .filter(CEntryPoint::Evaluation.is_in(evaluations.iter().copied()))
        .all(db)
        .await
}

pub async fn attribute_paths_by_derivation_id<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    derivations: &[DerivationId],
) -> Result<HashMap<DerivationId, Vec<String>>, DbErr> {
    let entry_points = crate::fetch_in_chunks(derivations, |chunk| {
        EEntryPoint::find()
            .filter(CEntryPoint::Evaluation.eq(evaluation))
            .filter(CEntryPoint::Derivation.is_in(chunk))
            .order_by_asc(CEntryPoint::Eval)
            .all(db)
    })
    .await?;
    let mut paths: HashMap<DerivationId, Vec<String>> = HashMap::new();
    for entry_point in entry_points {
        paths
            .entry(entry_point.derivation)
            .or_default()
            .push(entry_point.eval);
    }
    Ok(paths)
}

pub async fn by_attribute<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    attribute: &str,
) -> Result<Option<MEntryPoint>, DbErr> {
    EEntryPoint::find()
        .filter(CEntryPoint::Evaluation.eq(evaluation))
        .filter(CEntryPoint::Eval.eq(attribute))
        .one(db)
        .await
}

pub async fn any_evaluation_ever_has_entry_point_with_attribute<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    attribute: &str,
) -> Result<bool, DbErr> {
    Ok(EEntryPoint::find()
        .filter(CEntryPoint::Task.eq(task))
        .filter(CEntryPoint::Eval.eq(attribute))
        .one(db)
        .await?
        .is_some())
}

pub async fn newest_entry_points_for_task_attribute_path<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    attribute: &str,
    limit: u64,
) -> Result<Vec<MEntryPoint>, DbErr> {
    let completed_or_failed = Query::select()
        .column(CEvaluation::Id)
        .from(gradient_entity::evaluation::Entity)
        .and_where(CEvaluation::Task.eq(task))
        .and_where(
            CEvaluation::Status.is_in(EvaluationStatus::AVERAGE_RUN_TIME_EVALUATION_STATUSES),
        )
        .to_owned();
    EEntryPoint::find()
        .filter(CEntryPoint::Task.eq(task))
        .filter(CEntryPoint::Eval.eq(attribute))
        .filter(CEntryPoint::Evaluation.in_subquery(completed_or_failed))
        .order_by_desc(CEntryPoint::CreatedAt)
        .limit(limit)
        .all(db)
        .await
}

pub async fn of_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Vec<MEntryPoint>, DbErr> {
    EEntryPoint::find()
        .filter(CEntryPoint::Evaluation.eq(evaluation))
        .all(db)
        .await
}

crate::sql! {
    ENTRY_POINTS_OF_EVALUATION_WITH_DERIVATION_ID =
        "SELECT id, eval, derivation FROM entry_point WHERE evaluation = $1",
        params = [EvaluationId],
        tier = Bulk;

    // Wrapping the subquery in `IS TRUE` can stop PostgreSQL from turning it into a join. Planner statistics expect one row for a new evaluation. This can last until the next `ANALYZE`. A join can make PostgreSQL read all jobs of the evaluation again for each entry point.
    ENTRY_POINTS_OF_EVALUATION_WITH_DERIVATION_ID_AND_BUILD_STATUS =
        "SELECT bj.derivation, COALESCE(bj.status_at_evaluation_end, db.status) AS build_status \
         FROM build_job bj JOIN derivation_build db ON db.id = bj.derivation_build \
         WHERE bj.evaluation = $1 \
           AND (bj.derivation IN (SELECT derivation FROM entry_point WHERE evaluation = $1)) IS TRUE",
        params = [EvaluationId],
        tier = Bulk,
        budget = crate::sql::Budget::bulk().buffers(100_000)
            .because("Status requests read all jobs for an evaluation and one build per entry point. One evaluation can contain over 20,000 entry points and 60,000 jobs.");
}

#[derive(FromQueryResult)]
struct EntryPointDerivationRow {
    id: EntryPointId,
    eval: String,
    derivation: DerivationId,
}

#[derive(FromQueryResult)]
struct EvalEntryPointBuildStatusRow {
    derivation: DerivationId,
    build_status: BuildStatus,
}

#[derive(Debug, PartialEq, Eq)]
pub struct EntryPointBuildStatusRow {
    pub id: EntryPointId,
    pub eval: String,
    pub build_status: Option<BuildStatus>,
}

pub async fn list_for_evaluation_with_build_status<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Vec<EntryPointBuildStatusRow>, DbErr> {
    let mut entry_points = EntryPointDerivationRow::find_by_statement(
        ENTRY_POINTS_OF_EVALUATION_WITH_DERIVATION_ID.bind([evaluation.into()]),
    )
    .all(db)
    .await?;
    if entry_points.is_empty() {
        return Ok(Vec::new());
    }
    entry_points.sort_unstable_by_key(|entry_point| entry_point.id);

    let build_statuses: HashMap<DerivationId, BuildStatus> =
        EvalEntryPointBuildStatusRow::find_by_statement(
            ENTRY_POINTS_OF_EVALUATION_WITH_DERIVATION_ID_AND_BUILD_STATUS
                .bind([evaluation.into()]),
        )
        .all(db)
        .await?
        .into_iter()
        .map(|row| (row.derivation, row.build_status))
        .collect();
    Ok(entry_points
        .into_iter()
        .map(|entry_point| EntryPointBuildStatusRow {
            id: entry_point.id,
            eval: entry_point.eval,
            build_status: build_statuses.get(&entry_point.derivation).copied(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn entry_points_have_the_status_at_evaluation_end_before_the_current_build_status() {
        use gradient_fixtures::shape::shape;

        let (evaluation, other_evaluation) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let drv = |letter: &str| format!("{}-{letter}.drv", letter.repeat(32));
        let db = shape()
            .evaluation(evaluation)
            .derivation(&drv("a"))
            .build_status(BuildStatus::Building)
            .job()
            .entry_point("pkg.running")
            .derivation(&drv("b"))
            .build_status(BuildStatus::Completed)
            .job()
            .entry_point("pkg.failed_then_repaired")
            .derivation(&drv("c"))
            .entry_point("pkg.without_job")
            .evaluation(other_evaluation)
            .derivation(&drv("d"))
            .build_status(BuildStatus::Completed)
            .job()
            .entry_point("pkg.other")
            .into_database()
            .await;
        let conn = db.connection();
        conn.execute_unprepared(&format!(
            "UPDATE build_job SET status_at_evaluation_end = {} WHERE derivation = \
             (SELECT derivation FROM entry_point WHERE eval = 'pkg.failed_then_repaired')",
            i32::from(BuildStatus::FailedPermanent)
        ))
        .await
        .unwrap();

        let mut rows: Vec<_> = list_for_evaluation_with_build_status(&conn, evaluation)
            .await
            .unwrap()
            .into_iter()
            .map(|row| (row.eval, row.build_status))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        db.finish().await;

        assert_eq!(
            rows,
            [
                (
                    "pkg.failed_then_repaired".to_owned(),
                    Some(BuildStatus::FailedPermanent)
                ),
                ("pkg.running".to_owned(), Some(BuildStatus::Building)),
                ("pkg.without_job".to_owned(), None),
            ]
        );
    }

    #[tokio::test]
    async fn a_new_large_evaluation_without_planner_statistics_reads_rows_linearly_and_does_not_scan_all_jobs_per_entry_point()
     {
        use gradient_fixtures::shape::shape;
        use sea_orm::TransactionTrait;

        const JOBS: i64 = 2000;
        const ENTRY_POINTS: usize = 500;
        let (known, new) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let mut shape = shape().evaluation(new).evaluation(known);
        for number in 0..JOBS {
            shape = shape
                .derivation(&format!("{number:032}-package.drv"))
                .build_status(BuildStatus::Queued)
                .job();
            if number < ENTRY_POINTS as i64 {
                shape = shape.entry_point(&format!("pkg.{number}"));
            }
        }
        let db = shape.into_database().await;
        db.execute(&format!(
            "ALTER TABLE build_job SET (autovacuum_enabled = false); \
             ALTER TABLE entry_point SET (autovacuum_enabled = false); \
             ANALYZE; \
             INSERT INTO build_job \
             SELECT (jsonb_populate_record(job, jsonb_build_object('id', uuidv7(), 'evaluation', '{new}'))).* \
             FROM build_job job; \
             INSERT INTO entry_point \
             SELECT (jsonb_populate_record(ep, jsonb_build_object('id', uuidv7(), 'evaluation', '{new}'))).* \
             FROM entry_point ep"
        ))
        .await;

        let rows_read = "SELECT sum(coalesce(idx_tup_fetch, 0) + coalesce(seq_tup_read, 0))::bigint \
                         FROM pg_stat_xact_user_tables";
        let txn = db.connection().begin().await.unwrap();
        let before = crate::test_ctx::count(&txn, rows_read).await;
        let listed = list_for_evaluation_with_build_status(&txn, new)
            .await
            .unwrap();
        let read = crate::test_ctx::count(&txn, rows_read).await - before;
        txn.commit().await.unwrap();
        db.finish().await;

        assert_eq!(listed.len(), ENTRY_POINTS);
        assert!(
            listed
                .iter()
                .all(|row| row.build_status == Some(BuildStatus::Queued))
        );
        assert!(listed.is_sorted_by_key(|row| row.id));
        assert!(
            read <= 5 * JOBS,
            "read {read} rows for {JOBS} jobs and {ENTRY_POINTS} entry points"
        );
    }

    #[tokio::test]
    async fn test_built_entry_points_page_and_count_with_search_ranking_and_paging() {
        use gradient_entity::build::BuildStatus;
        use gradient_fixtures::shape::shape;

        let evaluation = EvaluationId::now_v7();
        let drv = |letter: &str| format!("{}-{letter}.drv", letter.repeat(32));
        let db = shape()
            .evaluation(evaluation)
            .derivation(&drv("a"))
            .build_status(BuildStatus::Completed)
            .job()
            .entry_point("pkg.alpha")
            .derivation(&drv("b"))
            .build_status(BuildStatus::FailedPermanent)
            .job()
            .entry_point("pkg.zeta")
            .derivation(&drv("c"))
            .build_status(BuildStatus::DependencyFailed)
            .job()
            .entry_point("pkg.mid")
            .derivation(&drv("f"))
            .build_status(BuildStatus::Building)
            .job()
            .entry_point("pkg.running")
            .derivation(&drv("d"))
            .entry_point("pkg.hidden")
            .into_database()
            .await;
        let conn = db.connection();
        let attrs = |entry_points: Vec<MEntryPoint>| -> Vec<String> {
            entry_points.into_iter().map(|e| e.eval).collect()
        };

        let everything = built_page(&conn, evaluation, None, 0, 10).await.unwrap();
        let blank = count_built(&conn, evaluation, Some("  ")).await.unwrap();
        let searched = built_page(&conn, evaluation, Some(" ALPHA "), 0, 10)
            .await
            .unwrap();
        let searched_count = count_built(&conn, evaluation, Some(" ALPHA "))
            .await
            .unwrap();
        let second = built_page(&conn, evaluation, None, 1, 1).await.unwrap();
        let unknown = count_built(&conn, EvaluationId::now_v7(), None)
            .await
            .unwrap();
        db.finish().await;

        assert_eq!(
            attrs(everything),
            ["pkg.zeta", "pkg.mid", "pkg.running", "pkg.alpha"]
        );
        assert_eq!(blank, 4, "an entry point without a build job is not built");
        assert_eq!(attrs(searched), ["pkg.alpha"]);
        assert_eq!(searched_count, 1);
        assert_eq!(attrs(second), ["pkg.mid"]);
        assert_eq!(unknown, 0);
    }

    #[tokio::test]
    async fn metrics_read_entry_points_of_completed_and_failed_evaluations_only() {
        const HELLO: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello.drv";
        let [completed, failed, aborted] = [(); 3].map(|_| EvaluationId::now_v7());
        let db = gradient_fixtures::shape::shape()
            .evaluation(completed)
            .evaluation_status(EvaluationStatus::Completed)
            .derivation(HELLO)
            .entry_point("packages.hello")
            .evaluation(failed)
            .same_task_as(completed)
            .evaluation_status(EvaluationStatus::Failed)
            .derivation(HELLO)
            .entry_point("packages.hello")
            .evaluation(aborted)
            .same_task_as(completed)
            .evaluation_status(EvaluationStatus::Aborted)
            .derivation(HELLO)
            .entry_point("packages.hello")
            .into_database()
            .await;
        let task = db.rows::<EEntryPoint>().await[0].task;

        let mut read: Vec<EvaluationId> = newest_entry_points_for_task_attribute_path(
            &db.connection(),
            task,
            "packages.hello",
            10,
        )
        .await
        .expect("the entry points are read")
        .into_iter()
        .map(|entry_point| entry_point.evaluation)
        .collect();
        read.sort();

        let mut expected = vec![completed, failed];
        expected.sort();
        assert_eq!(read, expected);
        db.finish().await;
    }
}
