/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::{EvaluationId, ProjectId};
use sea_orm::{ConnectionTrait, DbErr};

crate::sql! {
    INSERT_EVALUATION_STORE_PATHS =
        "INSERT INTO unapproved_fork_store_paths (project, store_path_hash, evaluation) \
         SELECT DISTINCT $1::uuid, stored.hash, $2::uuid FROM unnest($3::text[]) stored(hash) \
         ORDER BY stored.hash \
         ON CONFLICT (project, store_path_hash) DO UPDATE SET evaluation = excluded.evaluation \
         WHERE unapproved_fork_store_paths.evaluation < excluded.evaluation",
        params = [ProjectId, EvaluationId, CachedPathHashes(64)],
        tier = Bulk;
}

pub(crate) fn unapproved_fork_store_path_condition(
    hash: &str,
    project: &str,
    evaluation: &str,
) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM unapproved_fork_store_paths stored_by_fork \
                  WHERE stored_by_fork.project = {project} AND stored_by_fork.store_path_hash = {hash}) \
          OR EXISTS (SELECT 1 FROM evaluation reading_evaluation \
                     WHERE reading_evaluation.id = {evaluation} \
                       AND {hash} IN (substr(reading_evaluation.flake_source, length('/nix/store/') + 1, 32), \
                                      substr(reading_evaluation.repository, length('/nix/store/') + 1, 32))))"
    )
}

pub async fn insert_missing_evaluation_paths<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    evaluation: EvaluationId,
    store_path_hashes: &[String],
) -> Result<(), DbErr> {
    db.execute_raw(INSERT_EVALUATION_STORE_PATHS.bind([
        project.into_inner().into(),
        evaluation.into_inner().into(),
        store_path_hashes.to_vec().into(),
    ]))
    .await?;
    Ok(())
}
