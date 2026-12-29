/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Planner estimates put a recursive CTE at ten times its seed, two orders of magnitude over
//! for these walks. Recursive terms therefore sit in `LATERAL` subqueries behind `OFFSET 0`
//! fences, which leave a nested loop with a per-row index lookup as the sole legal plan.
//! The first step of `open_closure_below_seed_cte_all_seeds` is the exception. It is not recursive
//! and has no fence and PostgreSQL chooses its plan.
//!
//! Keep the set operator at `UNION`, the per-iteration dedup of the frontier. `UNION ALL` walks
//! grow exponential in depth on these diamond-heavy graphs.

use super::predicates::{builder_predicate, open_predicate};
use super::store_path_references::{
    derivation_references, exact_derivation_references, select_runtime_needed_derivations,
};
use crate::sql::{Flag, Query};
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr, TransactionTrait};
use std::ops::Deref;

pub const WALK_WORK_MEM: &str = "SET LOCAL work_mem = '64MB'";
pub const DEFAULT_WORK_MEM: &str = "SET LOCAL work_mem = '4MB'";
pub const WORK_MEM_16MB: &str = "SET LOCAL work_mem = '16MB'";

/// `SET LOCAL` is the sole safe form, reverting with the transaction. Bare `SET`s outlive the
/// walk on a pooled connection. Dedup tables of recursive `UNION`s take their size from the
/// planner's estimate, capped by hash_mem, and cost a zero-fill and an unmap per execution.
/// Walks seeded by the root array declare `DefaultWorkMem` to keep that limit small. Walks that
/// write temporary files to disk at that limit declare `WorkMem16Mb`.
pub fn work_mem(statement: &Query) -> &'static str {
    if statement.flags.contains(&Flag::DefaultWorkMem) {
        DEFAULT_WORK_MEM
    } else if statement.flags.contains(&Flag::WorkMem16Mb) {
        WORK_MEM_16MB
    } else {
        WALK_WORK_MEM
    }
}

pub trait HasOpenTransaction {
    fn open_transaction(&self) -> Option<&DatabaseTransaction>;
}

impl HasOpenTransaction for DatabaseConnection {
    fn open_transaction(&self) -> Option<&DatabaseTransaction> {
        None
    }
}

impl HasOpenTransaction for DatabaseTransaction {
    fn open_transaction(&self) -> Option<&DatabaseTransaction> {
        Some(self)
    }
}

impl HasOpenTransaction for crate::WebDb {
    fn open_transaction(&self) -> Option<&DatabaseTransaction> {
        None
    }
}

impl HasOpenTransaction for crate::CacheDb {
    fn open_transaction(&self) -> Option<&DatabaseTransaction> {
        None
    }
}

impl HasOpenTransaction for crate::WorkerDb {
    fn open_transaction(&self) -> Option<&DatabaseTransaction> {
        self.as_transaction()
    }
}

pub enum WalkTransaction<'a> {
    InCallerTransaction(&'a DatabaseTransaction),
    OwnTransaction(DatabaseTransaction),
}

impl WalkTransaction<'_> {
    pub async fn commit(self) -> Result<(), DbErr> {
        match self {
            Self::InCallerTransaction(_) => Ok(()),
            Self::OwnTransaction(txn) => txn.commit().await,
        }
    }
}

impl Deref for WalkTransaction<'_> {
    type Target = DatabaseTransaction;

    fn deref(&self) -> &DatabaseTransaction {
        match self {
            Self::InCallerTransaction(txn) => txn,
            Self::OwnTransaction(txn) => txn,
        }
    }
}

pub async fn reuse_or_begin_transaction<C>(db: &C) -> Result<WalkTransaction<'_>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction> + HasOpenTransaction,
{
    Ok(match db.open_transaction() {
        Some(txn) => WalkTransaction::InCallerTransaction(txn),
        None => WalkTransaction::OwnTransaction(db.begin().await?),
    })
}

pub async fn begin_walk<'a, C>(db: &'a C, statement: &Query) -> Result<WalkTransaction<'a>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction> + HasOpenTransaction,
{
    let walk = reuse_or_begin_transaction(db).await?;
    walk.execute_unprepared(work_mem(statement)).await?;
    Ok(walk)
}

pub async fn recount_if_drifted<C>(db: &C, drifted: &Query, recount: &Query) -> Result<u64, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction> + HasOpenTransaction,
{
    let walk = begin_walk(db, recount).await?;
    let changed = if walk.query_one_raw(drifted.stmt()).await?.is_some() {
        walk.execute_raw(recount.stmt()).await?.rows_affected()
    } else {
        0
    };
    walk.commit().await?;

    Ok(changed)
}

pub enum ClosureDirection {
    Dependencies,
    WantedBy,
}

pub fn dependency_closure_cte(
    name: &str,
    seed_select: &str,
    direction: ClosureDirection,
) -> String {
    format!(
        "WITH RECURSIVE {}",
        dependency_closure_cte_body(name, seed_select, direction)
    )
}

pub fn dependency_closure_cte_body(
    name: &str,
    seed_select: &str,
    direction: ClosureDirection,
) -> String {
    bounded_dependency_closure_cte_body(name, seed_select, direction, "", Some(""), None)
}

pub fn live_store_path_closure_cte_body(
    name: &str,
    seed_select: &str,
    direction: ClosureDirection,
) -> String {
    bounded_dependency_closure_cte_body_from_runtime_reference_select(
        exact_derivation_references(),
        name,
        seed_select,
        direction,
        "",
        Some(""),
        None,
    )
}

pub fn bounded_dependency_closure_cte_body(
    name: &str,
    seed_select: &str,
    direction: ClosureDirection,
    bound: &str,
    runtime_reference_condition: Option<&str>,
    within: Option<&str>,
) -> String {
    bounded_dependency_closure_cte_body_from_runtime_reference_select(
        derivation_references(),
        name,
        seed_select,
        direction,
        bound,
        runtime_reference_condition,
        within,
    )
}

fn bounded_dependency_closure_cte_body_from_runtime_reference_select(
    references: &str,
    name: &str,
    seed_select: &str,
    direction: ClosureDirection,
    bound: &str,
    runtime_reference_condition: Option<&str>,
    within: Option<&str>,
) -> String {
    let (probe, project) = match direction {
        ClosureDirection::Dependencies => ("e.derivation", "e.dependency"),
        ClosureDirection::WantedBy => ("e.dependency", "e.derivation"),
    };
    let build_step = format!(
        "SELECT {project} AS next FROM derivation_dependency e \
         WHERE {probe} = c.derivation{}",
        and_condition(bound)
    );
    let probe_select = match runtime_reference_condition {
        None => build_step,
        Some(condition) => format!(
            "{build_step} UNION SELECT {project} FROM ({references}) e \
             WHERE {probe} = c.derivation{}",
            and_condition(condition),
        ),
    };
    let step = lateral_step(name, "s.next", &probe_select);
    let step = within_step(step, "t.next", within);
    format!("{name}(derivation) AS ({seed_select} UNION {step})")
}

fn and_condition(condition: &str) -> String {
    if condition.is_empty() {
        String::new()
    } else {
        format!(" AND {condition}")
    }
}

fn within_step(step: String, project: &str, within: Option<&str>) -> String {
    match within {
        None => step,
        Some(set) => format!(
            "SELECT {project} FROM ({step} OFFSET 0) t \
             WHERE EXISTS (SELECT 1 FROM {set} x WHERE x.derivation = t.next)"
        ),
    }
}

fn lateral_step(name: &str, project: &str, probe_select: &str) -> String {
    format!("SELECT {project} FROM {name} c, LATERAL ({probe_select} OFFSET 0) s")
}

pub fn build_input_closure_cte(name: &str, seed_select: &str) -> String {
    format!(
        "WITH RECURSIVE {}",
        bounded_dependency_closure_cte_body(
            name,
            seed_select,
            ClosureDirection::Dependencies,
            "",
            None,
            None,
        )
    )
}

pub fn runtime_closure_cte(name: &str, seed_select: &str) -> String {
    format!(
        "WITH RECURSIVE {}",
        runtime_closure_cte_body(name, seed_select)
    )
}

pub fn runtime_closure_cte_body(name: &str, seed_select: &str) -> String {
    let step = lateral_step(
        name,
        "s.next",
        "SELECT r.referenced AS next FROM store_path_reference r WHERE r.referrer = c.hash",
    );
    format!("{name}(hash) AS ({seed_select} UNION {step})")
}

pub fn eval_closure_cte() -> String {
    format!("WITH RECURSIVE {}", eval_closure_cte_body())
}

pub fn eval_closure_cte_body() -> String {
    dependency_closure_cte_body(
        "closure",
        "SELECT bj.derivation FROM build_job bj WHERE bj.evaluation = $1",
        ClosureDirection::Dependencies,
    )
}

pub fn derivation_is_garbage_collection_root_predicate(derivation: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM build_job bj WHERE bj.derivation = {derivation}) \
         OR EXISTS (SELECT 1 FROM entry_point ep WHERE ep.derivation = {derivation}))"
    )
}

const GC_CANDIDATE_UPWARD_DEPENDENT_WALK_CTE_NAME_SUFFIX: &str = "_upward_dependent_walk";

pub fn build_gc_root_reachability_cte_bodies(name: &str, seed_select: &str) -> String {
    let upward_name = format!("{name}{GC_CANDIDATE_UPWARD_DEPENDENT_WALK_CTE_NAME_SUFFIX}");
    let upward = lateral_step(
        &upward_name,
        "CASE WHEN s.is_root THEN c.derivation ELSE s.next END, s.is_root",
        &format!(
            "SELECT e.derivation AS next, {root} AS is_root \
             FROM (SELECT derivation, dependency FROM derivation_dependency \
                   UNION {references}) e \
             WHERE e.dependency = c.derivation",
            root = derivation_is_garbage_collection_root_predicate("e.derivation"),
            references = exact_derivation_references(),
        ),
    );
    let downward = bounded_dependency_closure_cte_body_from_runtime_reference_select(
        exact_derivation_references(),
        name,
        &format!("SELECT derivation FROM {upward_name} WHERE has_direct_root_dependent"),
        ClosureDirection::Dependencies,
        "",
        Some(""),
        Some(&upward_name),
    );
    format!(
        "{upward_name}(derivation, has_direct_root_dependent) AS (\
         SELECT seed.derivation, false FROM ({seed_select}) seed(derivation) \
         UNION {upward} WHERE NOT c.has_direct_root_dependent), {downward}"
    )
}

pub fn open_closure_cte(name: &str, seed_select: &str) -> String {
    format!(
        "WITH RECURSIVE {}",
        open_closure_cte_body(name, seed_select, None)
    )
}

pub fn open_closure_cte_body(name: &str, seed_select: &str, within: Option<&str>) -> String {
    open_closure_cte_body_until(name, seed_select, within, "")
}

pub fn open_closure_cte_body_until(
    name: &str,
    seed_select: &str,
    within: Option<&str>,
    stop_at: &str,
) -> String {
    closure_cte_body(
        name,
        seed_select,
        within,
        stop_at,
        &builder_predicate("dep", "w"),
        None,
    )
}

pub fn need_closure_cte_body(name: &str, seed_select: &str) -> String {
    closure_cte_body(
        name,
        seed_select,
        None,
        "",
        &crate::graph::predicates::builds_once_wanted_predicate("dep", "w"),
        None,
    )
}

pub fn need_walk_dependency_recursive_cte_body_until_after_index_lookup(
    name: &str,
    seed_select: &str,
    within: Option<&str>,
    stop_at: &str,
    render_stop_condition: &dyn Fn(&str) -> String,
) -> String {
    closure_cte_body(
        name,
        seed_select,
        within,
        stop_at,
        &crate::graph::predicates::builds_once_wanted_predicate("dep", "w"),
        Some(render_stop_condition),
    )
}

pub fn open_closure_below_seed_cte_until(
    name: &str,
    seed_select: &str,
    unnamed_start_select: Option<&str>,
    stop_at: &str,
) -> String {
    let seed_name = format!("{name}_seed");
    let mut first_step = format!(
        "SELECT c.evaluation, s.derivation, s.builder FROM listed_open_needs c, \
         LATERAL (SELECT dep.derivation, ({builder}) AS builder FROM derivation_build dep \
                  JOIN derivation w ON w.id = dep.derivation \
                  WHERE dep.derivation = c.derivation AND {open} AND NOT ({stop_at}) OFFSET 0) s",
        builder = builder_predicate("dep", "w"),
        open = open_predicate("dep"),
    );
    if let Some(unnamed_start) = unnamed_start_select {
        first_step = format!("{first_step} UNION {unnamed_start}");
    }
    format!(
        "WITH RECURSIVE {seed_name}(evaluation, derivation, builder) AS MATERIALIZED ({seed_select}), \
         listed_open_needs(evaluation, derivation) AS MATERIALIZED (\
           SELECT DISTINCT c.evaluation, s.next FROM {seed_name} c, \
           LATERAL (SELECT e.dependency AS next FROM derivation_dependency e \
                    WHERE c.builder AND e.derivation = c.derivation \
                    UNION ALL SELECT rt.dependency FROM ({runtime}) rt OFFSET 0) s), \
         {walk}",
        runtime = select_runtime_needed_derivations("c.derivation"),
        walk = open_closure_cte_body_until(name, &first_step, None, stop_at),
    )
}

pub fn open_closure_below_seed_cte_all_seeds(
    name: &str,
    seed_select: &str,
    stop_at: &str,
) -> String {
    let seed_name = format!("{name}_seed");
    let first_step = format!(
        "SELECT c.evaluation, dep.derivation, ({builder}) FROM listed_open_needs c \
         JOIN derivation_build dep ON dep.derivation = c.derivation \
         JOIN derivation w ON w.id = dep.derivation \
         WHERE {open} AND NOT ({stop_at})",
        builder = builder_predicate("dep", "w"),
        open = open_predicate("dep"),
    );
    format!(
        "WITH RECURSIVE {seed_name}(evaluation, derivation, builder) AS MATERIALIZED ({seed_select}), \
         listed_open_needs(evaluation, derivation) AS MATERIALIZED (\
           SELECT c.evaluation, e.dependency FROM {seed_name} c \
           JOIN derivation_dependency e ON e.derivation = c.derivation WHERE c.builder \
           UNION SELECT c.evaluation, rt.dependency FROM {seed_name} c \
           JOIN derivation_build seed_build ON seed_build.derivation = c.derivation \
                AND seed_build.missing_runtime_deps > 0 \
           CROSS JOIN LATERAL ({runtime}) rt), \
         {walk}",
        runtime = select_runtime_needed_derivations("c.derivation"),
        walk = open_closure_cte_body_until(name, &first_step, None, stop_at),
    )
}

fn closure_cte_body(
    name: &str,
    seed_select: &str,
    within: Option<&str>,
    stop_at: &str,
    builder: &str,
    render_stop_condition: Option<&dyn Fn(&str) -> String>,
) -> String {
    let step = closure_step(name, within, stop_at, builder, render_stop_condition);
    format!("{name}(evaluation, derivation, builder) AS ({seed_select} UNION {step})")
}

fn closure_step(
    source: &str,
    within: Option<&str>,
    stop_at: &str,
    builder: &str,
    render_stop_condition: Option<&dyn Fn(&str) -> String>,
) -> String {
    let stop = if stop_at.is_empty() {
        String::new()
    } else {
        format!(" AND NOT ({stop_at})")
    };
    let (step_columns, step_stop) = match render_stop_condition {
        None => (String::new(), String::new()),
        Some(render) => (
            ", c.derivation AS derivation, x.next AS dependency, dep.status, dep.fetchable"
                .to_owned(),
            format!(" WHERE NOT ({})", render("s")),
        ),
    };
    let step = lateral_step(
        source,
        "c.evaluation, s.next, s.builder",
        &format!(
            "SELECT x.next, ({builder}) AS builder{step_columns} \
             FROM (SELECT e.dependency AS next FROM derivation_dependency e \
                   WHERE c.builder AND e.derivation = c.derivation \
                   UNION SELECT rt.dependency FROM ({runtime}) rt) x \
             JOIN derivation_build dep ON dep.derivation = x.next \
             JOIN derivation w ON w.id = dep.derivation \
             WHERE {open}{stop}",
            open = open_predicate("dep"),
            runtime = select_runtime_needed_derivations("c.derivation"),
        ),
    ) + &step_stop;
    within_step(step, "t.evaluation, t.next, t.builder", within)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::{mock_db, statements};

    fn norm(s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn gc_root_reachability_walks_up_reverse_dependency_then_down_inside_upward_set() {
        let cte = norm(&build_gc_root_reachability_cte_bodies(
            "reachable_non_root_derivations",
            "SELECT $1::uuid",
        ));
        let upward = "reachable_non_root_derivations_upward_dependent_walk";

        assert!(
            cte.contains(&format!(
                "UNION {}) e WHERE e.dependency = c.derivation OFFSET 0) s \
                 WHERE NOT c.has_direct_root_dependent)",
                norm(exact_derivation_references())
            )),
            "{cte}"
        );
        assert!(
            cte.contains(&format!(
                "reachable_non_root_derivations(derivation) AS (SELECT derivation FROM {upward} \
                 WHERE has_direct_root_dependent UNION"
            )),
            "{cte}"
        );
        assert!(
            cte.ends_with(&format!(
                "WHERE e.derivation = c.derivation OFFSET 0) s OFFSET 0) t \
                 WHERE EXISTS (SELECT 1 FROM {upward} x WHERE x.derivation = t.next))"
            )),
            "{cte}"
        );
    }

    crate::sql! {
        RAISED_PROBE = "SELECT 1 FROM derivation", params = [], tier = Walk, flags = [Walk];
        DEFAULT_PROBE = "SELECT 2 FROM derivation", params = [], tier = Walk, flags = [Walk, DefaultWorkMem];
    }

    async fn walk_statements(statement: &Query) -> Vec<String> {
        let db = mock_db()
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .into_connection();
        begin_walk(&db, statement)
            .await
            .expect("the walk opens")
            .commit()
            .await
            .expect("the walk closes");

        statements(db.into_transaction_log())
    }

    #[tokio::test]
    async fn a_walk_raises_work_mem_with_set_local_inside_its_own_transaction() {
        let log = walk_statements(&RAISED_PROBE).await;
        assert_eq!(
            log.len(),
            1,
            "just the raise, bracketed by the walk: {log:?}"
        );
        assert!(log[0].contains("SET LOCAL work_mem"), "{log:?}");
        assert!(log[0].contains("64MB"), "{log:?}");
    }

    crate::sql! {
        SHOW_WORK_MEM = "SHOW work_mem", params = [], tier = Hot, flags = [];
    }

    #[tokio::test]
    async fn a_walk_inside_a_transaction_opens_no_savepoint() {
        let database = gradient_fixtures::database::TestDatabase::create().await;
        let pool = crate::WorkerDb::new(database.connection());
        let outer = std::sync::Arc::new(pool.begin().await.expect("the caller's transaction"));
        let scoped = pool.in_transaction(std::sync::Arc::clone(&outer));

        let walk = begin_walk(&scoped, &RAISED_PROBE)
            .await
            .expect("the walk opens");
        let walk_transaction: &DatabaseTransaction = &walk;
        assert!(
            std::ptr::eq(walk_transaction, outer.as_ref()),
            "a walk inside a transaction runs on that transaction"
        );
        walk.commit().await.expect("the walk closes");

        let work_mem: String = outer
            .query_one_raw(SHOW_WORK_MEM.stmt())
            .await
            .expect("work_mem is shown")
            .expect("one row")
            .try_get("", "work_mem")
            .expect("a text value");
        assert_eq!(work_mem, "64MB");

        drop(scoped);
        std::sync::Arc::try_unwrap(outer)
            .expect("the test holds the last handle")
            .rollback()
            .await
            .expect("the caller's transaction ends");
        drop(pool);
        database.finish().await;
    }

    #[tokio::test]
    async fn work_mem_is_cleared_after_commit_rollback_or_failure() {
        use sea_orm::sqlx::postgres::PgPoolOptions;

        async fn current_work_mem(db: &impl ConnectionTrait) -> String {
            db.query_one_raw(SHOW_WORK_MEM.stmt())
                .await
                .expect("work_mem is shown")
                .expect("one row")
                .try_get("", "work_mem")
                .expect("a text value")
        }

        let database = gradient_fixtures::database::TestDatabase::create().await;
        let options = database
            .connection()
            .get_postgres_connection_pool()
            .connect_options()
            .as_ref()
            .clone()
            .options([("work_mem", "7MB")]);
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("one pooled connection");
        let db = sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(pool);
        let adopt = crate::sql::query::registry()
            .find(|query| query.name == "ADOPT_EVAL_QUERY")
            .expect("the statement is registered");
        let limits = [
            (&DEFAULT_PROBE, "4MB"),
            (adopt, "16MB"),
            (&RAISED_PROBE, "64MB"),
        ];

        for (statement, limit) in limits {
            let committed = begin_walk(&db, statement).await.expect("the walk opens");
            assert_eq!(current_work_mem(&*committed).await, limit);
            committed.commit().await.expect("the walk commits");
            assert_eq!(current_work_mem(&db).await, "7MB", "after a commit");

            let rolled_back = begin_walk(&db, statement).await.expect("the walk opens");
            assert_eq!(current_work_mem(&*rolled_back).await, limit);
            drop(rolled_back);
            assert_eq!(current_work_mem(&db).await, "7MB", "after a rollback");

            let failed = begin_walk(&db, statement).await.expect("the walk opens");
            failed
                .execute_unprepared("SELECT 1 / 0")
                .await
                .expect_err("the statement fails");
            drop(failed);
            assert_eq!(current_work_mem(&db).await, "7MB", "after a failure");
        }

        db.close().await.expect("the pool closes");
        database.finish().await;
    }

    #[tokio::test]
    async fn a_root_array_walk_keeps_the_default_work_mem_so_its_dedup_tables_stay_small() {
        let log = walk_statements(&DEFAULT_PROBE).await;
        assert!(log[0].contains("SET LOCAL work_mem"), "{log:?}");
        assert!(
            !log[0].contains("64MB"),
            "the recursive UNION dedup tables are sized up to hash_mem per execution: {log:?}"
        );
    }

    #[test]
    fn wanted_by_walk_upward() {
        let cte = norm(&dependency_closure_cte(
            "wanted_by",
            "SELECT $1::uuid",
            ClosureDirection::WantedBy,
        ));
        assert!(
            cte.starts_with("WITH RECURSIVE wanted_by(derivation) AS"),
            "{cte}"
        );
        assert!(
            cte.contains(
                "SELECT e.derivation AS next FROM derivation_dependency e WHERE e.dependency = c.derivation"
            ),
            "must walk parents upward via the dependency edge: {cte}"
        );
    }

    #[test]
    fn dependencies_walk_downward() {
        let cte = norm(&eval_closure_cte());
        assert!(
            cte.starts_with("WITH RECURSIVE closure(derivation) AS"),
            "{cte}"
        );
        assert!(
            cte.contains("SELECT bj.derivation FROM build_job bj WHERE bj.evaluation = $1"),
            "{cte}"
        );
        assert!(
            cte.contains(
                "SELECT e.dependency AS next FROM derivation_dependency e WHERE e.derivation = c.derivation"
            ),
            "must recurse toward dependencies: {cte}"
        );
    }

    #[test]
    fn every_recursive_term_is_fenced_into_a_nested_loop() {
        for cte in [
            norm(&eval_closure_cte()),
            norm(&build_gc_root_reachability_cte_bodies(
                "reachable",
                "SELECT $1::uuid",
            )),
            norm(&dependency_closure_cte(
                "wanted_by",
                "SELECT $1::uuid",
                ClosureDirection::WantedBy,
            )),
            norm(&runtime_closure_cte("refs", "SELECT $1::uuid")),
            norm(&open_closure_cte(
                "pending",
                "SELECT $1::uuid, $2::uuid, true",
            )),
        ] {
            assert!(
                cte.contains("LATERAL ("),
                "recursive term must be lateral: {cte}"
            );
            assert!(
                cte.contains("OFFSET 0) s"),
                "lateral probe must be fenced: {cte}"
            );
            assert!(
                !cte.contains("UNION ALL"),
                "UNION dedupes the frontier; UNION ALL is exponential on a diamond graph: {cte}"
            );
        }
    }

    #[test]
    fn a_bounded_walk_restricts_inside_the_probe() {
        let cte = norm(&bounded_dependency_closure_cte_body(
            "wanted_by",
            "SELECT $1::uuid",
            ClosureDirection::WantedBy,
            "e.build_bound",
            Some("e.reference_bound"),
            None,
        ));

        assert!(
            cte.contains("FROM derivation_dependency e WHERE e.dependency = c.derivation AND e.build_bound UNION"),
            "the build bound belongs inside the fenced probe: {cte}"
        );
        assert!(
            cte.contains("WHERE e.dependency = c.derivation AND e.reference_bound OFFSET 0) s"),
            "the reference bound belongs inside the fenced probe: {cte}"
        );
    }

    #[test]
    fn a_walk_without_a_reference_bound_follows_build_edges_only() {
        let cte = norm(&bounded_dependency_closure_cte_body(
            "wanted_by",
            "SELECT $1::uuid",
            ClosureDirection::WantedBy,
            "e.build_bound",
            None,
            None,
        ));

        assert!(!cte.contains("store_path_reference"), "{cte}");
    }

    #[test]
    fn a_walk_within_a_closure_semi_joins_it_once_per_level() {
        let cte = norm(&bounded_dependency_closure_cte_body(
            "wanted_by",
            "SELECT $1::uuid",
            ClosureDirection::WantedBy,
            "e.build_bound",
            None,
            Some("closure"),
        ));

        assert!(
            cte.contains(
                "AND e.build_bound OFFSET 0) s OFFSET 0) t \
                 WHERE EXISTS (SELECT 1 FROM closure x WHERE x.derivation = t.next))"
            ),
            "the closure test sits outside the fenced probe: {cte}"
        );
        assert!(
            !cte.contains("IN (SELECT derivation FROM closure)"),
            "no closure membership is a subplan: {cte}"
        );
    }

    #[test]
    fn the_runtime_closure_walks_store_path_references() {
        let cte = norm(&runtime_closure_cte("eval_paths", "SELECT $1::text"));

        assert!(
            cte.starts_with("WITH RECURSIVE eval_paths(hash) AS"),
            "{cte}"
        );
        assert!(
            cte.contains(
                "SELECT r.referenced AS next FROM store_path_reference r \
                 WHERE r.referrer = c.hash OFFSET 0) s"
            ),
            "{cte}"
        );
    }

    #[test]
    fn an_incomplete_terminal_shared_build_is_reached_and_stepped_through() {
        let cte = norm(&open_closure_cte(
            "pending",
            "SELECT $1::uuid, $2::uuid, true",
        ));
        assert!(
            !cte.contains("build_job"),
            "a name is what adoption writes for what the walk reaches: {cte}"
        );
        assert!(
            cte.contains(&format!(
                "WHERE {} OFFSET 0) s",
                norm(&open_predicate("dep"))
            )),
            "reach is open, never a status list: {cte}"
        );
        assert!(
            !cte.contains("AND dep.status IN (0, 1, 2, 8, 10)"),
            "the old reach set must not come back: {cte}"
        );
    }

    #[test]
    fn a_walk_within_a_set_semi_joins_it_once_per_level() {
        let cte = norm(&open_closure_cte_body(
            "wanted",
            "SELECT NULL::uuid, r.derivation, r.builder FROM region r",
            Some("region"),
        ));
        assert!(
            cte.contains(&format!(
                "WHERE {} OFFSET 0) s OFFSET 0) t \
                 WHERE EXISTS (SELECT 1 FROM region x WHERE x.derivation = t.next))",
                norm(&open_predicate("dep"))
            )),
            "{cte}"
        );
        assert!(
            norm(&open_closure_cte_body("x", "SELECT 1", None)).ends_with(&format!(
                "WHERE {} OFFSET 0) s)",
                norm(&open_predicate("dep"))
            )),
            "no set is the unrestricted walk"
        );
    }

    #[test]
    fn a_walk_with_a_stop_does_not_enter_what_the_stop_names() {
        let cte = norm(&open_closure_cte_body_until(
            "x",
            "SELECT 1",
            None,
            "dep.wanted",
        ));
        assert!(
            cte.ends_with(&format!(
                "WHERE {} AND NOT (dep.wanted) OFFSET 0) s)",
                norm(&open_predicate("dep"))
            )),
            "{cte}"
        );
        assert_eq!(
            open_closure_cte_body_until("x", "SELECT 1", None, ""),
            open_closure_cte_body("x", "SELECT 1", None),
            "an empty stop is the unrestricted walk"
        );
    }

    #[test]
    fn need_walk_stop_condition_applies_to_fetched_step_row_after_subquery_fence_and_dependency_lookup_stays_in_lateral_subquery()
     {
        let cte = norm(
            &need_walk_dependency_recursive_cte_body_until_after_index_lookup(
                "x",
                "SELECT 1",
                None,
                "",
                &|row| format!("{row}.status = 5"),
            ),
        );
        assert!(
            cte.ends_with(&format!(
                "WHERE {} OFFSET 0) s WHERE NOT (s.status = 5))",
                norm(&open_predicate("dep"))
            )),
            "Checks for the stop condition run on dependency rows fetched after the subquery fence. Dependency lookups keep the index join of the walk without a stop. {cte}"
        );
        assert_eq!(
            cte.replacen(
                ", c.derivation AS derivation, x.next AS dependency, dep.status, dep.fetchable",
                "",
                1
            )
            .replacen(" WHERE NOT (s.status = 5)", "", 1),
            norm(&need_closure_cte_body("x", "SELECT 1")),
            "Lookups inside a fence match a walk with no stops."
        );
    }
}
