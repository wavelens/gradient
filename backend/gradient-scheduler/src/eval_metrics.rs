/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::chunked::insert_in_chunks;
use gradient_db::eval_costs::ROWS_PER_STATEMENT;
use gradient_db::eval_reports::{fold_eval_reports, stage_eval_report};
use gradient_db::evaluations::entry_point_comparison::compare_entry_points_with_previous;
use gradient_db::pool::{WorkerDb, begin_read_only_transaction_and_set_statement_timeout};
use gradient_wire::types::{EvalAttrCost, EvalStatsReport, FlakeOutputNode};
use sea_orm::IntoActiveModel;
use std::time::Duration;
use tracing::{debug, info, warn};

use gradient_types::*;

use crate::Scheduler;

const PREVIOUS_EVAL_QUERY_TIMEOUT: Duration = Duration::from_secs(2);

impl Scheduler {
    pub async fn record_eval_metrics(
        &self,
        worker_id: &str,
        job_id: &str,
        mut report: EvalStatsReport,
    ) -> anyhow::Result<()> {
        let Some(evaluation_id) = self
            .get_job_for_reporting_worker(worker_id, job_id, "evaluation statistics")
            .await
            .map(|j| j.evaluation_id())
        else {
            return Ok(());
        };

        let db = &self.db.worker_db;
        let costs = std::mem::take(&mut report.per_entry_point);
        record_attr_costs(db, evaluation_id, costs).await;
        let nodes = std::mem::take(&mut report.flake_nodes);
        record_flake_nodes(db, evaluation_id, nodes).await;
        report.worker_id = worker_id.to_owned();
        if let Err(e) = stage_eval_report(db, evaluation_id, job_id, &report).await {
            warn!(%evaluation_id, error = %e, "failed to stage eval stats");
        }

        Ok(())
    }

    pub(crate) async fn fold_eval_stats(
        &self,
        evaluation: EvaluationId,
        task: Option<TaskId>,
        evaluation_succeeded: bool,
    ) {
        if let Err(e) = fold_eval_reports(
            &self.db.worker_db,
            evaluation,
            task,
            evaluation_succeeded,
            gradient_types::now(),
        )
        .await
        {
            warn!(%evaluation, error = %e, "failed to fold eval stats");
        }
    }

    pub(crate) fn spawn_evaluation_reuse_count_log(&self, evaluation: EvaluationId) {
        self.db.shutdown.spawn(log_evaluation_reuse_counts(
            self.db.worker_db.clone(),
            evaluation,
        ));
    }
}

async fn log_evaluation_reuse_counts(db: WorkerDb, evaluation: EvaluationId) {
    let compared = async {
        let transaction =
            begin_read_only_transaction_and_set_statement_timeout(&db, PREVIOUS_EVAL_QUERY_TIMEOUT)
                .await?;
        compare_entry_points_with_previous(&transaction, evaluation).await
    };
    match compared.await {
        Ok(Some(counts)) => info!(
            evaluation_id = %evaluation,
            entry_points = counts.entry_points,
            same_as_previous = counts.same_as_previous,
            previous_entry_points = counts.previous_entry_points,
            same_result = counts.same_entry_points(),
            "Compared the result of the evaluation with the previous evaluation of the task."
        ),
        Ok(None) => {}
        Err(e) => debug!(
            evaluation_id = %evaluation,
            error = %e,
            "evaluation not compared with the previous one"
        ),
    }
}

async fn record_attr_costs(db: &WorkerDb, evaluation_id: EvaluationId, costs: Vec<EvalAttrCost>) {
    let rows = costs
        .into_iter()
        .map(|cost| {
            MEvaluationAttrCost {
                id: EvaluationAttrCostId::now_v7(),
                evaluation: evaluation_id,
                attr: cost.attr,
                thunks: cost.thunks as i64,
                fn_calls: cost.fn_calls as i64,
                eval_ms: cost.eval_ms as i64,
                alloc_bytes: cost.alloc_bytes as i64,
            }
            .into_active_model()
        })
        .collect();

    if let Err(e) = insert_in_chunks(db, rows, ROWS_PER_STATEMENT, None).await {
        warn!(%evaluation_id, error = %e, "failed to record evaluation_attr_cost");
    }
}

async fn record_flake_nodes(
    db: &WorkerDb,
    evaluation_id: EvaluationId,
    nodes: Vec<FlakeOutputNode>,
) {
    let rows = nodes
        .into_iter()
        .map(|node| {
            MFlakeOutputNode {
                id: FlakeOutputNodeId::now_v7(),
                evaluation: evaluation_id,
                path: node.path,
                parent: node.parent,
                name: node.name,
                kind: node.kind,
                is_derivation: node.is_derivation,
                drv_path: node.drv_path,
            }
            .into_active_model()
        })
        .collect();

    if let Err(e) = insert_in_chunks(db, rows, ROWS_PER_STATEMENT, None).await {
        warn!(%evaluation_id, error = %e, "failed to record flake_output_node");
    }
}
