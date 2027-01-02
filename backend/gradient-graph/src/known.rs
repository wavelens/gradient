/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::WorkerDb;
use gradient_types::*;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, QueryFilter};

gradient_db::sql! {
    LOCK_AND_READ_COMPLETE_DERIVATIONS_SQL = r#"
SELECT d.id, d.hash, d.name, d.architecture, o.outputs, i.dependency_ids, i.dependencies,
       d.ifd AND EXISTS (
           SELECT 1 FROM derivation_build b WHERE b.derivation = d.id AND b.fetchable
       ) AS built_output_stored
FROM derivation d
CROSS JOIN LATERAL (
    SELECT COALESCE(array_agg(o.hash || '-' || o.package), '{}') AS outputs
    FROM derivation_output o
    WHERE o.derivation = d.id AND NOT o.path_known_after_build AND o.hash IS NOT NULL
) o
CROSS JOIN LATERAL (
    SELECT COALESCE(array_agg(i.id ORDER BY i.id), '{}') AS dependency_ids,
           COALESCE(array_agg(i.hash || '-' || i.name || '.drv' ORDER BY i.id), '{}') AS dependencies
    FROM derivation_dependency e
    JOIN derivation i ON i.id = e.dependency
    WHERE e.derivation = d.id
) i
WHERE d.hash = ANY($1::text[])
  AND d.inputs_recorded
  AND d.unrecorded_input_closure_count = 0
  AND d.serialized_derivation_hash_for_dependent_output_paths IS NOT NULL
ORDER BY d.id
FOR SHARE OF d
"#,
        params = [DerivationHashes(64)];

    SAVED_ENTRY_POINT_PAIRS_SQL = r#"
SELECT asked.drv_path
FROM unnest($2::text[], $3::text[], $4::text[], $5::text[]) AS asked(attr, drv_path, hash, name)
LEFT JOIN derivation d ON d.hash = asked.hash AND d.name = asked.name
LEFT JOIN entry_point ep ON ep.evaluation = $1 AND ep.eval = asked.attr AND ep.derivation = d.id
GROUP BY asked.drv_path
HAVING bool_and(ep.id IS NOT NULL AND d.inputs_recorded AND d.unrecorded_input_closure_count = 0)
"#,
        params = [
            EvaluationId, Texts("packages.x86_64-linux.hello", 64), Texts("hello.drv", 64),
            DerivationHashes(64), Texts("hello", 64),
        ];
}

/// A derivation is prunable if both `inputs_recorded` and `unrecorded_input_closure_count = 0` are true and a verified hash modulo is present in the row. The closure check for dependent derivations can't get input from that row if that value is absent. Evaluation workers report the derivation again.
/// The second flag is keeping pruning safe against a walk abandoned between batches.
/// Build and cache state are not telling whether the graph is recorded.
/// Keying on them re-walked complete records until their shared build succeeded.
/// `inputs_recorded` can also mean that the cache can provide the `.drv` file and its input sources.
/// Retiring either one can clear `inputs_recorded`. Later evaluations parse the derivation again and push them.
pub(crate) async fn prunable(
    db: &WorkerDb,
    drv_hashes: Vec<String>,
) -> Result<Vec<String>, sea_orm::DbErr> {
    Ok(EDerivation::find()
        .filter(CDerivation::Hash.is_in(drv_hashes))
        .filter(CDerivation::InputsRecorded.eq(true))
        .filter(CDerivation::UnrecordedInputClosureCount.eq(0))
        .filter(CDerivation::SerializedDerivationHashForDependentOutputPaths.is_not_null())
        .all(db)
        .await?
        .into_iter()
        .map(|d| d.store_path())
        .collect())
}

#[derive(FromQueryResult)]
pub(crate) struct CompleteDerivation {
    pub(crate) id: uuid::Uuid,
    pub(crate) hash: String,
    pub(crate) name: String,
    pub(crate) architecture: String,
    pub(crate) outputs: Vec<String>,
    pub(crate) dependency_ids: Vec<uuid::Uuid>,
    pub(crate) dependencies: Vec<String>,
    pub(crate) built_output_stored: bool,
}

pub(crate) async fn load_complete_derivations(
    db: &WorkerDb,
    drv_hashes: Vec<String>,
) -> Result<Vec<CompleteDerivation>, DbErr> {
    CompleteDerivation::find_by_statement(
        LOCK_AND_READ_COMPLETE_DERIVATIONS_SQL.bind([drv_hashes.into()]),
    )
    .all(db)
    .await
}

pub(crate) async fn get_paths_with_all_saved_attributes(
    db: &WorkerDb,
    evaluation: EvaluationId,
    asked: Vec<(String, String)>,
) -> Result<Vec<String>, DbErr> {
    let (hashes, names): (Vec<String>, Vec<String>) = asked
        .iter()
        .map(|(_, drv_path)| drv_hash_name(drv_path).unwrap_or_default())
        .unzip();
    let (attrs, drv_paths): (Vec<String>, Vec<String>) = asked.into_iter().unzip();
    db.query_all_raw(SAVED_ENTRY_POINT_PAIRS_SQL.bind([
        evaluation.into_inner().into(),
        attrs.into(),
        drv_paths.into(),
        hashes.into(),
        names.into(),
    ]))
    .await?
    .iter()
    .map(|row| row.try_get("", "drv_path"))
    .collect()
}

pub(crate) fn drv_hash_name(drv_path: &str) -> Option<(String, String)> {
    let sp = StorePath::parse_stored(drv_path).ok()?;
    let name = sp.name().strip_suffix(".drv")?;
    Some((sp.hash().to_owned(), name.to_owned()))
}
