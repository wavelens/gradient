/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use gradient_util::store_path::strip_store_prefix;
use gradient_wire::types::DerivationMetaReport;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait, Value};
use tracing::warn;

use crate::graph::walks::{begin_walk, build_input_closure_cte};

const NUL_ESCAPE: &str = "\\u0000";

crate::sql! {
    UPSERT_PROJECT_DERIVATION_META_SQL =
        "INSERT INTO project_derivation_meta \
           (project, derivation, license, homepage, source_urls, cpe, purls, nixpkgs_source_store_path) \
         SELECT DISTINCT ON (d.id) t.project, d.id, nullif(meta.license, '')::jsonb, nullif(meta.homepage, ''), \
                ARRAY(SELECT jsonb_array_elements_text(meta.source_urls::jsonb)), nullif(meta.cpe, ''), \
                ARRAY(SELECT jsonb_array_elements_text(meta.purls::jsonb)), \
                nullif(meta.nixpkgs_source_store_path, '') \
         FROM evaluation e \
         JOIN task t ON t.id = e.task \
         CROSS JOIN unnest($2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[], $8::text[], $9::text[]) \
           WITH ORDINALITY \
           AS meta(hash, name, license, homepage, source_urls, cpe, purls, nixpkgs_source_store_path, position) \
         JOIN derivation d ON d.hash = meta.hash AND d.name = meta.name \
         WHERE e.id = $1 ORDER BY d.id, meta.position DESC \
         ON CONFLICT (project, derivation) DO UPDATE \
         SET license = excluded.license, homepage = excluded.homepage, source_urls = excluded.source_urls, \
             nixpkgs_source_store_path = excluded.nixpkgs_source_store_path, \
             cpe = excluded.cpe, purls = excluded.purls, copied_from_pname = NULL",
        params = [
            EvaluationId, DerivationHashes(64), Texts("hello-2.12", 64), Texts("{}", 64),
            Texts("https://example.org", 64), Texts("[]", 64), Texts("", 64), Texts("[]", 64),
            Texts("", 64),
        ];
}

fn copy_description_same_source_sql() -> String {
    format!(
        "{closure} \
         INSERT INTO project_derivation_meta AS stored \
           (project, derivation, license, homepage, source_urls, cpe, purls, copied_from_pname) \
         SELECT DISTINCT ON (d.id) t.project, d.id, nullif(meta.license, '')::jsonb, nullif(meta.homepage, ''), \
                ARRAY(SELECT jsonb_array_elements_text(meta.source_urls::jsonb)), \
                CASE WHEN d.pname = meta.pname THEN nullif(meta.cpe, '') END, \
                ARRAY(SELECT jsonb_array_elements_text(meta.purls::jsonb) WHERE d.pname = meta.pname), \
                meta.pname \
         FROM evaluation e \
         JOIN task t ON t.id = e.task \
         CROSS JOIN closure c \
         JOIN derivation d ON d.id = c.derivation \
         JOIN derivation_dependency needed ON needed.derivation = d.id \
         JOIN derivation_output source ON source.derivation = needed.dependency \
         JOIN unnest($2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[], $8::text[]) \
           WITH ORDINALITY AS meta(source_hash, pname, license, homepage, source_urls, cpe, purls, position) \
           ON meta.source_hash = source.hash \
             AND (d.pname = meta.pname OR starts_with(d.pname, meta.pname || '-') \
                  OR right(d.pname, length(meta.pname) + 1) = '-' || meta.pname) \
         WHERE e.id = $1 ORDER BY d.id, d.pname <> meta.pname, meta.position \
         ON CONFLICT (project, derivation) DO UPDATE \
         SET license = excluded.license, homepage = excluded.homepage, source_urls = excluded.source_urls, \
             cpe = excluded.cpe, purls = excluded.purls, copied_from_pname = excluded.copied_from_pname \
         WHERE stored.copied_from_pname = excluded.copied_from_pname \
           OR stored.copied_from_pname <> (SELECT pname FROM derivation WHERE id = excluded.derivation)",
        closure = build_input_closure_cte(
            "closure",
            "SELECT ep.derivation FROM sbom_evaluation_entry_point selected \
             JOIN entry_point ep ON ep.id = selected.entry_point WHERE selected.evaluation = $1",
        ),
    )
}

crate::sql_fn! {
    COPY_DESCRIPTION_SAME_SOURCE_SQL = copy_description_same_source_sql,
        params = [
            EvaluationId, CachedPathHashes(64), Texts("hello", 64), Texts("{}", 64),
            Texts("https://example.org", 64), Texts("[]", 64), Texts("", 64), Texts("[]", 64),
        ],
        tier = Walk,
        flags = [Walk];
}

pub async fn store_derivation_meta<C>(
    db: &C,
    evaluation: EvaluationId,
    reports: &[DerivationMetaReport],
) -> Result<usize, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let described: Vec<(&str, &str, &DerivationMetaReport)> = reports
        .iter()
        .filter_map(|report| {
            let (hash, name) = strip_store_prefix(&report.drv_path).split_once('-')?;
            Some((hash, name.strip_suffix(".drv")?, report))
        })
        .collect();
    if described.is_empty() {
        return Ok(0);
    }
    let nixpkgs_sources = described.iter().map(|(_, _, report)| {
        let source = report.nixpkgs_source_store_path.clone();
        source.unwrap_or_default()
    });
    let nixpkgs_sources: Vec<String> = nixpkgs_sources.collect();
    let columns = description_columns(evaluation, &described);
    let columns = columns.into_iter().chain([nixpkgs_sources.into()]);
    let stored = db
        .execute_raw(UPSERT_PROJECT_DERIVATION_META_SQL.bind(columns))
        .await?
        .rows_affected();
    if let Err(error) =
        share_description_across_same_source_derivations(db, evaluation, reports).await
    {
        warn!(%evaluation, %error, "Failed to copy the package description to other packages from the same source. Unresolved questions remain for these packages.");
    }
    Ok(usize::try_from(stored).unwrap_or(usize::MAX))
}

/// License can depend on build options, so mark the copy as a suggestion for the user to review.
async fn share_description_across_same_source_derivations<C>(
    db: &C,
    evaluation: EvaluationId,
    reports: &[DerivationMetaReport],
) -> Result<(), DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let of_source: Vec<(&str, &str, &DerivationMetaReport)> = reports
        .iter()
        .filter(|report| report.license_json.is_some() || report.homepage.is_some())
        .filter_map(|report| {
            let pname = report.pname.as_deref().filter(|pname| !pname.is_empty())?;
            let (hash, _) = strip_store_prefix(report.src_path.as_deref()?).split_once('-')?;
            Some((hash, pname, report))
        })
        .collect();
    if !of_source.is_empty() {
        let walk = begin_walk(db, &COPY_DESCRIPTION_SAME_SOURCE_SQL).await?;
        walk.execute_raw(
            COPY_DESCRIPTION_SAME_SOURCE_SQL.bind(description_columns(evaluation, &of_source)),
        )
        .await?;
        walk.commit().await?;
    }
    Ok(())
}

fn description_columns(
    evaluation: EvaluationId,
    described: &[(&str, &str, &DerivationMetaReport)],
) -> [Value; 8] {
    let column = |value: &dyn Fn(&(&str, &str, &DerivationMetaReport)) -> String| -> Value {
        described.iter().map(value).collect::<Vec<_>>().into()
    };
    [
        evaluation.into_inner().into(),
        column(&|(hash, _, _)| (*hash).to_owned()),
        column(&|(_, name, _)| (*name).to_owned()),
        column(&|(_, _, report)| license_or_empty(report)),
        column(&|(_, _, report)| report.homepage.clone().unwrap_or_default()),
        column(&|(_, _, report)| serde_json::json!(report.source_urls).to_string()),
        column(&|(_, _, report)| report.cpe.clone().unwrap_or_default()),
        column(&|(_, _, report)| serde_json::json!(report.purls).to_string()),
    ]
}

fn license_or_empty(report: &DerivationMetaReport) -> String {
    let Some(license) = report.license_json.as_deref() else {
        return String::new();
    };
    let is_valid =
        !license.contains(NUL_ESCAPE) && serde_json::from_str::<serde_json::Value>(license).is_ok();
    if is_valid {
        return license.to_owned();
    }
    warn!(drv_path = %report.drv_path, "The license of a package description is not valid JSON. The server stored the description without a license.");
    String::new()
}
