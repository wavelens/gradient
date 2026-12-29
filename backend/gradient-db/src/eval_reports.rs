/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;

use gradient_entity::eval_cost_report::{
    Column as CCostReport, Entity as ECostReport, Model as MCostReport,
};
use gradient_entity::eval_split::Entity as EEvalSplit;
use gradient_entity::eval_task_cost::Entity as ETaskCost;
use gradient_entity::evaluation_metric::{
    Column as CEvaluationMetric, Entity as EEvaluationMetric, Model as MEvaluationMetric,
};
use gradient_entity::ids::{EvalCostReportId, EvaluationId, EvaluationMetricId, TaskId};
use gradient_wire::types::{EvalSetCost, EvalStatsReport, EvalSubtreeCost};
use sea_orm::sea_query::{LockType, OnConflict};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder,
    QuerySelect, TransactionSession, TransactionTrait,
};

use crate::eval_costs::{record_eval_costs, record_worker_eval_time, save_split_costs};
use crate::eval_shards::read_member_count_and_time;

crate::sql! {
    WORKER_EVAL_OVERLAP = "SELECT EXISTS ( \
             SELECT 1 FROM dispatched_job own \
             JOIN dispatched_job other ON other.worker_id = own.worker_id AND other.kind = 0 \
               AND other.evaluation_id <> own.evaluation_id \
               AND other.dispatched_at > own.dispatched_at - interval '1 day' \
               AND other.dispatched_at < COALESCE(own.finished_at, now() AT TIME ZONE 'UTC') \
               AND (other.finished_at IS NULL OR other.finished_at > own.dispatched_at) \
             WHERE own.evaluation_id = $1 AND own.kind = 0) AS overlaps",
        params = [EvaluationId];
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
        save_report_costs(&txn, evaluation, task, &merged, evaluation_succeeded).await?;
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
) -> Result<(), DbErr> {
    let (sets, subtrees) = (&merged.sets, &merged.subtrees);
    ETaskCost::find_by_id(task)
        .lock(LockType::NoKeyUpdate)
        .one(txn)
        .await?;
    if EEvalSplit::find_by_id(evaluation).one(txn).await?.is_some() {
        if evaluation_succeeded
            && let Some(totals) = read_member_count_and_time(txn, evaluation).await?
        {
            save_split_costs(txn, task, sets, subtrees, totals).await?;
        }

        return Ok(());
    }

    record_eval_costs(txn, task, sets, subtrees).await?;
    if evaluation_succeeded && !has_worker_eval_overlap(txn, evaluation).await? {
        record_worker_eval_time(txn, task, merged.total_eval_ms).await?;
    }

    Ok(())
}

async fn has_worker_eval_overlap<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<bool, DbErr> {
    WORKER_EVAL_OVERLAP
        .scalar(db, [evaluation.into()], "overlaps")
        .await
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
    use crate::eval_costs::{
        DEFAULT_REPEATED_WORK_SHARE, SplitEvalTotals, TaskEvalCosts, load_eval_costs,
    };
    use chrono::TimeDelta;
    use gradient_entity::cluster_job::ClusterJobStatus;
    use gradient_entity::eval_shard::{Entity as EEvalShard, EvalShardState, Model as MEvalShard};
    use gradient_entity::ids::{ClusterJobId, EvalShardId};
    use gradient_fixtures::mock::{exec_ok, mock_db, raw_statements};
    use sea_orm::{DatabaseConnection, Statement, Value};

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
            .append_query_results([Vec::<gradient_entity::eval_task_cost::Model>::new()])
            .append_query_results([Vec::<gradient_entity::eval_split::Model>::new()])
            .append_query_results([[BTreeMap::from([("overlaps", Value::from(false))])]])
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

        fold_eval_reports(&db, evaluation, Some(TaskId::now_v7()), true)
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

    const TIME_OF_ONE_WORKER_MS: u64 = 40_000;

    fn single_worker_report() -> EvalStatsReport {
        EvalStatsReport {
            total_eval_ms: TIME_OF_ONE_WORKER_MS,
            sets: vec![set("perl", Some(100), 900)],
            subtrees: vec![subtree("perl", 10, 5000)],
            ..member("w1", 1000, 900)
        }
    }

    fn split_member_report() -> EvalStatsReport {
        EvalStatsReport {
            total_eval_ms: 30_000,
            sets: vec![set("perl", Some(700), 1300)],
            subtrees: vec![subtree("perl", 10, 9000), subtree("added", 1, 900)],
            ..member("w2", 1000, 1300)
        }
    }

    struct SplitEvaluationCase {
        db: gradient_fixtures::database::TestDatabase,
        single: EvaluationId,
        split: EvaluationId,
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
                .evaluation(split)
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
            fold_eval_reports(&conn, evaluation, Some(self.task), evaluation_succeeded)
                .await
                .expect("fold");
        }

        async fn evaluate_on_one_worker(&self) {
            self.fold(self.single, &[single_worker_report()], true)
                .await;
        }

        async fn evaluate_on_three_workers(
            &self,
            member_ms: i64,
            attempts: i16,
            evaluation_succeeded: bool,
        ) {
            let conn = self.db.connection();
            EEvalShard::delete_many().exec(&conn).await.expect("empty");
            let start = gradient_types::now();
            let shards = (0..6).map(|seq| {
                let begin = start + TimeDelta::milliseconds(i64::from(seq / 3) * member_ms / 2);
                MEvalShard {
                    id: EvalShardId::now_v7(),
                    evaluation: self.split,
                    seq,
                    pattern: "hydraJobs.perl.*".into(),
                    state: EvalShardState::Done,
                    attempts,
                    taken_job: Some(format!("eval:{}:{}", self.split, seq % 3)),
                    created_at: start,
                    taken_at: Some(begin),
                    finished_at: Some(begin + TimeDelta::milliseconds(member_ms / 2)),
                    ..Default::default()
                }
                .into_active_model()
            });
            EEvalShard::insert_many(shards)
                .exec_without_returning(&conn)
                .await
                .expect("the shards insert");
            let reports = [(); 3].map(|()| split_member_report());
            self.fold(self.split, &reports, evaluation_succeeded).await;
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
    async fn split_evaluations_teach_the_repeated_work_and_keep_the_times_of_one_worker() {
        let case = SplitEvaluationCase::start().await;
        case.evaluate_on_one_worker().await;
        let alone = case.costs().await;
        for _ in 0..3 {
            case.evaluate_on_three_workers(30_000, 0, true).await;
        }
        let after_splits = case.costs().await;
        case.evaluate_on_one_worker().await;
        let alone_again = case.costs().await;
        case.db.finish().await;

        assert_eq!(alone.single_worker_mean_ms, Some(40_000.0));
        assert_eq!(alone.repeated_work_share(), DEFAULT_REPEATED_WORK_SHARE);
        assert_eq!(after_splits.single_worker_mean_ms, Some(40_000.0));
        assert_eq!(
            after_splits.last_split_eval,
            Some(SplitEvalTotals {
                worker_count: 3,
                total_member_shard_span_ms: 90_000.0,
            })
        );
        assert_eq!(after_splits.repeated_work_share(), 0.625);
        assert_eq!(after_splits.sets[0].startup_ms, Some(100.0));
        assert_eq!(after_splits.sets[0].max_peak_rss_mb, 1300.0);
        let times: Vec<(&str, f64)> = after_splits
            .subtrees
            .iter()
            .map(|subtree| (subtree.path[1].as_str(), subtree.ms_per_attr))
            .collect();
        assert_eq!(times, vec![("added", 400.0), ("perl", 500.0)]);
        assert_eq!(alone_again, after_splits);
    }

    #[tokio::test]
    async fn two_split_evaluations_that_end_together_both_count() {
        const WAITING: &str = "SELECT wait_event_type FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'";
        let case = SplitEvaluationCase::start().await;
        case.evaluate_on_one_worker().await;
        case.evaluate_on_three_workers(30_000, 0, true).await;

        let other = case.db.connection().begin().await.expect("begin");
        other
            .execute_unprepared("UPDATE eval_task_cost SET total_member_shard_span_ms = 60000")
            .await
            .expect("the other evaluation stores its time");
        let commit_other = async {
            let mut polls = 0;
            while case.db.texts(WAITING).await.is_empty() {
                polls += 1;
                assert!(polls < 500, "the evaluation never waited for the other one");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            other.commit().await.expect("commit");
        };
        tokio::join!(
            case.evaluate_on_three_workers(30_000, 0, true),
            commit_other
        );

        let learned = case.costs().await.last_split_eval.expect("a measurement");
        case.db.finish().await;
        assert!(
            (60_000.0..90_000.0).contains(&learned.total_member_shard_span_ms),
            "{learned:?}"
        );
    }

    #[tokio::test]
    async fn split_with_retried_shards_cached_results_or_failure_teaches_nothing() {
        let case = SplitEvaluationCase::start().await;
        case.evaluate_on_three_workers(30_000, 0, true).await;
        let without_single_worker_time = case.costs().await;
        case.evaluate_on_one_worker().await;
        let alone = case.costs().await;
        let mut after = Vec::new();
        for (member_ms, attempts, evaluation_succeeded) in
            [(30_000, 1, true), (2000, 0, true), (30_000, 0, false)]
        {
            case.evaluate_on_three_workers(member_ms, attempts, evaluation_succeeded)
                .await;
            after.push(case.costs().await);
        }
        case.fold(
            case.single,
            &[EvalStatsReport {
                total_eval_ms: 90_000,
                ..single_worker_report()
            }],
            false,
        )
        .await;
        after.push(case.costs().await);
        case.db.finish().await;

        assert_eq!(without_single_worker_time, TaskEvalCosts::default());
        assert!(after.iter().all(|costs| *costs == alone), "{after:?}");
    }

    #[tokio::test]
    async fn the_time_of_one_worker_counts_only_without_another_evaluation_on_it() {
        let start = gradient_types::now() - TimeDelta::minutes(10);
        let minute = TimeDelta::minutes(1);
        let time_beside = |worker: &'static str, from: i32, until: Option<i32>| async move {
            let (single, other) = (EvaluationId::now_v7(), EvaluationId::now_v7());
            let db = gradient_fixtures::shape::shape()
                .evaluation(single)
                .eval_assignment()
                .by_worker("w1")
                .dispatched_at(start)
                .assignment_option(|job| job.finished_at = Some(start + minute * 5))
                .evaluation(other)
                .eval_assignment()
                .by_worker(worker)
                .dispatched_at(start + minute * from)
                .assignment_option(|job| {
                    job.finished_at = until.map(|until| start + minute * until);
                })
                .into_database()
                .await;
            let task = db.task_of(single).await;
            let conn = db.connection();
            stage_eval_report(&conn, single, "eval:job", &single_worker_report())
                .await
                .expect("stage");
            fold_eval_reports(&conn, single, Some(task), true)
                .await
                .expect("fold");
            let costs = load_eval_costs(&conn, task).await.expect("costs");
            db.finish().await;
            assert_eq!(costs.subtrees.len(), 1);
            costs.single_worker_mean_ms
        };
        let alone = Some(TIME_OF_ONE_WORKER_MS as f64);

        assert_eq!(time_beside("w1", -5, Some(0)).await, alone);
        assert_eq!(time_beside("w1", 5, None).await, alone);
        assert_eq!(time_beside("w2", 1, Some(2)).await, alone);
        assert_eq!(time_beside("w1", 1, Some(2)).await, None);
        assert_eq!(time_beside("w1", -5, Some(1)).await, None);
        assert_eq!(time_beside("w1", 4, None).await, None);
    }

    #[tokio::test]
    async fn measurements_older_than_thirty_days_are_forgotten() {
        let case = SplitEvaluationCase::start().await;
        case.evaluate_on_one_worker().await;
        case.evaluate_on_three_workers(30_000, 0, true).await;
        case.db
            .execute("UPDATE eval_task_cost SET split_measured_at = split_measured_at - interval '40 days'")
            .await;
        let split_expired = case.costs().await;
        case.db
            .execute("UPDATE eval_task_cost SET single_worker_measured_at = single_worker_measured_at - interval '40 days'")
            .await;
        let both_expired = case.costs().await;
        case.evaluate_on_three_workers(30_000, 0, true).await;
        let rows = case
            .db
            .rows::<gradient_entity::eval_task_cost::Entity>()
            .await
            .len();
        case.db.finish().await;

        assert_eq!(split_expired.single_worker_mean_ms, Some(40_000.0));
        assert_eq!(split_expired.last_split_eval, None);
        assert_eq!(both_expired.single_worker_mean_ms, None);
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn a_standalone_evaluation_folds_its_single_report() {
        let evaluation = EvaluationId::now_v7();
        let db = holding(vec![staged(evaluation, &member("w1", 1000, 800))]);

        fold_eval_reports(&db, evaluation, None, true)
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
