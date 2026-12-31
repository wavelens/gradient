/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap};

use chrono::{NaiveDateTime, TimeDelta};
use gradient_types::*;
use gradient_util::store_path::nix_store_path;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait, Value};

use super::sbom_store_paths::{SbomStorePath, StorePathRole, select_derivation_sql};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageReadPathRow {
    pub hash: String,
    pub package: String,
    pub role: StorePathRole,
    pub source_attribute: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageNameVersion {
    pub pname: Option<String>,
    pub version: Option<String>,
    pub build_folders: Option<String>,
    pub derivation_source_urls: Option<String>,
    pub build_command_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivationOutputs {
    pub derivation: DerivationId,
    pub drv_path: String,
    pub outputs: Vec<(String, StorePath)>,
}

crate::sql_fn! {
    DERIVATIONS_FOR_OUTPUT_HASHES_QUERY = || format!(
        "SELECT wanted.hash AS wanted, d.id, d.hash AS drv_hash, d.name AS drv_name, \
                o.name, o.hash, o.package \
         FROM unnest($1::text[]) wanted(hash) \
         CROSS JOIN LATERAL ({pick}) picked \
         JOIN derivation d ON d.id = picked.derivation \
         JOIN derivation_output o ON o.derivation = d.id \
         WHERE o.hash IS NOT NULL AND o.package IS NOT NULL \
         ORDER BY wanted.hash, o.name",
        pick = select_derivation_sql("wanted.hash", "$2::uuid"),
    ),
        params = [CachedPathHashes(64), ProjectId];
}

crate::sql! {
    UNREAD_SHIPPED_DERIVATIONS_QUERY =
        "SELECT d.id, d.hash, d.name FROM unnest($1::uuid[]) shipped(id) \
         JOIN derivation d ON d.id = shipped.id \
         WHERE NOT EXISTS (SELECT 1 FROM derivation_read_state state \
                           WHERE state.project = $2 AND state.derivation = d.id \
                             AND (state.readable OR state.last_read_result_at >= \
                                  (SELECT e.created_at FROM evaluation e WHERE e.id = $3))) \
         ORDER BY random()",
        params = [DerivationIds(64), ProjectId, EvaluationId];

    IMAGE_PACKAGE_LISTS_QUERY =
        "WITH image AS MATERIALIZED (SELECT id FROM unnest($1::uuid[]) image(id)), \
         direct AS MATERIALIZED ( \
           SELECT DISTINCT edge.dependency AS id FROM image \
           JOIN derivation_dependency edge ON edge.derivation = image.id), \
         list AS MATERIALIZED ( \
           SELECT named.id FROM ( \
             SELECT id FROM direct \
             UNION \
             SELECT edge.dependency FROM direct CROSS JOIN LATERAL ( \
               SELECT edge.dependency FROM derivation_dependency edge WHERE edge.derivation = direct.id OFFSET 0) edge) used \
           CROSS JOIN LATERAL ( \
             SELECT d.id FROM derivation d \
             WHERE d.id = used.id \
               AND (d.name IN ('closure-info', 'runtime-deps') OR d.name LIKE 'stream-%') OFFSET 0) named), \
         parent AS MATERIALIZED ( \
           SELECT edge.derivation AS id, list.id AS list FROM list CROSS JOIN LATERAL ( \
             SELECT edge.derivation FROM derivation_dependency edge WHERE edge.dependency = list.id OFFSET 0) edge) \
         SELECT found.id AS derivation, o.hash, o.package \
         FROM (SELECT parent.id, parent.list FROM parent JOIN image ON image.id = parent.id \
               UNION \
               SELECT edge.derivation, parent.list FROM parent CROSS JOIN LATERAL ( \
                 SELECT edge.derivation FROM derivation_dependency edge WHERE edge.dependency = parent.id OFFSET 0) edge \
               JOIN image ON image.id = edge.derivation) found \
         CROSS JOIN LATERAL ( \
           SELECT DISTINCT o.hash, o.package FROM derivation_output o \
           WHERE o.derivation = found.list AND o.hash IS NOT NULL AND o.package IS NOT NULL OFFSET 0) o",
        params = [DerivationIds(64)],
        tier = Sweep;

    INSERT_PACKAGE_READ_PATHS_SQL =
        "INSERT INTO package_read_paths (project, derivation, hash, package, role, source_attribute) \
         SELECT state.project, state.derivation, path.hash, path.package, path.role, \
                nullif(path.source_attribute, '') \
         FROM derivation_read_state state \
         CROSS JOIN unnest($3::text[], $4::text[], $5::int2[], $6::text[]) \
           AS path(hash, package, role, source_attribute) \
         WHERE state.project = $1 AND state.derivation = $2 \
         ON CONFLICT (project, derivation, hash) DO UPDATE \
           SET role = excluded.role, source_attribute = excluded.source_attribute \
           WHERE excluded.role < package_read_paths.role",
        params = [
            ProjectId, DerivationId, CachedPathHashes(64), Texts("source", 64), Ints(3, 64), Texts("src", 64)
        ];

    UPSERT_PACKAGE_NAME_VERSION_SQL =
        "INSERT INTO project_derivation_package_name_version AS own \
           (project, derivation, pname, version, build_folders, derivation_source_urls, build_command_hash) \
         SELECT $1, d.id, nullif(found.pname, ''), nullif(found.version, ''), found.build_folders, \
                nullif(found.source_urls, ''), nullif(found.command_hash, '') \
         FROM unnest($2::uuid[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[]) \
           found(derivation, pname, version, build_folders, source_urls, command_hash) \
         JOIN derivation d ON d.id = found.derivation \
         ORDER BY d.id \
         ON CONFLICT (project, derivation) DO UPDATE \
           SET pname = excluded.pname, version = excluded.version, \
               build_folders = excluded.build_folders, \
               derivation_source_urls = \
                 coalesce(excluded.derivation_source_urls, own.derivation_source_urls), \
               build_command_hash = excluded.build_command_hash",
        params = [
            ProjectId, DerivationIds(64), Texts("hello", 64), Texts("2.12", 64), Texts("source", 64),
            Texts("https://example.org", 64), Texts("a1", 64)
        ];

    UPSERT_DERIVATION_READ_STATE_SQL =
        "INSERT INTO derivation_read_state (project, derivation, readable, last_read_result_at) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (project, derivation) DO UPDATE \
           SET readable = derivation_read_state.readable OR excluded.readable, \
               last_read_result_at = excluded.last_read_result_at, first_read_error_at = NULL, \
               last_read_error_at = NULL",
        params = [ProjectId, DerivationId, Bool(true), Now];

    RECORD_DERIVATION_READ_ERRORS_SQL =
        "INSERT INTO derivation_read_state AS state \
           (project, derivation, readable, first_read_error_at, last_read_error_at) \
         SELECT t.project, failed.id, false, $3, $3 \
         FROM unnest($2::uuid[]) failed(id) \
         CROSS JOIN evaluation e JOIN task t ON t.id = e.task \
         WHERE e.id = $1 ORDER BY failed.id \
         ON CONFLICT (project, derivation) DO UPDATE \
           SET first_read_error_at = CASE WHEN state.last_read_error_at >= $4 \
                 THEN state.first_read_error_at ELSE excluded.first_read_error_at END, \
               last_read_error_at = excluded.last_read_error_at \
           WHERE NOT state.readable \
             AND (state.last_read_result_at IS NULL OR state.last_read_result_at < \
                  (SELECT e.created_at FROM evaluation e WHERE e.id = $1)) \
         RETURNING state.derivation, \
           greatest(state.first_read_error_at, \
                    (SELECT e.created_at FROM evaluation e WHERE e.id = $1)) AS retry_period_start",
        params = [EvaluationId, DerivationIds(64), Now, Now];
}

pub(crate) fn uuids(derivations: &[DerivationId]) -> Value {
    derivations
        .iter()
        .map(|id| id.into_inner())
        .collect::<Vec<_>>()
        .into()
}

pub(crate) fn derivation_file_path(hash: &str, name: &str) -> String {
    nix_store_path(&format!("{hash}-{name}.drv"))
}

/// Each call returns a new order. A derivation file with a storage error can't block the others.
pub async fn find_unread_shipped_derivations<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    evaluation: EvaluationId,
    paths: &[SbomStorePath],
) -> Result<Vec<(DerivationId, String)>, DbErr> {
    let mut shipped: Vec<DerivationId> = paths
        .iter()
        .filter(|path| path.role == StorePathRole::Shipped)
        .map(|path| path.derivation)
        .collect();
    shipped.sort_unstable();
    shipped.dedup();
    if shipped.is_empty() {
        return Ok(Vec::new());
    }
    db.query_all_raw(UNREAD_SHIPPED_DERIVATIONS_QUERY.bind([
        uuids(&shipped),
        project.into_inner().into(),
        evaluation.into_inner().into(),
    ]))
    .await?
    .iter()
    .map(|row| {
        let (hash, name): (String, String) = (row.try_get("", "hash")?, row.try_get("", "name")?);
        Ok((
            DerivationId::new(row.try_get("", "id")?),
            derivation_file_path(&hash, &name),
        ))
    })
    .collect()
}

pub async fn find_image_package_lists<C: ConnectionTrait>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<HashMap<DerivationId, Vec<PackageReadPathRow>>, DbErr> {
    let mut lists: HashMap<DerivationId, Vec<PackageReadPathRow>> = HashMap::new();
    for row in db
        .query_all_raw(IMAGE_PACKAGE_LISTS_QUERY.bind([uuids(derivations)]))
        .await?
    {
        lists
            .entry(DerivationId::new(row.try_get("", "derivation")?))
            .or_default()
            .push(PackageReadPathRow {
                hash: row.try_get("", "hash")?,
                package: row.try_get("", "package")?,
                role: StorePathRole::ImagePackageList,
                source_attribute: None,
            });
    }
    Ok(lists)
}

pub async fn find_derivations_for_output_hashes<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    hashes: &[String],
) -> Result<HashMap<String, DerivationOutputs>, DbErr> {
    let mut found: HashMap<String, DerivationOutputs> = HashMap::new();
    if hashes.is_empty() {
        return Ok(found);
    }
    for row in db
        .query_all_raw(
            DERIVATIONS_FOR_OUTPUT_HASHES_QUERY
                .bind([hashes.to_vec().into(), project.into_inner().into()]),
        )
        .await?
    {
        let wanted: String = row.try_get("", "wanted")?;
        let derivation = match found.entry(wanted) {
            std::collections::hash_map::Entry::Occupied(known) => known.into_mut(),
            std::collections::hash_map::Entry::Vacant(new) => new.insert(DerivationOutputs {
                derivation: DerivationId::new(row.try_get("", "id")?),
                drv_path: derivation_file_path(
                    &row.try_get::<String>("", "drv_hash")?,
                    &row.try_get::<String>("", "drv_name")?,
                ),
                outputs: Vec::new(),
            }),
        };
        let (hash, package): (String, String) =
            (row.try_get("", "hash")?, row.try_get("", "package")?);
        derivation.outputs.push((
            row.try_get("", "name")?,
            StorePath::from_hash_and_name_without_validation(hash, package),
        ));
    }
    Ok(found)
}

pub async fn write_derivation_read_rows<C>(
    db: &C,
    project: ProjectId,
    derivation: DerivationId,
    readable: bool,
    rows: &[PackageReadPathRow],
) -> Result<(), DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let transaction = db.begin().await?;
    transaction
        .execute_raw(UPSERT_DERIVATION_READ_STATE_SQL.bind([
            project.into_inner().into(),
            derivation.into_inner().into(),
            readable.into(),
            gradient_types::now().into(),
        ]))
        .await?;
    if !rows.is_empty() {
        transaction
            .execute_raw(
                INSERT_PACKAGE_READ_PATHS_SQL.bind([
                    project.into_inner().into(),
                    derivation.into_inner().into(),
                    rows.iter()
                        .map(|row| row.hash.clone())
                        .collect::<Vec<_>>()
                        .into(),
                    rows.iter()
                        .map(|row| row.package.clone())
                        .collect::<Vec<_>>()
                        .into(),
                    rows.iter()
                        .map(|row| i16::from(row.role))
                        .collect::<Vec<_>>()
                        .into(),
                    rows.iter()
                        .map(|row| row.source_attribute.clone().unwrap_or_default())
                        .collect::<Vec<_>>()
                        .into(),
                ]),
            )
            .await?;
    }
    transaction.commit().await
}

pub async fn write_package_name_version<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    packages: &BTreeMap<DerivationId, PackageNameVersion>,
) -> Result<(), DbErr> {
    if packages.is_empty() {
        return Ok(());
    }
    let texts = |value: fn(&PackageNameVersion) -> &Option<String>| -> Value {
        let values = packages.values().map(|own| {
            let text = value(own).as_deref().unwrap_or_default();
            text.replace('\0', "")
        });
        values.collect::<Vec<_>>().into()
    };
    let derivations: Vec<DerivationId> = packages.keys().copied().collect();
    db.execute_raw(UPSERT_PACKAGE_NAME_VERSION_SQL.bind([
        project.into_inner().into(),
        uuids(&derivations),
        texts(|own| &own.pname),
        texts(|own| &own.version),
        texts(|own| &own.build_folders),
        texts(|own| &own.derivation_source_urls),
        texts(|own| &own.build_command_hash),
    ]))
    .await?;
    Ok(())
}

pub async fn record_derivation_read_errors<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    derivations: &[DerivationId],
    gap_time_limit: TimeDelta,
) -> Result<HashMap<DerivationId, NaiveDateTime>, DbErr> {
    let now = gradient_types::now();
    db.query_all_raw(RECORD_DERIVATION_READ_ERRORS_SQL.bind([
        evaluation.into_inner().into(),
        uuids(derivations),
        now.into(),
        (now - gap_time_limit).into(),
    ]))
    .await?
    .iter()
    .map(|row| {
        Ok((
            DerivationId::new(row.try_get("", "derivation")?),
            row.try_get("", "retry_period_start")?,
        ))
    })
    .collect()
}
