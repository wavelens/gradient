/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, FromQueryResult, TransactionTrait};
use std::collections::{BTreeMap, HashMap};

use crate::graph::walks::{begin_walk, build_input_closure_cte};
use gradient_types::*;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::closure::{reachable_through_build_inputs, transitive_closure_reachable};
    use gradient_fixtures::shape::shape;
    use std::collections::HashSet;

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
}
