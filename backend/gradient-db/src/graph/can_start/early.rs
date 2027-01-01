/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::graph::predicates::{
    builds_with_unneeded_output_predicate, drv_present_predicate, inputs_cached_predicate,
    inputs_recorded_predicate, probe_answer_withdrawn,
};
use crate::graph::promotion::{returned_derivations, transitions_from};
use crate::sql::StatusWrite;
use crate::status::TransitionChange;
use gradient_entity::build::BuildStatus;
use gradient_types::{DerivationBuildId, DerivationId};
use sea_orm::{ConnectionTrait, DbErr};
use uuid::Uuid;

use super::lock::ids;

pub const MAX_PARENT_BUILDS_PER_BATCH: i64 = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentWithPendingInputs {
    pub derivation: DerivationId,
    pub derivation_build: DerivationBuildId,
    pub pending_inputs: Vec<DerivationId>,
}

// The CTE fence can keep ORDER BY and LIMIT outside the join order. The query planner can scan the whole table in index order to return the first rows fast when the fence is absent.
fn startable_builds_cte(candidates: &str) -> String {
    format!(
        "WITH startable_parent_builds AS MATERIALIZED (\
         SELECT p.derivation, p.id AS derivation_build, pending.inputs AS pending_inputs \
         FROM ({candidates}) parent \
         JOIN derivation_build p ON p.derivation = parent.derivation \
         CROSS JOIN LATERAL (\
           SELECT array_agg(i.dependency ORDER BY i.dependency) AS inputs \
           FROM derivation_dependency i \
           JOIN derivation_build dep ON dep.derivation = i.dependency \
           WHERE i.derivation = p.derivation \
             AND i.dependency = ANY($2::uuid[]) \
             AND NOT dep.fetchable \
             AND NOT {unneeded_output}) pending \
         WHERE p.status = {created} \
           AND p.blocking_deps BETWEEN 1 AND cardinality($2::uuid[]) \
           AND cardinality(pending.inputs) = p.blocking_deps \
           AND pending.inputs && $1::uuid[] \
           AND p.wanted AND p.probed AND NOT p.cache_available AND NOT {withdrawn} \
           AND {inputs_recorded} \
           AND EXISTS (SELECT 1 FROM build_job bj WHERE bj.derivation = p.derivation AND NOT bj.aborted OFFSET 0) \
           AND NOT EXISTS (SELECT 1 FROM cluster_member m WHERE m.derivation_build = p.id) \
           AND {drv_present} \
           AND {inputs_cached})",
        unneeded_output = builds_with_unneeded_output_predicate("i", "dep"),
        created = crate::sql::status::build(BuildStatus::Created),
        inputs_recorded = inputs_recorded_predicate("p"),
        drv_present = drv_present_predicate("p"),
        inputs_cached = inputs_cached_predicate("p"),
        withdrawn = probe_answer_withdrawn("p"),
    )
}

crate::sql_fn! {
    STARTABLE_PARENT_BUILDS_QUERY = || format!(
        "{startable} \
         SELECT derivation, derivation_build, pending_inputs FROM startable_parent_builds \
         ORDER BY derivation \
         LIMIT $3",
        startable = startable_builds_cte(
            "SELECT DISTINCT e.derivation FROM derivation_dependency e \
             WHERE e.dependency = ANY($1::uuid[])"
        ),
    ),
        params = [
            DerivationIds(64),
            DerivationIds(64),
            Int(MAX_PARENT_BUILDS_PER_BATCH)
        ],
        tier = Bulk;
}

pub async fn find_startable_parent_builds(
    txn: &impl ConnectionTrait,
    reported: &[DerivationId],
    other_derivations_on_worker: &[DerivationId],
) -> anyhow::Result<Vec<ParentWithPendingInputs>> {
    if reported.is_empty() {
        return Ok(Vec::new());
    }

    let mut pending: Vec<DerivationId> = [reported, other_derivations_on_worker].concat();
    pending.sort_unstable();
    pending.dedup();
    txn.query_all_raw(STARTABLE_PARENT_BUILDS_QUERY.bind([
        ids(reported),
        ids(&pending),
        MAX_PARENT_BUILDS_PER_BATCH.into(),
    ]))
    .await?
    .iter()
    .map(|row| {
        let pending_inputs: Vec<Uuid> = row.try_get("", "pending_inputs")?;
        Ok(ParentWithPendingInputs {
            derivation: DerivationId::new(row.try_get::<Uuid>("", "derivation")?),
            derivation_build: DerivationBuildId::new(row.try_get::<Uuid>("", "derivation_build")?),
            pending_inputs: pending_inputs.into_iter().map(DerivationId::new).collect(),
        })
    })
    .collect()
}

crate::sql_fn! {
    QUEUE_CREATED_BUILDS_QUERY = || format!(
        "{startable} \
         UPDATE derivation_build db \
         SET status = {queued}, queued_at = coalesce(db.queued_at, now() AT TIME ZONE 'UTC'), \
             updated_at = (now() AT TIME ZONE 'UTC') \
         FROM startable_parent_builds s \
         WHERE db.id = s.derivation_build AND db.status = {created} \
         RETURNING db.derivation",
        startable = startable_builds_cte("SELECT unnest($1::uuid[]) AS derivation"),
        queued = crate::sql::status::to(BuildStatus::QUEUE),
        created = crate::sql::status::build(BuildStatus::Created),
    ),
        params = [DerivationIds(64), DerivationIds(64)],
        tier = Bulk,
        status_write = StatusWrite::build(BuildStatus::QUEUE);
}

pub async fn queue_created_builds(
    txn: &impl ConnectionTrait,
    derivations: &[DerivationId],
) -> Result<Vec<TransitionChange>, DbErr> {
    let rows = txn
        .query_all_raw(QUEUE_CREATED_BUILDS_QUERY.bind([ids(derivations), ids(derivations)]))
        .await?;

    Ok(transitions_from(
        returned_derivations(rows),
        BuildStatus::Created,
        BuildStatus::Queued,
    ))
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

    async fn candidates(db: &TestDatabase, reported: &[&str]) -> Vec<ParentWithPendingInputs> {
        candidates_beside(db, reported, &[]).await
    }

    async fn candidates_beside(
        db: &TestDatabase,
        reported: &[&str],
        others: &[&str],
    ) -> Vec<ParentWithPendingInputs> {
        let mut ids = Vec::new();
        for key in reported.iter().chain(others) {
            ids.push(db.id_of(key).await);
        }
        let (reported, others) = ids.split_at(reported.len());
        let txn = db.connection().begin().await.unwrap();
        let found = find_startable_parent_builds(&txn, reported, others)
            .await
            .unwrap();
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
            vec![ParentWithPendingInputs {
                derivation: a,
                derivation_build: a_build,
                pending_inputs: vec![b],
            }]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_parent_with_two_pending_inputs_needs_both_on_the_worker() {
        let fixture = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&path('b', "b"))
            .build_status(BuildStatus::Building)
            .derivation(&path('c', "c"))
            .build_status(BuildStatus::Building);
        let db = parent_waiting_on(fixture, 2, &[&path('b', "b"), &path('c', "c")])
            .into_database()
            .await;
        let (b, c) = (path('b', "b"), path('c', "c"));
        let mut inputs = vec![db.id_of(&b).await, db.id_of(&c).await];
        inputs.sort_unstable();

        assert_eq!(candidates(&db, &[&b]).await, vec![]);
        for found in [
            candidates(&db, &[&b, &c]).await,
            candidates_beside(&db, &[&b], &[&c]).await,
        ] {
            let found: Vec<_> = found.into_iter().map(|p| p.pending_inputs).collect();
            assert_eq!(found, vec![inputs.clone()]);
        }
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
    async fn a_parent_in_a_cluster_job_is_not_a_candidate() {
        let db = one_reported_input_and_one_fetchable().await;
        let build = db.shared_build(&path('a', "a")).await.id;

        db.execute(&format!(
            "WITH cluster AS (\
               INSERT INTO cluster_job (id, retry_budget, created_at, updated_at) \
               VALUES (gen_random_uuid(), 0, now(), now()) RETURNING id) \
             INSERT INTO cluster_member (id, cluster_job, derivation_build, role) \
             SELECT gen_random_uuid(), id, '{build}', 'left' FROM cluster"
        ))
        .await;

        assert_eq!(candidates(&db, &[&path('b', "b")]).await, vec![]);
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
                [
                    vec![reported].into(),
                    vec![reported].into(),
                    MAX_PARENT_BUILDS_PER_BATCH.into(),
                ],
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
    async fn build_jobs_of_each_startable_parent_are_read_by_a_subplan() {
        let db = one_reported_input_and_one_fetchable().await;
        let plan = explain_startable_parent_builds_for_derivation(
            &db,
            &path('b', "b"),
            "SET LOCAL plan_cache_mode = force_generic_plan",
        )
        .await;

        assert!(
            plan_nodes(&plan[0]["Plan"])
                .into_iter()
                .filter(|node| node["Parent Relationship"] == "SubPlan")
                .flat_map(plan_nodes)
                .any(|node| node["Relation Name"] == "build_job"),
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
