/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::{ConnectionTrait, DbErr, Value};
use std::collections::HashSet;

crate::sql! {
    PRODUCERS_OF_HASHES = "SELECT DISTINCT o.derivation FROM derivation_output o WHERE o.hash = ANY($1)",
        params = [CachedPathHashes(64)];

    PRODUCERS_OF_HASHES_WITHOUT_UNNEEDED_OUTPUTS = "SELECT DISTINCT o.derivation FROM derivation_output o \
         JOIN derivation_build db ON db.derivation = o.derivation \
         WHERE o.hash = ANY($1) AND o.name <> ALL(db.unneeded_outputs)",
        params = [CachedPathHashes(64)];

    INHERIT_NAMES = "INSERT INTO build_job \
         (id, evaluation, derivation, derivation_build, score, score_breakdown, created_at) \
         SELECT uuidv7(), $2, bj.derivation, bj.derivation_build, 0, '{}'::jsonb, \
         (now() AT TIME ZONE 'UTC') \
         FROM build_job bj WHERE bj.evaluation = $1 \
         ON CONFLICT (evaluation, derivation) DO NOTHING",
        params = [EvaluationId, EvaluationId],
        tier = Bulk,
        budget = crate::sql::Budget::bulk().buffers(650_000)
            .because("copies every name of the evaluation, ~5 buffers per row across the \
                      heap and its indexes, and the fixture's largest names ~98k");
}

pub async fn inherit_names<C: ConnectionTrait>(
    db: &C,
    from: EvaluationId,
    to: EvaluationId,
) -> Result<u64, DbErr> {
    Ok(db
        .execute_raw(INHERIT_NAMES.bind([
            Value::Uuid(Some(from.into_inner())),
            Value::Uuid(Some(to.into_inner())),
        ]))
        .await?
        .rows_affected())
}

pub async fn producers_of_hashes<C: ConnectionTrait>(
    db: &C,
    hashes: &[String],
) -> Result<Vec<DerivationId>, DbErr> {
    query_distinct_producer_derivation_ids_for_hashes(db, &PRODUCERS_OF_HASHES, hashes, []).await
}

pub async fn producers_of_hashes_with_output_not_in_shared_build_unneeded_outputs<
    C: ConnectionTrait,
>(
    db: &C,
    hashes: &[String],
) -> Result<Vec<DerivationId>, DbErr> {
    query_distinct_producer_derivation_ids_for_hashes(
        db,
        &PRODUCERS_OF_HASHES_WITHOUT_UNNEEDED_OUTPUTS,
        hashes,
        [],
    )
    .await
}

fn lock_producers_of_hashes_sql() -> String {
    let (with, filter) = crate::graph::shared_build_guard::producer_filter("$1");
    format!(
        "WITH {with} SELECT DISTINCT o.derivation FROM derivation_output o \
         WHERE o.hash = ANY($1) AND {filter}"
    )
}

crate::sql_fn! {
    LOCK_PRODUCERS_OF_HASHES = lock_producers_of_hashes_sql,
        params = [CachedPathHashes(64)];
}

pub async fn lock_producers_of_hashes<C: ConnectionTrait>(
    db: &C,
    hashes: &[String],
) -> Result<Vec<DerivationId>, DbErr> {
    query_distinct_producer_derivation_ids_for_hashes(db, &LOCK_PRODUCERS_OF_HASHES, hashes, [])
        .await
}

fn lock_producers_and_fill_nar_size_sql() -> String {
    let (with, filter) = crate::graph::shared_build_guard::producer_filter("$1");
    format!(
        "WITH {with}, filled AS (UPDATE derivation_output o SET nar_size = v.nar_size \
         FROM unnest($1::text[], $2::bigint[]) AS v(hash, nar_size) \
         WHERE o.hash = v.hash AND o.nar_size IS NULL AND v.nar_size >= 0 AND {filter}) \
         SELECT DISTINCT o.derivation FROM derivation_output o \
         WHERE o.hash = ANY($1) AND {filter}"
    )
}

crate::sql_fn! {
    LOCK_PRODUCERS_OF_HASHES_AND_SET_NAR_SIZES = lock_producers_and_fill_nar_size_sql,
        params = [CachedPathHashes(64), Ints(-1, 64)];
}

pub async fn lock_producers_and_record_nar_sizes<C: ConnectionTrait>(
    db: &C,
    hashes: &[String],
    nar_sizes: &[i64],
) -> Result<Vec<DerivationId>, DbErr> {
    query_distinct_producer_derivation_ids_for_hashes(
        db,
        &LOCK_PRODUCERS_OF_HASHES_AND_SET_NAR_SIZES,
        hashes,
        [nar_sizes.to_vec().into()],
    )
    .await
}

async fn query_distinct_producer_derivation_ids_for_hashes<C: ConnectionTrait>(
    db: &C,
    query: &crate::sql::Query,
    hashes: &[String],
    extra_query_values: impl IntoIterator<Item = Value>,
) -> Result<Vec<DerivationId>, DbErr> {
    if hashes.is_empty() {
        return Ok(Vec::new());
    }

    let rows = db
        .query_all_raw(
            query.bind(std::iter::once(hashes.to_vec().into()).chain(extra_query_values)),
        )
        .await?;

    Ok(rows
        .iter()
        .filter_map(|r| r.try_get::<uuid::Uuid>("", "derivation").ok())
        .map(DerivationId::new)
        .collect())
}

crate::sql_fn! {
    /// Reserved `build-request` tasks are always signable, no matter how the project sets its cache
    /// subscription.
    /// Always substitute those outputs on the submitting client.
    PRIVATE_OUTPUT_HASHES = || format!(
        "SELECT h.hash FROM (SELECT DISTINCT unnest($1::text[]) AS hash) h \
         WHERE EXISTS (SELECT 1 FROM derivation_output o \
             JOIN build_job b ON b.derivation = o.derivation WHERE o.hash = h.hash) \
         AND {unsigned}",
        unsigned = sql_condition_for_hash_without_signing_build_job("h.hash"),
    ),
        params = [CachedPathHashes(64)];
}

pub fn sql_condition_for_output_that_must_not_be_signed(output: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM build_job b WHERE b.derivation = {output}.derivation) AND {unsigned}",
        unsigned = sql_condition_for_hash_without_signing_build_job(&format!("{output}.hash")),
    )
}

fn sql_condition_for_hash_without_signing_build_job(hash: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM derivation_output s \
             JOIN build_job b ON b.derivation = s.derivation \
             JOIN evaluation e ON e.id = b.evaluation \
             JOIN task t ON t.id = e.task \
             WHERE s.hash = {hash} AND (t.name = 'build-request' OR (t.sign_outputs AND t.project IN (SELECT pc.project \
                 FROM project_cache pc WHERE {signing}))))",
        signing = crate::store_path_content_variant_trust::signing_subscription("pc"),
    )
}

pub async fn private_output_hashes<C: ConnectionTrait>(
    db: &C,
    hashes: &[String],
) -> Result<HashSet<String>, DbErr> {
    if hashes.is_empty() {
        return Ok(HashSet::new());
    }

    let rows = db
        .query_all_raw(PRIVATE_OUTPUT_HASHES.bind([hashes.to_vec().into()]))
        .await?;

    Ok(rows
        .iter()
        .filter_map(|r| r.try_get::<String>("", "hash").ok())
        .collect())
}

crate::sql! {
    DERIVATIONS_WITH_HASHES = "SELECT d.id FROM derivation d WHERE d.hash = ANY($1)",
        params = [DerivationHashes(64)];
}

pub async fn derivations_with_hashes<C: ConnectionTrait>(
    db: &C,
    hashes: &[String],
) -> Result<Vec<DerivationId>, DbErr> {
    if hashes.is_empty() {
        return Ok(Vec::new());
    }

    let rows = db
        .query_all_raw(DERIVATIONS_WITH_HASHES.bind([hashes.to_vec().into()]))
        .await?;

    Ok(rows
        .iter()
        .filter_map(|r| r.try_get::<uuid::Uuid>("", "id").ok())
        .map(DerivationId::new)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::shape::shape;
    use gradient_types::ids::{CacheId, EvaluationId};

    const BUILT: &str = "1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c";
    const ALSO_REQUESTED: &str = "3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e";
    const NEVER_BUILT: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";
    const UNKNOWN: &str = "7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b";
    const SHARED: &str = "8c8c8c8c8c8c8c8c8c8c8c8c8c8c8c8c";
    const SIGNED: &str = "9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d";

    #[tokio::test]
    async fn only_hashes_built_by_jobs_and_never_by_a_build_request_or_signing_project_are_private()
    {
        let project = EvaluationId::now_v7();
        let request = EvaluationId::now_v7();
        let signing = EvaluationId::now_v7();
        let db = shape()
            .evaluation(project)
            .derivation("b5c0yypb27mfgrhnbhwfq75n9mpmn5ir-built.drv")
            .output(BUILT)
            .job()
            .derivation("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-requested.drv")
            .output(ALSO_REQUESTED)
            .job()
            .derivation("0123456789abcdfghijklmnpqrsvwxyz-never.drv")
            .output(NEVER_BUILT)
            .derivation("1111111111111111111111111111111s-shared-built.drv")
            .output(SHARED)
            .job()
            .derivation("0c7kxbq0fdq6pnxpzhg5yvbbrylx4v3f-shared-unbuilt.drv")
            .output(SHARED)
            .derivation("3333333333333333333333333333333s-signed.drv")
            .output(SIGNED)
            .job()
            .evaluation(request)
            .derivation("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-requested.drv")
            .job()
            .evaluation(signing)
            .into_cache(CacheId::now_v7())
            .derivation("3333333333333333333333333333333s-signed.drv")
            .job()
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE task SET name = 'build-request' \
             WHERE id = (SELECT task FROM evaluation WHERE id = '{request}')"
        ))
        .await;
        let hashes = [
            BUILT,
            BUILT,
            ALSO_REQUESTED,
            NEVER_BUILT,
            SHARED,
            SIGNED,
            UNKNOWN,
        ]
        .map(String::from);

        let private = private_output_hashes(&db.connection(), &hashes)
            .await
            .expect("private hashes");

        assert_eq!(
            private,
            HashSet::from([BUILT.to_owned(), SHARED.to_owned()])
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn outputs_of_a_task_with_sign_outputs_off_stay_private_unless_a_signing_task_built_them()
    {
        let untrusted = EvaluationId::now_v7();
        let trusted = EvaluationId::now_v7();
        let db = shape()
            .evaluation(untrusted)
            .into_cache(CacheId::now_v7())
            .derivation("b5c0yypb27mfgrhnbhwfq75n9mpmn5ir-untrusted.drv")
            .output(BUILT)
            .job()
            .derivation("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-shared.drv")
            .output(SHARED)
            .job()
            .evaluation(trusted)
            .into_cache(CacheId::now_v7())
            .derivation("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-shared.drv")
            .job()
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE task SET sign_outputs = false \
             WHERE id = (SELECT task FROM evaluation WHERE id = '{untrusted}')"
        ))
        .await;
        let hashes = [BUILT, SHARED].map(String::from);

        let private = private_output_hashes(&db.connection(), &hashes)
            .await
            .expect("private hashes");

        assert_eq!(private, HashSet::from([BUILT.to_owned()]));
        db.finish().await;
    }
}
