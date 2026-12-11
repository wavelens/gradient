/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::ids::DerivationId;
use sea_orm::{ConnectionTrait, DbErr, QueryResult};
use uuid::Uuid;

pub const MAX_ROWS_PER_BATCH: i64 = 16_384;

crate::sql! {
    DERIVATION_DEPENDENCY_CLOSURE_SQL = r#"
WITH RECURSIVE drv_closure(build, derivation, hash, name) AS (
    SELECT e.derivation, d.id, d.hash, d.name || '.drv'
    FROM derivation_dependency e
    JOIN derivation d ON d.id = e.dependency
    WHERE e.derivation = ANY($1::uuid[]) AND e.kind IN (0, 2)
  UNION
    SELECT c.build, s.id, s.hash, s.name
    FROM drv_closure c,
    LATERAL (SELECT d.id, d.hash, d.name || '.drv' AS name
             FROM derivation_dependency e
             JOIN derivation d ON d.id = e.dependency
             WHERE e.derivation = c.derivation AND e.kind IN (0, 2) OFFSET 0) s
)
SELECT build, derivation, hash, name FROM drv_closure LIMIT $2
"#,
        params = [DerivationIds(64), Int(8_192)],
        tier = Walk;

    INPUT_CLOSURE_STORE_PATHS_SQL = r#"
WITH RECURSIVE path_closure(build, hash, name) AS (
    SELECT e.derivation, o.hash, o.package
    FROM derivation_dependency e
    JOIN derivation_output o ON o.derivation = e.dependency
        AND (e.dependency_outputs IS NULL OR o.name = ANY(e.dependency_outputs))
    WHERE e.derivation = ANY($1::uuid[]) AND e.kind IN (0, 2) AND o.hash IS NOT NULL AND o.package IS NOT NULL
  UNION
    SELECT s.derivation, s.hash, substr(regexp_replace(s.store_path, '^.*/', ''), 34)
    FROM derivation_input_source s
    WHERE s.derivation = ANY($1::uuid[])
  UNION
    SELECT m.build, s.hash, substr(regexp_replace(s.store_path, '^.*/', ''), 34)
    FROM unnest($2::uuid[], $3::uuid[]) AS m(build, derivation)
    CROSS JOIN LATERAL (SELECT s.hash, s.store_path FROM derivation_input_source s WHERE s.derivation = m.derivation OFFSET 0) s
  UNION
    SELECT p.build, left(r.entry, 32), substr(r.entry, 34)
    FROM path_closure p
    CROSS JOIN LATERAL (SELECT cp."references" AS refs FROM cached_path cp WHERE cp.hash = p.hash OFFSET 0) c
    CROSS JOIN LATERAL regexp_split_to_table(c.refs, ' ') AS r(entry)
    WHERE r.entry <> ''
)
SELECT build, hash, name FROM path_closure LIMIT $4
"#,
        params = [DerivationIds(64), DerivationIds(64), DerivationIds(64), Int(16_384)],
        tier = Walk;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureQueryRow {
    pub build: DerivationId,
    pub hash: String,
    pub name: String,
    pub derivation: Option<DerivationId>,
}

pub async fn load_input_closure_paths(
    db: &impl ConnectionTrait,
    builds: &[DerivationId],
) -> Result<Vec<ClosureQueryRow>, DbErr> {
    if builds.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<Uuid> = builds.iter().map(|build| build.into_inner()).collect();
    let mut rows = db
        .query_all_raw(
            DERIVATION_DEPENDENCY_CLOSURE_SQL
                .bind([ids.clone().into(), (MAX_ROWS_PER_BATCH / 2).into()]),
        )
        .await?
        .iter()
        .map(|row| closure_row(row, true))
        .collect::<Result<Vec<_>, _>>()?;

    let remaining = MAX_ROWS_PER_BATCH - rows.len() as i64;
    if remaining <= 0 {
        return Ok(rows);
    }

    let (drv_builds, drv_derivations) = split_build_and_derivation_ids(&rows);
    let paths = db
        .query_all_raw(INPUT_CLOSURE_STORE_PATHS_SQL.bind([
            ids.into(),
            drv_builds.into(),
            drv_derivations.into(),
            remaining.into(),
        ]))
        .await?;
    for row in &paths {
        rows.push(closure_row(row, false)?);
    }
    Ok(rows)
}

fn split_build_and_derivation_ids(rows: &[ClosureQueryRow]) -> (Vec<Uuid>, Vec<Uuid>) {
    rows.iter()
        .filter_map(|row| Some((row.build.into_inner(), row.derivation?.into_inner())))
        .unzip()
}

fn closure_row(row: &QueryResult, with_derivation: bool) -> Result<ClosureQueryRow, DbErr> {
    let derivation = if with_derivation {
        row.try_get::<Option<Uuid>>("", "derivation")?
            .map(DerivationId::new)
    } else {
        None
    };
    Ok(ClosureQueryRow {
        build: DerivationId::new(row.try_get("", "build")?),
        hash: row.try_get("", "hash")?,
        name: row.try_get("", "name")?,
        derivation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::shape::shape;
    use sea_orm::TransactionTrait;
    use std::collections::BTreeSet;

    fn hashes_of(rows: &[ClosureQueryRow], build: DerivationId) -> BTreeSet<String> {
        rows.iter()
            .filter(|row| row.build == build)
            .map(|row| row.hash.clone())
            .collect()
    }

    fn drv(hash_char: char, name: &str) -> String {
        format!("/nix/store/{}-{name}.drv", hash_char.to_string().repeat(32))
    }

    fn hash(c: char) -> String {
        c.to_string().repeat(32)
    }

    #[tokio::test]
    async fn a_5_level_input_closure_is_returned_by_one_call() {
        let (a, b) = (drv('a', "a"), drv('b', "b"));
        let source = format!("/nix/store/{}-src", hash('s'));
        let db = shape()
            .derivation(&b)
            .output(&hash('B'))
            .cached_path(&hash('B'), "b")
            .references(&[(&hash('C'), "c")])
            .cached_path(&hash('C'), "c")
            .references(&[(&hash('D'), "d")])
            .cached_path(&hash('D'), "d")
            .references(&[(&hash('X'), "x")])
            .cached_path(&hash('X'), "x")
            .references(&[(&hash('s'), "src")])
            .derivation(&a)
            .depends_on(&b)
            .input_source(&source)
            .into_database()
            .await;
        let a_id = db.id_of(&a).await;
        let txn = db.connection().begin().await.unwrap();

        let rows = load_input_closure_paths(&txn, &[a_id]).await.unwrap();

        let expected = [
            (hash('b'), "b.drv"),
            (hash('B'), "b"),
            (hash('C'), "c"),
            (hash('D'), "d"),
            (hash('X'), "x"),
            (hash('s'), "src"),
        ]
        .map(|(hash, name)| (hash, name.to_owned()));
        let found: BTreeSet<(String, String)> = rows
            .iter()
            .filter(|row| row.build == a_id)
            .map(|row| (row.hash.clone(), row.name.clone()))
            .collect();
        assert_eq!(found, BTreeSet::from(expected));
        db.finish().await;
    }

    #[tokio::test]
    async fn a_drv_closure_beyond_its_half_of_the_budget_still_leaves_room_for_direct_outputs() {
        let (a, b) = (drv('a', "a"), drv('b', "b"));
        let leaves: Vec<String> = (0..17_000)
            .map(|i| format!("/nix/store/{i:0>32}-leaf{i}.drv"))
            .collect();
        let mut fixture = shape().derivation(&b).output(&hash('B'));
        for leaf in &leaves {
            fixture = fixture.derivation(leaf);
        }
        fixture = fixture.derivation(&a).depends_on(&b);
        for leaf in &leaves {
            fixture = fixture.depends_on(leaf);
        }
        let db = fixture.into_database().await;
        let a_id = db.id_of(&a).await;
        let txn = db.connection().begin().await.unwrap();

        let rows = load_input_closure_paths(&txn, &[a_id]).await.unwrap();

        assert_eq!(
            rows.iter().filter(|row| row.derivation.is_some()).count() as i64,
            MAX_ROWS_PER_BATCH / 2
        );
        assert!(hashes_of(&rows, a_id).contains(&hash('B')));
        db.finish().await;
    }

    #[tokio::test]
    async fn an_output_without_a_package_does_not_fail_the_closure() {
        let (a, b) = (drv('a', "a"), drv('b', "b"));
        let db = shape()
            .derivation(&b)
            .output(&hash('B'))
            .derivation(&a)
            .depends_on(&b)
            .into_database()
            .await;
        let a_id = db.id_of(&a).await;
        let txn = db.connection().begin().await.unwrap();
        txn.execute_unprepared("UPDATE derivation_output SET package = NULL")
            .await
            .unwrap();

        let rows = load_input_closure_paths(&txn, &[a_id]).await.unwrap();

        assert_eq!(hashes_of(&rows, a_id), BTreeSet::from([hash('b')]));
        db.finish().await;
    }

    fn plan_nodes(node: &serde_json::Value) -> Vec<&serde_json::Value> {
        let mut nodes = vec![node];
        for child in node["Plans"].as_array().into_iter().flatten() {
            nodes.extend(plan_nodes(child));
        }
        nodes
    }

    #[tokio::test]
    async fn the_drv_closure_walk_looks_up_edges_per_derivation_without_statistics() {
        let chain: Vec<String> = (0..1_500)
            .map(|i| format!("/nix/store/{i:0>32}-pkg{i}.drv"))
            .collect();
        let mut fixture = shape();
        for (at, path) in chain.iter().enumerate() {
            fixture = fixture.derivation(path);
            for back in 1..=3 {
                if let Some(dependency) = at.checked_sub(back).map(|i| &chain[i]) {
                    fixture = fixture.depends_on(dependency);
                }
            }
        }
        let db = fixture.into_database().await;
        let root = db.id_of(chain.last().unwrap()).await.into_inner();
        let txn = db.connection().begin().await.unwrap();
        txn.execute_unprepared("SET LOCAL plan_cache_mode = force_generic_plan")
            .await
            .unwrap();

        let plan: serde_json::Value = txn
            .query_one_raw(DERIVATION_DEPENDENCY_CLOSURE_SQL.bind_built(
                format!(
                    "EXPLAIN (FORMAT JSON) {}",
                    DERIVATION_DEPENDENCY_CLOSURE_SQL.text()
                ),
                [vec![root].into(), (MAX_ROWS_PER_BATCH / 2).into()],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "QUERY PLAN")
            .unwrap();
        txn.rollback().await.unwrap();

        let nodes = plan_nodes(&plan[0]["Plan"]);
        let recursive_union = nodes
            .iter()
            .find(|node| node["Node Type"] == "Recursive Union")
            .unwrap_or_else(|| panic!("{plan}"));
        let edge_reads: Vec<_> = plan_nodes(&recursive_union["Plans"][1])
            .into_iter()
            .filter(|node| node["Relation Name"] == "derivation_dependency")
            .collect();
        assert!(!edge_reads.is_empty(), "{plan}");
        assert!(
            edge_reads
                .iter()
                .all(|node| node["Node Type"] != "Seq Scan"),
            "{plan}"
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn the_closure_of_a_batch_stops_at_the_row_limit_and_starts_with_direct_inputs() {
        let (a, b) = (drv('a', "a"), drv('b', "b"));
        let many: Vec<(String, String)> = (0..20_000)
            .map(|i| (format!("{i:0>32}"), format!("p{i}")))
            .collect();
        let references: Vec<(&str, &str)> =
            many.iter().map(|(h, n)| (h.as_str(), n.as_str())).collect();
        let db = shape()
            .derivation(&b)
            .output(&hash('B'))
            .cached_path(&hash('B'), "b")
            .references(&references)
            .derivation(&a)
            .depends_on(&b)
            .into_database()
            .await;
        let a_id = db.id_of(&a).await;
        let txn = db.connection().begin().await.unwrap();

        let rows = load_input_closure_paths(&txn, &[a_id]).await.unwrap();

        assert_eq!(rows.len() as i64, MAX_ROWS_PER_BATCH);
        assert!(rows.iter().any(|row| row.hash == hash('B')));
        db.finish().await;
    }
}
