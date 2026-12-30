/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;

use chrono::NaiveDateTime;
use gradient_entity::cluster_job::ClusterJobStatus;
use gradient_entity::eval_cost_report::{
    Column as CCostReport, Entity as ECostReport, Model as MCostReport,
};
use gradient_entity::eval_shard::EvalShardState;
use gradient_entity::evaluation_attr_cost::{
    Column as CEvaluationAttrCost, Entity as EEvaluationAttrCost,
};
use gradient_entity::evaluation_metric::{
    Column as CEvaluationMetric, Entity as EEvaluationMetric, Model as MEvaluationMetric,
};
use gradient_entity::flake_output_node::{Column as CFlakeOutputNode, Entity as EFlakeOutputNode};
use gradient_entity::ids::{EvalCostReportId, EvaluationId, EvaluationMetricId, TaskId};
use gradient_wire::types::{EvalSetCost, EvalStatsReport, EvalSubtreeCost};
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, IntoActiveModel,
    QueryFilter, QueryOrder, TransactionSession, TransactionTrait,
};

use crate::eval_costs::{record_eval_costs, record_last_five_times, save_split_costs};
use crate::scheduling::assignment_record::EVAL_KEY_PREFIX;

crate::sql_fn! {
    EVALUATION_ELAPSED_MS = || format!(
        "SELECT run.worker_count, run.elapsed_ms, run.has_failed_shard FROM ( \
             SELECT CASE c.status WHEN {failed_cluster} THEN 2 ELSE 0 END AS rank, \
                 count(*)::smallint AS worker_count, \
                 extract(epoch FROM $2::timestamp - c.created_at)::float8 * 1000 AS elapsed_ms, \
                 EXISTS (SELECT 1 FROM eval_shard s \
                         WHERE s.evaluation = $1 AND s.state = {failed_shard}) AS has_failed_shard \
             FROM cluster_member m JOIN cluster_job c ON c.id = m.cluster_job \
             WHERE m.evaluation = $1 AND m.eval_index IS NOT NULL GROUP BY c.id \
             UNION ALL \
             SELECT 1, 1::smallint, \
                 sum(extract(epoch FROM coalesce(d.finished_at, $2::timestamp) \
                     - d.dispatched_at))::float8 * 1000, false \
             FROM dispatched_job d \
             WHERE d.evaluation_id = $1 AND d.cluster_attempt IS NULL \
                 AND d.job_id = '{EVAL_KEY_PREFIX}' || $1::text \
             HAVING count(*) > 0) run \
         ORDER BY run.rank LIMIT 1",
        failed_cluster = i16::from(ClusterJobStatus::Failed),
        failed_shard = i16::from(EvalShardState::Failed),
    ),
        params = [EvaluationId, Now];

    MAX_THUNKS_OF_NEWEST_OTHER_SAME_TASK_SAME_WORKER_EVALS = || format!(
        "SELECT max(same.total_thunks) AS max_thunks FROM ( \
             SELECT m.total_thunks \
             FROM (SELECT id, created_at FROM evaluation WHERE task = $1 AND id <> $2 \
                   ORDER BY created_at DESC LIMIT 50) e \
                 JOIN evaluation_metric m ON m.evaluation = e.id \
             WHERE greatest(1, (SELECT count(*) \
                     FROM cluster_member s JOIN cluster_job c ON c.id = s.cluster_job \
                     WHERE s.evaluation = e.id AND s.eval_index IS NOT NULL \
                         AND c.status <> {failed_cluster})) = $3 \
             ORDER BY e.created_at DESC LIMIT 10) same",
        failed_cluster = i16::from(ClusterJobStatus::Failed),
    ),
        params = [TaskId, EvaluationId, Int(1)];
}

#[derive(Debug, FromQueryResult)]
struct EvaluationRun {
    worker_count: i16,
    elapsed_ms: f64,
    has_failed_shard: bool,
}

pub async fn stage_eval_report<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    job: &str,
    report: &EvalStatsReport,
) -> Result<(), DbErr> {
    let report = serde_json::to_value(report).map_err(|e| DbErr::Json(e.to_string()))?;
    let row = MCostReport {
        id: EvalCostReportId::now_v7(),
        evaluation,
        job: job.to_owned(),
        report,
        created_at: gradient_types::now(),
    };

    ECostReport::insert(row.into_active_model())
        .exec_without_returning(db)
        .await?;

    Ok(())
}

pub async fn fold_eval_reports<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    evaluation: EvaluationId,
    task: Option<TaskId>,
    evaluation_succeeded: bool,
    end_time: NaiveDateTime,
) -> Result<(), DbErr> {
    let txn = db.begin().await?;
    let reports = staged_reports(&txn, evaluation).await?;
    if reports.is_empty() {
        return txn.commit().await;
    }

    let merged = merge_reports(reports);
    upsert_metric(&txn, evaluation, &merged).await?;
    let has_costs = !merged.sets.is_empty() || !merged.subtrees.is_empty();
    if let Some(task) = task
        && has_costs
    {
        save_report_costs(
            &txn,
            evaluation,
            task,
            &merged,
            evaluation_succeeded,
            end_time,
        )
        .await?;
    }

    drop_eval_reports(&txn, evaluation).await?;
    txn.commit().await
}

async fn save_report_costs<C: ConnectionTrait + TransactionTrait>(
    txn: &C,
    evaluation: EvaluationId,
    task: TaskId,
    merged: &EvalStatsReport,
    evaluation_succeeded: bool,
    end_time: NaiveDateTime,
) -> Result<(), DbErr> {
    let (sets, subtrees) = (&merged.sets, &merged.subtrees);
    let run = evaluation_elapsed_ms(txn, evaluation, end_time).await?;
    match &run {
        Some(run) if run.worker_count > 1 => {
            if evaluation_succeeded && !run.has_failed_shard {
                let all_workers_ms = f64::from(run.worker_count) * run.elapsed_ms;
                save_split_costs(txn, task, sets, subtrees, all_workers_ms).await?;
            }
        }
        _ => record_eval_costs(txn, task, sets, subtrees).await?,
    }
    if evaluation_succeeded
        && let Some(run) = run.filter(|run| !run.has_failed_shard)
        && !is_mostly_cached(txn, evaluation, task, run.worker_count, merged.total_thunks).await?
    {
        record_last_five_times(txn, task, run.worker_count, run.elapsed_ms).await?;
    }

    Ok(())
}

async fn evaluation_elapsed_ms<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    end_time: NaiveDateTime,
) -> Result<Option<EvaluationRun>, DbErr> {
    let values = [evaluation.into(), end_time.into()];
    EvaluationRun::find_by_statement(EVALUATION_ELAPSED_MS.bind(values))
        .one(db)
        .await
}

async fn is_mostly_cached<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    task: TaskId,
    worker_count: i16,
    total_thunks: u64,
) -> Result<bool, DbErr> {
    let query = MAX_THUNKS_OF_NEWEST_OTHER_SAME_TASK_SAME_WORKER_EVALS.bind([
        task.into(),
        evaluation.into(),
        i64::from(worker_count).into(),
    ]);
    let max_thunks: Option<i64> = match db.query_one_raw(query).await? {
        Some(row) => row.try_get("", "max_thunks")?,
        None => None,
    };

    Ok(max_thunks.is_some_and(|max| total_thunks * 2 < max.unsigned_abs()))
}

pub async fn drop_eval_reports<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<(), DbErr> {
    ECostReport::delete_many()
        .filter(CCostReport::Evaluation.eq(evaluation))
        .exec(db)
        .await?;

    Ok(())
}

pub async fn drop_reported_eval_stats<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<(), DbErr> {
    drop_eval_reports(db, evaluation).await?;
    EEvaluationAttrCost::delete_many()
        .filter(CEvaluationAttrCost::Evaluation.eq(evaluation))
        .exec(db)
        .await?;
    EFlakeOutputNode::delete_many()
        .filter(CFlakeOutputNode::Evaluation.eq(evaluation))
        .exec(db)
        .await?;

    Ok(())
}

pub fn merge_reports(reports: Vec<EvalStatsReport>) -> EvalStatsReport {
    let mut merged = EvalStatsReport {
        worker_id: reports
            .first()
            .map(|report| report.worker_id.clone())
            .unwrap_or_default(),
        ..Default::default()
    };
    let mut sets: BTreeMap<Vec<String>, Vec<EvalSetCost>> = BTreeMap::new();
    let mut subtrees: BTreeMap<Vec<String>, EvalSubtreeCost> = BTreeMap::new();

    for report in reports {
        add_totals(&mut merged, &report);
        merged.per_entry_point.extend(report.per_entry_point);
        merged.flake_nodes.extend(report.flake_nodes);
        for set in report.sets {
            sets.entry(set.path.clone()).or_default().push(set);
        }

        for subtree in report.subtrees {
            let sum = subtrees
                .entry(subtree.path.clone())
                .or_insert_with(|| EvalSubtreeCost {
                    path: subtree.path.clone(),
                    ..Default::default()
                });
            sum.attrs += subtree.attrs;
            sum.eval_ms += subtree.eval_ms;
        }
    }

    merged.sets = sets.into_values().map(merge_set).collect();
    merged.subtrees = subtrees.into_values().collect();
    merged
}

fn add_totals(merged: &mut EvalStatsReport, report: &EvalStatsReport) {
    merged.total_thunks += report.total_thunks;
    merged.fn_calls += report.fn_calls;
    merged.primop_calls += report.primop_calls;
    merged.lookups += report.lookups;
    merged.alloc_bytes += report.alloc_bytes;
    merged.total_eval_ms += report.total_eval_ms;
    merged.peak_heap_mb = merged.peak_heap_mb.max(report.peak_heap_mb);
    merged.peak_rss_mb = merged.peak_rss_mb.max(report.peak_rss_mb);
}

fn merge_set(reported: Vec<EvalSetCost>) -> EvalSetCost {
    let startups: Vec<u64> = reported.iter().filter_map(|set| set.startup_ms).collect();

    EvalSetCost {
        path: reported[0].path.clone(),
        startup_ms: median(startups),
        peak_rss_mb: reported
            .iter()
            .map(|set| set.peak_rss_mb)
            .max()
            .unwrap_or(0),
    }
}

fn median(mut values: Vec<u64>) -> Option<u64> {
    values.sort_unstable();
    let middle = values.len() / 2;
    match values.len() {
        0 => None,
        len if len % 2 == 1 => Some(values[middle]),
        _ => Some(values[middle - 1].midpoint(values[middle])),
    }
}

async fn staged_reports(
    db: &impl ConnectionTrait,
    evaluation: EvaluationId,
) -> Result<Vec<EvalStatsReport>, DbErr> {
    ECostReport::find()
        .filter(CCostReport::Evaluation.eq(evaluation))
        .order_by_asc(CCostReport::CreatedAt)
        .order_by_asc(CCostReport::Id)
        .all(db)
        .await?
        .into_iter()
        .map(|row| serde_json::from_value(row.report).map_err(|e| DbErr::Json(e.to_string())))
        .collect()
}

async fn upsert_metric(
    db: &impl ConnectionTrait,
    evaluation: EvaluationId,
    report: &EvalStatsReport,
) -> Result<(), DbErr> {
    let metric = MEvaluationMetric {
        id: EvaluationMetricId::now_v7(),
        evaluation,
        total_thunks: report.total_thunks as i64,
        fn_calls: report.fn_calls as i64,
        primop_calls: report.primop_calls as i64,
        lookups: report.lookups as i64,
        alloc_bytes: report.alloc_bytes as i64,
        peak_heap_mb: report.peak_heap_mb as i64,
        peak_rss_mb: report.peak_rss_mb as i64,
        total_eval_ms: report.total_eval_ms as i64,
        worker_id: report.worker_id.clone(),
        created_at: gradient_types::now(),
        ..Default::default()
    }
    .into_active_model();

    let stats = [
        CEvaluationMetric::TotalThunks,
        CEvaluationMetric::FnCalls,
        CEvaluationMetric::PrimopCalls,
        CEvaluationMetric::Lookups,
        CEvaluationMetric::AllocBytes,
        CEvaluationMetric::PeakHeapMb,
        CEvaluationMetric::PeakRssMb,
        CEvaluationMetric::TotalEvalMs,
        CEvaluationMetric::WorkerId,
    ];
    EEvaluationMetric::insert(metric)
        .on_conflict(
            OnConflict::column(CEvaluationMetric::Evaluation)
                .update_columns(stats)
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval_costs::{TaskEvalCosts, WorkerCountSample, load_eval_costs};
    use crate::scheduling::cluster::finish_cluster_job;
    use gradient_entity::cluster_job::ClusterJobStatus;
    use gradient_entity::eval_shard::EvalShardState;
    use gradient_entity::evaluation::EvaluationStatus;
    use gradient_entity::ids::ClusterJobId;
    use gradient_fixtures::mock::{exec_ok, mock_db, raw_statements};
    use gradient_fixtures::test_date;
    use sea_orm::{DatabaseConnection, Statement};

    fn path(name: &str) -> Vec<String> {
        vec!["hydraJobs".into(), name.into()]
    }

    fn set(name: &str, startup_ms: Option<u64>, peak_rss_mb: u64) -> EvalSetCost {
        EvalSetCost {
            path: path(name),
            startup_ms,
            peak_rss_mb,
        }
    }

    fn subtree(name: &str, attrs: u64, eval_ms: u64) -> EvalSubtreeCost {
        EvalSubtreeCost {
            path: path(name),
            attrs,
            eval_ms,
        }
    }

    fn member(worker: &str, thunks: u64, peak_rss_mb: u64) -> EvalStatsReport {
        EvalStatsReport {
            worker_id: worker.into(),
            total_thunks: thunks,
            fn_calls: thunks / 2,
            total_eval_ms: thunks / 10,
            peak_heap_mb: peak_rss_mb / 2,
            peak_rss_mb,
            ..Default::default()
        }
    }

    fn staged(evaluation: EvaluationId, report: &EvalStatsReport) -> MCostReport {
        MCostReport {
            id: EvalCostReportId::now_v7(),
            evaluation,
            job: format!("eval:{evaluation}"),
            report: serde_json::to_value(report).expect("a report encodes"),
            created_at: gradient_types::now(),
        }
    }

    fn holding(rows: Vec<MCostReport>) -> DatabaseConnection {
        mock_db()
            .append_query_results([rows])
            .append_query_results([Vec::<BTreeMap<&str, sea_orm::Value>>::new()])
            .append_exec_results((0..16).map(|_| exec_ok()))
            .into_connection()
    }

    fn starting_with<'a>(statements: &'a [Statement], prefix: &str) -> Vec<&'a Statement> {
        statements
            .iter()
            .filter(|statement| statement.sql.starts_with(prefix))
            .collect()
    }

    fn bound(statement: &Statement) -> String {
        format!("{:?}", statement.values)
    }

    #[test]
    fn counters_add_and_peaks_take_the_maximum() {
        let merged = merge_reports(vec![member("w1", 1000, 800), member("w2", 3000, 500)]);

        assert_eq!(
            (
                merged.total_thunks,
                merged.fn_calls,
                merged.total_eval_ms,
                merged.peak_heap_mb,
                merged.peak_rss_mb,
                merged.worker_id.as_str(),
            ),
            (4000, 2000, 400, 400, 800, "w1")
        );
    }

    #[test]
    fn a_set_reported_by_two_members_takes_the_median_startup() {
        let first = EvalStatsReport {
            sets: vec![set("perl", Some(100), 900), set("python", None, 300)],
            subtrees: vec![subtree("perl", 10, 500)],
            ..Default::default()
        };
        let second = EvalStatsReport {
            sets: vec![set("perl", Some(300), 1200), set("python", None, 400)],
            subtrees: vec![subtree("perl", 5, 100), subtree("python", 2, 40)],
            ..Default::default()
        };

        let merged = merge_reports(vec![first, second]);

        assert_eq!(
            merged.sets,
            vec![set("perl", Some(200), 1200), set("python", None, 400)]
        );
        assert_eq!(
            merged.subtrees,
            vec![subtree("perl", 15, 600), subtree("python", 2, 40)]
        );
    }

    #[tokio::test]
    async fn member_reports_of_one_evaluation_fold_into_one_sample() {
        let evaluation = EvaluationId::now_v7();
        let primary = EvalStatsReport {
            sets: vec![set("perl", Some(100), 900)],
            subtrees: vec![subtree("perl", 10, 500)],
            ..member("w1", 1000, 800)
        };
        let companion = EvalStatsReport {
            sets: vec![set("perl", Some(300), 700)],
            subtrees: vec![subtree("perl", 5, 100)],
            ..member("w2", 2000, 600)
        };
        let db = holding(vec![
            staged(evaluation, &primary),
            staged(evaluation, &companion),
        ]);

        fold_eval_reports(&db, evaluation, Some(TaskId::now_v7()), true, test_date())
            .await
            .expect("fold");

        let statements = raw_statements(db.into_transaction_log());
        let metrics = starting_with(&statements, "INSERT INTO \"evaluation_metric\"");
        assert_eq!(metrics.len(), 1, "{statements:?}");
        assert!(
            bound(metrics[0]).contains("BigInt(Some(3000))"),
            "{}",
            bound(metrics[0])
        );
        assert_eq!(
            starting_with(&statements, "INSERT INTO \"eval_set_cost\"").len(),
            1
        );
        let subtrees = starting_with(&statements, "INSERT INTO \"eval_subtree_cost\"");
        assert_eq!(subtrees.len(), 1);
        assert!(
            bound(subtrees[0]).contains("Double(Some(15.0))"),
            "{}",
            bound(subtrees[0])
        );
        assert_eq!(
            starting_with(&statements, "DELETE FROM \"eval_cost_report\"").len(),
            1
        );
    }

    fn single_worker_report() -> EvalStatsReport {
        EvalStatsReport {
            sets: vec![set("perl", Some(100), 900)],
            subtrees: vec![subtree("perl", 10, 5000)],
            ..member("w1", 1000, 900)
        }
    }

    fn split_member_report() -> EvalStatsReport {
        EvalStatsReport {
            sets: vec![set("perl", Some(700), 1300)],
            subtrees: vec![subtree("perl", 10, 9000), subtree("added", 1, 900)],
            ..member("w2", 1000, 1300)
        }
    }

    fn evaluation_start_time(eval_ms: i64) -> NaiveDateTime {
        test_date() - chrono::TimeDelta::milliseconds(eval_ms)
    }

    struct SplitEvaluationCase {
        db: gradient_fixtures::database::TestDatabase,
        single: EvaluationId,
        split: EvaluationId,
        cluster: ClusterJobId,
        task: TaskId,
    }

    impl SplitEvaluationCase {
        async fn start() -> Self {
            let (single, split, cluster) = (
                EvaluationId::now_v7(),
                EvaluationId::now_v7(),
                ClusterJobId::now_v7(),
            );
            let db = gradient_fixtures::shape::shape()
                .evaluation(single)
                .eval_assignment()
                .evaluation(split)
                .eval_assignment()
                .split_member_of(cluster, "primary", 0)
                .split_member_of(cluster, "companion", 1)
                .split_member_of(cluster, "companion", 2)
                .cluster(
                    cluster,
                    false,
                    2,
                    ClusterJobStatus::Running,
                    1,
                    gradient_types::now(),
                )
                .eval_split_of(cluster)
                .into_database()
                .await;
            let task = db.task_of(single).await;

            Self {
                db,
                single,
                split,
                cluster,
                task,
            }
        }

        async fn fold(
            &self,
            evaluation: EvaluationId,
            reports: &[EvalStatsReport],
            evaluation_succeeded: bool,
        ) {
            let conn = self.db.connection();
            for report in reports {
                stage_eval_report(&conn, evaluation, "eval:job", report)
                    .await
                    .expect("stage");
            }
            fold_eval_reports(
                &conn,
                evaluation,
                Some(self.task),
                evaluation_succeeded,
                test_date(),
            )
            .await
            .expect("fold");
        }

        async fn evaluate_on_one_worker(&self, eval_ms: i64, evaluation_succeeded: bool) {
            self.db
                .execute(&format!(
                    "UPDATE dispatched_job SET dispatched_at = '{}'",
                    evaluation_start_time(eval_ms)
                ))
                .await;
            self.fold(self.single, &[single_worker_report()], evaluation_succeeded)
                .await;
        }

        async fn evaluate_on_three_workers(&self, eval_ms: i64, evaluation_succeeded: bool) {
            self.db
                .execute(&format!(
                    "UPDATE cluster_job SET created_at = '{}'",
                    evaluation_start_time(eval_ms)
                ))
                .await;
            let reports = [(); 3].map(|()| split_member_report());
            self.fold(self.split, &reports, evaluation_succeeded).await;
        }

        async fn seconds(&self, worker_count: i16) -> Vec<f64> {
            self.costs()
                .await
                .last_times_by_worker_count
                .get(&worker_count)
                .map(|sample| sample.recent_eval_ms.iter().map(|ms| ms / 1000.0).collect())
                .unwrap_or_default()
        }

        async fn costs(&self) -> TaskEvalCosts {
            let mut costs = load_eval_costs(&self.db.connection(), self.task)
                .await
                .expect("costs");
            costs.subtrees.sort_by(|a, b| a.path.cmp(&b.path));
            costs
        }
    }

    #[tokio::test]
    async fn split_evaluations_store_their_time_and_keep_the_costs_of_one_worker() {
        let case = SplitEvaluationCase::start().await;
        case.evaluate_on_one_worker(40_000, true).await;
        let alone = case.costs().await;
        case.evaluate_on_three_workers(30_000, true).await;
        let after_split = case.costs().await;
        let seconds = [case.seconds(1).await, case.seconds(3).await];
        case.db.finish().await;

        assert_eq!(seconds, [[40.0], [30.0]]);
        assert_eq!(alone.closest_measured_sample(3), None);
        assert_eq!(after_split.sets[0].startup_ms, Some(100.0));
        assert_eq!(after_split.sets[0].max_peak_rss_mb, 1300.0);
        let times: Vec<(&str, f64)> = after_split
            .subtrees
            .iter()
            .map(|subtree| (subtree.path[1].as_str(), subtree.ms_per_attr))
            .collect();
        assert_eq!(times, vec![("added", 400.0), ("perl", 500.0)]);
    }

    #[tokio::test]
    async fn only_the_last_five_times_of_each_worker_count_stay_and_their_median_ignores_outliers()
    {
        let case = SplitEvaluationCase::start().await;
        for seconds in [900, 40, 42, 800, 41, 43] {
            case.evaluate_on_one_worker(seconds * 1000, true).await;
        }
        case.evaluate_on_three_workers(30_000, true).await;
        case.evaluate_on_three_workers(600_000, true).await;
        let costs = case.costs().await;
        let seconds = [case.seconds(1).await, case.seconds(3).await];
        case.db.finish().await;

        assert_eq!(
            seconds,
            [vec![43.0, 41.0, 800.0, 42.0, 40.0], vec![600.0, 30.0]]
        );
        let medians = [
            Some(&costs.last_times_by_worker_count[&1]),
            costs.closest_measured_sample(4),
        ]
        .map(|sample| sample.and_then(WorkerCountSample::lower_median_time));
        assert_eq!(medians, [Some(42_000.0), Some(30_000.0)]);
    }

    #[tokio::test]
    async fn failed_evaluations_store_no_time() {
        let case = SplitEvaluationCase::start().await;
        case.evaluate_on_one_worker(40_000, true).await;
        let alone = case.costs().await;
        case.evaluate_on_three_workers(30_000, false).await;
        let after_split = case.costs().await;
        case.evaluate_on_one_worker(90_000, false).await;
        let seconds = [case.seconds(1).await, case.seconds(3).await];
        case.db.finish().await;

        assert_eq!(after_split, alone);
        assert_eq!(seconds, [vec![40.0], vec![]]);
    }

    #[tokio::test]
    async fn one_worker_after_a_failed_split_stores_only_its_own_time() {
        let case = SplitEvaluationCase::start().await;
        let conn = case.db.connection();
        finish_cluster_job(&conn, case.cluster, ClusterJobStatus::Failed)
            .await
            .expect("finish");
        case.db
            .execute(&format!(
                "UPDATE dispatched_job SET dispatched_at = '{}'",
                evaluation_start_time(40_000)
            ))
            .await;
        case.fold(case.split, &[single_worker_report()], true).await;
        let seconds = [case.seconds(1).await, case.seconds(3).await];
        case.db.finish().await;

        assert_eq!(seconds, [vec![40.0], vec![]]);
    }

    #[tokio::test]
    async fn completed_splits_with_failed_shards_store_no_fast_time_or_costs() {
        let case = SplitEvaluationCase::start().await;
        case.evaluate_on_one_worker(40_000, true).await;
        let alone = case.costs().await;
        case.db
            .execute(&format!(
                "INSERT INTO eval_shard \
                     (id, evaluation, seq, pattern, predicted_ms, state, attempts, created_at) \
                 VALUES (gen_random_uuid(), '{}', 1, 'packages.*', 1, {}, 2, now())",
                case.split,
                i16::from(EvalShardState::Failed)
            ))
            .await;
        case.evaluate_on_three_workers(30_000, true).await;
        let after_split = case.costs().await;
        case.db.finish().await;

        assert_eq!(after_split, alone);
    }

    #[tokio::test]
    async fn time_of_one_worker_includes_its_separate_source_download() {
        let evaluation = EvaluationId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .eval_assignment()
            .dispatched_at(evaluation_start_time(60_000))
            .assignment_option(|download| {
                download.finished_at = Some(evaluation_start_time(40_000))
            })
            .eval_assignment()
            .dispatched_at(evaluation_start_time(30_000))
            .into_database()
            .await;
        let run = evaluation_elapsed_ms(&db.connection(), evaluation, test_date()).await;
        db.finish().await;

        let run = run.expect("the time reads").expect("the evaluation ran");
        assert_eq!(run.elapsed_ms, 50_000.0);
    }

    #[tokio::test]
    async fn mostly_cached_evaluations_store_no_time() {
        let evaluations = [(); 4].map(|()| EvaluationId::now_v7());
        let shape =
            evaluations
                .iter()
                .fold(gradient_fixtures::shape::shape(), |shape, evaluation| {
                    let shape = shape
                        .evaluation(*evaluation)
                        .evaluation_status(EvaluationStatus::Completed);
                    let shape = if *evaluation == evaluations[0] {
                        shape
                    } else {
                        shape.same_task_as(evaluations[0])
                    };
                    shape.eval_assignment()
                });
        let db = shape.into_database().await;
        let (conn, task) = (db.connection(), db.task_of(evaluations[0]).await);

        let mut stored_times = Vec::new();
        for (evaluation, thunks) in evaluations.into_iter().zip([1000, 400, 600, 2000]) {
            let report = EvalStatsReport {
                total_thunks: thunks,
                ..single_worker_report()
            };
            stage_eval_report(&conn, evaluation, "eval:job", &report)
                .await
                .expect("stage");
            fold_eval_reports(&conn, evaluation, Some(task), true, test_date())
                .await
                .expect("fold");
            let costs = load_eval_costs(&conn, task).await.expect("costs");
            stored_times.push(costs.last_times_by_worker_count[&1].recent_eval_ms.len());
        }
        let [_, small, ..] = evaluations;
        let small_split = is_mostly_cached(&conn, small, task, 3, 400).await;
        db.finish().await;

        assert_eq!(stored_times, [1, 1, 2, 3]);
        assert!(
            !small_split.expect("the thunks read"),
            "a split repeats work, only splits of the same size compare"
        );
    }

    #[tokio::test]
    async fn a_standalone_evaluation_folds_its_single_report() {
        let evaluation = EvaluationId::now_v7();
        let db = holding(vec![staged(evaluation, &member("w1", 1000, 800))]);

        fold_eval_reports(&db, evaluation, None, true, test_date())
            .await
            .expect("fold");

        let statements = raw_statements(db.into_transaction_log());
        let metrics = starting_with(&statements, "INSERT INTO \"evaluation_metric\"");
        assert_eq!(metrics.len(), 1, "{statements:?}");
        let values = bound(metrics[0]);
        assert!(values.contains("BigInt(Some(1000))"), "{values}");
        assert!(values.contains("\"w1\""), "{values}");
        assert!(starting_with(&statements, "INSERT INTO \"eval_set_cost\"").is_empty());
        assert_eq!(
            starting_with(&statements, "DELETE FROM \"eval_cost_report\"").len(),
            1
        );
    }
}
