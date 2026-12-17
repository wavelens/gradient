/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::{DerivationId, EvaluationId};
use sea_orm::{ConnectionTrait, DbErr, QueryResult};
use uuid::Uuid;

use crate::IN_CHUNK_SIZE;
use crate::scheduling::dependency_graph::{DependencyGraph, EvaluationDerivation};

crate::sql! {
    LOAD_DERIVATIONS_FOR_EVALUATION_PAGE = r#"
SELECT d.id, d.hash, d.name, d.inputs_recorded
FROM build_job j
JOIN derivation d ON d.id = j.derivation
WHERE j.evaluation = $1 AND j.derivation > $2
ORDER BY j.derivation
LIMIT $3
"#,
        params = [EvaluationId, DerivationId, Int(30_000)],
        tier = Bulk,
        budget = crate::sql::Budget::bulk().buffers(150_000).because(
            "Evaluation derivations joined with build jobs enter memory at startup as a page of 30,000 rows. Rows access about 3 buffers each."
        );

    DERIVATION_ROWS_BY_ID = "SELECT id, hash, name, inputs_recorded FROM derivation WHERE id = ANY($1::uuid[])",
        params = [DerivationIds(64)],
        tier = Bulk;

    BUILD_TIME_DEPENDENCY_EDGES_QUERY = r#"
SELECT derivation, dependency
FROM derivation_dependency
WHERE derivation = ANY($1::uuid[]) AND kind IN (0, 2)
"#,
        params = [DerivationIds(64)],
        tier = Bulk;
}

fn non_terminal_evaluation_ids_sql() -> String {
    format!(
        "SELECT id FROM evaluation WHERE status NOT IN ({})",
        crate::sql::status::eval_in(&EvaluationStatus::TERMINAL)
    )
}

const DERIVATION_RECORDED_STATUSES: [EvaluationStatus; 2] =
    [EvaluationStatus::Building, EvaluationStatus::Waiting];

fn recorded_evaluation_ids_sql() -> String {
    format!(
        "SELECT id FROM evaluation WHERE status IN ({})",
        crate::sql::status::eval_in(&DERIVATION_RECORDED_STATUSES)
    )
}

fn unfinished_evaluation_ids_sql() -> String {
    format!(
        "SELECT id FROM evaluation WHERE id = ANY($1::uuid[]) AND status NOT IN ({})",
        crate::sql::status::eval_in(&EvaluationStatus::TERMINAL)
    )
}

crate::sql_fn! {
    NON_TERMINAL_EVALUATION_IDS_QUERY = non_terminal_evaluation_ids_sql,
        params = [],
        tier = Sweep;

    RECORDED_EVALUATION_IDS_QUERY = recorded_evaluation_ids_sql,
        params = [],
        tier = Sweep;

    UNFINISHED_EVALUATION_IDS_QUERY = unfinished_evaluation_ids_sql,
        params = [EvaluationIds(64)],
        tier = Bulk;
}

pub async fn load_in_flight_evaluations(
    db: &impl ConnectionTrait,
    graph: &DependencyGraph,
) -> Result<(), DbErr> {
    for evaluation in unfinished_evaluation_ids(db).await? {
        load_evaluation_derivations(db, graph, evaluation).await?;
    }
    Ok(())
}

pub async fn load_missing_in_flight_evaluations(
    db: &impl ConnectionTrait,
    graph: &DependencyGraph,
) -> Result<(), DbErr> {
    let held = graph.evaluation_ids();
    for row in db
        .query_all_raw(RECORDED_EVALUATION_IDS_QUERY.bind([]))
        .await?
    {
        let evaluation = EvaluationId::new(row.try_get("", "id")?);
        if !held.contains(&evaluation) {
            load_evaluation_derivations(db, graph, evaluation).await?;
        }
    }
    Ok(())
}

pub async fn unfinished_evaluation_ids(
    db: &impl ConnectionTrait,
) -> Result<HashSet<EvaluationId>, DbErr> {
    db.query_all_raw(NON_TERMINAL_EVALUATION_IDS_QUERY.bind([]))
        .await?
        .iter()
        .map(|row| Ok(EvaluationId::new(row.try_get("", "id")?)))
        .collect()
}

pub async fn load_finished_or_deleted_evaluation_ids(
    db: &impl ConnectionTrait,
    graph: &DependencyGraph,
) -> Result<HashSet<EvaluationId>, DbErr> {
    let mut held_evaluation_ids = graph.evaluation_ids();
    let ids: Vec<Uuid> = held_evaluation_ids
        .iter()
        .map(|id| id.into_inner())
        .collect();
    for chunk in ids.chunks(IN_CHUNK_SIZE) {
        for row in db
            .query_all_raw(UNFINISHED_EVALUATION_IDS_QUERY.bind([chunk.to_vec().into()]))
            .await?
        {
            held_evaluation_ids.remove(&EvaluationId::new(row.try_get("", "id")?));
        }
    }
    Ok(held_evaluation_ids)
}

pub async fn load_evaluation_derivations(
    db: &impl ConnectionTrait,
    graph: &DependencyGraph,
    evaluation: EvaluationId,
) -> Result<usize, DbErr> {
    let mut loaded = 0;
    let mut requested = HashSet::new();
    let mut dependencies = HashSet::new();
    let mut after = DerivationId::new(Uuid::nil());
    loop {
        let page = load_derivation_page_after_id(db, evaluation, after).await?;
        let Some(last) = page.last() else { break };
        after = last.id;
        let full_page = page.len() == IN_CHUNK_SIZE;
        loaded += page.len();
        requested.extend(page.iter().map(|derivation| derivation.id));
        dependencies.extend(load_build_dependencies(db, graph, Some(evaluation), page).await?);
        if !full_page {
            break;
        }
    }

    loop {
        let missing: Vec<DerivationId> = graph
            .derivations_to_load(dependencies.drain())
            .into_iter()
            .filter(|&derivation| requested.insert(derivation))
            .collect();
        if missing.is_empty() {
            return Ok(loaded);
        }
        for chunk in missing.chunks(IN_CHUNK_SIZE) {
            let rows = fetch_missing_derivations(db, chunk).await?;
            loaded += rows.len();
            dependencies.extend(load_build_dependencies(db, graph, None, rows).await?);
        }
    }
}

async fn load_derivation_page_after_id(
    db: &impl ConnectionTrait,
    evaluation: EvaluationId,
    after: DerivationId,
) -> Result<Vec<EvaluationDerivation>, DbErr> {
    let page_size = i64::try_from(IN_CHUNK_SIZE).unwrap_or(i64::MAX);
    db.query_all_raw(LOAD_DERIVATIONS_FOR_EVALUATION_PAGE.bind([
        evaluation.into_inner().into(),
        after.into_inner().into(),
        page_size.into(),
    ]))
    .await?
    .iter()
    .map(evaluation_derivation_from_row)
    .collect()
}

async fn fetch_missing_derivations(
    db: &impl ConnectionTrait,
    derivations: &[DerivationId],
) -> Result<Vec<EvaluationDerivation>, DbErr> {
    let ids: Vec<Uuid> = derivations.iter().map(|id| id.into_inner()).collect();
    db.query_all_raw(DERIVATION_ROWS_BY_ID.bind([ids.into()]))
        .await?
        .iter()
        .map(evaluation_derivation_from_row)
        .collect()
}

async fn load_build_dependencies(
    db: &impl ConnectionTrait,
    graph: &DependencyGraph,
    evaluation: Option<EvaluationId>,
    mut derivations: Vec<EvaluationDerivation>,
) -> Result<Vec<DerivationId>, DbErr> {
    if derivations.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = derivations.iter().map(|d| d.id.into_inner()).collect();
    let mut dependencies_by_derivation: HashMap<DerivationId, Vec<DerivationId>> = HashMap::new();
    for row in db
        .query_all_raw(BUILD_TIME_DEPENDENCY_EDGES_QUERY.bind([ids.into()]))
        .await?
    {
        dependencies_by_derivation
            .entry(DerivationId::new(row.try_get("", "derivation")?))
            .or_default()
            .push(DerivationId::new(row.try_get("", "dependency")?));
    }

    let mut seen = Vec::new();
    for derivation in &mut derivations {
        derivation.build_dependency_ids = dependencies_by_derivation
            .remove(&derivation.id)
            .unwrap_or_default();
        seen.extend_from_slice(&derivation.build_dependency_ids);
    }
    graph.add_derivations(evaluation, &derivations);
    Ok(seen)
}

fn evaluation_derivation_from_row(row: &QueryResult) -> Result<EvaluationDerivation, DbErr> {
    Ok(EvaluationDerivation {
        id: DerivationId::new(row.try_get("", "id")?),
        hash: row.try_get("", "hash")?,
        name: row.try_get("", "name")?,
        drv_file_reported: row.try_get("", "inputs_recorded")?,
        build_dependency_ids: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduling::build_input_closure::input_closure_rows_after_commit;
    use gradient_fixtures::shape::{Shape, shape};
    use std::collections::BTreeSet;

    fn drv(n: usize) -> String {
        format!("/nix/store/{n:032}-d{n}.drv")
    }

    async fn sql_closure_ids(
        db: &impl ConnectionTrait,
        builds: &[DerivationId],
    ) -> HashMap<DerivationId, BTreeSet<DerivationId>> {
        let mut closures: HashMap<DerivationId, BTreeSet<DerivationId>> = builds
            .iter()
            .map(|&build| (build, BTreeSet::new()))
            .collect();
        for row in input_closure_rows_after_commit(db, &DependencyGraph::default(), builds)
            .await
            .unwrap()
        {
            if let Some(derivation) = row.derivation {
                closures.entry(row.build).or_default().insert(derivation);
            }
        }
        closures
    }

    fn graph_closure_ids(
        graph: &DependencyGraph,
        build: DerivationId,
    ) -> Option<BTreeSet<DerivationId>> {
        Some(
            graph
                .reachable_build_derivations(build)?
                .into_iter()
                .map(|derivation| derivation.id)
                .collect(),
        )
    }

    #[tokio::test]
    async fn a_loaded_evaluation_answers_like_a_recorded_one() {
        let [e1, e2, e3] = [(); 3].map(|()| EvaluationId::now_v7());
        let [r1, r2, r3, x, y, z, v, w] = [1, 2, 3, 4, 5, 6, 7, 8].map(drv);
        let db = shape()
            .evaluation(e1)
            .derivation(&r1)
            .inputs_recorded()
            .job()
            .depends_on(&x)
            .runtime_depends_on(&w)
            .derivation(&x)
            .inputs_recorded()
            .job()
            .depends_on(&y)
            .derivation(&y)
            .inputs_recorded()
            .job()
            .depends_on(&z)
            .derivation(&z)
            .inputs_recorded()
            .job()
            .derivation(&w)
            .inputs_recorded()
            .job()
            .evaluation(e2)
            .derivation(&r2)
            .inputs_recorded()
            .job()
            .depends_on(&x)
            .both_depends_on(&v)
            .derivation(&x)
            .job()
            .derivation(&v)
            .inputs_recorded()
            .job()
            .evaluation(e3)
            .derivation(&r3)
            .inputs_recorded()
            .job()
            .depends_on(&y)
            .into_database()
            .await;
        let connection = db.connection();
        let graph = DependencyGraph::default();

        let loaded = load_evaluation_derivations(&connection, &graph, e2)
            .await
            .unwrap();

        assert_eq!(loaded, 5, "R2, X and V of E2, then Y and Z below X");
        assert_eq!(graph.len(), 5);
        assert_eq!(graph.evaluation_ids(), HashSet::from([e2]));
        let mut members = Vec::new();
        for path in [&r2, &x, &v] {
            members.push(db.id_of(path).await);
        }
        let sql = sql_closure_ids(&connection, &members).await;
        for member in members {
            assert_eq!(
                graph_closure_ids(&graph, member).as_ref(),
                Some(&sql[&member]),
                "closure of {member}"
            );
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn only_unfinished_evaluations_are_loaded_at_start() {
        let (running, finished) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = shape()
            .evaluation(running)
            .derivation(&drv(1))
            .inputs_recorded()
            .job()
            .evaluation(finished)
            .evaluation_status(EvaluationStatus::Completed)
            .derivation(&drv(2))
            .inputs_recorded()
            .job()
            .into_database()
            .await;
        let graph = DependencyGraph::default();

        load_in_flight_evaluations(&db.connection(), &graph)
            .await
            .unwrap();

        assert_eq!(graph.evaluation_ids(), HashSet::from([running]));
        assert_eq!(graph.len(), 1);
        db.finish().await;
    }

    #[tokio::test]
    async fn a_later_pass_loads_recorded_evaluations_of_other_servers() {
        let [held, recorded_elsewhere, still_recording] = [(); 3].map(|()| EvaluationId::now_v7());
        let db = shape()
            .evaluation(held)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(&drv(1))
            .inputs_recorded()
            .job()
            .evaluation(recorded_elsewhere)
            .evaluation_status(EvaluationStatus::Waiting)
            .derivation(&drv(2))
            .inputs_recorded()
            .job()
            .evaluation(still_recording)
            .evaluation_status(EvaluationStatus::EvaluatingDerivation)
            .derivation(&drv(3))
            .inputs_recorded()
            .job()
            .into_database()
            .await;
        let graph = DependencyGraph::default();
        load_evaluation_derivations(&db.connection(), &graph, held)
            .await
            .unwrap();

        load_missing_in_flight_evaluations(&db.connection(), &graph)
            .await
            .unwrap();

        assert_eq!(
            graph.evaluation_ids(),
            HashSet::from([held, recorded_elsewhere])
        );
        assert_eq!(graph.len(), 2);
        db.finish().await;
    }

    #[tokio::test]
    async fn cleanup_removes_only_finished_or_deleted_evaluations_it_asked_about() {
        let [running, finished, deleted, started_after_the_query] =
            [(); 4].map(|()| EvaluationId::now_v7());
        let db = shape()
            .evaluation(running)
            .evaluation(finished)
            .evaluation_status(EvaluationStatus::Completed)
            .into_database()
            .await;
        let graph = DependencyGraph::default();
        let member = |n: u128| EvaluationDerivation {
            id: DerivationId::new(Uuid::from_u128(n)),
            hash: format!("{n:032}"),
            name: format!("d{n}"),
            drv_file_reported: true,
            build_dependency_ids: Vec::new(),
        };
        for (n, evaluation) in (1..).zip([running, finished, deleted]) {
            graph.add_derivations(Some(evaluation), &[member(n)]);
        }

        let finished_or_deleted = load_finished_or_deleted_evaluation_ids(&db.connection(), &graph)
            .await
            .unwrap();
        graph.add_derivations(Some(started_after_the_query), &[member(4)]);
        graph.remove_evaluations_and_unreachable_derivations(&finished_or_deleted);

        assert_eq!(finished_or_deleted, HashSet::from([finished, deleted]));
        assert_eq!(
            graph.evaluation_ids(),
            HashSet::from([running, started_after_the_query])
        );
        assert_eq!(graph.len(), 2);
        db.finish().await;
    }

    struct RandomShape {
        members: Vec<usize>,
        stub_node_indexes: HashSet<usize>,
        evaluation: EvaluationId,
    }

    fn next_random(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = *state;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn add_random_shape(mut fixture: Shape, seed: u64, first: usize) -> (Shape, RandomShape) {
        const DERIVATIONS: usize = 40;
        let mut state = seed;
        let mut chance = |percent: u64| next_random(&mut state) % 100 < percent;
        let (evaluation, other) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let mut random = RandomShape {
            members: Vec::new(),
            stub_node_indexes: HashSet::new(),
            evaluation,
        };
        let mut owner = Vec::with_capacity(DERIVATIONS);
        for node in first..first + DERIVATIONS {
            owner.push(if chance(60) {
                random.members.push(node);
                Some(evaluation)
            } else if chance(50) {
                Some(other)
            } else {
                None
            });
            if chance(10) {
                random.stub_node_indexes.insert(node);
            }
        }
        for evaluation in [evaluation, other] {
            fixture = fixture.evaluation(evaluation);
        }
        for (node, owner) in (first..).zip(owner) {
            if let Some(owner) = owner {
                fixture = fixture.evaluation(owner);
            }
            fixture = fixture.derivation(&drv(node));
            if owner.is_some() {
                fixture = fixture.job();
            }
            if random.stub_node_indexes.contains(&node) {
                continue;
            }
            fixture = fixture.inputs_recorded();
            for dependency in first..node {
                fixture = match next_random(&mut state) % 20 {
                    0 | 1 => fixture.depends_on(&drv(dependency)),
                    2 => fixture.runtime_depends_on(&drv(dependency)),
                    3 => fixture.both_depends_on(&drv(dependency)),
                    _ => fixture,
                };
            }
        }
        (fixture, random)
    }

    #[tokio::test]
    async fn the_load_and_the_sql_walk_agree_on_random_graphs() {
        let mut fixture = shape();
        let mut shapes = Vec::new();
        for (seed, first) in (0..50).zip((0..).step_by(100)) {
            let random;
            (fixture, random) = add_random_shape(fixture, seed, first);
            shapes.push(random);
        }
        let db = fixture.into_database().await;
        let connection = db.connection();
        let (mut unknown_closures, mut deep_closures) = (0, 0);

        for (seed, random) in shapes.iter().enumerate() {
            let graph = DependencyGraph::default();
            load_evaluation_derivations(&connection, &graph, random.evaluation)
                .await
                .unwrap();
            let mut members = Vec::new();
            for &node in &random.members {
                members.push(db.id_of(&drv(node)).await);
            }
            let stub_derivation_ids: HashSet<DerivationId> = {
                let mut ids = HashSet::new();
                for &node in &random.stub_node_indexes {
                    ids.insert(db.id_of(&drv(node)).await);
                }
                ids
            };
            let sql = sql_closure_ids(&connection, &members).await;
            for member in members {
                let closure = &sql[&member];
                let expected = (!stub_derivation_ids.contains(&member)
                    && closure.iter().all(|id| !stub_derivation_ids.contains(id)))
                .then_some(closure);
                assert_eq!(
                    graph_closure_ids(&graph, member).as_ref(),
                    expected,
                    "seed {seed}: closure of {member}"
                );
                match expected {
                    None => unknown_closures += 1,
                    Some(closure) if closure.len() > 2 => deep_closures += 1,
                    Some(_) => {}
                }
            }
        }
        assert!(
            unknown_closures > 0 && deep_closures > 0,
            "the shapes cover unknown ({unknown_closures}) and deep ({deep_closures}) closures"
        );
        db.finish().await;
    }
}
