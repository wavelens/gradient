/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! No edge may join twins producing the same output paths, and no edge may close a cycle with a
//! direct edge back. Real Nix references can form neither, and either edge would make two closures
//! wait on each other, so no build of them could ever become fetchable.
//!
//! Edges to a twin without recorded inputs do not appear while recorded inputs exist on the other
//! twin. Only derivations with recorded inputs can build. Edges to an unrecorded twin make the
//! referrer incomplete forever. The repair pass can move such existing edges to the twin with
//! recorded inputs.

use gradient_entity::build::BuildStatus;
use gradient_types::ids::{DerivationId, EvaluationId};
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait, Value};
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::HasOpenTransaction;
use crate::graph::can_start::ids;
use crate::status::TransitionChange;

/// A bare `NOT EXISTS` becomes an anti join, which the overestimated `&&` matches turn into a scan
/// of every edge. The scalar subquery stays one index probe per candidate pair.
fn no_edge_back(referrer: &str, producer: &str) -> String {
    format!(
        "(SELECT NOT EXISTS (SELECT 1 FROM derivation_dependency back \
         WHERE back.derivation = {producer} AND back.dependency = {referrer}))"
    )
}

fn twin_derivation_id_subquery(producer: &str) -> String {
    format!(
        "(SELECT twin.id FROM derivation_output own_output \
          JOIN derivation_output twin_output \
            ON twin_output.hash = own_output.hash \
           AND twin_output.derivation <> own_output.derivation \
          JOIN derivation twin ON twin.id = twin_output.derivation AND twin.inputs_recorded \
          LEFT JOIN derivation_build twin_build ON twin_build.derivation = twin.id \
          WHERE own_output.derivation = {producer} \
            AND NOT EXISTS (SELECT 1 FROM derivation_output uncovered \
                            WHERE uncovered.derivation = {producer} \
                              AND NOT EXISTS (SELECT 1 FROM derivation_output covering \
                                              WHERE covering.derivation = twin.id \
                                                AND covering.hash = uncovered.hash)) \
          ORDER BY coalesce(twin_build.status IN ({failed}), false), twin.id \
          LIMIT 1)",
        failed = crate::sql::status::build_in(&BuildStatus::TERMINAL_FAILURE),
    )
}

fn producer_inputs_recorded_condition(producer: &str) -> String {
    format!(
        "(SELECT CASE WHEN produced_by.inputs_recorded THEN true \
         ELSE {twin} IS NULL END \
         FROM derivation produced_by WHERE produced_by.id = {producer})",
        twin = twin_derivation_id_subquery("produced_by.id"),
    )
}

static INSERT_RUNTIME_DEPENDENCIES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        r#"
WITH allowed AS (
    SELECT DISTINCT d.derivation, d.dependency
    FROM unnest($1::uuid[], $2::uuid[]) AS d(derivation, dependency)
    WHERE d.dependency <> d.derivation
      AND NOT EXISTS (SELECT 1 FROM derivation_output own
                      JOIN derivation_output twin ON twin.hash = own.hash
                      WHERE own.derivation = d.derivation AND twin.derivation = d.dependency)
      AND {no_cycle}
      AND {recorded_or_no_recorded_twin}
)
INSERT INTO derivation_dependency (derivation, dependency, kind)
SELECT a.derivation, a.dependency, 1 FROM allowed a
WHERE NOT (a.derivation > a.dependency
           AND EXISTS (SELECT 1 FROM allowed b
                       WHERE b.derivation = a.dependency AND b.dependency = a.derivation))
ON CONFLICT (derivation, dependency) DO UPDATE SET kind = 2 WHERE derivation_dependency.kind = 0
"#,
        no_cycle = no_edge_back("d.derivation", "d.dependency"),
        recorded_or_no_recorded_twin = producer_inputs_recorded_condition("d.dependency"),
    )
});

static ADOPT_REFERENCED_OUTPUTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        r#"
INSERT INTO derivation_dependency (derivation, dependency, kind)
SELECT a.referrer, a.producer, 1
FROM (
    SELECT r.derivation AS referrer, o.derivation AS producer
    FROM derivation_output o
    CROSS JOIN LATERAL (SELECT array_agg(tw.derivation) AS twins
                        FROM derivation_output tw WHERE tw.hash = o.hash) tw
    CROSS JOIN LATERAL (VALUES (ARRAY[o.hash || '-' || o.package, '/nix/store/' || o.hash || '-' || o.package])) AS t(tokens)
    JOIN LATERAL (
        SELECT cp.hash FROM cached_path cp WHERE string_to_array(cp."references", ' ') && t.tokens
        UNION
        SELECT ro.hash FROM derivation_output ro WHERE string_to_array(ro.references_list, ' ') && t.tokens
    ) h ON true
    JOIN LATERAL (
        SELECT p.derivation FROM derivation_output p
        WHERE p.hash = h.hash AND p.derivation <> ALL(tw.twins)
        OFFSET 0) r ON true
    WHERE o.derivation = ANY($1::uuid[])
    UNION
    SELECT o.derivation, p.derivation
    FROM derivation_output o
    JOIN cached_path cp ON cp.hash = o.hash
    CROSS JOIN LATERAL (SELECT array_agg(tw.derivation) AS twins
                        FROM derivation_output tw WHERE tw.hash = o.hash) tw
    CROSS JOIN LATERAL unnest(string_to_array(cp."references", ' ')) AS t(token)
    JOIN derivation_output p
      ON p.hash = split_part(regexp_replace(t.token, '^/nix/store/', ''), '-', 1)
     AND p.derivation <> ALL(tw.twins)
    WHERE o.derivation = ANY($1::uuid[])
) a
WHERE (SELECT NOT EXISTS (SELECT 1 FROM derivation_dependency known
                          WHERE known.derivation = a.referrer AND known.dependency = a.producer
                            AND known.kind <> 0)
              AND {no_cycle}
              AND {recorded_or_no_recorded_twin})
ON CONFLICT (derivation, dependency) DO UPDATE SET kind = 2 WHERE derivation_dependency.kind = 0
RETURNING derivation
"#,
        no_cycle = no_edge_back("a.referrer", "a.producer"),
        recorded_or_no_recorded_twin = producer_inputs_recorded_condition("a.producer"),
    )
});

crate::sql! {
    PRODUCERS_BY_HASH =
        "SELECT o.hash, o.derivation FROM derivation_output o WHERE o.hash = ANY($1::text[])",
        params = [CachedPathHashes(64)];
}

crate::sql_lazy! {
    INSERT_RUNTIME_DEPENDENCIES = || INSERT_RUNTIME_DEPENDENCIES_SQL.as_str(),
        params = [DerivationIds(64), DerivationIds(64)];

    ADOPT_REFERENCED_OUTPUTS = || ADOPT_REFERENCED_OUTPUTS_SQL.as_str(),
        params = [DerivationIds(64)],
        tier = Bulk;
}

pub fn hash_of_token(token: &str) -> Option<String> {
    let path = gradient_types::StorePath::parse_stored(token).ok()?;
    gradient_util::nix_hash::is_nix32_hash(path.hash()).then(|| path.hash().to_owned())
}

pub async fn producers_of_tokens<C: ConnectionTrait>(
    db: &C,
    tokens: &[String],
) -> Result<Vec<DerivationId>, DbErr> {
    let hashes: Vec<String> = tokens.iter().filter_map(|t| hash_of_token(t)).collect();

    crate::graph::reachability::producers_of_hashes(db, &hashes).await
}

pub async fn derivations_for_output_hashes<C: ConnectionTrait>(
    db: &C,
    hashes: Vec<String>,
) -> Result<HashMap<String, Vec<DerivationId>>, DbErr> {
    let mut producers_by_hash: HashMap<String, Vec<DerivationId>> = HashMap::new();
    if hashes.is_empty() {
        return Ok(producers_by_hash);
    }

    for row in db
        .query_all_raw(PRODUCERS_BY_HASH.bind([hashes.into()]))
        .await?
    {
        let hash: String = row.try_get("", "hash")?;
        let producer: uuid::Uuid = row.try_get("", "derivation")?;
        producers_by_hash
            .entry(hash)
            .or_default()
            .push(DerivationId::new(producer));
    }

    Ok(producers_by_hash)
}

pub async fn insert_runtime_dependencies_from_references<C: ConnectionTrait>(
    db: &C,
    references_by_referrer: &[(DerivationId, Vec<String>)],
) -> Result<u64, DbErr> {
    let mut hashes: Vec<String> = references_by_referrer
        .iter()
        .flat_map(|(_, tokens)| tokens.iter().filter_map(|t| hash_of_token(t)))
        .collect();
    hashes.sort_unstable();
    hashes.dedup();
    if hashes.is_empty() {
        return Ok(0);
    }

    let producers_by_hash = derivations_for_output_hashes(db, hashes).await?;
    let pairs: Vec<(DerivationId, DerivationId)> = references_by_referrer
        .iter()
        .flat_map(|(referrer, tokens)| {
            tokens
                .iter()
                .filter_map(|t| hash_of_token(t))
                .filter_map(|hash| producers_by_hash.get(&hash))
                .flatten()
                .map(|producer| (*referrer, *producer))
                .collect::<Vec<_>>()
        })
        .collect();

    insert_referrer_and_producer_pairs(db, &pairs).await
}

pub async fn insert_runtime_dependencies<C: ConnectionTrait>(
    db: &C,
    referrers: &[DerivationId],
    producers: &[DerivationId],
) -> Result<u64, DbErr> {
    let pairs: Vec<(DerivationId, DerivationId)> = referrers
        .iter()
        .flat_map(|referrer| producers.iter().map(move |producer| (*referrer, *producer)))
        .collect();

    insert_referrer_and_producer_pairs(db, &pairs).await
}

pub async fn insert_referrer_and_producer_pairs<C: ConnectionTrait>(
    db: &C,
    referrer_and_producer_pairs: &[(DerivationId, DerivationId)],
) -> Result<u64, DbErr> {
    if referrer_and_producer_pairs.is_empty() {
        return Ok(0);
    }
    let (referrers, producers): (Vec<DerivationId>, Vec<DerivationId>) =
        referrer_and_producer_pairs.iter().copied().unzip();

    Ok(db
        .execute_raw(INSERT_RUNTIME_DEPENDENCIES.bind([ids(&referrers), ids(&producers)]))
        .await?
        .rows_affected())
}

pub async fn adopt_referenced_outputs<C: ConnectionTrait>(
    db: &C,
    walked: &[DerivationId],
) -> Result<Vec<DerivationId>, DbErr> {
    if walked.is_empty() {
        return Ok(Vec::new());
    }

    let mut wanted_by: Vec<DerivationId> = db
        .query_all_raw(ADOPT_REFERENCED_OUTPUTS.bind([ids(walked)]))
        .await?
        .iter()
        .filter_map(|r| r.try_get::<uuid::Uuid>("", "derivation").ok())
        .map(DerivationId::new)
        .collect();
    wanted_by.sort_unstable();
    wanted_by.dedup();

    Ok(wanted_by)
}

crate::sql_fn! {
    UNRECORDED_DEP_TWIN_QUERY = || format!(
        r#"
WITH unrecorded AS MATERIALIZED (
    SELECT DISTINCT e.dependency AS derivation
    FROM build_job bj
    JOIN derivation_build referrer
      ON referrer.derivation = bj.derivation AND {open} AND referrer.missing_runtime_deps > 0
    JOIN derivation_dependency e ON e.derivation = referrer.derivation AND e.kind = 1
    WHERE bj.evaluation = $1
      AND (SELECT NOT d.inputs_recorded FROM derivation d WHERE d.id = e.dependency)
      AND (SELECT NOT db.fetchable FROM derivation_build db WHERE db.derivation = e.dependency)
), moved AS MATERIALIZED (
    SELECT u.derivation AS unrecorded, {twin} AS twin FROM unrecorded u
)
SELECT e.derivation AS referrer, m.unrecorded, m.twin
FROM moved m
JOIN derivation_dependency e ON e.dependency = m.unrecorded AND e.kind = 1
WHERE m.twin IS NOT NULL
ORDER BY e.derivation, m.unrecorded
"#,
        twin = twin_derivation_id_subquery("u.derivation"),
        open = super::predicates::open_predicate("referrer"),
    ),
        params = [EvaluationId],
        tier = Walk;
}

crate::sql! {
    DELETE_RUNTIME_EDGES_TO_UNRECORDED_DERIVATIONS = r#"
DELETE FROM derivation_dependency e
USING unnest($1::uuid[], $2::uuid[], $3::uuid[]) AS m(referrer, unrecorded, twin)
WHERE e.derivation = m.referrer AND e.dependency = m.unrecorded AND e.kind = 1
  AND EXISTS (SELECT 1 FROM derivation_dependency kept
              WHERE kept.derivation = m.referrer AND kept.dependency = m.twin
                AND kept.kind IN (1, 2))
"#,
        params = [DerivationIds(64), DerivationIds(64), DerivationIds(64)];
}

#[derive(Debug, Default)]
pub struct RuntimeEdgeRepairChanges {
    pub dependencies_moved: u64,
    pub changes: Vec<TransitionChange>,
    pub complete: Vec<DerivationId>,
}

pub async fn move_runtime_deps_to_recorded_twin<C>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<RuntimeEdgeRepairChanges, DbErr>
where
    C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction> + HasOpenTransaction,
{
    let txn = crate::graph::walks::reuse_or_begin_transaction(db).await?;
    let rows = txn
        .query_all_raw(UNRECORDED_DEP_TWIN_QUERY.bind([Value::Uuid(Some(evaluation.into_inner()))]))
        .await?;
    let mut referrers = Vec::with_capacity(rows.len());
    let mut unrecorded = Vec::with_capacity(rows.len());
    let mut twins = Vec::with_capacity(rows.len());
    for row in &rows {
        referrers.push(DerivationId::new(row.try_get("", "referrer")?));
        unrecorded.push(DerivationId::new(row.try_get("", "unrecorded")?));
        twins.push(DerivationId::new(row.try_get("", "twin")?));
    }
    if referrers.is_empty() {
        txn.commit().await?;
        return Ok(RuntimeEdgeRepairChanges::default());
    }

    let pairs: Vec<(DerivationId, DerivationId)> = referrers
        .iter()
        .copied()
        .zip(twins.iter().copied())
        .collect();
    insert_referrer_and_producer_pairs(&*txn, &pairs).await?;
    let dependencies_moved = txn
        .execute_raw(DELETE_RUNTIME_EDGES_TO_UNRECORDED_DERIVATIONS.bind([
            ids(&referrers),
            ids(&unrecorded),
            ids(&twins),
        ]))
        .await?
        .rows_affected();

    let mut need_roots: Vec<DerivationId> = unrecorded.iter().chain(&twins).copied().collect();
    need_roots.sort_unstable();
    need_roots.dedup();
    let mut changes = crate::graph::can_start::update_and_settle_need(&*txn, &need_roots)
        .await?
        .changes;
    referrers.sort_unstable();
    referrers.dedup();
    let seed_lock = crate::graph::can_start::lock_seed_shared_builds(&txn, &referrers).await?;
    let seeded = crate::graph::runtime_can_start::seed_runtime_deps(&seed_lock, &[]).await?;
    if !seeded.incomplete.is_empty() {
        let lock = crate::graph::can_start::lock_shared_builds(&txn, &seeded.incomplete).await?;
        changes.extend(crate::graph::can_start::lost_fetchability(&lock).await?);
    }
    txn.commit().await?;

    Ok(RuntimeEdgeRepairChanges {
        dependencies_moved,
        changes,
        complete: seeded.complete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::{empty_db, mock_db};
    use sea_orm::Value;

    fn drv_path(key: &str) -> String {
        format!("/nix/store/{}-runtime.drv", key.repeat(32))
    }

    #[tokio::test]
    async fn insert_runtime_dependencies_skips_self_twin_and_cycle_edges_and_upgrades_build_time_edge()
     {
        use gradient_entity::derivation_dependency::EdgeKind;

        let [build_input, producer, twin, parent, cyclic] = ["1", "2", "3", "4", "5"];
        let hash = |key: &str| key.repeat(32);
        let db = gradient_fixtures::shape::shape()
            .evaluation(gradient_types::EvaluationId::now_v7())
            .derivation(&drv_path(build_input))
            .output(&hash(build_input))
            .derivation(&drv_path(producer))
            .output(&hash(producer))
            .derivation(&drv_path(twin))
            .output(&hash(parent))
            .derivation(&drv_path(parent))
            .output(&hash(parent))
            .depends_on(&drv_path(build_input))
            .derivation(&drv_path(cyclic))
            .output(&hash(cyclic))
            .depends_on(&drv_path(parent))
            .into_database()
            .await;
        let mut ids = Vec::new();
        for key in [parent, producer, twin, cyclic, build_input] {
            ids.push(db.id_of(&drv_path(key)).await);
        }

        let written = insert_runtime_dependencies(&db.connection(), &ids[..1], &ids)
            .await
            .unwrap();
        let mut edges = Vec::new();
        for key in [parent, producer, twin, cyclic, build_input] {
            edges.push(
                db.edge(&drv_path(parent), &drv_path(key))
                    .await
                    .map(|edge| edge.kind),
            );
        }
        db.finish().await;

        assert_eq!(written, 2);
        assert_eq!(
            edges,
            [
                None,
                Some(EdgeKind::Runtime),
                None,
                None,
                Some(EdgeKind::Both)
            ]
        );
    }

    #[tokio::test]
    async fn runtime_edges_skip_an_unrecorded_twin_while_another_twin_has_recorded_inputs() {
        let [
            referrer,
            unrecorded,
            recorded,
            lone_unrecorded,
            partial,
            partial_twin,
        ] = ["a", "b", "c", "d", "f", "h"];
        let hash = |key: &str| key.repeat(32);
        let db = gradient_fixtures::shape::shape()
            .evaluation(gradient_types::EvaluationId::now_v7())
            .derivation(&drv_path(referrer))
            .output(&hash(referrer))
            .derivation(&drv_path(unrecorded))
            .output(&hash(unrecorded))
            .derivation(&drv_path(recorded))
            .inputs_recorded()
            .output(&hash(unrecorded))
            .derivation(&drv_path(lone_unrecorded))
            .output(&hash(lone_unrecorded))
            .derivation(&drv_path(partial))
            .output(&hash(partial))
            .named_output(&hash("g"), "dev")
            .derivation(&drv_path(partial_twin))
            .inputs_recorded()
            .output(&hash(partial))
            .into_database()
            .await;
        let mut producers = Vec::new();
        for key in [unrecorded, recorded, lone_unrecorded, partial] {
            producers.push(db.id_of(&drv_path(key)).await);
        }
        let referrer_id = db.id_of(&drv_path(referrer)).await;

        let written = insert_runtime_dependencies(&db.connection(), &[referrer_id], &producers)
            .await
            .unwrap();
        let mut edges = Vec::new();
        for key in [unrecorded, recorded, lone_unrecorded, partial] {
            edges.push(db.edge(&drv_path(referrer), &drv_path(key)).await.is_some());
        }
        db.finish().await;

        assert_eq!(written, 3);
        assert_eq!(edges, [false, true, true, true]);
    }

    #[tokio::test]
    async fn references_of_several_referrers_link_their_producers_and_keep_one_edge_of_a_mutual_pair()
     {
        let [first, second, producer] = ["6", "7", "8"];
        let hash = |key: &str| key.repeat(32);
        let token = |key: &str| format!("/nix/store/{}-runtime", hash(key));
        let db = gradient_fixtures::shape::shape()
            .evaluation(gradient_types::EvaluationId::now_v7())
            .derivation(&drv_path(first))
            .output(&hash(first))
            .derivation(&drv_path(second))
            .output(&hash(second))
            .derivation(&drv_path(producer))
            .output(&hash(producer))
            .into_database()
            .await;
        let (first_id, second_id) = (
            db.id_of(&drv_path(first)).await,
            db.id_of(&drv_path(second)).await,
        );

        let written = insert_runtime_dependencies_from_references(
            &db.connection(),
            &[
                (
                    first_id,
                    vec![token(second), token(producer), "not-a-path".to_owned()],
                ),
                (second_id, vec![token(first), token(second)]),
            ],
        )
        .await
        .unwrap();
        let first_to_producer = db.edge(&drv_path(first), &drv_path(producer)).await;
        let mutual = [
            db.edge(&drv_path(first), &drv_path(second)).await,
            db.edge(&drv_path(second), &drv_path(first)).await,
        ];
        db.finish().await;

        assert_eq!(written, 2);
        assert!(first_to_producer.is_some());
        assert_eq!(mutual.iter().filter(|edge| edge.is_some()).count(), 1);
    }

    #[tokio::test]
    async fn adopt_referenced_outputs_links_referrers_for_stored_or_recorded_reference_token_forms_skips_twins_and_creates_one_edge_for_two_named_producer_outputs()
     {
        use gradient_entity::derivation_dependency::EdgeKind;

        let [
            producer,
            stored_plain,
            stored_full,
            recorded_plain,
            recorded_full,
        ] = ["1", "2", "3", "4", "5"];
        let [twin, unrelated, walked, own_input] = ["6", "7", "8", "9"];
        let hash = |key: &str| key.repeat(32);
        let twin_side_hash = "a".repeat(32);
        let dev_hash = "b".repeat(32);
        let db = gradient_fixtures::shape::shape()
            .evaluation(gradient_types::EvaluationId::now_v7())
            .derivation(&drv_path(producer))
            .output(&hash(producer))
            .named_output(&dev_hash, "dev")
            .derivation(&drv_path(stored_plain))
            .output(&hash(stored_plain))
            .cached_path(&hash(stored_plain), "stored-plain")
            .derivation(&drv_path(stored_full))
            .output(&hash(stored_full))
            .cached_path(&hash(stored_full), "stored-full")
            .derivation(&drv_path(recorded_plain))
            .output(&hash(recorded_plain))
            .derivation(&drv_path(recorded_full))
            .output(&hash(recorded_full))
            .derivation(&drv_path(twin))
            .output(&hash(producer))
            .named_output(&twin_side_hash, "dev")
            .cached_path(&twin_side_hash, "twin-side")
            .derivation(&drv_path(unrelated))
            .output(&hash(unrelated))
            .cached_path(&hash(unrelated), "unrelated")
            .derivation(&drv_path(own_input))
            .output(&hash(own_input))
            .derivation(&drv_path(walked))
            .output(&hash(walked))
            .cached_path(&hash(walked), "walked")
            .into_database()
            .await;
        let token = async |name: &str| {
            let output = db.output_of(&drv_path(producer), name).await;
            format!(
                "{}-{}",
                output.hash.expect("a hash"),
                output.package.expect("a package")
            )
        };
        let (out, dev) = (token("out").await, token("dev").await);
        let cached = |hash: String, references: String| {
            format!("UPDATE cached_path SET \"references\" = '{references}' WHERE hash = '{hash}';")
        };
        let recorded = |hash: String, references: String| {
            format!(
                "UPDATE derivation_output SET references_list = '{references}' WHERE hash = '{hash}';"
            )
        };
        db.execute(
            &[
                cached(hash(stored_plain), format!("{out} /nix/store/{dev}")),
                cached(hash(stored_full), format!("/nix/store/{out}")),
                recorded(hash(recorded_plain), out.clone()),
                recorded(hash(recorded_full), format!("/nix/store/{out}")),
                cached(twin_side_hash.clone(), out.clone()),
                cached(hash(unrelated), format!("{}-elsewhere", hash("c"))),
                cached(
                    hash(walked),
                    format!("{}-walked {}-input", hash(walked), hash(own_input)),
                ),
            ]
            .concat(),
        )
        .await;
        let ids = [
            db.id_of(&drv_path(producer)).await,
            db.id_of(&drv_path(walked)).await,
        ];

        let adopted = adopt_referenced_outputs(&db.connection(), &ids)
            .await
            .unwrap();
        let mut edges = Vec::new();
        for (from, to) in [
            (stored_plain, producer),
            (stored_full, producer),
            (recorded_plain, producer),
            (recorded_full, producer),
            (twin, producer),
            (unrelated, producer),
            (walked, own_input),
            (walked, walked),
        ] {
            edges.push(
                db.edge(&drv_path(from), &drv_path(to))
                    .await
                    .map(|edge| edge.kind),
            );
        }
        let mut expected_adopted = Vec::new();
        for key in [
            stored_plain,
            stored_full,
            recorded_plain,
            recorded_full,
            walked,
        ] {
            expected_adopted.push(db.id_of(&drv_path(key)).await);
        }
        expected_adopted.sort_unstable();
        db.finish().await;

        assert_eq!(adopted, expected_adopted);
        let linked = Some(EdgeKind::Runtime);
        assert_eq!(
            edges,
            [linked, linked, linked, linked, None, None, linked, None]
        );
    }

    #[tokio::test]
    async fn adopt_referenced_outputs_keeps_runtime_edges_upgrades_buildtime_edges_and_skips_edges_back()
     {
        use gradient_entity::derivation_dependency::EdgeKind;

        let [
            cyclic,
            producer,
            runtime_known,
            both_known,
            buildtime_known,
            fresh,
        ] = ["1", "2", "3", "4", "5", "6"];
        let referrers = [cyclic, runtime_known, both_known, buildtime_known, fresh];
        let hash = |key: &str| key.repeat(32);
        let mut shape = gradient_fixtures::shape::shape()
            .evaluation(gradient_types::EvaluationId::now_v7())
            .derivation(&drv_path(cyclic))
            .output(&hash(cyclic))
            .cached_path(&hash(cyclic), "cyclic")
            .derivation(&drv_path(producer))
            .output(&hash(producer))
            .depends_on(&drv_path(cyclic));
        for key in [runtime_known, both_known, buildtime_known] {
            shape = shape
                .derivation(&drv_path(key))
                .output(&hash(key))
                .cached_path(&hash(key), "known")
                .depends_on(&drv_path(producer));
        }
        let db = shape
            .derivation(&drv_path(fresh))
            .output(&hash(fresh))
            .cached_path(&hash(fresh), "fresh")
            .into_database()
            .await;
        let output = db.output_of(&drv_path(producer), "out").await;
        let token = format!(
            "{}-{}",
            output.hash.expect("a hash"),
            output.package.expect("a package")
        );
        let producer_id = db.id_of(&drv_path(producer)).await;
        let mut statements: Vec<String> = referrers
            .iter()
            .map(|key| {
                format!(
                    "UPDATE cached_path SET \"references\" = '{token}' WHERE hash = '{}';",
                    hash(key)
                )
            })
            .collect();
        for (key, kind) in [
            (runtime_known, EdgeKind::Runtime),
            (both_known, EdgeKind::Both),
        ] {
            statements.push(format!(
                "UPDATE derivation_dependency SET kind = {} \
                 WHERE derivation = '{}' AND dependency = '{producer_id}';",
                kind as i16,
                db.id_of(&drv_path(key)).await
            ));
        }
        db.execute(&statements.concat()).await;

        let adopted = adopt_referenced_outputs(&db.connection(), &[producer_id])
            .await
            .unwrap();
        let mut edges = Vec::new();
        for key in referrers {
            edges.push(
                db.edge(&drv_path(key), &drv_path(producer))
                    .await
                    .map(|edge| edge.kind),
            );
        }
        let mut expected_adopted = vec![
            db.id_of(&drv_path(buildtime_known)).await,
            db.id_of(&drv_path(fresh)).await,
        ];
        expected_adopted.sort_unstable();
        db.finish().await;

        assert_eq!(adopted, expected_adopted);
        assert_eq!(
            edges,
            [
                None,
                Some(EdgeKind::Runtime),
                Some(EdgeKind::Both),
                Some(EdgeKind::Both),
                Some(EdgeKind::Runtime)
            ]
        );
    }

    #[tokio::test]
    async fn adopt_referenced_outputs_creates_one_edge_when_the_batch_holds_referrer_and_producer()
    {
        use gradient_entity::derivation_dependency::EdgeKind;

        let [producer, referrer] = ["1", "2"];
        let hash = |key: &str| key.repeat(32);
        let db = gradient_fixtures::shape::shape()
            .evaluation(gradient_types::EvaluationId::now_v7())
            .derivation(&drv_path(producer))
            .output(&hash(producer))
            .derivation(&drv_path(referrer))
            .output(&hash(referrer))
            .cached_path(&hash(referrer), "referrer")
            .into_database()
            .await;
        let output = db.output_of(&drv_path(producer), "out").await;
        let token = format!(
            "{}-{}",
            output.hash.expect("a hash"),
            output.package.expect("a package")
        );
        db.execute(&format!(
            "UPDATE cached_path SET \"references\" = '{token}' WHERE hash = '{}';",
            hash(referrer)
        ))
        .await;
        let producer_id = db.id_of(&drv_path(producer)).await;
        let referrer_id = db.id_of(&drv_path(referrer)).await;

        let adopted = adopt_referenced_outputs(&db.connection(), &[referrer_id, producer_id])
            .await
            .unwrap();
        let edges = [
            db.edge(&drv_path(referrer), &drv_path(producer))
                .await
                .map(|edge| edge.kind),
            db.edge(&drv_path(producer), &drv_path(referrer))
                .await
                .map(|edge| edge.kind),
        ];
        db.finish().await;

        assert_eq!(adopted, vec![referrer_id]);
        assert_eq!(edges, [Some(EdgeKind::Runtime), None]);
    }

    #[tokio::test]
    async fn adoption_reports_each_grown_parent_once() {
        use std::collections::BTreeMap;

        let parent = DerivationId::now_v7();
        let row = |id: DerivationId| {
            BTreeMap::from([("derivation".to_owned(), Value::from(id.into_inner()))])
        };
        let db = mock_db()
            .append_query_results([vec![row(parent), row(parent)]])
            .into_connection();

        let grown = adopt_referenced_outputs(&db, &[DerivationId::now_v7()])
            .await
            .unwrap();

        assert_eq!(grown, vec![parent]);
    }

    #[tokio::test]
    async fn adopting_nothing_touches_the_database() {
        let db = empty_db();

        assert!(adopt_referenced_outputs(&db, &[]).await.unwrap().is_empty());
        assert!(db.into_transaction_log().is_empty());
    }

    #[test]
    fn tokens_map_to_producers_through_the_output_hash() {
        assert_eq!(
            hash_of_token("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x"),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned())
        );
        assert_eq!(
            hash_of_token("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-y"),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned())
        );
        assert_eq!(hash_of_token("not-a-path"), None);
    }
}
