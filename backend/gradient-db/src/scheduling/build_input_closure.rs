/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet, VecDeque};

use gradient_entity::ids::DerivationId;
use gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words;
use sea_orm::{ConnectionTrait, DbErr};
use uuid::Uuid;

use crate::scheduling::dependency_graph::DependencyGraph;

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
WITH RECURSIVE input_path_closure(derivation, is_dependency_output, hash, name) AS (
    SELECT e.derivation, true, o.hash, o.package
    FROM derivation_dependency e
    JOIN derivation_output o ON o.derivation = e.dependency
        AND (e.dependency_outputs IS NULL OR o.name = ANY(e.dependency_outputs))
    WHERE e.derivation = ANY($1::uuid[]) AND e.kind IN (0, 2) AND o.hash IS NOT NULL AND o.package IS NOT NULL
  UNION
    SELECT m.derivation, false, s.hash, substr(regexp_replace(s.store_path, '^.*/', ''), 34)
    FROM unnest($2::uuid[]) AS m(derivation)
    CROSS JOIN LATERAL (SELECT s.hash, s.store_path FROM derivation_input_source s WHERE s.derivation = m.derivation OFFSET 0) s
),
path_closure(hash) AS (
    SELECT hash FROM input_path_closure
  UNION
    SELECT left(r.entry, 32)
    FROM path_closure p
    CROSS JOIN LATERAL (SELECT cp."references" AS refs FROM cached_path cp WHERE cp.hash = p.hash OFFSET 0) c
    CROSS JOIN LATERAL unnest(string_to_array(c.refs, ' ')) AS r(entry)
    WHERE r.entry <> ''
)
SELECT derivation, is_dependency_output, hash, name, NULL::text AS referrer_hash FROM input_path_closure
UNION ALL
SELECT NULL, NULL, left(r.entry, 32), substr(r.entry, 34), p.hash
FROM path_closure p
CROSS JOIN LATERAL (SELECT cp."references" AS refs FROM cached_path cp WHERE cp.hash = p.hash OFFSET 0) c
CROSS JOIN LATERAL unnest(string_to_array(c.refs, ' ')) AS r(entry)
WHERE r.entry <> ''
LIMIT $3
"#,
        params = [DerivationIds(64), DerivationIds(64), Int(16_384)],
        tier = Walk;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureQueryRow {
    pub build: DerivationId,
    pub hash: String,
    pub name: String,
    pub derivation: Option<DerivationId>,
    /// Probe words for the bloom filter, taken from the stored hash. Decode them once at
    /// construction. None can appear only for a hash that is not valid Nix base-32. Projects that
    /// use a mapper for store paths to rewrite hashes need to decode the mapped hash instead.
    pub bloom_probe_words: Option<[u64; 2]>,
}

struct DerivationStorePathRow {
    producer_derivation_id: DerivationId,
    is_dependency_output: bool,
    hash: String,
    name: String,
}

struct StorePathReferenceRow {
    referrer_hash: String,
    hash: String,
    name: String,
}

#[derive(Default)]
struct StorePathClosure {
    starting_store_paths: Vec<DerivationStorePathRow>,
    references: Vec<StorePathReferenceRow>,
}

#[derive(Default)]
struct ReferenceClosureIndex<'a> {
    node_id_by_store_path_hash: HashMap<&'a str, usize>,
    entry_id_by_path_hash_name: HashMap<(&'a str, &'a str), usize>,
    entry_hash_node_name: Vec<(usize, &'a str, &'a str)>,
    bloom_probe_words_by_entry: Vec<Option<[u64; 2]>>,
    referenced_entry_ids: Vec<Vec<usize>>,
    starting_entry_ids: Vec<usize>,
}

impl<'a> ReferenceClosureIndex<'a> {
    fn new(closure: &'a StorePathClosure) -> Self {
        let mut index = Self::default();
        for path in &closure.starting_store_paths {
            let entry = index.intern_store_path(&path.hash, &path.name);
            index.starting_entry_ids.push(entry);
        }
        for reference in &closure.references {
            let entry = index.intern_store_path(&reference.hash, &reference.name);
            let referrer = index.get_or_create_hash_node_id(&reference.referrer_hash);
            index.referenced_entry_ids[referrer].push(entry);
        }
        index
    }

    fn get_or_create_hash_node_id(&mut self, hash: &'a str) -> usize {
        *self
            .node_id_by_store_path_hash
            .entry(hash)
            .or_insert_with(|| {
                self.referenced_entry_ids.push(Vec::new());
                self.referenced_entry_ids.len() - 1
            })
    }

    fn intern_store_path(&mut self, hash: &'a str, name: &'a str) -> usize {
        let node = self.get_or_create_hash_node_id(hash);
        *self
            .entry_id_by_path_hash_name
            .entry((hash, name))
            .or_insert_with(|| {
                self.entry_hash_node_name.push((node, hash, name));
                self.bloom_probe_words_by_entry
                    .push(decode_store_path_hash_into_two_u64_words(hash));
                self.entry_hash_node_name.len() - 1
            })
    }

    fn reachable_entry_ids(
        &self,
        starting_entry_ids: impl IntoIterator<Item = usize>,
    ) -> Vec<usize> {
        let mut emitted = vec![false; self.entry_hash_node_name.len()];
        let mut expanded = vec![false; self.referenced_entry_ids.len()];
        let mut pending: VecDeque<usize> = starting_entry_ids.into_iter().collect();
        let mut reachable = Vec::new();
        while let Some(entry) = pending.pop_front() {
            if std::mem::replace(&mut emitted[entry], true) {
                continue;
            }
            reachable.push(entry);
            let node = self.entry_hash_node_name[entry].0;
            if !std::mem::replace(&mut expanded[node], true) {
                pending.extend(&self.referenced_entry_ids[node]);
            }
        }
        reachable
    }
}

pub async fn input_closure_rows_after_commit(
    db: &impl ConnectionTrait,
    graph: &DependencyGraph,
    builds: &[DerivationId],
) -> Result<Vec<ClosureQueryRow>, DbErr> {
    let mut rows = read_derivation_closure_rows_for_builds(db, graph, builds).await?;
    let lacking: HashSet<DerivationId> = rows.iter().filter_map(|row| row.derivation).collect();
    let path_rows = copy_input_store_paths_to_builds(db, builds, &rows, &lacking).await?;
    rows.extend(path_rows);
    Ok(rows)
}

pub async fn read_derivation_closure_rows_for_builds(
    db: &impl ConnectionTrait,
    graph: &DependencyGraph,
    builds: &[DerivationId],
) -> Result<Vec<ClosureQueryRow>, DbErr> {
    let builds = dedupe_derivation_ids(builds);
    if builds.is_empty() {
        return Ok(Vec::new());
    }
    let (mut rows, sql_builds) = split_closure_rows_and_sql_builds(graph, &builds);
    rows.extend(read_derivation_closure_rows(db, &sql_builds).await?);
    Ok(rows)
}

pub async fn copy_input_store_paths_to_builds(
    db: &impl ConnectionTrait,
    builds: &[DerivationId],
    drv_rows: &[ClosureQueryRow],
    lacking: &HashSet<DerivationId>,
) -> Result<Vec<ClosureQueryRow>, DbErr> {
    let builds = dedupe_derivation_ids(builds);
    if builds.is_empty() {
        return Ok(Vec::new());
    }
    let paths = query_input_store_paths(db, &builds, drv_rows, lacking).await?;
    Ok(copy_input_rows_to_builds(
        &builds, drv_rows, &paths, lacking,
    ))
}

fn dedupe_derivation_ids(builds: &[DerivationId]) -> Vec<DerivationId> {
    let mut seen = HashSet::new();
    builds.iter().copied().filter(|b| seen.insert(*b)).collect()
}

fn split_closure_rows_and_sql_builds(
    graph: &DependencyGraph,
    builds: &[DerivationId],
) -> (Vec<ClosureQueryRow>, Vec<DerivationId>) {
    let mut rows = Vec::new();
    let mut sql_builds = Vec::new();
    for &build in builds {
        match graph.reachable_build_derivations(build) {
            Some(derivations) => {
                rows.extend(derivations.into_iter().map(|derivation| ClosureQueryRow {
                    build,
                    hash: derivation.hash,
                    name: derivation.drv_name,
                    derivation: Some(derivation.id),
                    bloom_probe_words: derivation.bloom_probe_words,
                }));
            }
            None => sql_builds.push(build),
        }
    }
    (rows, sql_builds)
}

async fn read_derivation_closure_rows(
    db: &impl ConnectionTrait,
    builds: &[DerivationId],
) -> Result<Vec<ClosureQueryRow>, DbErr> {
    if builds.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = builds.iter().map(|build| build.into_inner()).collect();
    db.query_all_raw(
        DERIVATION_DEPENDENCY_CLOSURE_SQL.bind([ids.into(), (MAX_ROWS_PER_BATCH / 2).into()]),
    )
    .await?
    .iter()
    .map(|row| {
        let hash: String = row.try_get("", "hash")?;
        Ok(ClosureQueryRow {
            build: DerivationId::new(row.try_get("", "build")?),
            bloom_probe_words: decode_store_path_hash_into_two_u64_words(&hash),
            hash,
            name: row.try_get("", "name")?,
            derivation: Some(DerivationId::new(row.try_get("", "derivation")?)),
        })
    })
    .collect()
}

async fn query_input_store_paths(
    db: &impl ConnectionTrait,
    builds: &[DerivationId],
    drv_rows: &[ClosureQueryRow],
    lacking: &HashSet<DerivationId>,
) -> Result<StorePathClosure, DbErr> {
    let ids: Vec<Uuid> = builds.iter().map(|build| build.into_inner()).collect();
    let mut closure = StorePathClosure::default();
    for row in db
        .query_all_raw(INPUT_CLOSURE_STORE_PATHS_SQL.bind([
            ids.into(),
            derivation_ids_with_source_reads(builds, drv_rows, lacking).into(),
            MAX_ROWS_PER_BATCH.into(),
        ]))
        .await?
    {
        let hash: String = row.try_get("", "hash")?;
        let name: String = row.try_get("", "name")?;
        match row.try_get::<Option<String>>("", "referrer_hash")? {
            Some(referrer_hash) => closure.references.push(StorePathReferenceRow {
                referrer_hash,
                hash,
                name,
            }),
            None => closure.starting_store_paths.push(DerivationStorePathRow {
                producer_derivation_id: DerivationId::new(row.try_get("", "derivation")?),
                is_dependency_output: row.try_get("", "is_dependency_output")?,
                hash,
                name,
            }),
        }
    }
    Ok(closure)
}

fn derivation_ids_with_source_reads(
    builds: &[DerivationId],
    drv_rows: &[ClosureQueryRow],
    lacking: &HashSet<DerivationId>,
) -> Vec<Uuid> {
    let mut seen = HashSet::new();
    builds
        .iter()
        .copied()
        .chain(
            drv_rows
                .iter()
                .filter_map(|row| row.derivation)
                .filter(|derivation| lacking.contains(derivation)),
        )
        .filter(|derivation| seen.insert(*derivation))
        .map(|derivation| derivation.into_inner())
        .collect()
}

fn copy_input_rows_to_builds(
    builds: &[DerivationId],
    drv_rows: &[ClosureQueryRow],
    paths: &StorePathClosure,
    lacking: &HashSet<DerivationId>,
) -> Vec<ClosureQueryRow> {
    let index = ReferenceClosureIndex::new(paths);
    let mut paths_by_derivation: HashMap<DerivationId, Vec<(bool, usize)>> = HashMap::new();
    for (path, &entry) in paths
        .starting_store_paths
        .iter()
        .zip(&index.starting_entry_ids)
    {
        paths_by_derivation
            .entry(path.producer_derivation_id)
            .or_default()
            .push((path.is_dependency_output, entry));
    }
    let mut closure_by_build: HashMap<DerivationId, Vec<DerivationId>> = HashMap::new();
    for row in drv_rows {
        if let Some(derivation) = row.derivation
            && lacking.contains(&derivation)
        {
            closure_by_build
                .entry(row.build)
                .or_default()
                .push(derivation);
        }
    }
    let mut rows = Vec::new();
    for &build in builds {
        let closure = closure_by_build.get(&build).into_iter().flatten();
        let starting_entry_ids = std::iter::once(&build)
            .chain(closure)
            .flat_map(|derivation| {
                paths_by_derivation
                    .get(derivation)
                    .into_iter()
                    .flatten()
                    .filter(move |(is_dependency_output, _)| {
                        !is_dependency_output || *derivation == build
                    })
                    .map(|&(_, entry)| entry)
            });
        rows.extend(
            index
                .reachable_entry_ids(starting_entry_ids)
                .into_iter()
                .map(|entry| {
                    let (_, hash, name) = index.entry_hash_node_name[entry];
                    ClosureQueryRow {
                        build,
                        hash: hash.to_owned(),
                        name: name.to_owned(),
                        derivation: None,
                        bloom_probe_words: index.bloom_probe_words_by_entry[entry],
                    }
                }),
        );
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduling::dependency_graph::EvaluationDerivation;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::shape;
    use sea_orm::TransactionTrait;
    use std::collections::{BTreeSet, HashMap};
    use std::sync::{Arc, Mutex};

    type RowKey = (DerivationId, String, String, Option<DerivationId>);

    fn row_set(rows: &[ClosureQueryRow]) -> BTreeSet<RowKey> {
        rows.iter()
            .map(|row| {
                (
                    row.build,
                    row.hash.clone(),
                    row.name.clone(),
                    row.derivation,
                )
            })
            .collect()
    }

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

    async fn rows_from_the_database(
        db: &impl ConnectionTrait,
        builds: &[DerivationId],
    ) -> Vec<ClosureQueryRow> {
        input_closure_rows_after_commit(db, &DependencyGraph::default(), builds)
            .await
            .unwrap()
    }

    async fn graph_of_every_derivation(db: &TestDatabase) -> DependencyGraph {
        let mut dependencies: HashMap<String, Vec<DerivationId>> = HashMap::new();
        for edge in db
            .texts(
                "SELECT derivation::text || ' ' || dependency::text \
                 FROM derivation_dependency WHERE kind IN (0, 2)",
            )
            .await
        {
            let (derivation, dependency) = edge.split_once(' ').unwrap();
            dependencies
                .entry(derivation.to_owned())
                .or_default()
                .push(dependency.parse().map(DerivationId::new).unwrap());
        }
        let derivations: Vec<EvaluationDerivation> = db
            .texts("SELECT id::text || ' ' || hash || ' ' || name FROM derivation")
            .await
            .iter()
            .map(|row| {
                let mut columns = row.splitn(3, ' ');
                let (id, hash, name) = (
                    columns.next().unwrap(),
                    columns.next().unwrap(),
                    columns.next().unwrap(),
                );
                EvaluationDerivation {
                    id: id.parse().map(DerivationId::new).unwrap(),
                    hash: hash.to_owned(),
                    name: name.to_owned(),
                    drv_file_reported: true,
                    build_dependency_ids: dependencies.remove(id).unwrap_or_default(),
                }
            })
            .collect();
        let graph = DependencyGraph::default();
        graph.add_derivations(None, &derivations);
        graph
    }

    async fn five_level_closure() -> (TestDatabase, DerivationId) {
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
        (db, a_id)
    }

    async fn closure_with_an_output_without_a_package() -> (TestDatabase, DerivationId) {
        let (a, b) = (drv('a', "a"), drv('b', "b"));
        let db = shape()
            .derivation(&b)
            .output(&hash('B'))
            .derivation(&a)
            .depends_on(&b)
            .into_database()
            .await;
        db.connection()
            .execute_unprepared("UPDATE derivation_output SET package = NULL")
            .await
            .unwrap();
        let a_id = db.id_of(&a).await;
        (db, a_id)
    }

    async fn chain_with_three_dependencies_per_link() -> (TestDatabase, DerivationId) {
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
        let root = db.id_of(chain.last().unwrap()).await;
        (db, root)
    }

    #[tokio::test]
    async fn a_5_level_input_closure_is_returned_by_one_call() {
        let (db, a_id) = five_level_closure().await;
        let txn = db.connection().begin().await.unwrap();

        let rows = rows_from_the_database(&txn, &[a_id]).await;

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
    async fn rows_from_memory_equal_rows_from_the_database() {
        for (db, root) in [
            five_level_closure().await,
            closure_with_an_output_without_a_package().await,
            chain_with_three_dependencies_per_link().await,
        ] {
            let connection = db.connection();
            let graph = graph_of_every_derivation(&db).await;

            let from_memory = input_closure_rows_after_commit(&connection, &graph, &[root])
                .await
                .unwrap();
            let from_database = rows_from_the_database(&connection, &[root]).await;

            assert!(
                from_memory
                    .iter()
                    .any(|row| row.derivation.is_some() && row.bloom_probe_words.is_some()),
                "{from_memory:?}"
            );
            assert_eq!(row_set(&from_memory), row_set(&from_database));
            db.finish().await;
        }
    }

    #[tokio::test]
    async fn two_builds_with_a_shared_closure_read_each_derivation_once_and_keep_their_rows() {
        let (a, b, c, d) = (drv('a', "a"), drv('b', "b"), drv('c', "c"), drv('d', "d"));
        let source = |c: char, name: &str| format!("/nix/store/{}-{name}", hash(c));
        let db = shape()
            .derivation(&d)
            .input_source(&source('p', "psrc"))
            .derivation(&c)
            .depends_on(&d)
            .input_source(&source('q', "qsrc"))
            .output(&hash('C'))
            .cached_path(&hash('C'), "c")
            .references(&[(&hash('R'), "r")])
            .derivation(&a)
            .depends_on(&c)
            .input_source(&source('s', "ssrc"))
            .derivation(&b)
            .depends_on(&c)
            .into_database()
            .await;
        let (a_id, b_id) = (db.id_of(&a).await, db.id_of(&b).await);
        let shared: [DerivationId; 2] = [db.id_of(&c).await, db.id_of(&d).await];
        let graph = graph_of_every_derivation(&db).await;
        let bound = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut counted = db.connection();
        let recorded = Arc::clone(&bound);
        counted.set_metric_callback(move |info| {
            if info.statement.sql.contains("path_closure") {
                recorded
                    .lock()
                    .unwrap()
                    .push(format!("{:?}", info.statement.values));
            }
        });

        let together = input_closure_rows_after_commit(&counted, &graph, &[a_id, b_id])
            .await
            .unwrap();
        let path_statements = std::mem::take(&mut *bound.lock().unwrap());
        let mut alone = Vec::new();
        for build in [a_id, b_id] {
            alone.extend(
                input_closure_rows_after_commit(&counted, &graph, &[build])
                    .await
                    .unwrap(),
            );
        }

        assert_eq!(path_statements.len(), 1);
        for derivation in shared {
            assert_eq!(
                path_statements[0].matches(&derivation.to_string()).count(),
                1,
                "{}",
                path_statements[0]
            );
        }
        let shared_closure = [
            hash('c'),
            hash('d'),
            hash('C'),
            hash('R'),
            hash('q'),
            hash('p'),
        ];
        assert_eq!(
            hashes_of(&together, b_id),
            BTreeSet::from(shared_closure.clone())
        );
        let mut a_closure = BTreeSet::from(shared_closure);
        a_closure.insert(hash('s'));
        assert_eq!(hashes_of(&together, a_id), a_closure);
        assert_eq!(row_set(&together), row_set(&alone));
        db.finish().await;
    }

    fn store_paths_of(rows: &[ClosureQueryRow], build: DerivationId) -> Vec<(String, String)> {
        let mut paths: Vec<(String, String)> = rows
            .iter()
            .filter(|row| row.build == build && row.derivation.is_none())
            .map(|row| (row.hash.clone(), row.name.clone()))
            .collect();
        paths.sort();
        paths
    }

    fn sorted_paths(paths: &[(char, &str)]) -> Vec<(String, String)> {
        let mut paths: Vec<(String, String)> = paths
            .iter()
            .map(|&(c, name)| (hash(c), name.to_owned()))
            .collect();
        paths.sort();
        paths
    }

    #[tokio::test]
    async fn builds_sharing_a_reference_closure_walk_each_store_path_once_and_keep_their_rows() {
        let (a, b, x, y) = (drv('a', "a"), drv('b', "b"), drv('x', "x"), drv('y', "y"));
        let shared_source = format!("/nix/store/{}-src", hash('s'));
        let db = shape()
            .derivation(&x)
            .output(&hash('X'))
            .cached_path(&hash('X'), "x")
            .references(&[(&hash('X'), "x"), (&hash('M'), "m")])
            .cached_path(&hash('M'), "m")
            .references(&[(&hash('L'), "l"), (&hash('K'), "k")])
            .cached_path(&hash('L'), "l")
            .references(&[(&hash('K'), "k"), (&hash('M'), "m")])
            .cached_path(&hash('s'), "src")
            .references(&[(&hash('L'), "l")])
            .derivation(&y)
            .output(&hash('Y'))
            .cached_path(&hash('Y'), "y")
            .references(&[(&hash('M'), "m")])
            .derivation(&a)
            .depends_on(&x)
            .input_source(&shared_source)
            .derivation(&b)
            .depends_on(&y)
            .input_source(&shared_source)
            .into_database()
            .await;
        let (a_id, b_id) = (db.id_of(&a).await, db.id_of(&b).await);
        let connection = db.connection();
        let graph = graph_of_every_derivation(&db).await;

        let together = input_closure_rows_after_commit(&connection, &graph, &[a_id, b_id])
            .await
            .unwrap();
        let mut alone = Vec::new();
        for build in [a_id, b_id] {
            alone.extend(
                input_closure_rows_after_commit(&connection, &graph, &[build])
                    .await
                    .unwrap(),
            );
        }
        let drv_rows = read_derivation_closure_rows_for_builds(&connection, &graph, &[a_id, b_id])
            .await
            .unwrap();
        let lacking: HashSet<DerivationId> =
            drv_rows.iter().filter_map(|row| row.derivation).collect();
        let walked = query_input_store_paths(&connection, &[a_id, b_id], &drv_rows, &lacking)
            .await
            .unwrap();

        let shared = [('M', "m"), ('L', "l"), ('K', "k"), ('s', "src")];
        let mut a_paths = shared.to_vec();
        a_paths.push(('X', "x"));
        let mut b_paths = shared.to_vec();
        b_paths.push(('Y', "y"));
        assert_eq!(store_paths_of(&together, a_id), sorted_paths(&a_paths));
        assert_eq!(store_paths_of(&together, b_id), sorted_paths(&b_paths));
        assert_eq!(row_set(&together), row_set(&alone));
        for referrer in [hash('M'), hash('L')] {
            assert_eq!(
                walked
                    .references
                    .iter()
                    .filter(|reference| reference.referrer_hash == referrer)
                    .count(),
                2
            );
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn a_build_in_the_closure_of_another_build_lends_its_sources_but_not_its_dependency_outputs()
     {
        let (b, c, e) = (drv('b', "b"), drv('c', "c"), drv('f', "e"));
        let db = shape()
            .derivation(&e)
            .output(&hash('E'))
            .cached_path(&hash('E'), "e")
            .references(&[(&hash('Q'), "q")])
            .derivation(&c)
            .depends_on(&e)
            .input_source(&format!("/nix/store/{}-psrc", hash('p')))
            .output(&hash('C'))
            .cached_path(&hash('p'), "psrc")
            .references(&[(&hash('Q'), "q")])
            .derivation(&b)
            .depends_on(&c)
            .into_database()
            .await;
        let (b_id, c_id) = (db.id_of(&b).await, db.id_of(&c).await);
        let connection = db.connection();
        let graph = graph_of_every_derivation(&db).await;

        let rows = input_closure_rows_after_commit(&connection, &graph, &[b_id, c_id])
            .await
            .unwrap();

        assert_eq!(
            store_paths_of(&rows, b_id),
            sorted_paths(&[('C', "c"), ('p', "psrc"), ('Q', "q")])
        );
        assert_eq!(
            store_paths_of(&rows, c_id),
            sorted_paths(&[('E', "e"), ('p', "psrc"), ('Q', "q")])
        );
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

        let rows = rows_from_the_database(&txn, &[a_id]).await;

        assert_eq!(
            rows.iter().filter(|row| row.derivation.is_some()).count() as i64,
            MAX_ROWS_PER_BATCH / 2
        );
        assert!(hashes_of(&rows, a_id).contains(&hash('B')));
        db.finish().await;
    }

    #[tokio::test]
    async fn an_output_without_a_package_does_not_fail_the_closure() {
        let (db, a_id) = closure_with_an_output_without_a_package().await;

        let rows = rows_from_the_database(&db.connection(), &[a_id]).await;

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
        let (db, root) = chain_with_three_dependencies_per_link().await;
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
                [
                    vec![root.into_inner()].into(),
                    (MAX_ROWS_PER_BATCH / 2).into(),
                ],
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

        let rows = rows_from_the_database(&txn, &[a_id]).await;

        let path_rows = rows.iter().filter(|row| row.derivation.is_none());
        assert_eq!(path_rows.count() as i64, MAX_ROWS_PER_BATCH);
        assert!(rows.iter().any(|row| row.hash == hash('B')));
        db.finish().await;
    }

    #[tokio::test]
    async fn sources_are_read_only_for_drv_files_the_worker_lacks() {
        let (b, d1, d2, d3) = (
            drv('b', "b"),
            drv('1', "d1"),
            drv('2', "d2"),
            drv('3', "d3"),
        );
        let source = |c: char, name: &str| format!("/nix/store/{}-{name}", hash(c));
        let db = shape()
            .derivation(&d3)
            .input_source(&source('z', "src3"))
            .derivation(&d2)
            .depends_on(&d3)
            .input_source(&source('y', "src2"))
            .derivation(&d1)
            .depends_on(&d2)
            .input_source(&source('x', "src1"))
            .output(&hash('D'))
            .cached_path(&hash('D'), "d1")
            .derivation(&b)
            .depends_on(&d1)
            .input_source(&source('s', "srcb"))
            .into_database()
            .await;
        let (b_id, d2_id) = (db.id_of(&b).await, db.id_of(&d2).await);
        let connection = db.connection();
        let graph = graph_of_every_derivation(&db).await;

        let drv_rows = read_derivation_closure_rows_for_builds(&connection, &graph, &[b_id])
            .await
            .unwrap();
        let lacking = HashSet::from([d2_id]);
        let path_rows = copy_input_store_paths_to_builds(&connection, &[b_id], &drv_rows, &lacking)
            .await
            .unwrap();

        assert_eq!(
            hashes_of(&path_rows, b_id),
            BTreeSet::from([hash('s'), hash('y'), hash('D')])
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_worker_that_lacks_every_drv_gets_the_rows_of_today() {
        let (b, d1, d2, d3) = (
            drv('b', "b"),
            drv('1', "d1"),
            drv('2', "d2"),
            drv('3', "d3"),
        );
        let source = |c: char, name: &str| format!("/nix/store/{}-{name}", hash(c));
        let multi_source_db = shape()
            .derivation(&d3)
            .input_source(&source('z', "src3"))
            .derivation(&d2)
            .depends_on(&d3)
            .input_source(&source('y', "src2"))
            .derivation(&d1)
            .depends_on(&d2)
            .input_source(&source('x', "src1"))
            .output(&hash('D'))
            .cached_path(&hash('D'), "d1")
            .references(&[(&hash('R'), "r")])
            .derivation(&b)
            .depends_on(&d1)
            .input_source(&source('s', "srcb"))
            .into_database()
            .await;
        let multi_root = multi_source_db.id_of(&b).await;

        for (db, root) in [
            (multi_source_db, multi_root),
            five_level_closure().await,
            closure_with_an_output_without_a_package().await,
        ] {
            let connection = db.connection();
            let graph = graph_of_every_derivation(&db).await;
            let mut rows = read_derivation_closure_rows_for_builds(&connection, &graph, &[root])
                .await
                .unwrap();
            let lacking: HashSet<DerivationId> =
                rows.iter().filter_map(|row| row.derivation).collect();
            rows.extend(
                copy_input_store_paths_to_builds(&connection, &[root], &rows, &lacking)
                    .await
                    .unwrap(),
            );
            let baseline = rows_from_the_database(&connection, &[root]).await;

            assert_eq!(row_set(&rows), row_set(&baseline));
            db.finish().await;
        }
    }
}
