/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use gradient_db::DbContext;
use gradient_db::scheduling::assignment_record::shared_build_of_key;
use gradient_types::*;
use gradient_wire::BuildOutputMetadata;
use gradient_wire::types::{BuildOutput, BuildProduct};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Value};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::messages::QueuedBuildOutput;
use crate::policy;
use crate::transition::{
    find_worker_project_and_credentials_for_dispatched_job, report_missing_artefacts,
    write_derivation_metric_history_row_for_build_attempt,
};

gradient_db::sql! {
    WRITE_BUILD_OUTPUTS_OPEN_DISPATCHES = r#"
SELECT id, job_id FROM dispatched_job WHERE id = ANY($1::uuid[]) AND finished_at IS NULL
"#,
        params = [NewUuids(64)];

    WRITE_BUILD_OUTPUTS_ROWS = r#"
UPDATE derivation_output o
SET hash     = coalesce(o.hash, NULLIF(v.hash, '')),
    package  = CASE WHEN o.hash IS NULL THEN coalesce(NULLIF(v.package, ''), o.package) ELSE o.package END,
    nar_size = coalesce(NULLIF(v.nar_size, -1), o.nar_size)
FROM unnest($1::uuid[], $2::text[], $3::text[], $4::text[], $5::bigint[]) AS v(derivation, name, hash, package, nar_size)
WHERE o.derivation = v.derivation AND o.name = v.name
RETURNING o.id, o.derivation, o.name,
          CASE WHEN old.hash IS NULL THEN o.hash END AS filled_path_hash
"#,
        params = [DerivationIds(64), Texts("out", 64), Texts("", 64), Texts("", 64), Ints(-1, 64)];

    WRITE_BUILD_OUTPUTS_DELETE_PRODUCTS = r#"
DELETE FROM build_product WHERE derivation_output = ANY($1::uuid[])
"#,
        params = [NewUuids(64)];

    WRITE_BUILD_OUTPUTS_INSERT_PRODUCTS = r#"
INSERT INTO build_product (id, derivation_output, file_type, subtype, name, path, size, created_at)
SELECT v.id, v.derivation_output, v.file_type, v.subtype, v.name, v.path, v.size, $8
FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::text[], $5::text[], $6::text[], $7::bigint[])
     AS v(id, derivation_output, file_type, subtype, name, path, size)
"#,
        params = [
            NewUuids(64), DerivationOutputIds(64), Texts("doc", 64), Texts("manual", 64), Texts("index", 64),
            Texts("/nix/store/x-doc/index.html", 64), Ints(1, 64), Now,
        ];

    WRITE_BUILD_OUTPUTS_SET_SUBSTITUTED_AND_USED_COMPILE_CACHE = r#"
UPDATE derivation_build db
SET substituted = v.substituted, used_compile_cache = v.used_compile_cache, updated_at = $4
FROM unnest($1::uuid[], $2::bool[], $3::bool[]) AS v(id, substituted, used_compile_cache)
WHERE db.id = v.id
  AND (db.substituted, db.used_compile_cache) IS DISTINCT FROM (v.substituted, v.used_compile_cache)
"#,
        params = [SharedBuildIds(64), Bools(false, 64), Bools(false, 64), Now];

    WRITE_BUILD_OUTPUTS_MARK_REPORTED = r#"
UPDATE build_attempt SET outputs_reported_at = $2
WHERE dispatched_job = ANY($1::uuid[]) AND outcome = 0 AND outputs_reported_at IS NULL
"#,
        params = [NewUuids(64), Now];
}

pub(crate) async fn write_build_outputs(
    scoped: &DbContext,
    reports: &[QueuedBuildOutput],
) -> Result<(Vec<(DerivationBuildId, DerivationId)>, Vec<String>)> {
    let open = load_open_report_builds(scoped, reports).await?;
    if open.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let (output_rows, filled_path_hashes) = write_derivation_outputs(scoped, &open).await?;
    if !filled_path_hashes.is_empty() {
        let producers: Vec<DerivationId> = open.iter().map(|(_, b)| b.derivation).collect();
        recompute_runtime_closure_completeness(scoped, &producers, &filled_path_hashes).await?;
    }
    replace_build_products_with_size(scoped, &open, &output_rows).await?;
    mark_shared_build_cache_flags(scoped, &open).await?;
    mark_outputs_reported(scoped, &open).await?;
    for (report, shared_build) in &open {
        write_metric_history_row(scoped, report, shared_build).await;
        warn_missing_build_products(scoped, report, shared_build.derivation).await?;
    }
    debug!(reports = open.len(), "build outputs recorded");

    let written = open
        .iter()
        .map(|(_, shared_build)| (shared_build.id, shared_build.derivation))
        .collect();
    Ok((written, filled_path_hashes))
}

async fn load_open_report_builds<'a>(
    scoped: &DbContext,
    reports: &'a [QueuedBuildOutput],
) -> Result<Vec<(&'a QueuedBuildOutput, MDerivationBuild)>> {
    let dispatch_ids: Vec<Uuid> = reports
        .iter()
        .map(|r| r.dispatched_job.into_inner())
        .collect();
    let mut open_job_keys: HashMap<Uuid, String> = HashMap::new();
    for row in scoped
        .worker_db
        .query_all_raw(WRITE_BUILD_OUTPUTS_OPEN_DISPATCHES.bind([dispatch_ids.into()]))
        .await
        .context("fetch open dispatched jobs")?
    {
        if let Some(job_id) = row.try_get::<Option<String>>("", "job_id")? {
            open_job_keys.insert(row.try_get::<Uuid>("", "id")?, job_id);
        }
    }

    let (open, closed): (Vec<&QueuedBuildOutput>, Vec<&QueuedBuildOutput>) =
        reports.iter().partition(|r| {
            open_job_keys
                .get(&r.dispatched_job.into_inner())
                .and_then(|key| shared_build_of_key(key))
                == Some(r.shared_build)
        });
    for report in closed {
        warn!(shared_build = %report.shared_build, dispatched_job = %report.dispatched_job, "Build output of a dispatch that is no longer open for this build - ignore");
    }

    let shared_builds: HashMap<DerivationBuildId, MDerivationBuild> = EDerivationBuild::find()
        .filter(CDerivationBuild::Id.is_in(open.iter().map(|r| r.shared_build)))
        .all(&scoped.worker_db)
        .await
        .context("fetch derivation_build")?
        .into_iter()
        .map(|b| (b.id, b))
        .collect();
    Ok(open
        .into_iter()
        .filter_map(|report| match shared_builds.get(&report.shared_build) {
            Some(shared_build) => Some((report, shared_build.clone())),
            None => {
                warn!(shared_build = %report.shared_build, "derivation_build not found");
                None
            }
        })
        .collect())
}

async fn write_derivation_outputs(
    scoped: &DbContext,
    open: &[(&QueuedBuildOutput, MDerivationBuild)],
) -> Result<(
    HashMap<(DerivationId, String), DerivationOutputId>,
    Vec<String>,
)> {
    let reported: Vec<(DerivationId, &BuildOutput)> = open
        .iter()
        .flat_map(|(report, b)| report.outputs.iter().map(|o| (b.derivation, o)))
        .collect();
    if reported.is_empty() {
        return Ok((HashMap::new(), Vec::new()));
    }

    let (hashes, packages): (Vec<String>, Vec<String>) = reported
        .iter()
        .map(|(_, output)| parse_store_path_hash_and_name(output))
        .unzip();
    let rows = scoped
        .worker_db
        .query_all_raw(WRITE_BUILD_OUTPUTS_ROWS.bind([
            map_rows_to_array(&reported, |(d, _)| d.into_inner()),
            map_rows_to_array(&reported, |(_, o)| o.name.clone()),
            hashes.into(),
            packages.into(),
            map_rows_to_array(&reported, |(_, o)| match o.nar_metadata() {
                BuildOutputMetadata::Available { nar_size, .. } => nar_size,
                BuildOutputMetadata::Pending => -1,
            }),
        ]))
        .await
        .context("update derivation_output")?;

    let filled_path_hashes = rows
        .iter()
        .filter_map(|row| {
            row.try_get::<Option<String>>("", "filled_path_hash")
                .ok()
                .flatten()
        })
        .collect();
    let output_ids = rows
        .iter()
        .map(|row| {
            Ok((
                (
                    DerivationId::new(row.try_get::<Uuid>("", "derivation")?),
                    row.try_get::<String>("", "name")?,
                ),
                DerivationOutputId::new(row.try_get::<Uuid>("", "id")?),
            ))
        })
        .collect::<Result<_>>()?;

    Ok((output_ids, filled_path_hashes))
}

pub(crate) async fn recompute_runtime_closure_completeness(
    scoped: &DbContext,
    producers: &[DerivationId],
    path_hashes: &[String],
) -> Result<()> {
    if producers.is_empty() {
        return Ok(());
    }

    let txn = scoped
        .worker_db
        .as_transaction()
        .context("a build output report must run inside the graph writer transaction")?;
    let seed_lock = gradient_db::graph::can_start::lock_seed_shared_builds(txn, producers).await?;
    let seeded =
        gradient_db::graph::runtime_can_start::seed_runtime_deps(&seed_lock, &[], path_hashes)
            .await?;
    let mut changes = seeded.build_status_transitions;
    if !seeded.incomplete.is_empty() {
        let lock =
            gradient_db::graph::can_start::lock_shared_builds(txn, &seeded.incomplete).await?;
        changes.extend(gradient_db::graph::can_start::lost_fetchability(&lock).await?);
    }
    gradient_db::status::emit_transition_effects(scoped, &changes).await?;

    Ok(())
}

fn parse_store_path_hash_and_name(output: &BuildOutput) -> (String, String) {
    match StorePath::parse_stored(&output.store_path) {
        Ok(path) => (path.hash().to_owned(), path.name().to_owned()),
        Err(e) => {
            warn!(store_path = %output.store_path, error = %e, "the realised output path does not parse");
            (String::new(), String::new())
        }
    }
}

async fn replace_build_products_with_size(
    scoped: &DbContext,
    open: &[(&QueuedBuildOutput, MDerivationBuild)],
    output_rows: &HashMap<(DerivationId, String), DerivationOutputId>,
) -> Result<()> {
    let mut replaced: HashSet<DerivationOutputId> = HashSet::new();
    let mut products: Vec<(DerivationOutputId, &BuildProduct, i64)> = Vec::new();
    for (report, shared_build) in open {
        for output in &report.outputs {
            let Some(&row) = output_rows.get(&(shared_build.derivation, output.name.clone()))
            else {
                warn!(build_id = %shared_build.id, output_name = %output.name, "derivation_output row not found");
                continue;
            };
            if report.substituted && output.products.is_empty() {
                continue;
            }
            replaced.insert(row);
            products.extend(
                output
                    .products
                    .iter()
                    .filter_map(|p| p.size.map(|size| (row, p, size as i64))),
            );
        }
    }
    if replaced.is_empty() {
        return Ok(());
    }

    let replaced: Vec<Uuid> = replaced.into_iter().map(|id| id.into_inner()).collect();
    scoped
        .worker_db
        .execute_raw(WRITE_BUILD_OUTPUTS_DELETE_PRODUCTS.bind([replaced.into()]))
        .await
        .context("delete prior build_product rows")?;
    if products.is_empty() {
        return Ok(());
    }

    scoped
        .worker_db
        .execute_raw(WRITE_BUILD_OUTPUTS_INSERT_PRODUCTS.bind([
            map_rows_to_array(&products, |_| BuildProductId::now_v7().into_inner()),
            map_rows_to_array(&products, |(row, _, _)| row.into_inner()),
            map_rows_to_array(&products, |(_, p, _)| p.file_type.clone()),
            map_rows_to_array(&products, |(_, p, _)| p.subtype.clone()),
            map_rows_to_array(&products, |(_, p, _)| p.name.clone()),
            map_rows_to_array(&products, |(_, p, _)| p.path.clone()),
            map_rows_to_array(&products, |(_, _, size)| *size),
            now().into(),
        ]))
        .await
        .context("insert build_product rows")?;

    Ok(())
}

async fn mark_shared_build_cache_flags(
    scoped: &DbContext,
    open: &[(&QueuedBuildOutput, MDerivationBuild)],
) -> Result<()> {
    scoped
        .worker_db
        .execute_raw(
            WRITE_BUILD_OUTPUTS_SET_SUBSTITUTED_AND_USED_COMPILE_CACHE.bind([
                map_rows_to_array(open, |(_, b)| b.id.into_inner()),
                map_rows_to_array(open, |(report, _)| report.substituted),
                map_rows_to_array(open, |(report, _)| report.used_compile_cache),
                now().into(),
            ]),
        )
        .await
        .context("write the substituted and used_compile_cache flags of the shared builds")?;

    Ok(())
}

async fn mark_outputs_reported(
    scoped: &DbContext,
    open: &[(&QueuedBuildOutput, MDerivationBuild)],
) -> Result<()> {
    scoped
        .worker_db
        .execute_raw(WRITE_BUILD_OUTPUTS_MARK_REPORTED.bind([
            map_rows_to_array(open, |(report, _)| report.dispatched_job.into_inner()),
            now().into(),
        ]))
        .await
        .context("mark the build attempts as reported")?;

    Ok(())
}

async fn write_metric_history_row(
    scoped: &DbContext,
    report: &QueuedBuildOutput,
    shared_build: &MDerivationBuild,
) {
    let end = if report.substituted {
        policy::BuildEnd::Substituted
    } else if report.used_compile_cache {
        policy::BuildEnd::BuiltFromCompileCache
    } else {
        policy::BuildEnd::Built
    };
    let Some(metrics) = policy::history_sample(report.metrics.clone(), end) else {
        return;
    };

    let build_report_sender_worker =
        find_worker_project_and_credentials_for_dispatched_job(scoped, Some(report.dispatched_job))
            .await
            .unwrap_or_else(|e| {
                warn!(derivation_build = %shared_build.id, dispatched_job = %report.dispatched_job, error = %e, "Failed to read the worker and project for the dispatched job. The row for the build metric persisted without a worker, credentials, or project.");
                None
            });
    write_derivation_metric_history_row_for_build_attempt(
        scoped,
        shared_build,
        shared_build.derivation,
        &metrics,
        build_report_sender_worker,
    )
    .await;
}

async fn warn_missing_build_products(
    scoped: &DbContext,
    report: &QueuedBuildOutput,
    derivation: DerivationId,
) -> Result<()> {
    let missing: Vec<&BuildProduct> = report
        .outputs
        .iter()
        .flat_map(|o| &o.products)
        .filter(|p| p.size.is_none())
        .collect();
    report_missing_artefacts(scoped, derivation, &missing).await
}

fn map_rows_to_array<T, V>(rows: &[T], value: impl Fn(&T) -> V) -> Value
where
    Vec<V>: Into<Value>,
{
    rows.iter().map(value).collect::<Vec<V>>().into()
}
