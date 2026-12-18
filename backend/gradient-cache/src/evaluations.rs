/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_db::DbContext;
use gradient_db::maintenance::gc::{
    evaluation_gc_plan, orphan_derivation_candidates, tasks_exceeding_evaluation_limit,
};
use gradient_graph::{GcRequest, Graph};
use gradient_types::events::gc::Pass;
use tracing::{info, warn};

pub(crate) async fn cleanup_old_evaluations(db: &DbContext, graph: &Graph) -> Result<()> {
    let mut removed = 0u64;
    for (task_id, keep) in tasks_exceeding_evaluation_limit(&db.worker_db).await? {
        let ids = match evaluation_gc_plan(&db.worker_db, task_id, keep).await {
            Ok(ids) if ids.is_empty() => continue,
            Ok(ids) => ids,
            Err(e) => {
                warn!(error = %e, %task_id, "Evaluation GC selection failed for task");
                continue;
            }
        };

        let report = match graph.gc(GcRequest::Evaluations { ids }).await {
            Ok(report) => report,
            Err(failure) => {
                warn!(error = %failure, %task_id, "Evaluation GC failed for task");
                failure.committed_report
            }
        };
        removed += report.deleted_evaluations.len() as u64;
    }

    db.record_swept_if_removed(Pass::Evaluations, removed).await;
    Ok(())
}

pub(crate) async fn collect_orphan_derivations(db: &DbContext, graph: &Graph) -> Result<usize> {
    let candidates = orphan_derivation_candidates(
        &db.worker_db,
        i64::from(db.config.gc.orphan_derivation_hours),
    )
    .await?;

    let report = match graph.gc(GcRequest::Derivations { candidates }).await {
        Ok(report) => report,
        Err(failure) => {
            warn!(error = %failure, "GC: orphan derivation delete chunk failed; skipping");
            failure.committed_report
        }
    };
    let deleted = report.deleted_derivations.len();

    if deleted > 0 {
        info!(deleted, "Removed orphan derivations");
    }
    Ok(deleted)
}
