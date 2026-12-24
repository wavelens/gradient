/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::entry_point::Licenses;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, FromQueryResult, TransactionTrait};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::graph::runtime_closure::parse_reference_hash;
use crate::graph::walks::{begin_walk, build_input_closure_cte};
use crate::store_path_content_variant_reader_choice::{
    StorePathContentVariantReader,
    get_trusted_content_variant_for_each_store_path_hash_for_project_shared_build_or_binary_cache,
};
use gradient_types::*;

#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct RootOutput {
    pub hash: String,
    pub package: String,
    pub attr: Option<String>,
    pub licenses: Licenses,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivationName {
    pub name: String,
    pub pname: Option<String>,
}

#[derive(FromQueryResult)]
struct NamedOutput {
    hash: String,
    name: String,
    pname: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClosureDerivation {
    pub hash: String,
    pub name: String,
    pub pname: Option<String>,
    pub inputs_recorded: bool,
    pub outputs: BTreeMap<String, OutputPath>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputPath {
    pub hash: String,
    pub package: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivationDependency {
    pub derivation: DerivationId,
    pub dependency: DerivationId,
    pub outputs: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
pub struct ReachableDerivationGraph {
    pub derivations: HashMap<DerivationId, ClosureDerivation>,
    pub dependencies: Vec<DerivationDependency>,
}

impl ReachableDerivationGraph {
    pub fn output_hashes(&self) -> Vec<String> {
        self.derivations
            .values()
            .flat_map(|d| d.outputs.values().map(|o| o.hash.clone()))
            .collect()
    }
}

#[derive(FromQueryResult)]
struct ClosureOutputRow {
    derivation: uuid::Uuid,
    drv_hash: String,
    drv_name: String,
    pname: Option<String>,
    inputs_recorded: bool,
    output: Option<String>,
    hash: Option<String>,
    package: Option<String>,
}

#[derive(FromQueryResult)]
struct DependencyRow {
    derivation: uuid::Uuid,
    dependency: uuid::Uuid,
    dependency_outputs: Option<Vec<String>>,
}

fn build_closure_cte() -> String {
    build_input_closure_cte("closure", "SELECT $1::uuid")
}

fn build_closure_outputs_sql() -> String {
    format!(
        "{} SELECT d.id AS derivation, d.hash AS drv_hash, d.name AS drv_name, d.pname, d.inputs_recorded, \
         o.name AS output, o.hash, o.package FROM closure c \
         CROSS JOIN LATERAL (SELECT d.id, d.hash, d.name, d.pname, d.inputs_recorded FROM derivation d \
                             WHERE d.id = c.derivation OFFSET 0) d \
         LEFT JOIN LATERAL (SELECT o.name, o.hash, o.package FROM derivation_output o \
                            WHERE o.derivation = c.derivation OFFSET 0) o ON true",
        build_closure_cte()
    )
}

fn build_closure_dependencies_sql() -> String {
    format!(
        "{} SELECT s.derivation, s.dependency, s.dependency_outputs FROM closure c, \
         LATERAL (SELECT e.derivation, e.dependency, e.dependency_outputs \
                  FROM derivation_dependency e WHERE e.derivation = c.derivation OFFSET 0) s",
        build_closure_cte()
    )
}

crate::sql_fn! {
    BUILD_CLOSURE_OUTPUTS = build_closure_outputs_sql,
        params = [DerivationId],
        tier = Walk,
        flags = [Walk];
    BUILD_CLOSURE_DEPENDENCIES = build_closure_dependencies_sql,
        params = [DerivationId],
        tier = Walk,
        flags = [Walk];
}

crate::sql! {
    BUILD_OUTPUTS = "SELECT o.hash, o.package, ep.eval AS attr, \
        COALESCE(ep.licenses, '[]'::jsonb) AS licenses \
        FROM derivation_output o LEFT JOIN entry_point ep \
        ON ep.derivation = o.derivation AND ep.evaluation = $1 \
        WHERE o.derivation = $2 AND o.hash IS NOT NULL AND o.package IS NOT NULL",
        params = [EvaluationId, DerivationId];
    DERIVATION_NAMES = "SELECT DISTINCT ON (o.hash) o.hash, d.name, d.pname \
        FROM derivation_output o JOIN derivation d ON d.id = o.derivation \
        WHERE o.hash = ANY($1) ORDER BY o.hash, d.pname IS NULL, d.id",
        params = [CachedPathHashes(64)];
}

pub async fn build_outputs<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    derivation: DerivationId,
) -> Result<Vec<RootOutput>, DbErr> {
    RootOutput::find_by_statement(BUILD_OUTPUTS.bind([
        evaluation.into_inner().into(),
        derivation.into_inner().into(),
    ]))
    .all(db)
    .await
}

pub async fn load_derivation_dependencies<C>(
    db: &C,
    root: DerivationId,
) -> Result<ReachableDerivationGraph, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let walk = begin_walk(db, &BUILD_CLOSURE_OUTPUTS).await?;
    let outputs =
        ClosureOutputRow::find_by_statement(BUILD_CLOSURE_OUTPUTS.bind([root.into_inner().into()]))
            .all(&*walk)
            .await?;
    let dependencies = DependencyRow::find_by_statement(
        BUILD_CLOSURE_DEPENDENCIES.bind([root.into_inner().into()]),
    )
    .all(&*walk)
    .await?;
    walk.commit().await?;

    Ok(ReachableDerivationGraph {
        derivations: closure_derivations(outputs),
        dependencies: dependencies
            .into_iter()
            .map(|row| DerivationDependency {
                derivation: DerivationId::new(row.derivation),
                dependency: DerivationId::new(row.dependency),
                outputs: row.dependency_outputs,
            })
            .collect(),
    })
}

fn closure_derivations(rows: Vec<ClosureOutputRow>) -> HashMap<DerivationId, ClosureDerivation> {
    let mut derivations: HashMap<DerivationId, ClosureDerivation> = HashMap::new();
    for row in rows {
        let derivation = derivations
            .entry(DerivationId::new(row.derivation))
            .or_insert_with(|| ClosureDerivation {
                hash: row.drv_hash,
                name: row.drv_name,
                pname: row.pname,
                inputs_recorded: row.inputs_recorded,
                outputs: BTreeMap::new(),
            });
        if let (Some(output), Some(hash), Some(package)) = (row.output, row.hash, row.package) {
            derivation
                .outputs
                .insert(output, OutputPath { hash, package });
        }
    }
    derivations
}

pub async fn add_extra_cached_paths_with_references<C: ConnectionTrait>(
    db: &C,
    reader: StorePathContentVariantReader,
    mut reached: HashMap<String, MCachedPath>,
    hashes: &[String],
) -> Result<HashMap<String, MCachedPath>, DbErr> {
    let extra: Vec<String> = hashes
        .iter()
        .filter(|hash| !reached.contains_key(*hash))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    reached.extend(
        get_trusted_content_variant_for_each_store_path_hash_for_project_shared_build_or_binary_cache(
            db,
            reader.clone(),
            &extra,
        )
        .await?,
    );
    with_referenced_paths(db, reader, reached).await
}

pub async fn with_referenced_paths<C: ConnectionTrait>(
    db: &C,
    reader: StorePathContentVariantReader,
    mut reached: HashMap<String, MCachedPath>,
) -> Result<HashMap<String, MCachedPath>, DbErr> {
    let mut absent: HashSet<String> = HashSet::new();
    loop {
        let missing: Vec<String> = missing_references(&reached)
            .into_iter()
            .filter(|hash| !absent.contains(hash))
            .collect();
        if missing.is_empty() {
            return Ok(reached);
        }

        let found =
            get_trusted_content_variant_for_each_store_path_hash_for_project_shared_build_or_binary_cache(
                db,
                reader.clone(),
                &missing,
            )
            .await?;
        let found: HashSet<String> = found
            .into_iter()
            .map(|(hash, path)| {
                reached.insert(hash.clone(), path);
                hash
            })
            .collect();
        absent.extend(missing.into_iter().filter(|hash| !found.contains(hash)));
    }
}

pub fn missing_references(reached: &HashMap<String, MCachedPath>) -> Vec<String> {
    reached
        .values()
        .flat_map(|path| {
            path.references
                .as_deref()
                .unwrap_or_default()
                .split_whitespace()
                .filter_map(parse_reference_hash)
        })
        .filter(|hash| !reached.contains_key(hash))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub async fn derivation_names<C: ConnectionTrait>(
    db: &C,
    output_hashes: &[String],
) -> Result<HashMap<String, DerivationName>, DbErr> {
    if output_hashes.is_empty() {
        return Ok(HashMap::new());
    }

    let rows = crate::fetch_in_chunks(output_hashes, |chunk| async move {
        NamedOutput::find_by_statement(DERIVATION_NAMES.bind([chunk.into()]))
            .all(db)
            .await
    })
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| {
            (
                row.hash,
                DerivationName {
                    name: row.name,
                    pname: row.pname,
                },
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::closure::{reachable_through_build_inputs, transitive_closure_reachable};
    use gradient_entity::entry_point::License;
    use gradient_fixtures::mock::mock_db;
    use gradient_fixtures::shape::shape;
    use sea_orm::Value;
    use std::collections::BTreeMap;

    const APP: &str = "c123456789abcdfghijklmnpqrsvwxyz-app-1.0.drv";
    const GCC: &str = "d123456789abcdfghijklmnpqrsvwxyz-gcc-14.2.0.drv";
    const SOURCE: &str = "f123456789abcdfghijklmnpqrsvwxyz-source.tar.gz.drv";
    const UNRELATED: &str = "g123456789abcdfghijklmnpqrsvwxyz-unrelated.drv";
    const APP_OUT: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0";
    const GCC_OUT: &str = "b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0";
    const GCC_MAN: &str = "b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1";

    #[tokio::test]
    async fn the_build_graph_holds_every_reachable_derivation_with_its_outputs_and_edges() {
        let db = shape()
            .derivation(APP)
            .inputs_recorded()
            .output(APP_OUT)
            .depends_on_outputs(GCC, &["out"])
            .derivation(GCC)
            .inputs_recorded()
            .output(GCC_OUT)
            .named_output(GCC_MAN, "man")
            .depends_on(SOURCE)
            .derivation(UNRELATED)
            .inputs_recorded()
            .into_database()
            .await;
        let (app, gcc, source) = (
            db.derivation(APP).await.id,
            db.derivation(GCC).await.id,
            db.derivation(SOURCE).await.id,
        );
        let other_producer = db.derivation(UNRELATED).await.id;
        db.execute(&format!(
            "INSERT INTO derivation_runtime_dependency (derivation, dependency) \
             VALUES ('{app}', '{other_producer}')"
        ))
        .await;
        assert_eq!(
            reachable_through_build_inputs(&db.connection(), &[app])
                .await
                .unwrap(),
            HashSet::from([app, gcc, source])
        );
        assert_eq!(
            transitive_closure_reachable(&db.connection(), &[app])
                .await
                .unwrap(),
            HashSet::from([app, gcc, source, other_producer])
        );

        let graph = load_derivation_dependencies(&db.connection(), app)
            .await
            .unwrap();

        assert_eq!(
            graph.derivations.keys().copied().collect::<HashSet<_>>(),
            HashSet::from([app, gcc, source])
        );
        assert_eq!(
            graph.derivations[&gcc]
                .outputs
                .iter()
                .map(|(name, path)| (name.as_str(), path.hash.as_str()))
                .collect::<Vec<_>>(),
            vec![("man", GCC_MAN), ("out", GCC_OUT)]
        );
        assert!(!graph.derivations[&source].inputs_recorded);
        assert!(graph.derivations[&source].outputs.is_empty());
        let mut dependencies = graph.dependencies.clone();
        dependencies.sort_by_key(|d| d.derivation != app);
        assert_eq!(
            dependencies,
            vec![
                DerivationDependency {
                    derivation: app,
                    dependency: gcc,
                    outputs: Some(vec!["out".into()]),
                },
                DerivationDependency {
                    derivation: gcc,
                    dependency: source,
                    outputs: None,
                },
            ]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn build_outputs_decode_the_stored_licenses() {
        let row = BTreeMap::from([
            (
                "attr".to_owned(),
                Value::from("packages.x86_64-linux.hello"),
            ),
            (
                "licenses".to_owned(),
                Value::from(serde_json::json!([{"id": "GPL-3.0-or-later"}, {"name": "unfree"}])),
            ),
            ("hash".to_owned(), Value::from("abc")),
            ("package".to_owned(), Value::from("hello-2.12.1")),
        ]);
        let db = mock_db()
            .append_query_results([vec![row]])
            .into_connection();

        let outputs = build_outputs(&db, EvaluationId::now_v7(), DerivationId::now_v7())
            .await
            .unwrap();

        assert_eq!(
            outputs[0].licenses,
            Licenses(vec![
                License::Spdx {
                    id: "GPL-3.0-or-later".into()
                },
                License::Name {
                    name: "unfree".into()
                },
            ])
        );
    }

    fn path(hash: &str, references: &str) -> MCachedPath {
        MCachedPath {
            hash: hash.into(),
            nar_object_storage_key: hash.into(),
            package: format!("{hash}-pkg"),
            references: Some(references.into()),
            ..Default::default()
        }
    }

    #[test]
    fn only_references_outside_the_closure_are_missing() {
        let a = "0123456789abcdfghijklmnpqrsvwxyz";
        let b = "1123456789abcdfghijklmnpqrsvwxyz";
        let src = "2123456789abcdfghijklmnpqrsvwxyz";
        let reached = HashMap::from([
            (
                a.to_owned(),
                path(a, &format!("{a}-pkg {b}-pkg {src}-script.sh")),
            ),
            (b.to_owned(), path(b, "")),
        ]);

        assert_eq!(missing_references(&reached), vec![src.to_owned()]);
    }

    #[tokio::test]
    async fn derivation_names_are_keyed_by_output_hash() {
        let row = BTreeMap::from([
            ("hash".to_owned(), Value::from("abc")),
            ("name".to_owned(), Value::from("hello-2.12.1")),
            ("pname".to_owned(), Value::from("hello")),
        ]);
        let db = mock_db()
            .append_query_results([vec![row]])
            .into_connection();

        let names = derivation_names(&db, &["abc".to_owned()]).await.unwrap();

        assert_eq!(
            names.get("abc"),
            Some(&DerivationName {
                name: "hello-2.12.1".into(),
                pname: Some("hello".into()),
            })
        );
    }
}
