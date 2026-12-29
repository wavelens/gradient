/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::graph::{
    predicates::{builder_predicate, condition_as_case, open_predicate},
    store_path_references::{select_referencing_derivations, select_runtime_needed_derivations},
    walks::{
        open_closure_below_seed_cte_all_seeds, open_closure_below_seed_cte_until, open_closure_cte,
    },
};

use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait, Value};
use std::sync::LazyLock;

#[derive(Debug, Default, PartialEq)]
pub struct Adopted {
    pub pairs: Vec<(EvaluationId, DerivationId)>,
}

impl Adopted {
    pub fn evaluations(&self) -> Vec<EvaluationId> {
        let mut out: Vec<EvaluationId> = self.pairs.iter().map(|(e, _)| *e).collect();
        out.sort_unstable();
        out.dedup();

        out
    }

    pub fn derivations(&self) -> Vec<DerivationId> {
        let mut out: Vec<DerivationId> = self.pairs.iter().map(|(_, d)| *d).collect();
        out.sort_unstable();
        out.dedup();

        out
    }
}

fn named_open(scope: &str) -> String {
    named_builds_sql(&format!("{scope} AND {}", open_predicate("db")))
}

fn named_builds_sql(condition: &str) -> String {
    format!(
        "SELECT bj.evaluation, bj.derivation, ({builder}) FROM build_job bj \
         JOIN derivation_build db ON db.derivation = bj.derivation \
         JOIN derivation w ON w.id = db.derivation \
         WHERE {condition}",
        builder = builder_predicate("db", "w"),
    )
}

fn adopt_sql(seed_select: &str) -> String {
    format!(
        "{cte} {insert}",
        cte = open_closure_cte("pending", seed_select),
        insert = adopt_insert(),
    )
}

fn adopt_insert() -> &'static str {
    "INSERT INTO build_job \
     (id, evaluation, derivation, derivation_build, score, score_breakdown, created_at) \
     SELECT uuidv7(), p.evaluation, p.derivation, db.id, 0, '{}'::jsonb, \
     (now() AT TIME ZONE 'UTC') \
     FROM pending p CROSS JOIN LATERAL (SELECT db.id FROM derivation_build db \
                                        WHERE db.derivation = p.derivation OFFSET 0) db \
     ORDER BY p.evaluation, p.derivation \
     ON CONFLICT (evaluation, derivation) DO NOTHING \
     RETURNING evaluation, derivation"
}

fn evaluation_names_derivation(evaluation: &str, derivation: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM build_job naming_job WHERE naming_job.evaluation = {evaluation} \
         AND naming_job.derivation = {derivation} OFFSET 0)"
    )
}

fn adopt_below_seed_sql(seed_select: &str, unnamed_start_select: Option<&str>) -> String {
    format!(
        "{cte} {insert}",
        cte = open_closure_below_seed_cte_until(
            "pending",
            seed_select,
            unnamed_start_select,
            &evaluation_names_derivation("c.evaluation", "dep.derivation"),
        ),
        insert = adopt_insert(),
    )
}

static ADOPT_LIVE: LazyLock<String> = LazyLock::new(|| {
    adopt_below_seed_sql(
        &named_open(&format!(
            "EXISTS (SELECT 1 FROM evaluation ev WHERE ev.id = bj.evaluation AND ev.status IN ({live}))",
            live = crate::sql::status::eval_in(&EvaluationStatus::ACTIVE),
        )),
        None,
    )
});

static ADOPT_EVAL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{cte} {insert}",
        cte = open_closure_below_seed_cte_all_seeds(
            "pending",
            &named_open("bj.evaluation = $1"),
            &evaluation_names_derivation("c.evaluation", "dep.derivation"),
        ),
        insert = adopt_insert(),
    )
});

fn open_parent_needs_build_sql(parent_build_is_wanted: bool) -> String {
    format!(
        "SELECT naming.evaluation, db.derivation, ({builder}) \
         FROM unnest($1::uuid[]) AS g(derivation) \
         JOIN derivation_build db ON db.derivation = g.derivation \
         JOIN derivation w ON w.id = db.derivation \
         CROSS JOIN LATERAL (SELECT ARRAY(SELECT ev.id \
             FROM unnest(ARRAY(SELECT id FROM evaluation WHERE status IN ({live}))) ev(id) \
             WHERE NOT {named}) AS evaluations OFFSET 0) unnamed_by \
         CROSS JOIN LATERAL (SELECT ARRAY(SELECT e.parent \
             FROM (SELECT dd.derivation AS parent, true AS is_build_input FROM derivation_dependency dd \
                   WHERE dd.dependency = db.derivation \
                   UNION ALL SELECT rr.derivation, false FROM ({referencing}) rr) e \
             CROSS JOIN LATERAL (SELECT 1 FROM derivation_build p \
                 JOIN derivation pw ON pw.id = p.derivation \
                 WHERE p.derivation = e.parent{wanted} AND {parent_open} \
                   AND ((e.is_build_input AND {parent_builder}) \
                        OR EXISTS (SELECT 1 FROM ({runtime_needed}) rt \
                                   WHERE rt.dependency = db.derivation OFFSET 0)) OFFSET 0) needing \
             WHERE cardinality(unnamed_by.evaluations) > 0) AS parents OFFSET 0) needed_by \
         CROSS JOIN LATERAL (SELECT ev.id AS evaluation FROM unnest(unnamed_by.evaluations) ev(id) \
             WHERE EXISTS (SELECT 1 FROM build_job pj WHERE pj.evaluation = ev.id \
                             AND pj.derivation = ANY(needed_by.parents) OFFSET 0)) naming \
         WHERE {open}",
        named = evaluation_names_derivation("ev.id", "db.derivation"),
        referencing = select_referencing_derivations("db.derivation"),
        runtime_needed = select_runtime_needed_derivations("p.derivation"),
        builder = builder_predicate("db", "w"),
        open = open_predicate("db"),
        wanted = if parent_build_is_wanted {
            " AND p.wanted"
        } else {
            ""
        },
        parent_open = open_predicate("p"),
        parent_builder = builder_predicate("p", "pw"),
        live = crate::sql::status::eval_in(&EvaluationStatus::ACTIVE),
    )
}

static INSERT_BUILD_JOBS_BELOW_LIVE_NAMED_PARENTS_IGNORING_WANTED_SQL: LazyLock<String> =
    LazyLock::new(|| adopt_sql(&open_parent_needs_build_sql(false)));

fn active_open_build_jobs_sql() -> String {
    named_builds_sql(&format!(
        "db.derivation = ANY($1::uuid[]) AND {wanted_and_open} \
         AND bj.evaluation = ANY(ARRAY(SELECT ev.id FROM evaluation ev WHERE ev.status IN ({live})))",
        wanted_and_open = condition_as_case(&format!("db.wanted AND {}", open_predicate("db"))),
        live = crate::sql::status::eval_in(&EvaluationStatus::ACTIVE),
    ))
}

static ADOPT_UNNAMED_BELOW: LazyLock<String> = LazyLock::new(|| {
    adopt_below_seed_sql(
        &active_open_build_jobs_sql(),
        Some(&open_parent_needs_build_sql(true)),
    )
});

static ADOPT_BELOW_NAMED_ONLY: LazyLock<String> =
    LazyLock::new(|| adopt_below_seed_sql(&active_open_build_jobs_sql(), None));

crate::sql_lazy! {
    INSERT_BUILD_JOBS_BELOW_LIVE_NAMED_PARENTS_IGNORING_WANTED_QUERY =
        || INSERT_BUILD_JOBS_BELOW_LIVE_NAMED_PARENTS_IGNORING_WANTED_SQL.as_str(),
        params = [DerivationIds(64)],
        tier = Walk,
        flags = [Walk];
}

crate::sql_lazy! {
    ADOPT_UNNAMED_BELOW_QUERY = || ADOPT_UNNAMED_BELOW.as_str(),
        params = [DerivationIds(64)],
        tier = Walk,
        flags = [Walk];
}

crate::sql_lazy! {
    ADOPT_BELOW_NAMED_ONLY_QUERY = || ADOPT_BELOW_NAMED_ONLY.as_str(),
        params = [DerivationIds(64)],
        tier = Walk,
        flags = [Walk];
}

crate::sql_lazy! {
    ADOPT_LIVE_QUERY = || ADOPT_LIVE.as_str(),
        params = [],
        tier = Walk,
        flags = [Walk];
}

crate::sql_lazy! {
    ADOPT_EVAL_QUERY = || ADOPT_EVAL.as_str(),
        params = [EvaluationId],
        tier = Walk,
        budget = crate::sql::Budget::walk().seq_scan_allowed()
            .because("a scan with a hash join can beat per-build index lookups because one \
                      evaluation can cover most rows of derivation_build when few evaluations exist"),
        flags = [Walk, WorkMem16Mb];
}

fn pending_orphans_sql(scope: &str) -> String {
    format!(
        "SELECT 1 FROM derivation_build db WHERE {scope}{open} \
         AND NOT EXISTS (SELECT 1 FROM build_job bj WHERE bj.derivation = db.derivation) LIMIT 1",
        open = open_predicate("db"),
    )
}

static PENDING_ORPHANS_AMONG: LazyLock<String> =
    LazyLock::new(|| pending_orphans_sql("db.derivation = ANY($1::uuid[]) AND "));

crate::sql_lazy! {
    PENDING_ORPHANS_AMONG_QUERY = || PENDING_ORPHANS_AMONG.as_str(),
        params = [DerivationIds(64)];
}

pub const BUILD_SCAN_BATCH_SIZE: usize = 20_000;

static OPEN_BUILDS_WITHOUT_BUILD_JOB_WINDOW_SCAN: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH scanned AS MATERIALIZED (SELECT db.derivation FROM derivation_build db \
                                      WHERE db.derivation > $1 AND {open} \
                                      ORDER BY db.derivation LIMIT $2), \
         without_build_job AS (SELECT s.derivation FROM scanned s WHERE NOT EXISTS \
                               (SELECT 1 FROM build_job bj WHERE bj.derivation = s.derivation)), \
         window_end AS (SELECT s.derivation, (SELECT count(*) FROM scanned) AS scanned_count \
                        FROM scanned s ORDER BY s.derivation DESC LIMIT 1) \
         SELECT e.derivation AS last_derivation_id, \
                e.scanned_count AS open_build_count_in_window, \
                u.derivation AS derivation_id_without_build_job \
         FROM window_end e LEFT JOIN without_build_job u ON true",
        open = open_predicate("db"),
    )
});

crate::sql_lazy! {
    OPEN_BUILDS_WITHOUT_BUILD_JOB_WINDOW_SCAN_QUERY =
        || OPEN_BUILDS_WITHOUT_BUILD_JOB_WINDOW_SCAN.as_str(),
        params = [DerivationId, Int(BUILD_SCAN_BATCH_SIZE as i64)],
        tier = Sweep;
}

#[derive(Debug, Default, PartialEq)]
pub struct OpenBuildWindowScanResult {
    pub derivation_ids_without_build_job: Vec<DerivationId>,
    pub last_derivation_id: Option<DerivationId>,
    pub open_build_count_in_window: usize,
}

pub async fn pending_orphans_among<C: ConnectionTrait>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<bool, DbErr> {
    if derivations.is_empty() {
        return Ok(false);
    }

    let ids: Vec<uuid::Uuid> = derivations.iter().map(|d| d.into_inner()).collect();
    Ok(db
        .query_one_raw(PENDING_ORPHANS_AMONG_QUERY.bind([ids.into()]))
        .await?
        .is_some())
}

pub async fn read_open_build_window_without_build_job<C: ConnectionTrait>(
    db: &C,
    after: DerivationId,
    open_builds_scanned_per_transaction: usize,
) -> Result<OpenBuildWindowScanResult, DbErr> {
    let rows = db
        .query_all_raw(OPEN_BUILDS_WITHOUT_BUILD_JOB_WINDOW_SCAN_QUERY.bind([
            Value::Uuid(Some(after.into_inner())),
            Value::BigInt(Some(open_builds_scanned_per_transaction as i64)),
        ]))
        .await?;
    let Some(first) = rows.first() else {
        return Ok(OpenBuildWindowScanResult::default());
    };

    Ok(OpenBuildWindowScanResult {
        derivation_ids_without_build_job: rows
            .iter()
            .filter_map(|r| {
                r.try_get::<Option<uuid::Uuid>>("", "derivation_id_without_build_job")
                    .map(|d| d.map(DerivationId::new))
                    .transpose()
            })
            .collect::<Result<_, DbErr>>()?,
        last_derivation_id: Some(DerivationId::new(
            first.try_get::<uuid::Uuid>("", "last_derivation_id")?,
        )),
        open_build_count_in_window: usize::try_from(
            first.try_get::<i64>("", "open_build_count_in_window")?,
        )
        .unwrap_or(usize::MAX),
    })
}

/// The conflict clause is absorbing a concurrent record naming the same pair.
pub async fn adopt_pending_closures<C>(db: &C) -> Result<Adopted, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    adopt(db, &ADOPT_LIVE_QUERY, []).await
}

#[tracing::instrument(level = "debug", skip_all)]
pub async fn adopt_pending_closure<C>(db: &C, evaluation: EvaluationId) -> Result<Adopted, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    adopt(
        db,
        &ADOPT_EVAL_QUERY,
        [Value::Uuid(Some(evaluation.into_inner()))],
    )
    .await
}

pub async fn adopt_unnamed_below_for_live_evaluations<C>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<Adopted, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    if derivations.is_empty() {
        return Ok(Adopted::default());
    }

    let ids: Vec<uuid::Uuid> = derivations.iter().map(|d| d.into_inner()).collect();
    adopt(
        db,
        &INSERT_BUILD_JOBS_BELOW_LIVE_NAMED_PARENTS_IGNORING_WANTED_QUERY,
        [ids.into()],
    )
    .await
}

pub async fn adopt_unnamed_below<C>(db: &C, derivations: &[DerivationId]) -> Result<Adopted, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    if derivations.is_empty() {
        return Ok(Adopted::default());
    }

    let ids: Vec<uuid::Uuid> = derivations.iter().map(|d| d.into_inner()).collect();
    adopt(db, &ADOPT_UNNAMED_BELOW_QUERY, [ids.into()]).await
}

pub async fn adopt_below_named_only<C>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<Adopted, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    if derivations.is_empty() {
        return Ok(Adopted::default());
    }

    let ids: Vec<uuid::Uuid> = derivations.iter().map(|d| d.into_inner()).collect();
    adopt(db, &ADOPT_BELOW_NAMED_ONLY_QUERY, [ids.into()]).await
}

async fn adopt<C, V>(db: &C, query: &crate::sql::Query, values: V) -> Result<Adopted, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
    V: IntoIterator<Item = Value>,
{
    let walk = crate::graph::walks::begin_walk(db, query).await?;
    let rows = walk.query_all_raw(query.bind(values)).await?;
    walk.commit().await?;

    let pairs = rows
        .iter()
        .map(|r| {
            Ok((
                EvaluationId::new(r.try_get::<uuid::Uuid>("", "evaluation")?),
                DerivationId::new(r.try_get::<uuid::Uuid>("", "derivation")?),
            ))
        })
        .collect::<Result<Vec<_>, DbErr>>()?;

    Ok(Adopted { pairs })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::build::BuildStatus;
    use sea_orm::EntityTrait as _;

    fn path(key: &str) -> String {
        format!("/nix/store/{}-adopt.drv", key.repeat(32))
    }

    async fn sorted_pairs(
        db: &gradient_fixtures::database::TestDatabase,
        expected: &[(EvaluationId, &str)],
    ) -> Vec<(EvaluationId, DerivationId)> {
        let mut pairs = Vec::new();
        for (evaluation, key) in expected {
            pairs.push((*evaluation, db.id_of(&path(key)).await));
        }
        pairs.sort_unstable();

        pairs
    }

    fn sorted(adopted: Adopted) -> Vec<(EvaluationId, DerivationId)> {
        let mut pairs = adopted.pairs;
        pairs.sort_unstable();

        pairs
    }

    #[test]
    fn adopted_evaluations_and_derivations_are_sorted_and_deduplicated() {
        let (first, second) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let (a, b) = (DerivationId::now_v7(), DerivationId::now_v7());
        let adopted = Adopted {
            pairs: vec![(second, b), (first, b), (second, a), (first, a)],
        };

        assert_eq!(adopted.evaluations(), vec![first, second]);
        assert_eq!(adopted.derivations(), vec![a, b]);
    }

    #[tokio::test]
    async fn adopt_pending_closures_names_open_builds_and_skips_finished_evaluations() {
        let [
            named,
            unnamed,
            deeper_named,
            deeper_unnamed,
            deepest_unnamed,
            closed,
            failed,
        ] = ["1", "2", "3", "4", "b", "5", "6"];
        let [live_root, live_below, live_deeper, done_root, done_below] = ["7", "8", "c", "9", "a"];
        let (first, second, finished) = (
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
        );
        let db = gradient_fixtures::shape::shape()
            .evaluation(first)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(&path(named))
            .inputs_recorded()
            .probed()
            .job()
            .depends_on(&path(unnamed))
            .depends_on(&path(closed))
            .derivation(&path(unnamed))
            .inputs_recorded()
            .probed()
            .depends_on(&path(deeper_named))
            .depends_on(&path(failed))
            .derivation(&path(deeper_named))
            .inputs_recorded()
            .probed()
            .job()
            .depends_on(&path(deeper_unnamed))
            .derivation(&path(deeper_unnamed))
            .inputs_recorded()
            .probed()
            .depends_on(&path(deepest_unnamed))
            .derivation(&path(deepest_unnamed))
            .derivation(&path(closed))
            .output(&closed.repeat(32))
            .build_status(BuildStatus::Completed)
            .cached_path(&closed.repeat(32), "closed")
            .derivation(&path(failed))
            .build_status(BuildStatus::FailedPermanent)
            .evaluation(second)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(&path(live_root))
            .inputs_recorded()
            .probed()
            .job()
            .depends_on(&path(live_below))
            .derivation(&path(live_below))
            .inputs_recorded()
            .probed()
            .depends_on(&path(live_deeper))
            .depends_on(&path(deeper_named))
            .derivation(&path(live_deeper))
            .evaluation(finished)
            .evaluation_status(EvaluationStatus::Completed)
            .derivation(&path(done_root))
            .inputs_recorded()
            .probed()
            .job()
            .depends_on(&path(done_below))
            .derivation(&path(done_below))
            .into_database()
            .await;
        db.execute("UPDATE derivation_build SET fetchable = (status = 3)")
            .await;
        let connection = db.connection();

        let one_evaluation = adopt_pending_closure(&connection, first).await.unwrap();
        let live = adopt_pending_closures(&connection).await.unwrap();
        let again = adopt_pending_closures(&connection).await.unwrap();
        let expected_one = sorted_pairs(
            &db,
            &[
                (first, unnamed),
                (first, deeper_unnamed),
                (first, deepest_unnamed),
            ],
        )
        .await;
        let expected_live = sorted_pairs(
            &db,
            &[
                (second, live_below),
                (second, live_deeper),
                (second, deeper_named),
                (second, deeper_unnamed),
                (second, deepest_unnamed),
            ],
        )
        .await;
        let (one_evaluation, live) = (sorted(one_evaluation), sorted(live));
        db.finish().await;

        assert_eq!(one_evaluation, expected_one);
        assert_eq!(live, expected_live);
        assert!(again.pairs.is_empty());
    }

    #[tokio::test]
    async fn missing_build_job_inserts_order_by_evaluation_and_derivation() {
        let root = "1";
        let chain = ["2", "3", "4", "5", "6", "7", "8", "9"];
        let evaluations = [EvaluationId::now_v7(), EvaluationId::now_v7()];
        let mut shape = gradient_fixtures::shape::shape().evaluation(evaluations[1]);
        let mut deeper = None;
        for key in chain.into_iter().chain([root]) {
            shape = shape.derivation(&path(key)).inputs_recorded().probed();
            if let Some(deeper) = deeper.replace(key) {
                shape = shape.depends_on(&path(deeper));
            }
        }
        for evaluation in evaluations {
            shape = shape
                .evaluation(evaluation)
                .evaluation_status(EvaluationStatus::Building)
                .derivation(&path(root))
                .job();
        }
        let db = shape.into_database().await;
        db.execute(&format!(
            "UPDATE derivation_build SET wanted = derivation = '{}'",
            db.id_of(&path(root)).await
        ))
        .await;
        let connection = db.connection();
        let root_id = [db.id_of(&path(root)).await];
        let below_root = [db.id_of(&path("9")).await];

        let mut inserted = Vec::new();
        for statement in [
            "one evaluation",
            "live evaluations",
            "below named, ignoring wanted",
            "unnamed below",
            "below named only",
        ] {
            let transaction = connection.begin().await.unwrap();
            let adopted = match statement {
                "one evaluation" => adopt_pending_closure(&transaction, evaluations[0]).await,
                "live evaluations" => adopt_pending_closures(&transaction).await,
                "unnamed below" => adopt_unnamed_below(&transaction, &root_id).await,
                "below named only" => adopt_below_named_only(&transaction, &root_id).await,
                _ => adopt_unnamed_below_for_live_evaluations(&transaction, &below_root).await,
            };
            transaction.rollback().await.unwrap();
            inserted.push((statement, adopted.unwrap().pairs));
        }
        let expected = sorted_pairs(
            &db,
            &evaluations
                .iter()
                .flat_map(|evaluation| chain.map(|key| (*evaluation, key)))
                .collect::<Vec<_>>(),
        )
        .await;
        db.finish().await;

        for (statement, pairs) in inserted {
            let expected = match statement {
                "one evaluation" => &expected[..chain.len()],
                _ => &expected[..],
            };
            assert_eq!(pairs, expected, "{statement}");
        }
    }

    #[tokio::test]
    async fn adopt_pending_closure_handles_damaged_states() {
        let [first_job, second_job, shared, below_shared] = ["1", "2", "3", "4"];
        let [unrecorded_job, below_unrecorded] = ["5", "6"];
        let [substituted_job, only_built_with, missing_at_runtime] = ["7", "8", "9"];
        let [complete_job, referenced_by_complete] = ["a", "b"];
        let [failed_job, below_failed, other_job] = ["c", "d", "f"];
        let (evaluation, other_evaluation) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(&path(first_job))
            .inputs_recorded()
            .probed()
            .job()
            .depends_on(&path(shared))
            .derivation(&path(second_job))
            .inputs_recorded()
            .probed()
            .job()
            .depends_on(&path(shared))
            .depends_on(&path(first_job))
            .derivation(&path(shared))
            .inputs_recorded()
            .probed()
            .depends_on(&path(below_shared))
            .derivation(&path(unrecorded_job))
            .probed()
            .job()
            .depends_on(&path(below_unrecorded))
            .derivation(&path(missing_at_runtime))
            .output(&missing_at_runtime.repeat(32))
            .derivation(&path(substituted_job))
            .inputs_recorded()
            .probed()
            .output(&substituted_job.repeat(32))
            .cache_available()
            .job()
            .depends_on(&path(only_built_with))
            .runtime_depends_on(&path(missing_at_runtime))
            .derivation(&path(referenced_by_complete))
            .output(&referenced_by_complete.repeat(32))
            .derivation(&path(complete_job))
            .inputs_recorded()
            .probed()
            .output(&complete_job.repeat(32))
            .cache_available()
            .job()
            .runtime_depends_on(&path(referenced_by_complete))
            .derivation(&path(failed_job))
            .inputs_recorded()
            .probed()
            .build_status(BuildStatus::FailedPermanent)
            .job()
            .depends_on(&path(below_failed))
            .evaluation(other_evaluation)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(&path(other_job))
            .inputs_recorded()
            .probed()
            .job()
            .depends_on(&path(shared))
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE derivation_build SET missing_runtime_deps = \
                 CASE WHEN derivation = '{}' THEN 1 ELSE 0 END; \
             INSERT INTO path_closure_completeness (hash, is_missing) VALUES ('{}', true) \
             ON CONFLICT (hash) DO UPDATE SET is_missing = true",
            db.id_of(&path(substituted_job)).await,
            missing_at_runtime.repeat(32),
        ))
        .await;
        let connection = db.connection();

        let all_evaluations = connection.begin().await.unwrap();
        let mut looked_up_per_build = adopt_pending_closures(&all_evaluations).await.unwrap();
        all_evaluations.rollback().await.unwrap();
        looked_up_per_build
            .pairs
            .retain(|(adopting, _)| *adopting == evaluation);
        let joined = adopt_pending_closure(&connection, evaluation)
            .await
            .unwrap();
        let again = adopt_pending_closure(&connection, evaluation)
            .await
            .unwrap();
        let expected = sorted_pairs(
            &db,
            &[
                (evaluation, shared),
                (evaluation, below_shared),
                (evaluation, missing_at_runtime),
            ],
        )
        .await;
        let jobs = db.jobs(evaluation).await.len();
        let other_jobs = db.jobs(other_evaluation).await.len();
        db.finish().await;

        assert_eq!(sorted(joined), expected);
        assert_eq!(sorted(looked_up_per_build), expected);
        assert!(again.pairs.is_empty());
        assert_eq!((jobs, other_jobs), (6 + 3, 1));
    }

    #[tokio::test]
    async fn test_adoption_below_rules_for_named_and_unnamed_parents() {
        let [wanted_parent, below_wanted, unwanted_parent, below_unwanted] = ["1", "2", "3", "4"];
        let [
            named_root,
            below_named_root,
            finished_root,
            below_finished_root,
        ] = ["5", "6", "7", "8"];
        let [
            deeper_below_named_root,
            root_below_wanted,
            deeper_below_wanted,
        ] = ["9", "a", "b"];
        let (live, finished) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = gradient_fixtures::shape::shape()
            .evaluation(live)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(&path(wanted_parent))
            .inputs_recorded()
            .probed()
            .job()
            .depends_on(&path(below_wanted))
            .depends_on(&path(root_below_wanted))
            .derivation(&path(below_wanted))
            .derivation(&path(root_below_wanted))
            .inputs_recorded()
            .probed()
            .depends_on(&path(deeper_below_wanted))
            .derivation(&path(deeper_below_wanted))
            .derivation(&path(unwanted_parent))
            .inputs_recorded()
            .probed()
            .job()
            .depends_on(&path(below_unwanted))
            .derivation(&path(below_unwanted))
            .derivation(&path(named_root))
            .inputs_recorded()
            .probed()
            .job()
            .depends_on(&path(below_named_root))
            .derivation(&path(below_named_root))
            .inputs_recorded()
            .probed()
            .depends_on(&path(deeper_below_named_root))
            .derivation(&path(deeper_below_named_root))
            .evaluation(finished)
            .evaluation_status(EvaluationStatus::Completed)
            .derivation(&path(finished_root))
            .inputs_recorded()
            .probed()
            .job()
            .depends_on(&path(below_finished_root))
            .derivation(&path(below_finished_root))
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE derivation_build SET wanted = true; \
             UPDATE derivation_build SET wanted = false WHERE derivation = '{}'",
            db.id_of(&path(unwanted_parent)).await
        ))
        .await;
        let connection = db.connection();
        let below_both = [
            db.id_of(&path(below_wanted)).await,
            db.id_of(&path(below_unwanted)).await,
        ];
        let roots = [
            db.id_of(&path(named_root)).await,
            db.id_of(&path(finished_root)).await,
            db.id_of(&path(root_below_wanted)).await,
        ];

        let without_parent_search =
            adopt_below_named_only(&connection, &[below_both[0], roots[1], roots[2]])
                .await
                .unwrap();
        let below_wanted_parents = adopt_unnamed_below(&connection, &below_both).await.unwrap();
        let ignoring_wanted = adopt_unnamed_below_for_live_evaluations(&connection, &below_both)
            .await
            .unwrap();
        let below_roots = adopt_unnamed_below(&connection, &roots).await.unwrap();
        let expected_wanted = sorted_pairs(&db, &[(live, below_wanted)]).await;
        let expected_ignoring = sorted_pairs(&db, &[(live, below_unwanted)]).await;
        let expected_roots = sorted_pairs(
            &db,
            &[
                (live, below_named_root),
                (live, deeper_below_named_root),
                (live, root_below_wanted),
                (live, deeper_below_wanted),
            ],
        )
        .await;
        let results = (
            sorted(below_wanted_parents),
            sorted(ignoring_wanted),
            sorted(below_roots),
        );
        db.finish().await;

        assert!(without_parent_search.pairs.is_empty());
        assert_eq!(
            results,
            (expected_wanted, expected_ignoring, expected_roots)
        );
    }

    fn table_rows_read(node: &serde_json::Value, table: &str) -> f64 {
        let number = |key: &str| node[key].as_f64().unwrap_or_default();
        let own = if node["Relation Name"] == table {
            number("Actual Loops")
                * (number("Actual Rows")
                    + number("Rows Removed by Filter")
                    + number("Rows Removed by Index Recheck"))
        } else {
            0.0
        };
        let below = node["Plans"].as_array().into_iter().flatten();

        own + below
            .map(|child| table_rows_read(child, table))
            .sum::<f64>()
    }

    #[tokio::test]
    async fn parent_search_reads_each_dependency_a_few_times_when_many_builds_share_one_dependency()
    {
        const DERIVATION_COUNT: usize = 400;
        const OTHER_EVALUATION_COUNT: usize = 5;
        let (root, evaluation) = ("1", EvaluationId::now_v7());
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(&path(root))
            .inputs_recorded()
            .probed()
            .job()
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE derivation_build SET wanted = true; \
             CREATE TABLE numbered AS \
             SELECT g AS number, uuidv7() AS id FROM generate_series(1, {DERIVATION_COUNT}) g; \
             INSERT INTO derivation SELECT (jsonb_populate_record(d, jsonb_build_object( \
                 'id', n.id, 'hash', lpad(n.number::text, 32, '0')))).* \
             FROM derivation d, numbered n WHERE d.hash = '{root_hash}'; \
             INSERT INTO derivation_build SELECT (jsonb_populate_record(b, jsonb_build_object( \
                 'id', uuidv7(), 'derivation', n.id))).* \
             FROM derivation_build b JOIN derivation d ON d.id = b.derivation, numbered n \
             WHERE d.hash = '{root_hash}'; \
             INSERT INTO build_job SELECT (jsonb_populate_record(j, jsonb_build_object( \
                 'id', uuidv7(), 'derivation', b.derivation, 'derivation_build', b.id))).* \
             FROM build_job j, derivation_build b JOIN numbered n ON n.id = b.derivation; \
             CREATE TABLE other_evaluation AS \
             SELECT uuidv7() AS id FROM generate_series(1, {OTHER_EVALUATION_COUNT}); \
             INSERT INTO evaluation SELECT (jsonb_populate_record(e, jsonb_build_object( \
                 'id', o.id, 'branch', o.id))).* FROM evaluation e, other_evaluation o; \
             INSERT INTO build_job SELECT (jsonb_populate_record(j, jsonb_build_object( \
                 'id', uuidv7(), 'evaluation', o.id))).* \
             FROM build_job j JOIN numbered n ON n.id = j.derivation, other_evaluation o \
             WHERE n.number < {DERIVATION_COUNT}; \
             INSERT INTO derivation_dependency (derivation, dependency) \
             SELECT parent.id, child.id FROM numbered parent \
             JOIN numbered child ON child.number = parent.number + 1 \
               OR (child.number = {DERIVATION_COUNT} AND parent.number < child.number); \
             ANALYZE derivation, derivation_build, derivation_dependency, build_job, evaluation",
            root_hash = root.repeat(32),
        ))
        .await;
        let connection = db.connection();
        let ids: Vec<uuid::Uuid> = EDerivation::find()
            .all(&connection)
            .await
            .unwrap()
            .iter()
            .map(|d| d.id.into_inner())
            .collect();
        let dependency_count = db
            .rows::<gradient_entity::derivation_dependency::Entity>()
            .await
            .len();
        let build_job_count = db.rows::<gradient_entity::build_job::Entity>().await.len();

        for query in [
            &ADOPT_UNNAMED_BELOW_QUERY,
            &ADOPT_BELOW_NAMED_ONLY_QUERY,
            &INSERT_BUILD_JOBS_BELOW_LIVE_NAMED_PARENTS_IGNORING_WANTED_QUERY,
        ] {
            let walk = crate::graph::walks::begin_walk(&connection, query)
                .await
                .unwrap();
            let explain = format!("EXPLAIN (ANALYZE, FORMAT JSON) {}", query.text());
            let plan: serde_json::Value = walk
                .query_one_raw(query.bind_built(explain, [ids.clone().into()]))
                .await
                .unwrap()
                .unwrap()
                .try_get("", "QUERY PLAN")
                .unwrap();
            drop(walk);

            for (table, row_count) in [
                (
                    "derivation_dependency",
                    dependency_count * (OTHER_EVALUATION_COUNT + 1),
                ),
                ("build_job", build_job_count),
            ] {
                let read = table_rows_read(&plan[0]["Plan"], table);
                assert!(
                    read <= (6 * row_count) as f64,
                    "{} read {read} {table} rows, expected about {row_count}: {plan}",
                    query.name
                );
            }
            if query.name == ADOPT_BELOW_NAMED_ONLY_QUERY.name {
                let read = table_rows_read(&plan[0]["Plan"], "derivation_build");
                assert!(
                    read <= 2.5 * build_job_count as f64,
                    "The query read {read} builds for {build_job_count} build jobs that share one \
                     dependency in {plan}"
                );
            }
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn test_open_builds_without_build_job_are_reported_and_closed_or_out_of_scope_builds_are_ignored()
     {
        let [orphan, failed, named, fetchable, outside_scope] = ["1", "2", "3", "4", "5"];
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&path(orphan))
            .derivation(&path(failed))
            .build_status(BuildStatus::FailedPermanent)
            .derivation(&path(named))
            .job()
            .derivation(&path(fetchable))
            .output(&fetchable.repeat(32))
            .build_status(BuildStatus::Completed)
            .cached_path(&fetchable.repeat(32), "fetchable")
            .derivation(&path(outside_scope))
            .into_database()
            .await;
        db.execute("UPDATE derivation_build SET fetchable = (status = 3)")
            .await;
        let connection = db.connection();
        let mut ids = Vec::new();
        for key in [orphan, failed, named, fetchable, outside_scope] {
            ids.push(db.id_of(&path(key)).await);
        }

        let with_orphan = pending_orphans_among(&connection, &ids[..4]).await.unwrap();
        let without_orphan = pending_orphans_among(&connection, &ids[1..4])
            .await
            .unwrap();
        let empty_scope = pending_orphans_among(&connection, &[]).await.unwrap();
        let nil = DerivationId::new(uuid::Uuid::nil());
        let whole = read_open_build_window_without_build_job(&connection, nil, 100)
            .await
            .unwrap();
        let mut open = [ids[0], ids[2], ids[4]];
        open.sort_unstable();
        let first_two = read_open_build_window_without_build_job(&connection, nil, 2)
            .await
            .unwrap();
        let after_all = read_open_build_window_without_build_job(&connection, open[2], 100)
            .await
            .unwrap();
        db.finish().await;

        assert_eq!(
            (with_orphan, without_orphan, empty_scope),
            (true, false, false)
        );
        let mut orphans = whole.derivation_ids_without_build_job.clone();
        orphans.sort_unstable();
        let mut expected_orphans = vec![ids[0], ids[4]];
        expected_orphans.sort_unstable();
        assert_eq!(orphans, expected_orphans);
        assert_eq!(
            (whole.open_build_count_in_window, whole.last_derivation_id),
            (3, Some(open[2]))
        );
        assert_eq!(
            (
                first_two.open_build_count_in_window,
                first_two.last_derivation_id
            ),
            (2, Some(open[1]))
        );
        assert_eq!(after_all, OpenBuildWindowScanResult::default());
    }
}
