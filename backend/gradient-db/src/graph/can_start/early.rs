/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::graph::predicates::{
    builds_with_unneeded_output_predicate, drv_present_predicate, inputs_cached_predicate,
    inputs_recorded_predicate, probe_answer_withdrawn,
};
use gradient_entity::build::BuildStatus;
use gradient_types::{DerivationBuildId, DerivationId};
use sea_orm::ConnectionTrait;
use uuid::Uuid;

use super::lock::ids;

pub const MAX_PARENT_BUILDS_PER_BATCH: i64 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParentWithPendingInput {
    pub derivation: DerivationId,
    pub derivation_build: DerivationBuildId,
    pub pending_input: DerivationId,
}

// The CTE fence can keep ORDER BY and LIMIT outside the join order. The query planner can scan the whole table in index order to return the first rows fast when the fence is absent.
crate::sql_fn! {
    STARTABLE_PARENT_BUILDS_QUERY = || format!(
        "WITH startable_parent_builds AS MATERIALIZED (\
         SELECT p.derivation, p.id AS derivation_build, e.dependency AS pending_input \
         FROM derivation_dependency e \
         JOIN derivation_build dep ON dep.derivation = e.dependency \
         JOIN derivation_build p ON p.derivation = e.derivation \
         WHERE e.dependency = ANY($1::uuid[]) AND e.kind IN (0, 2) \
           AND NOT dep.fetchable \
           AND NOT {unneeded_output} \
           AND p.status = {created} AND p.blocking_deps = 1 \
           AND p.wanted AND p.probed AND NOT p.cache_available AND NOT {withdrawn} \
           AND {inputs_recorded} \
           AND EXISTS (SELECT 1 FROM build_job bj WHERE bj.derivation = p.derivation AND NOT bj.aborted) \
           AND {drv_present} \
           AND {inputs_cached}) \
         SELECT derivation, derivation_build, pending_input FROM startable_parent_builds \
         ORDER BY derivation \
         LIMIT $2",
        unneeded_output = builds_with_unneeded_output_predicate("e", "dep"),
        created = crate::sql::status::build(BuildStatus::Created),
        inputs_recorded = inputs_recorded_predicate("p"),
        drv_present = drv_present_predicate("p"),
        inputs_cached = inputs_cached_predicate("p"),
        withdrawn = probe_answer_withdrawn("p"),
    ),
        params = [DerivationIds(64), Int(MAX_PARENT_BUILDS_PER_BATCH)],
        tier = Bulk;
}

pub async fn find_startable_parent_builds(
    txn: &impl ConnectionTrait,
    reported: &[DerivationId],
) -> anyhow::Result<Vec<ParentWithPendingInput>> {
    if reported.is_empty() {
        return Ok(Vec::new());
    }

    txn.query_all_raw(
        STARTABLE_PARENT_BUILDS_QUERY.bind([ids(reported), MAX_PARENT_BUILDS_PER_BATCH.into()]),
    )
    .await?
    .iter()
    .map(|row| {
        Ok(ParentWithPendingInput {
            derivation: DerivationId::new(row.try_get::<Uuid>("", "derivation")?),
            derivation_build: DerivationBuildId::new(row.try_get::<Uuid>("", "derivation_build")?),
            pending_input: DerivationId::new(row.try_get::<Uuid>("", "pending_input")?),
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::build::BuildStatus;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::{Shape, shape};
    use gradient_types::EvaluationId;
    use sea_orm::{ConnectionTrait, TransactionTrait};

    fn path(key: char, name: &str) -> String {
        format!("/nix/store/{}-{name}.drv", key.to_string().repeat(32))
    }

    fn parent_waiting_on(shape: Shape, blocking_deps: i32, dependencies: &[&str]) -> Shape {
        let parent = dependencies.iter().fold(
            shape
                .derivation(&path('a', "a"))
                .inputs_recorded()
                .job()
                .probed()
                .drv_cached(),
            |parent, dependency| parent.depends_on(dependency),
        );
        parent.shared_build_option(|build| {
            build.wanted = true;
            build.blocking_deps = blocking_deps;
        })
    }

    async fn one_reported_input_and_one_fetchable() -> TestDatabase {
        let fixture = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&path('b', "b"))
            .build_status(BuildStatus::Building)
            .derivation(&path('c', "c"))
            .build_status(BuildStatus::Completed)
            .shared_build_option(|build| build.fetchable = true);
        parent_waiting_on(fixture, 1, &[&path('b', "b"), &path('c', "c")])
            .into_database()
            .await
    }

    async fn candidates(db: &TestDatabase, reported: &[&str]) -> Vec<ParentWithPendingInput> {
        let mut ids = Vec::new();
        for key in reported {
            ids.push(db.id_of(key).await);
        }
        let txn = db.connection().begin().await.unwrap();
        let found = find_startable_parent_builds(&txn, &ids).await.unwrap();
        txn.rollback().await.unwrap();
        found
    }

    #[tokio::test]
    async fn a_parent_whose_only_blocking_input_reported_is_a_candidate() {
        let db = one_reported_input_and_one_fetchable().await;
        let (a, a_build, b) = (
            db.id_of(&path('a', "a")).await,
            db.shared_build(&path('a', "a")).await.id,
            db.id_of(&path('b', "b")).await,
        );

        assert_eq!(
            candidates(&db, &[&path('b', "b")]).await,
            vec![ParentWithPendingInput {
                derivation: a,
                derivation_build: a_build,
                pending_input: b,
            }]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_parent_with_two_uploading_inputs_is_not_assigned_early() {
        let fixture = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&path('b', "b"))
            .build_status(BuildStatus::Building)
            .derivation(&path('c', "c"))
            .build_status(BuildStatus::Building);
        let db = parent_waiting_on(fixture, 2, &[&path('b', "b"), &path('c', "c")])
            .into_database()
            .await;

        assert_eq!(
            candidates(&db, &[&path('b', "b"), &path('c', "c")]).await,
            vec![]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn an_unwanted_or_unprobed_parent_is_not_a_candidate() {
        let db = one_reported_input_and_one_fetchable().await;
        let a = db.id_of(&path('a', "a")).await;

        db.execute(&format!(
            "UPDATE derivation_build SET wanted = false WHERE derivation = '{a}'"
        ))
        .await;
        assert_eq!(
            candidates(&db, &[&path('b', "b")]).await,
            vec![],
            "unwanted"
        );

        db.execute(&format!(
            "UPDATE derivation_build SET wanted = true, probed = false WHERE derivation = '{a}'"
        ))
        .await;
        assert_eq!(
            candidates(&db, &[&path('b', "b")]).await,
            vec![],
            "unprobed"
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_parent_whose_probe_answer_was_withdrawn_is_not_a_candidate() {
        let db = one_reported_input_and_one_fetchable().await;
        let a = db.id_of(&path('a', "a")).await;

        db.execute(&format!(
            "UPDATE derivation_build SET probed = true, probed_at = NULL WHERE derivation = '{a}'"
        ))
        .await;

        assert_eq!(candidates(&db, &[&path('b', "b")]).await, vec![]);
        db.finish().await;
    }

    async fn explain_startable_parent_builds_for_derivation(
        db: &TestDatabase,
        reported: &str,
        settings: &str,
    ) -> serde_json::Value {
        let reported = db.id_of(reported).await.into_inner();
        let txn = db.connection().begin().await.unwrap();
        txn.execute_unprepared(settings).await.unwrap();
        let plan: serde_json::Value = txn
            .query_one_raw(STARTABLE_PARENT_BUILDS_QUERY.bind_built(
                format!(
                    "EXPLAIN (FORMAT JSON) {}",
                    STARTABLE_PARENT_BUILDS_QUERY.text()
                ),
                [vec![reported].into(), MAX_PARENT_BUILDS_PER_BATCH.into()],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "QUERY PLAN")
            .unwrap();
        txn.rollback().await.unwrap();
        plan
    }

    #[tokio::test]
    async fn reported_inputs_are_read_through_the_reverse_edge_index() {
        let db = one_reported_input_and_one_fetchable().await;
        let plan = explain_startable_parent_builds_for_derivation(
            &db,
            &path('b', "b"),
            "SET LOCAL enable_seqscan = off",
        )
        .await;

        assert!(
            plan_nodes(&plan[0]["Plan"])
                .iter()
                .any(|node| node["Index Name"] == "idx-derivation_dependency-reverse-pair"),
            "{plan}"
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn the_limit_of_startable_parents_cannot_choose_the_join_order() {
        let db = one_reported_input_and_one_fetchable().await;
        let plan = explain_startable_parent_builds_for_derivation(
            &db,
            &path('b', "b"),
            "SET LOCAL plan_cache_mode = force_generic_plan",
        )
        .await;

        let mut below_limit = &plan[0]["Plan"];
        while matches!(below_limit["Node Type"].as_str(), Some("Limit" | "Sort")) {
            below_limit = below_limit["Plans"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|child| child["Parent Relationship"] == "Outer")
                .expect("a limit or sort node reads an outer input");
        }
        assert_eq!(below_limit["Node Type"], "CTE Scan", "{plan}");
        db.finish().await;
    }

    fn plan_nodes(node: &serde_json::Value) -> Vec<&serde_json::Value> {
        let mut nodes = vec![node];
        for child in node["Plans"].as_array().into_iter().flatten() {
            nodes.extend(plan_nodes(child));
        }
        nodes
    }
}
