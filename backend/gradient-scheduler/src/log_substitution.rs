/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! A build-once shared build is holding a single attempt, with no sibling log to dedup from. The
//! upstream cache's Hydra-style `/log/{drv}` endpoint is the only source. Every failure must be
//! non-fatal to the build pipeline.

use anyhow::Result;
use gradient_core::upstream_source::{UpstreamSource, fetch_upstream_log};
use gradient_db::lookup::by_id;
use gradient_db::{DbContext, WorkerDb};
use gradient_entity::evaluation::Entity as EEvaluation;
use gradient_types::ids::{DerivationBuildId, DerivationId, ProjectId};
use tracing::{debug, warn};

const UPSTREAM_WINDOW_MINUTES: i64 = 60;

pub async fn substitute_log(
    db: DbContext,
    derivation_build: DerivationBuildId,
    derivation_id: DerivationId,
    drv_path: String,
) -> Result<()> {
    let Some(attempt_id) =
        gradient_db::scheduling::build_attempt::latest_attempt_id(&db.worker_db, derivation_build)
            .await
            .ok()
            .flatten()
    else {
        return Ok(());
    };

    let has_log = db
        .storage
        .log_storage
        .read(attempt_id)
        .await
        .map(|b| !b.is_empty())
        .unwrap_or(false);
    if has_log {
        return Ok(());
    }

    let Some(project_id) = project_for_derivation(&db.worker_db, derivation_id).await else {
        return Ok(());
    };

    let sources = match gradient_db::caches::upstream::upstream_endpoints_for_project(
        &db.worker_db,
        project_id,
        UPSTREAM_WINDOW_MINUTES,
    )
    .await
    {
        Ok(mut endpoints) => {
            gradient_core::upstream::order_endpoints(&mut endpoints);
            endpoints
                .into_iter()
                .map(|e| UpstreamSource {
                    id: e.id,
                    url: e.url,
                    http1_only: e.http1_only,
                    credential: None,
                })
                .collect::<Vec<_>>()
        }
        Err(e) => {
            warn!(error = %e, "substitute_log: upstream lookup failed");
            return Ok(());
        }
    };

    let mapper = match db.project_mapper(project_id).await {
        Ok(mapper) => mapper,
        Err(e) => {
            warn!(error = %e, "substitute_log: the project's store paths cannot be mapped");
            return Ok(());
        }
    };
    let Ok(drv_path) = mapper.outbound_text(&drv_path) else {
        return Ok(());
    };
    let Some(drv_basename) = std::path::Path::new(&drv_path)
        .file_name()
        .and_then(|n| n.to_str())
    else {
        return Ok(());
    };

    match fetch_upstream_log(&db.user_supplied_url_http_client, &sources, drv_basename).await {
        Some(body) => {
            if let Err(e) = db.storage.log_storage.append(attempt_id, &body).await {
                warn!(error = %e, "substitute_log: log_storage.append failed");
            } else if let Err(e) = gradient_db::status::finalize_build_log(&db, attempt_id).await {
                warn!(
                    error = format!("{e:#}"),
                    "substitute_log: failed to finalize the substituted log"
                );
            }
        }
        None => debug!(drv = drv_basename, "substitute_log: no upstream has a log"),
    }

    Ok(())
}

async fn project_for_derivation(db: &WorkerDb, derivation: DerivationId) -> Option<ProjectId> {
    let jobs = gradient_db::graph::reachability::build_jobs_for_derivation(db, derivation)
        .await
        .ok()?;
    for job in jobs {
        if let Ok(Some(eval)) = by_id::<EEvaluation, _>(db, job.evaluation).await
            && let Some(project) = crate::loops::project_id_for_eval(db, &eval).await
        {
            return Some(project);
        }
    }

    None
}
