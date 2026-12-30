/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

use gradient_types::*;
use gradient_wire::types::{DependencyDescriptionQuery, NixpkgsPackageQuery};
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait};

use crate::graph::walks::{begin_walk, build_input_closure_cte};

fn evaluation_build_closure_package_names_sql() -> String {
    format!(
        "{closure} SELECT d.architecture AS system, \
                array_agg(DISTINCT d.pname ORDER BY d.pname) AS names \
         FROM closure c \
         CROSS JOIN LATERAL (SELECT d.architecture, d.pname FROM derivation d \
                             WHERE d.id = c.derivation OFFSET 0) d \
         WHERE d.pname <> '' AND d.architecture <> '{BUILTIN_ARCH}' \
         GROUP BY d.architecture ORDER BY d.architecture",
        closure = build_input_closure_cte(
            "closure",
            "SELECT ep.derivation FROM sbom_evaluation_entry_point selected \
             JOIN entry_point ep ON ep.id = selected.entry_point WHERE selected.evaluation = $1",
        ),
    )
}

crate::sql! {
    SBOM_COVERED_PACKAGE_PATHS_QUERY =
        "SELECT DISTINCT ep.eval FROM sbom_evaluation_entry_point selected \
         JOIN entry_point ep ON ep.id = selected.entry_point \
         WHERE selected.evaluation = $1 ORDER BY ep.eval",
        params = [EvaluationId];
}

crate::sql_fn! {
    SBOM_EVAL_PACKAGE_NAMES_QUERY = evaluation_build_closure_package_names_sql,
        params = [EvaluationId],
        tier = Walk,
        flags = [Walk];
}

pub async fn load_dependency_description_query<C>(
    db: &C,
    evaluation: EvaluationId,
    statement_timeout: Duration,
) -> Result<DependencyDescriptionQuery, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let id = || [evaluation.into_inner().into()];
    let walk = begin_walk(db, &SBOM_EVAL_PACKAGE_NAMES_QUERY).await?;
    walk.execute_unprepared(&format!(
        "SET LOCAL statement_timeout = {}",
        statement_timeout.as_millis()
    ))
    .await?;
    let attribute_paths = walk
        .query_all_raw(SBOM_COVERED_PACKAGE_PATHS_QUERY.bind(id()))
        .await?
        .iter()
        .map(|row| row.try_get("", "eval"))
        .collect::<Result<_, _>>()?;
    let packages = walk
        .query_all_raw(SBOM_EVAL_PACKAGE_NAMES_QUERY.bind(id()))
        .await?
        .iter()
        .map(|row| {
            Ok(NixpkgsPackageQuery {
                system: row.try_get("", "system")?,
                names: row.try_get("", "names")?,
            })
        })
        .collect::<Result<_, DbErr>>()?;
    walk.commit().await?;

    Ok(DependencyDescriptionQuery {
        attribute_paths,
        packages,
    })
}
