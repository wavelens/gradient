/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_db::DbContext;
use gradient_db::caches::demotion::{
    StoreContentToRetire, diagnose_missing_input, object_exists_in_storage_or_error,
};
use gradient_db::store_path_content_variant_reader_choice::list_all_content_variant_rows_for_store_path_hashes;
use gradient_types::*;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::read_derivation_from_trusted_nar::TrustedDerivationFiles;

const MISSING_INPUT_REPAIR_TIMEOUT: Duration = Duration::from_secs(20);
const MIN_CONTENT_CHECK_INTERVAL: Duration = Duration::from_secs(600);

#[derive(Default)]
pub(crate) struct LastCheckTimes(HashMap<String, Instant>);

impl LastCheckTimes {
    fn start_check(&mut self, object_key: &str, now: Instant) -> bool {
        self.0
            .retain(|_, checked| now.duration_since(*checked) < MIN_CONTENT_CHECK_INTERVAL);
        match self.0.entry(object_key.to_owned()) {
            Entry::Occupied(_) => false,
            Entry::Vacant(entry) => {
                entry.insert(now);
                true
            }
        }
    }
}

pub(crate) async fn delete_damaged_objects(
    ctx: &DbContext,
    last_check_times: &mut LastCheckTimes,
    store_paths: &[String],
) -> Result<Vec<CachedPathId>> {
    let hashes: Vec<String> = store_paths
        .iter()
        .filter_map(|path| StorePath::parse_stored(path).ok())
        .map(|path| path.hash().to_owned())
        .collect();
    let copies =
        list_all_content_variant_rows_for_store_path_hashes(&ctx.worker_db, &hashes).await?;
    let nar_storage = &ctx.storage.nar_storage;
    let started = Instant::now();
    let mut damaged = Vec::new();
    for copy in copies {
        if started.elapsed() > MIN_CONTENT_CHECK_INTERVAL {
            break;
        }
        let key = &copy.nar_object_storage_key;
        let Some(file_hash) = copy
            .file_hash
            .as_ref()
            .filter(|_| copy.server_computed_hashes_and_sizes)
        else {
            continue;
        };
        if !last_check_times.start_check(key, Instant::now()) {
            continue;
        }
        match nar_storage.verify_stored_object(key, file_hash).await {
            Ok(true) => {}
            Ok(false) => match nar_storage.delete(key).await {
                Ok(()) => {
                    warn!(%key, store_path = %copy.store_path(), "Deleted a damaged stored NAR after a worker reported it. The server can build or fetch the path again.");
                    damaged.push(copy.id);
                }
                Err(e) => warn!(%key, error = %e, "damaged NAR object could not be deleted"),
            },
            Err(e) => warn!(%key, error = %e, "stored NAR object could not be read for a check"),
        }
    }
    Ok(damaged)
}

async fn any_reachable<C: sea_orm::ConnectionTrait>(db: &C, derivations: &[DerivationId]) -> bool {
    for d in derivations {
        if gradient_db::graph::reachability::derivation_is_reachable(db, *d)
            .await
            .unwrap_or(false)
        {
            return true;
        }
    }

    false
}

async fn stored_content_with_missing_object(
    ctx: &DbContext,
    path: &str,
    hash: &str,
    text_remains: bool,
) -> Option<StoreContentToRetire> {
    let variants = match list_all_content_variant_rows_for_store_path_hashes(
        &ctx.worker_db,
        &[hash.to_owned()],
    )
    .await
    {
        Ok(variants) => variants,
        Err(e) => {
            warn!(%path, error = %e, "missing input: content variant query failed");
            return None;
        }
    };
    if variants.is_empty() && text_remains {
        return None;
    }
    if variants.is_empty() {
        warn!(%path, hash, "missing input: no stored content variant");
        return Some(StoreContentToRetire::StoreHashesWithGraphOutput(vec![
            hash.to_owned(),
        ]));
    }

    let mut missing = Vec::new();
    for variant in &variants {
        let object_present = object_exists_in_storage_or_error(ctx, variant).await;
        match diagnose_missing_input(&ctx.worker_db, variant).await {
            Ok(d) => warn!(
                %path,
                content_variant = %d.content_variant,
                nar_object_storage_key = %d.nar_object_storage_key,
                object_present,
                outputs_total = d.outputs_total,
                producer_statuses = ?d.producer_build_statuses,
                "missing input: cache/build state at failure"
            ),
            Err(e) => warn!(%path, error = %e, "missing input: diagnosis query failed"),
        }
        if !object_present {
            missing.push(variant.id);
        }
    }

    (!missing.is_empty()).then_some(StoreContentToRetire::OnlyTheseCachedPathIds(missing))
}

async fn text_remains_after_check(
    ctx: &DbContext,
    project: ProjectId,
    drv_path: &str,
) -> Result<bool> {
    let mapper = ctx.project_mapper(project).await?;
    TrustedDerivationFiles::lookup_trusted_copies(
        &ctx.worker_db,
        &ctx.storage.nar_storage,
        &mapper,
        project,
        &[drv_path.to_owned()],
    )
    .await?
    .remove_mismatched_text(drv_path)
    .await
}

/// Present inputs stay, whoever reported them missing: a worker view of the cache can lag behind
/// storage. Retire the `cached_path` row of a gone object. An immediate retry for its
/// terminal-failed producer.
pub(crate) async fn repair_missing_inputs(
    ctx: &DbContext,
    failed_derivation: DerivationId,
    reporting_project: Option<ProjectId>,
    missing_paths: &[String],
) -> Result<()> {
    use gradient_db::caches::demotion::{
        DemoteWhen, clear_inputs_recorded_of_parents, demote_cached_output,
    };

    let db = &ctx.worker_db;
    let mut purged = 0usize;
    let mut cleared_parent_count = 0usize;
    let mut kept: Vec<&str> = Vec::new();
    let mut demoted_producers: Vec<DerivationId> = Vec::new();
    let started = Instant::now();
    for path in missing_paths {
        if started.elapsed() > MISSING_INPUT_REPAIR_TIMEOUT {
            warn!(
                paths = missing_paths.len(),
                "Repair of missing inputs took too long and stopped. The next failed build can continue the repair."
            );
            break;
        }
        let Ok(stored) = StorePath::parse_stored(path) else {
            continue;
        };
        let text_remains = match reporting_project.filter(|_| stored.is_derivation()) {
            None => false,
            Some(project) => match text_remains_after_check(ctx, project, path).await {
                Ok(remains) => remains,
                Err(e) => {
                    warn!(%path, error = %e, "missing input: check of the derivation text failed");
                    kept.push(path);
                    continue;
                }
            },
        };
        let hash = stored.hash();
        let Some(content) = stored_content_with_missing_object(ctx, path, hash, text_remains).await
        else {
            kept.push(path);
            continue;
        };

        match demote_cached_output(ctx, &content, DemoteWhen::ObjectMissing, false)
            .await
            .map(|demoted| demoted.producers)
        {
            Ok(drvs) if !drvs.is_empty() => {
                purged += 1;
                if !any_reachable(db, &drvs).await {
                    match clear_inputs_recorded_of_parents(ctx, hash).await {
                        Ok(parents) => cleared_parent_count += parents.len(),
                        Err(e) => {
                            warn!(%path, error = %e, "repair: re-walk of the orphan producer's parents failed")
                        }
                    }
                }
                demoted_producers.extend(drvs);
            }
            Ok(_) => kept.push(path),
            Err(e) => warn!(%path, error = %e, "repair: purge cached output failed"),
        }
    }

    // Leave the derivation walked. Once the evaluation has left its walk phase nothing can walk
    // it again and every consumer of an unwalked row cannot start. The retry loop cannot
    // outgrow `max_attempts`.

    // An immediate retry for a wanted output with a terminal-failed producer: an aborted eval
    // can skip the requeue.
    let requeued = if demoted_producers.is_empty() {
        0
    } else {
        match gradient_db::graph::promotion::requeue_failed_shared_builds(
            db,
            &demoted_producers,
            ctx.config.build.max_attempts.get(),
        )
        .await
        {
            Ok(changes) => {
                let thawed: Vec<_> = changes.iter().map(|c| c.derivation).collect();
                gradient_db::status::emit_transition_effects(ctx, &changes).await?;
                let settled = gradient_db::graph::can_start::settle_created(db, &thawed).await?;
                gradient_db::status::emit_transition_effects(ctx, &settled).await?;
                thawed.len()
            }
            Err(e) => {
                warn!(error = %e, "repair: requeue failed producers failed");
                0
            }
        }
    };

    info!(
        %failed_derivation,
        purged,
        kept = kept.len(),
        sample = ?kept.iter().take(5).collect::<Vec<_>>(),
        cleared_parent_count,
        requeued,
        paths = missing_paths.len(),
        "Repaired missing inputs. Purged gone outputs. Marked derivations that list gone paths as unwalked. Kept present objects."
    );
    Ok(())
}
