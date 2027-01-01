/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use crate::graph::predicates::{
    builds_with_unneeded_output_predicate, drv_present_predicate, inputs_recorded_predicate,
    probe_answer_withdrawn,
};
use gradient_entity::build::BuildStatus;
use gradient_types::{DerivationBuildId, DerivationId};
use sea_orm::ConnectionTrait;
use uuid::Uuid;

use super::lock::ids;

pub const MAX_LATER_BUILD_LEVELS: i64 = 4;
const MAX_WAITING_BUILDS_PER_RUNNING_BUILD: i64 = 8;
const MAX_PARENT_EDGES_READ: i64 = 64;
const MAX_INPUT_CHECKS_PER_LEVEL: i64 = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingBuildWithInputs {
    pub running_derivation: DerivationId,
    pub derivation: DerivationId,
    pub derivation_build: DerivationBuildId,
    pub level: i32,
    pub pending_inputs: Vec<DerivationId>,
    pub inputs_not_building: Vec<DerivationId>,
    pub pending_input_paths: Vec<String>,
}

crate::sql_fn! {
    DEPENDENT_BUILDS_EARLY_INPUT_STATUS_QUERY = || format!(
        "WITH RECURSIVE later AS (\
           SELECT running.id AS running_derivation, 0 AS level, \
             ARRAY[running.id] AS newest, '{{}}'::uuid[] AS found \
           FROM unnest($1::uuid[]) running(id) \
           UNION ALL \
           SELECT later.running_derivation, later.level + 1, next.found, later.found || next.found \
           FROM later CROSS JOIN LATERAL (SELECT ARRAY(\
             SELECT p.derivation \
             FROM (SELECT c.id, c.derivation, c.blocking_deps, c.probed, c.probed_at \
                   FROM (SELECT DISTINCT e.derivation \
                         FROM unnest(later.newest) input(id) CROSS JOIN LATERAL (\
                           SELECT e.derivation FROM derivation_dependency e \
                           WHERE e.dependency = input.id \
                           ORDER BY e.derivation LIMIT $4) e) edge \
                   JOIN derivation_build c ON c.derivation = edge.derivation \
                   WHERE c.status = {created} AND c.blocking_deps > 0 \
                     AND c.wanted AND c.probed AND NOT c.cache_available AND NOT {withdrawn} \
                     AND c.derivation <> ALL(later.found) \
                   ORDER BY c.blocking_deps, c.derivation \
                   LIMIT $6) p \
             WHERE NOT EXISTS (SELECT 1 FROM derivation_dependency i \
                 JOIN derivation_build dep ON dep.derivation = i.dependency \
                 WHERE i.derivation = p.derivation \
                   AND NOT dep.fetchable AND NOT {unneeded_output} \
                   AND dep.status <> {building} \
                   AND dep.id <> ALL($2::uuid[]) \
                   AND dep.derivation <> ALL(later.found)) \
               AND {inputs_recorded} \
               AND EXISTS (SELECT 1 FROM build_job bj WHERE bj.derivation = p.derivation AND NOT bj.aborted OFFSET 0) \
               AND NOT EXISTS (SELECT 1 FROM cluster_member m WHERE m.derivation_build = p.id) \
               AND {drv_present} \
             ORDER BY p.blocking_deps, p.derivation \
             LIMIT $5 - cardinality(later.found)) AS found OFFSET 0) next \
           WHERE later.level < $3 AND cardinality(later.newest) > 0 \
             AND cardinality(later.found) < $5), \
         nearest AS MATERIALIZED (\
           SELECT later.running_derivation, later.level, build.derivation \
           FROM later CROSS JOIN LATERAL unnest(later.newest) build(derivation) \
           WHERE later.level > 0), \
         waiting AS MATERIALIZED (\
           SELECT build.derivation, p.id, pending.inputs, pending.not_building, pending.paths \
           FROM (SELECT DISTINCT derivation FROM nearest) build \
           JOIN derivation_build p ON p.derivation = build.derivation \
           CROSS JOIN LATERAL (\
             SELECT array_agg(i.dependency ORDER BY i.dependency) AS inputs, \
               coalesce(array_agg(i.dependency ORDER BY i.dependency) \
                 FILTER (WHERE dep.status <> {building}), '{{}}') AS not_building, \
               bool_and(outputs.known) AS outputs_known, \
               coalesce(string_to_array(string_agg(array_to_string(outputs.paths, ' '), ' '), ' '), '{{}}') AS paths \
             FROM derivation_dependency i \
             JOIN derivation_build dep ON dep.derivation = i.dependency \
             CROSS JOIN LATERAL (\
               SELECT array_agg('/nix/store/' || o.hash || '-' || o.package ORDER BY o.hash) AS paths, \
                 coalesce(bool_and(o.hash IS NOT NULL AND o.package IS NOT NULL), false) AS known \
               FROM derivation_output o WHERE o.derivation = i.dependency) outputs \
             WHERE i.derivation = build.derivation \
               AND NOT dep.fetchable \
               AND NOT {unneeded_output}) pending \
           WHERE pending.outputs_known) \
         SELECT nearest.running_derivation, nearest.derivation, waiting.id AS derivation_build, \
           nearest.level, waiting.inputs, waiting.not_building, waiting.paths, NULL::int AS status \
         FROM nearest JOIN waiting ON waiting.derivation = nearest.derivation \
         UNION ALL \
         SELECT NULL, b.derivation, b.id, 0, '{{}}', '{{}}', '{{}}', b.status \
         FROM derivation_build b \
         WHERE b.id = ANY($2::uuid[]) AND b.wanted",
        unneeded_output = builds_with_unneeded_output_predicate("i", "dep"),
        created = crate::sql::status::build(BuildStatus::Created),
        building = crate::sql::status::build(BuildStatus::Building),
        inputs_recorded = inputs_recorded_predicate("p"),
        drv_present = drv_present_predicate("p"),
        withdrawn = probe_answer_withdrawn("c"),
    ),
        params = [
            DerivationIds(16),
            SharedBuildIds(16),
            Int(MAX_LATER_BUILD_LEVELS),
            Int(MAX_PARENT_EDGES_READ),
            Int(MAX_WAITING_BUILDS_PER_RUNNING_BUILD),
            Int(MAX_INPUT_CHECKS_PER_LEVEL)
        ],
        tier = Bulk;
}

pub async fn find_later_builds_with_status(
    db: &impl ConnectionTrait,
    running: &[DerivationId],
    requested: &[DerivationBuildId],
) -> anyhow::Result<(
    Vec<WaitingBuildWithInputs>,
    HashMap<DerivationBuildId, BuildStatus>,
)> {
    let (mut later, mut wanted_status) = (Vec::new(), HashMap::new());
    if running.is_empty() && requested.is_empty() {
        return Ok((later, wanted_status));
    }

    let requested: Vec<Uuid> = requested.iter().map(|id| id.into_inner()).collect();
    for row in db
        .query_all_raw(DEPENDENT_BUILDS_EARLY_INPUT_STATUS_QUERY.bind([
            ids(running),
            requested.into(),
            MAX_LATER_BUILD_LEVELS.into(),
            MAX_PARENT_EDGES_READ.into(),
            MAX_WAITING_BUILDS_PER_RUNNING_BUILD.into(),
            MAX_INPUT_CHECKS_PER_LEVEL.into(),
        ]))
        .await?
    {
        let derivation_build = DerivationBuildId::new(row.try_get::<Uuid>("", "derivation_build")?);
        if let Some(status) = row.try_get::<Option<i32>>("", "status")? {
            wanted_status.insert(derivation_build, BuildStatus::try_from(status)?);
            continue;
        }
        let derivations = |column: &str| -> anyhow::Result<Vec<DerivationId>> {
            let derivations: Vec<Uuid> = row.try_get("", column)?;
            Ok(derivations.into_iter().map(DerivationId::new).collect())
        };
        later.push(WaitingBuildWithInputs {
            running_derivation: DerivationId::new(row.try_get::<Uuid>("", "running_derivation")?),
            derivation: DerivationId::new(row.try_get::<Uuid>("", "derivation")?),
            derivation_build,
            level: row.try_get("", "level")?,
            pending_inputs: derivations("inputs")?,
            inputs_not_building: derivations("not_building")?,
            pending_input_paths: row.try_get("", "paths")?,
        });
    }
    later.sort_by_key(|build| {
        let waits_for = build.pending_inputs.len();
        let (running, derivation) = (build.running_derivation, build.derivation);
        (build.level, running, waits_for, derivation)
    });
    Ok((later, wanted_status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::{Shape, shape};
    use gradient_types::EvaluationId;

    fn path(key: char) -> String {
        format!("/nix/store/{}-{key}.drv", key.to_string().repeat(32))
    }

    fn output_hash(key: char) -> String {
        format!("{key}0").repeat(16)
    }

    fn waiting_build(shape: Shape, key: char, dependencies: &[char]) -> Shape {
        let build = dependencies.iter().fold(
            shape
                .derivation(&path(key))
                .inputs_recorded()
                .job()
                .probed()
                .drv_cached()
                .output(&output_hash(key)),
            |build, dependency| build.depends_on(&path(*dependency)),
        );
        build.shared_build_option(|build| {
            build.wanted = true;
            build.blocking_deps = i32::try_from(dependencies.len()).unwrap();
        })
    }

    fn building(shape: Shape, key: char) -> Shape {
        shape
            .derivation(&path(key))
            .build_status(BuildStatus::Building)
            .output(&output_hash(key))
    }

    async fn chain_after_a_running_build(length: usize) -> TestDatabase {
        let keys: Vec<char> = "abcdfghij".chars().take(length + 1).collect();
        let first = building(shape().evaluation(EvaluationId::now_v7()), keys[0]);
        keys.windows(2)
            .fold(first, |chain, pair| {
                waiting_build(chain, pair[1], &[pair[0]])
            })
            .into_database()
            .await
    }

    async fn later_builds(db: &TestDatabase, running: char) -> Vec<WaitingBuildWithInputs> {
        let running = db.id_of(&path(running)).await;
        find_later_builds_with_status(&db.connection(), &[running], &[])
            .await
            .unwrap()
            .0
    }

    async fn derivations_of(db: &TestDatabase, keys: &str) -> Vec<DerivationId> {
        let mut derivations = Vec::new();
        for key in keys.chars() {
            derivations.push(db.id_of(&path(key)).await);
        }
        derivations
    }

    #[tokio::test]
    async fn builds_after_a_running_build_are_found_four_levels_deep() {
        let db = chain_after_a_running_build(6).await;

        let found = later_builds(&db, 'a').await;

        let found: Vec<_> = found.iter().map(|b| (b.level, b.derivation)).collect();
        let expected: Vec<_> = (1..).zip(derivations_of(&db, "bcdf").await).collect();
        assert_eq!(found, expected);
        db.finish().await;
    }

    #[tokio::test]
    async fn only_inputs_that_are_not_building_are_listed_apart() {
        let db = chain_after_a_running_build(2).await;
        let chain = derivations_of(&db, "abc").await;

        let found = later_builds(&db, 'a').await;

        assert_eq!(found[0].pending_inputs, [chain[0]]);
        assert_eq!(found[0].inputs_not_building, []);
        assert_eq!(found[1].pending_inputs, [chain[1]]);
        assert_eq!(found[1].inputs_not_building, [chain[1]]);
        assert!(!found[0].pending_input_paths.is_empty());
        db.finish().await;
    }

    #[tokio::test]
    async fn an_unknown_output_path_excludes_the_build_that_needs_it() {
        let db = chain_after_a_running_build(1).await;
        let running = db.id_of(&path('a')).await;
        db.execute(&format!(
            "UPDATE derivation_output SET hash = NULL, package = NULL WHERE derivation = '{running}'"
        ))
        .await;

        assert_eq!(later_builds(&db, 'a').await, []);
        db.finish().await;
    }

    #[tokio::test]
    async fn unwanted_or_cached_builds_end_the_search() {
        let db = chain_after_a_running_build(2).await;
        let next = db.id_of(&path('b')).await;
        for (change, undo) in [
            ("wanted = false", "wanted = true"),
            ("cache_available = true", "cache_available = false"),
            ("probed = false", "probed = true"),
        ] {
            let update =
                |set| format!("UPDATE derivation_build SET {set} WHERE derivation = '{next}'");
            db.execute(&update(change)).await;
            assert_eq!(later_builds(&db, 'a').await, [], "{change}");
            db.execute(&update(undo)).await;
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn the_status_of_requested_builds_is_returned_while_they_are_wanted() {
        let db = chain_after_a_running_build(2).await;
        let next = db.shared_build(&path('b')).await.id;
        let status = |builds: Vec<DerivationBuildId>| {
            let db = &db;
            async move {
                find_later_builds_with_status(&db.connection(), &[], &builds)
                    .await
                    .unwrap()
            }
        };

        let (later, wanted) = status(vec![next]).await;
        assert!(later.is_empty());
        assert_eq!(wanted, HashMap::from([(next, BuildStatus::Created)]));

        db.execute(&format!(
            "UPDATE derivation_build SET wanted = false WHERE id = '{next}'"
        ))
        .await;
        assert!(status(vec![next]).await.1.is_empty());
        db.finish().await;
    }

    #[tokio::test]
    async fn running_builds_are_read_through_the_reverse_edge_index() {
        let db = chain_after_a_running_build(2).await;
        let running = db.id_of(&path('a')).await.into_inner();
        let plan: serde_json::Value = db
            .connection()
            .query_one_raw(DEPENDENT_BUILDS_EARLY_INPUT_STATUS_QUERY.bind_built(
                format!(
                    "EXPLAIN (FORMAT JSON) {}",
                    DEPENDENT_BUILDS_EARLY_INPUT_STATUS_QUERY.text()
                ),
                [
                    vec![running].into(),
                    Vec::<Uuid>::new().into(),
                    MAX_LATER_BUILD_LEVELS.into(),
                    MAX_PARENT_EDGES_READ.into(),
                    MAX_WAITING_BUILDS_PER_RUNNING_BUILD.into(),
                    MAX_INPUT_CHECKS_PER_LEVEL.into(),
                ],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "QUERY PLAN")
            .unwrap();

        assert!(
            plan.to_string()
                .contains("idx-derivation_dependency-reverse-pair"),
            "{plan}"
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn nothing_is_read_without_running_or_requested_builds() {
        let without_connection = sea_orm::DatabaseConnection::default();

        let found = find_later_builds_with_status(&without_connection, &[], &[]).await;

        assert_eq!(found.unwrap(), (Vec::new(), HashMap::new()));
    }
}
