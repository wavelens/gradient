/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::derivation_texts::derivation_text_is_readable_by_project_sql;
use crate::store_path_content_variant_trust::{
    active_public_cache_signature_sql, project_trusts_content_variant_copy_sql,
    project_trusts_content_variant_exists_sql,
};
use gradient_entity::StorePath;
use gradient_types::{CacheId, ProjectId};
use sea_orm::{ConnectionTrait, DbErr};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy)]
pub enum UploadDestination {
    Project(ProjectId),
    Cache(CacheId),
}

crate::sql_fn! {
    REFERENCES_READABLE_BY_PROJECT = || format!(
        "{stored_paths} \
         UNION \
         SELECT built.hash FROM derivation built \
         JOIN derivation_text_producer producer ON producer.derivation = built.id \
         WHERE built.hash = ANY($1::text[]) AND {readable_text}",
        stored_paths = readable_references_sql(
            &project_trusts_content_variant_exists_sql("stored.id", "$2::uuid"),
        ),
        readable_text = derivation_text_is_readable_by_project_sql("producer", "$2::uuid"),
    ),
        params = [CachedPathHashes(64), ProjectId];

    REFERENCES_READABLE_IN_CACHE = || readable_references_sql(
        "EXISTS (SELECT 1 FROM cached_path_signature held \
                 WHERE held.cached_path = stored.id AND held.cache = $2::uuid)",
    ),
        params = [CachedPathHashes(64), CacheId];

    STORED_OR_BUILDING_HASHES_QUERY = || format!(
        "WITH requested_hashes_with_usable_copy AS MATERIALIZED ( \
             SELECT wanted.hash, \
                    EXISTS (SELECT 1 FROM cached_path stored \
                            WHERE stored.hash = wanted.hash AND {stored_by_project}) \
                    OR EXISTS (SELECT 1 FROM derivation reported \
                               JOIN derivation_text_producer producer ON producer.derivation = reported.id \
                               WHERE reported.hash = wanted.hash AND {readable_text}) \
                        AS stored_path_trusted \
             FROM unnest($1::text[]) AS wanted(hash)), \
         untrusted_hash_evaluations AS MATERIALIZED ( \
             SELECT requested.hash, job.evaluation \
             FROM requested_hashes_with_usable_copy requested \
             JOIN derivation built ON built.hash = requested.hash \
             JOIN build_job job ON job.derivation = built.id \
             WHERE NOT requested.stored_path_trusted) \
         SELECT hash FROM requested_hashes_with_usable_copy WHERE stored_path_trusted \
         UNION \
         SELECT hash FROM untrusted_hash_evaluations \
         WHERE evaluation IN ( \
             SELECT evaluation.id \
             FROM (SELECT DISTINCT evaluation AS id FROM untrusted_hash_evaluations) building \
             JOIN evaluation ON evaluation.id = building.id \
             JOIN task ON task.id = evaluation.task \
             WHERE task.project = $2::uuid)",
        stored_by_project =
            project_trusts_content_variant_copy_sql("stored.id", "$2::uuid", None),
        readable_text = derivation_text_is_readable_by_project_sql("producer", "$2::uuid"),
    ),
        params = [CachedPathHashes(64), ProjectId];
}

pub async fn project_allowed_hashes<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    hashes: Vec<String>,
) -> Result<HashSet<String>, DbErr> {
    db.query_all_raw(STORED_OR_BUILDING_HASHES_QUERY.bind([hashes.into(), project.into()]))
        .await?
        .iter()
        .map(|row| row.try_get("", "hash"))
        .collect()
}

fn readable_references_sql(readable: &str) -> String {
    format!(
        "SELECT DISTINCT stored.hash FROM cached_path stored \
         WHERE stored.hash = ANY($1::text[]) AND ({readable} OR {public})",
        public = active_public_cache_signature_sql("stored.id"),
    )
}

/// The result is a position in `references`.
pub async fn first_unreadable_reference_for_uploader<C: ConnectionTrait>(
    db: &C,
    destination: UploadDestination,
    uploaded_store_path_hash: &str,
    references: &[String],
) -> anyhow::Result<Option<usize>> {
    let hashes = references
        .iter()
        .map(|reference| Ok(StorePath::parse_stored(reference)?.hash().to_owned()))
        .collect::<anyhow::Result<Vec<String>>>()?;
    if hashes.iter().all(|hash| hash == uploaded_store_path_hash) {
        return Ok(None);
    }

    let statement = match destination {
        UploadDestination::Project(project) => {
            REFERENCES_READABLE_BY_PROJECT.bind([hashes.clone().into(), project.into()])
        }
        UploadDestination::Cache(cache) => {
            REFERENCES_READABLE_IN_CACHE.bind([hashes.clone().into(), cache.into()])
        }
    };
    let readable = db
        .query_all_raw(statement)
        .await?
        .iter()
        .map(|row| row.try_get("", "hash"))
        .collect::<Result<HashSet<String>, DbErr>>()?;
    Ok(hashes
        .iter()
        .position(|hash| hash != uploaded_store_path_hash && !readable.contains(hash)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_types::EvaluationId;

    #[tokio::test]
    async fn project_allowed_hashes_are_stored_for_the_project_or_built_by_its_evaluations() {
        let [stored, building, foreign_building, foreign_stored, absent] =
            ["1", "2", "3", "4", "5"].map(|digit| digit.repeat(32));
        let (evaluation, foreign) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = gradient_fixtures::shape::shape()
            .evaluation(foreign)
            .derivation(&format!("{building}-building.drv"))
            .job()
            .derivation(&format!("{foreign_building}-foreign.drv"))
            .job()
            .evaluation(evaluation)
            .derivation(&format!("{building}-building.drv"))
            .job()
            .cached_path(&stored, "stored")
            .cached_path(&foreign_stored, "foreign")
            .into_database()
            .await;
        let project = db.project_of(evaluation).await;
        db.execute(&format!(
            "DELETE FROM project_cache; \
             DELETE FROM store_path_content_producer; \
             INSERT INTO store_path_content_producer (cached_path, kind, uploading_member_project_id) \
             SELECT id, 2, '{project}' FROM cached_path WHERE hash = '{stored}';"
        ))
        .await;
        let allowed = project_allowed_hashes(
            &db.connection(),
            project,
            vec![
                stored.clone(),
                building.clone(),
                foreign_building,
                foreign_stored,
                absent,
            ],
        )
        .await
        .unwrap();
        db.finish().await;

        assert_eq!(allowed, HashSet::from([stored, building]));
    }

    #[tokio::test]
    async fn isolation_only_readable_or_signed_reference_is_stored() {
        let [uploaded, own, foreign, in_cache, public, absent] =
            ["1", "2", "3", "4", "5", "6"].map(|digit| digit.repeat(32));
        let evaluation = EvaluationId::now_v7();
        let (target, public_cache) = (CacheId::now_v7(), CacheId::now_v7());
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .cached_path(&own, "own")
            .cached_path(&foreign, "foreign")
            .cached_path(&in_cache, "in-cache")
            .cached_path(&public, "public")
            .into_cache(target)
            .into_cache(public_cache)
            .into_database()
            .await;
        let project = db.project_of(evaluation).await;
        db.execute(&format!(
            "DELETE FROM project_cache; \
             DELETE FROM cached_path_signature; \
             UPDATE cache SET active = true, public = (id = '{public_cache}'); \
             INSERT INTO cached_path_signature (id, cached_path, cache, signature, signing_allowed_at, fetch_count, created_at) \
             SELECT uuidv7(), id, '{target}'::uuid, NULL::bytea, NULL::timestamp, 0, now() FROM cached_path WHERE hash = '{in_cache}' \
             UNION ALL \
             SELECT uuidv7(), id, '{public_cache}'::uuid, decode(repeat('ab', 64), 'hex'), now(), 0, now() FROM cached_path WHERE hash = '{public}'; \
             DELETE FROM store_path_content_producer; \
             INSERT INTO store_path_content_producer (cached_path, kind, uploading_member_project_id) \
             SELECT id, 2, '{project}' FROM cached_path WHERE hash = '{own}';"
        ))
        .await;
        let conn = db.connection();
        let mut unreadable = Vec::new();
        for destination in [
            UploadDestination::Project(project),
            UploadDestination::Cache(target),
        ] {
            for hash in [&uploaded, &own, &foreign, &in_cache, &public, &absent] {
                let references = [format!("{public}-public"), format!("{hash}-name")];
                unreadable.push(
                    first_unreadable_reference_for_uploader(
                        &conn,
                        destination,
                        &uploaded,
                        &references,
                    )
                    .await
                    .unwrap(),
                );
            }
        }
        db.finish().await;

        let (stored, missing) = (None, Some(1));
        assert_eq!(
            unreadable,
            [
                [stored, stored, missing, missing, stored, missing],
                [stored, missing, missing, stored, stored, missing],
            ]
            .concat()
        );
    }
}
