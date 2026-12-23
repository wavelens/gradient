/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{Caller, ProjectItemAccessRequirement};
use crate::authorization::{MaybeApiKey, MaybeUser};
use crate::error::{WebError, WebResult};
use crate::extractors::{Path, Query};
use crate::helpers::ok_json;
use crate::store_paths::original_text;
use axum::extract::State;
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_types::*;
use sea_orm::ConnectionTrait;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::BuildAccessContext;
pub use gradient_api_types::{BuildGraph, DependencyEdge, DependencyGraphNode, DependencyUse};

const GRAPH_NODE_CAP: usize = 500;

#[derive(Clone, Copy, Debug, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GraphDirection {
    #[default]
    BuildDependencies,
    SameEvaluationDependents,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct BuildGraphQuery {
    /// Direction to traverse the graph.
    /// `build_dependencies`: the builds that are dependencies of this build.
    /// `same_evaluation_dependents`: the builds in the same evaluation that depend on this build.
    /// Default: `build_dependencies`.
    #[serde(default)]
    pub direction: GraphDirection,
    /// Number of steps from the root build to search. Set `1` to return only direct dependencies or direct dependents. Default: no limit.
    #[serde(default)]
    pub max_depth: Option<u32>,
}

pub async fn dependency_graph<C: ConnectionTrait>(
    db: &C,
    root: &MBuildJob,
    query: &BuildGraphQuery,
) -> WebResult<BuildGraph> {
    let Walk {
        reached,
        edges,
        truncated_node_ids,
    } = walk(db, root, query).await?;
    let drv_by_id = gradient_db::graph::reachability::derivations_by_id(db, &reached).await?;
    let nodes = graph_nodes(db, root.evaluation, &reached, &drv_by_id).await?;
    let runtime =
        gradient_db::derivation_dependencies::runtime_dependency_pairs(db, &reached).await?;
    let edges = edges
        .into_iter()
        .map(|row| DependencyEdge {
            source: row.dependency,
            target: row.derivation,
            kind: if runtime.contains(&(row.derivation, row.dependency)) {
                DependencyUse::Runtime
            } else if drv_by_id
                .get(&row.dependency)
                .is_some_and(|d| d.is_fixed_output)
            {
                DependencyUse::Source
            } else {
                DependencyUse::BuildTime
            },
        })
        .collect();

    Ok(BuildGraph {
        root: root.derivation,
        nodes,
        edges,
        truncated: !truncated_node_ids.is_empty(),
        truncated_node_ids: truncated_node_ids.into_iter().collect(),
    })
}

struct Walk {
    reached: Vec<DerivationId>,
    edges: Vec<MDerivationDependency>,
    truncated_node_ids: HashSet<DerivationId>,
}

async fn walk<C: ConnectionTrait>(
    db: &C,
    root_build: &MBuildJob,
    query: &BuildGraphQuery,
) -> WebResult<Walk> {
    let root = root_build.derivation;
    let direction = query.direction;
    let mut reached = vec![root];
    let mut seen = HashSet::from([root]);
    let mut edges = Vec::new();
    let mut frontier = vec![root];
    let mut truncated_node_ids = HashSet::new();
    let mut depth = 0;

    while !frontier.is_empty() {
        if query.max_depth.is_some_and(|max_depth| depth >= max_depth) {
            truncated_node_ids.extend(frontier);
            break;
        }
        depth += 1;
        let layer = std::mem::take(&mut frontier);
        let rows = match direction {
            GraphDirection::BuildDependencies => {
                gradient_db::derivation_dependencies::build_inputs_of(db, layer).await?
            }
            GraphDirection::SameEvaluationDependents => {
                gradient_db::derivation_dependencies::build_dependents_of(
                    db,
                    root_build.evaluation,
                    layer,
                )
                .await?
            }
        };
        for row in rows {
            let (from, next) = match direction {
                GraphDirection::BuildDependencies => (row.derivation, row.dependency),
                GraphDirection::SameEvaluationDependents => (row.dependency, row.derivation),
            };
            if !seen.contains(&next) {
                if reached.len() < GRAPH_NODE_CAP {
                    seen.insert(next);
                    reached.push(next);
                    frontier.push(next);
                } else {
                    truncated_node_ids.insert(from);
                }
            }

            if seen.contains(&next) {
                edges.push(row);
            }
        }
    }

    Ok(Walk {
        reached,
        edges,
        truncated_node_ids,
    })
}

async fn graph_nodes<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    derivations: &[DerivationId],
    drv_by_id: &HashMap<DerivationId, MDerivation>,
) -> WebResult<Vec<DependencyGraphNode>> {
    let builds: HashMap<DerivationId, MBuildJob> =
        gradient_db::build_jobs::of_derivations_in_evaluation(db, evaluation, derivations)
            .await?
            .into_iter()
            .map(|j| (j.derivation, j))
            .collect();

    let shared_builds =
        gradient_db::graph::reachability::shared_builds_by_derivation(db, derivations).await?;
    let shared_build_ids: Vec<DerivationBuildId> = shared_builds.values().map(|b| b.id).collect();
    let attempts =
        gradient_db::scheduling::build_attempt::latest_attempts(db, &shared_build_ids).await?;

    Ok(derivations
        .iter()
        .filter_map(|id| {
            let drv = drv_by_id.get(id)?;
            let build = builds.get(id);
            let shared_build = shared_builds.get(id);
            let attempt = shared_build.and_then(|b| attempts.get(&b.id));
            Some(DependencyGraphNode {
                id: *id,
                build: build.map(|job| job.id),
                name: drv.name.clone(),
                path: drv.drv_path(),
                status: shared_build.map(|shared| {
                    let status = build.map_or(shared.status.for_api(), |job| {
                        gradient_db::build_jobs::build_status(job, shared)
                    });
                    format!("{status:?}")
                }),
                build_time_ms: attempt.and_then(|a| a.duration_ms()),
                build_started_at: attempt.and_then(|a| a.build_started_at),
            })
        })
        .collect())
}

#[utoipa::path(
    get,
    path = "/builds/{build}/graph",
    operation_id = "getBuildGraph",
    tag = "builds",
    summary = "Get dependency graph",
    description = "Return the dependency graph for the derivation of the specified build. The derivation is the root. The server can build this graph with a breadth-first search over recorded derivation dependencies. The search can stop at 500 nodes or `max_depth`. Nodes in `truncated_node_ids` have truncated edges. Node ids are\nderivation UUIDs; `build` is the build of the same evaluation, or null for a\nderivation that evaluation does not list. Each edge `source -> target` means\n`source` must be built before `target`.\n\n`direction=same_evaluation_dependents` walks the other way: the root plus every build of the same evaluation that needs it, directly or through other builds.\n\nA node's `status` is the build status in this evaluation. Finished evaluations keep the status from their end time. That status doesn't change when later evaluations build the same derivation again. Derivations with no build in this evaluation show the status of the shared build.\n\n**Access:** Accessible to members of any project whose evaluation references this derivation (a derivation is built once and shared across projects via cache reachability). See `docs/src/concepts/overview.md#shared-builds`.",
    params(("build" = BuildJobId, Path), BuildGraphQuery),
    responses((status = OK, description = "Dependency graph", body = BuildGraph), WebError)
)]
pub async fn get_build_graph(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(build_id): Path<BuildJobId>,
    Query(query): Query<BuildGraphQuery>,
) -> WebResult<Json<BaseResponse<BuildGraph>>> {
    let ctx = BuildAccessContext::load(
        &state.web_db,
        build_id,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let mapper = state.project_mapper(ctx.project.id).await?;
    let mut graph = dependency_graph(&state.web_db, &ctx.build_job, &query).await?;
    for node in &mut graph.nodes {
        node.path = original_text(&mapper, std::mem::take(&mut node.path));
    }

    Ok(ok_json(graph))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::build::BuildStatus;
    use gradient_entity::{build_attempt, build_job, derivation_build, derivation_dependency};
    use gradient_fixtures::mock::mock_db;
    use gradient_fixtures::rows::{derivation_dependency, derivation_named};

    fn runtime_pairs(
        pairs: &[(DerivationId, DerivationId)],
    ) -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
        pairs
            .iter()
            .map(|(derivation, dependency)| {
                std::collections::BTreeMap::from([
                    ("derivation", sea_orm::Value::from(derivation.into_inner())),
                    ("dependency", sea_orm::Value::from(dependency.into_inner())),
                ])
            })
            .collect()
    }

    fn shared_build(derivation: DerivationId, status: BuildStatus) -> derivation_build::Model {
        derivation_build::Model {
            id: DerivationBuildId::now_v7(),
            derivation,
            status,
            created_at: gradient_types::now(),
            updated_at: gradient_types::now(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn the_graph_reaches_dependencies_the_evaluation_has_no_build_for() {
        let evaluation = EvaluationId::now_v7();
        let (root, input, interior) = (
            DerivationId::now_v7(),
            DerivationId::now_v7(),
            DerivationId::now_v7(),
        );

        let root_build = shared_build(root, BuildStatus::Completed);
        let root_job = build_job::Model {
            id: BuildJobId::now_v7(),
            evaluation,
            derivation: root,
            derivation_build: root_build.id,
            created_at: gradient_types::now(),
            status_at_evaluation_end: Some(BuildStatus::FailedPermanent),
            ..Default::default()
        };

        let db = mock_db()
            .append_query_results([vec![derivation_dependency(root, input)]])
            .append_query_results([vec![derivation_dependency(input, interior)]])
            .append_query_results([Vec::<derivation_dependency::Model>::new()])
            .append_query_results([vec![
                derivation_named(root, "root"),
                derivation_named(input, "input"),
                gradient_entity::derivation::Model {
                    is_fixed_output: true,
                    ..derivation_named(interior, "interior")
                },
            ]])
            .append_query_results([vec![root_job.clone()]])
            .append_query_results([vec![
                root_build,
                shared_build(input, BuildStatus::Substituted),
            ]])
            .append_query_results([vec![build_attempt::Model {
                derivation_build: root_job.derivation_build,
                build_started_at: chrono::DateTime::from_timestamp(100, 0).map(|t| t.naive_utc()),
                build_finished_at: chrono::DateTime::from_timestamp(107, 0).map(|t| t.naive_utc()),
                ..Default::default()
            }]])
            .append_query_results([runtime_pairs(&[(root, input)])])
            .into_connection();

        let graph = dependency_graph(&db, &root_job, &BuildGraphQuery::default())
            .await
            .unwrap();

        let reached: Vec<_> = graph
            .nodes
            .iter()
            .map(|n| (n.id, n.build, n.status.as_deref(), n.build_time_ms))
            .collect();
        assert_eq!(
            reached,
            [
                (
                    root,
                    Some(root_job.id),
                    Some("FailedPermanent"),
                    Some(7_000)
                ),
                (input, None, Some("Substituted"), None),
                (interior, None, None, None),
            ]
        );

        assert_eq!(
            graph.edges,
            [
                DependencyEdge {
                    source: input,
                    target: root,
                    kind: DependencyUse::Runtime,
                },
                DependencyEdge {
                    source: interior,
                    target: input,
                    kind: DependencyUse::Source,
                },
            ]
        );
        assert_eq!(graph.root, root);
        assert!(!graph.truncated);
    }

    #[tokio::test]
    async fn the_walk_reports_inputs_beyond_the_node_cap() {
        let root = DerivationId::now_v7();
        let inputs: Vec<_> = (0..GRAPH_NODE_CAP)
            .map(|_| derivation_dependency(root, DerivationId::now_v7()))
            .collect();
        let root_job = build_job::Model {
            derivation: root,
            ..Default::default()
        };
        let db = mock_db()
            .append_query_results([inputs])
            .append_query_results([Vec::<derivation_dependency::Model>::new()])
            .into_connection();

        let walked = walk(&db, &root_job, &BuildGraphQuery::default())
            .await
            .unwrap();

        assert_eq!(walked.truncated_node_ids, HashSet::from([root]));
        assert_eq!(walked.reached.len(), GRAPH_NODE_CAP);
    }

    #[tokio::test]
    async fn the_dependents_walk_stays_in_the_evaluation_of_the_root() {
        let evaluation = EvaluationId::now_v7();
        let (root, app, image) = (
            DerivationId::now_v7(),
            DerivationId::now_v7(),
            DerivationId::now_v7(),
        );
        let root_job = build_job::Model {
            evaluation,
            derivation: root,
            ..Default::default()
        };

        let db = mock_db()
            .append_query_results([vec![derivation_dependency(app, root)]])
            .append_query_results([vec![derivation_dependency(image, app)]])
            .append_query_results([Vec::<derivation_dependency::Model>::new()])
            .append_query_results([vec![
                derivation_named(root, "root"),
                derivation_named(app, "app"),
                derivation_named(image, "image"),
            ]])
            .append_query_results([Vec::<build_job::Model>::new()])
            .append_query_results([Vec::<derivation_build::Model>::new()])
            .append_query_results([runtime_pairs(&[])])
            .into_connection();

        let dependents_query = BuildGraphQuery {
            direction: GraphDirection::SameEvaluationDependents,
            max_depth: None,
        };
        let graph = dependency_graph(&db, &root_job, &dependents_query)
            .await
            .unwrap();

        let reached: Vec<_> = graph.nodes.iter().map(|n| n.id).collect();
        assert_eq!(reached, [root, app, image]);
        assert_eq!(
            graph.edges,
            [
                DependencyEdge {
                    source: root,
                    target: app,
                    kind: DependencyUse::BuildTime,
                },
                DependencyEdge {
                    source: app,
                    target: image,
                    kind: DependencyUse::BuildTime,
                },
            ]
        );
        let log = db.into_transaction_log();
        let walk = &log[0].statements()[0];
        assert!(
            walk.sql.contains(r#""build_job"."evaluation" = "#),
            "{}",
            walk.sql
        );
    }

    #[tokio::test]
    async fn a_depth_limit_stops_the_walk_and_lists_the_unexpanded_nodes() {
        let (root, app) = (DerivationId::now_v7(), DerivationId::now_v7());
        let root_job = build_job::Model {
            derivation: root,
            ..Default::default()
        };
        let db = mock_db()
            .append_query_results([vec![derivation_dependency(app, root)]])
            .into_connection();
        let direct_dependents = BuildGraphQuery {
            direction: GraphDirection::SameEvaluationDependents,
            max_depth: Some(1),
        };

        let walked = walk(&db, &root_job, &direct_dependents).await.unwrap();

        assert_eq!(walked.reached, [root, app]);
        assert_eq!(walked.truncated_node_ids, HashSet::from([app]));
        assert_eq!(db.into_transaction_log().len(), 1);
    }
}
