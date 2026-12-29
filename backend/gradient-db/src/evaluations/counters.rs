/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The `evaluation_shared_build_*` triggers are the only writers of the ledger.

use crate::advisory_locks::FOLD_LOCK;
use crate::scheduling::assignment_record::BUILD_KEY_PREFIX;
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, QueryResult, TransactionTrait, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EvalCounters {
    pub named: i64,
    pub active: i64,
    pub failed: i64,
    pub queued: i64,
    pub building: i64,
}

impl EvalCounters {
    fn from_row(row: &QueryResult) -> Result<Self, DbErr> {
        Ok(Self {
            named: row.try_get("", "named")?,
            active: row.try_get("", "active")?,
            failed: row.try_get("", "failed")?,
            queued: row.try_get("", "queued")?,
            building: row.try_get("", "building")?,
        })
    }
}

crate::sql! {
    EVAL_COUNTERS = "SELECT \
        (e.named_shared_builds + coalesce(sum(d.named), 0))::bigint AS named, \
        (e.active_shared_builds + coalesce(sum(d.active), 0))::bigint AS active, \
        (e.failed_shared_builds + coalesce(sum(d.failed), 0))::bigint AS failed, \
        (e.queued_shared_builds + coalesce(sum(d.queued), 0))::bigint AS queued, \
        (e.building_shared_builds + coalesce(sum(d.building), 0))::bigint AS building \
        FROM evaluation e LEFT JOIN evaluation_shared_build_delta d ON d.evaluation = e.id \
        WHERE e.id = $1 GROUP BY e.id",
        params = [EvaluationId],
        tier = Hot;

    IN_FLIGHT_COUNTERS = "SELECT e.id, \
        (e.named_shared_builds + coalesce(sum(d.named), 0))::bigint AS named, \
        (e.active_shared_builds + coalesce(sum(d.active), 0))::bigint AS active, \
        (e.failed_shared_builds + coalesce(sum(d.failed), 0))::bigint AS failed, \
        (e.queued_shared_builds + coalesce(sum(d.queued), 0))::bigint AS queued, \
        (e.building_shared_builds + coalesce(sum(d.building), 0))::bigint AS building \
        FROM evaluation e LEFT JOIN evaluation_shared_build_delta d ON d.evaluation = e.id \
        WHERE e.id = ANY($1::uuid[]) GROUP BY e.id",
        params = [EvaluationIds(64)],
        tier = Bulk;

    FOLD_LOCK_TRY = "SELECT pg_try_advisory_xact_lock($1) AS locked",
        params = [Int(FOLD_LOCK)],
        tier = Hot;

    FOLD_LOCK_WAIT = "SELECT pg_advisory_xact_lock($1)",
        params = [Int(FOLD_LOCK)],
        tier = Hot;

    // SKIP LOCKED is keeping the fold and the recount from waiting on an evaluation row.
    // Neither can close a deadlock with a writer holding one.
    // A skipped evaluation is staying in the ledger for the next pass.
    FOLD_SHARED_BUILD_DELTAS = "WITH locked AS (SELECT id FROM evaluation \
        WHERE id IN (SELECT evaluation FROM evaluation_shared_build_delta) \
        ORDER BY id FOR NO KEY UPDATE SKIP LOCKED), \
        gone AS (DELETE FROM evaluation_shared_build_delta d USING locked \
        WHERE d.evaluation = locked.id RETURNING \
        d.evaluation, d.named, d.active, d.failed, d.queued, d.building), \
        s AS (SELECT evaluation, sum(named)::int AS named, sum(active)::int AS active, \
              sum(failed)::int AS failed, sum(queued)::int AS queued, \
              sum(building)::int AS building FROM gone GROUP BY evaluation) \
        UPDATE evaluation e SET named_shared_builds = e.named_shared_builds + s.named, \
        active_shared_builds = e.active_shared_builds + s.active, \
        failed_shared_builds = e.failed_shared_builds + s.failed, \
        queued_shared_builds = e.queued_shared_builds + s.queued, \
        building_shared_builds = e.building_shared_builds + s.building \
        FROM s WHERE e.id = s.evaluation",
        params = [],
        tier = Bulk;
}

fn shared_build_counter_conditions(alias: &str) -> [(&'static str, String); 4] {
    [
        (
            "active",
            crate::graph::predicates::evaluation_unfinished_predicate(alias),
        ),
        (
            "failed",
            format!(
                "{alias}.status IN ({})",
                crate::sql::status::build_in(&BuildStatus::REQUEUEABLE)
            ),
        ),
        (
            "queued",
            format!(
                "{alias}.status = {}",
                crate::sql::status::build(BuildStatus::Queued)
            ),
        ),
        (
            "building",
            format!(
                "{alias}.status = {}",
                crate::sql::status::build(BuildStatus::Building)
            ),
        ),
    ]
}

static RECOUNT_EVAL_COUNTERS_SQL: LazyLock<String> = LazyLock::new(|| {
    let counts = shared_build_counter_conditions("db")
        .map(|(name, condition)| format!("coalesce(sum(({condition})::int), 0)::int AS {name}"))
        .join(", ");
    format!(
        "WITH locked AS (SELECT id FROM evaluation \
        WHERE id = ANY($1::uuid[]) ORDER BY id FOR NO KEY UPDATE SKIP LOCKED), \
        gone AS (DELETE FROM evaluation_shared_build_delta d USING locked \
        WHERE d.evaluation = locked.id RETURNING \
        d.evaluation, d.named, d.active, d.failed, d.queued, d.building), \
        pending AS (SELECT evaluation, sum(named)::int AS named, sum(active)::int AS active, \
              sum(failed)::int AS failed, sum(queued)::int AS queued, \
              sum(building)::int AS building FROM gone GROUP BY evaluation), \
        c AS (SELECT e.id, count(bj.id)::int AS named, {counts} \
              FROM locked e LEFT JOIN build_job bj ON bj.evaluation = e.id \
              LEFT JOIN derivation_build db ON db.id = bj.derivation_build \
              GROUP BY e.id) \
        UPDATE evaluation e SET named_shared_builds = c.named, active_shared_builds = c.active, \
        failed_shared_builds = c.failed, queued_shared_builds = c.queued, building_shared_builds = c.building \
        FROM c LEFT JOIN pending p ON p.evaluation = c.id \
        WHERE e.id = c.id AND (e.named_shared_builds, e.active_shared_builds, e.failed_shared_builds, \
        e.queued_shared_builds, e.building_shared_builds) IS DISTINCT FROM \
        (c.named, c.active, c.failed, c.queued, c.building) \
        RETURNING (old.named_shared_builds + coalesce(p.named, 0), \
        old.active_shared_builds + coalesce(p.active, 0), old.failed_shared_builds + coalesce(p.failed, 0), \
        old.queued_shared_builds + coalesce(p.queued, 0), \
        old.building_shared_builds + coalesce(p.building, 0)) IS DISTINCT FROM \
        (c.named, c.active, c.failed, c.queued, c.building) AS drifted"
    )
});

crate::sql_lazy! {
    RECOUNT_EVAL_COUNTERS = || RECOUNT_EVAL_COUNTERS_SQL.as_str(),
        params = [EvaluationIds(64)],
        tier = Sweep;
}

crate::sql_fn! {
    IN_FLIGHT_EVALS = in_flight_evals_sql,
        params = [];

    EVAL_IDS_WITH_BUILDING_BUILDS = eval_ids_with_building_builds_sql,
        params = [EvaluationIds(64)],
        tier = Bulk;

    UNFINISHED_SHARED_BUILD_IDS = unfinished_shared_build_ids_sql,
        params = [SharedBuildIds(64)],
        tier = Bulk;
}

fn eval_ids_with_building_builds_sql() -> String {
    format!(
        "WITH building AS MATERIALIZED (SELECT db.derivation FROM dispatched_job dj \
         CROSS JOIN LATERAL (SELECT db.derivation FROM derivation_build db \
         WHERE db.id = CASE WHEN dj.job_id LIKE '{BUILD_KEY_PREFIX}%' \
         THEN substr(dj.job_id, {id_start})::uuid END AND db.status = {building} OFFSET 0) db \
         WHERE dj.finished_at IS NULL) \
         SELECT e.id FROM unnest($1::uuid[]) e(id) WHERE EXISTS (SELECT 1 FROM building b \
         WHERE EXISTS (SELECT 1 FROM build_job bj WHERE bj.evaluation = e.id \
         AND bj.derivation = b.derivation OFFSET 0) OFFSET 0)",
        id_start = BUILD_KEY_PREFIX.len() + 1,
        building = crate::sql::status::build(BuildStatus::Building),
    )
}

fn unfinished_shared_build_ids_sql() -> String {
    format!(
        "SELECT db.id FROM derivation_build db WHERE db.id = ANY($1::uuid[]) AND {}",
        crate::graph::predicates::evaluation_unfinished_predicate("db"),
    )
}

fn in_flight_evals_sql() -> String {
    format!(
        "SELECT id FROM evaluation WHERE status IN ({})",
        crate::sql::status::eval_in(&EvaluationStatus::ACTIVE),
    )
}

fn uuids(evaluations: &[EvaluationId]) -> Value {
    evaluations
        .iter()
        .map(|e| e.into_inner())
        .collect::<Vec<uuid::Uuid>>()
        .into()
}

pub async fn eval_counters<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Option<EvalCounters>, DbErr> {
    db.query_one_raw(EVAL_COUNTERS.bind([Value::Uuid(Some(evaluation.into_inner()))]))
        .await?
        .map(|row| EvalCounters::from_row(&row))
        .transpose()
}

pub async fn in_flight_counters<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
) -> Result<HashMap<EvaluationId, EvalCounters>, DbErr> {
    let mut out = HashMap::with_capacity(evaluations.len());
    for chunk in evaluations.chunks(crate::IN_CHUNK_SIZE) {
        for row in db
            .query_all_raw(IN_FLIGHT_COUNTERS.bind([uuids(chunk)]))
            .await?
        {
            let id = EvaluationId::new(row.try_get::<uuid::Uuid>("", "id")?);
            out.insert(id, EvalCounters::from_row(&row)?);
        }
    }

    Ok(out)
}

pub async fn eval_ids_with_building_builds<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
) -> Result<HashSet<EvaluationId>, DbErr> {
    let mut found = HashSet::new();
    for chunk in evaluations.chunks(crate::IN_CHUNK_SIZE) {
        for row in db
            .query_all_raw(EVAL_IDS_WITH_BUILDING_BUILDS.bind([uuids(chunk)]))
            .await?
        {
            found.insert(EvaluationId::new(row.try_get("", "id")?));
        }
    }

    Ok(found)
}

pub async fn unfinished_shared_build_ids<C: ConnectionTrait>(
    db: &C,
    shared_builds: &[DerivationBuildId],
) -> Result<HashSet<DerivationBuildId>, DbErr> {
    let mut found = HashSet::new();
    for chunk in shared_builds.chunks(crate::IN_CHUNK_SIZE) {
        let ids: Vec<uuid::Uuid> = chunk.iter().map(|b| b.into_inner()).collect();
        for row in db
            .query_all_raw(UNFINISHED_SHARED_BUILD_IDS.bind([ids.into()]))
            .await?
        {
            found.insert(DerivationBuildId::new(row.try_get("", "id")?));
        }
    }

    Ok(found)
}

pub async fn fold_shared_build_deltas<C>(db: &C) -> Result<bool, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    let locked = txn
        .query_one_raw(FOLD_LOCK_TRY.bind([FOLD_LOCK.into()]))
        .await?
        .map(|r| r.try_get::<bool>("", "locked"))
        .transpose()?
        .unwrap_or(false);
    if !locked {
        return Ok(false);
    }

    txn.execute_raw(FOLD_SHARED_BUILD_DELTAS.stmt()).await?;
    txn.commit().await?;
    Ok(true)
}

pub async fn recount_eval_shared_build_counters<C>(db: &C) -> Result<u64, DbErr>
where
    C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
{
    let evaluations: Vec<EvaluationId> = db
        .query_all_raw(IN_FLIGHT_EVALS.stmt())
        .await?
        .iter()
        .map(|r| r.try_get::<uuid::Uuid>("", "id").map(EvaluationId::new))
        .collect::<Result<_, _>>()?;

    recount_evaluations(db, &evaluations).await
}

pub async fn recount_evaluations<C>(db: &C, evaluations: &[EvaluationId]) -> Result<u64, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let mut drift = 0;
    for chunk in evaluations.chunks(crate::IN_CHUNK_SIZE) {
        let txn = db.begin().await?;
        txn.execute_raw(FOLD_LOCK_WAIT.bind([FOLD_LOCK.into()]))
            .await?;
        drift += txn
            .query_all_raw(RECOUNT_EVAL_COUNTERS.bind([uuids(chunk)]))
            .await?
            .iter()
            .filter(|r| r.try_get::<bool>("", "drifted").unwrap_or(true))
            .count() as u64;
        txn.commit().await?;
    }

    Ok(drift)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::mock_db;
    use sea_orm::Value;
    use std::collections::BTreeMap;

    #[test]
    fn membership_matches_the_graph_predicates() {
        let f = gradient_migration::function_sql("evaluation_shared_build_counts");
        let body = shared_build_counter_conditions("evaluation_shared_build_counts")
            .map(|(_, condition)| format!("({condition})::int"))
            .join(", ");
        assert!(
            f.contains(&format!("AS $$ SELECT {body} $$;")),
            "{f}\n{body}"
        );
    }

    async fn evaluation_with_two_ledger_rows()
    -> (gradient_fixtures::database::TestDatabase, EvaluationId) {
        use gradient_fixtures::shape::shape;

        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        db.execute(&format!(
            "INSERT INTO evaluation_shared_build_delta \
             (evaluation, named, active, failed, queued, building) \
             VALUES ('{evaluation}', 2, 1, 0, 1, 0), ('{evaluation}', 1, 0, 1, 0, 0)"
        ))
        .await;
        (db, evaluation)
    }

    #[tokio::test]
    async fn the_fold_deletes_what_it_adds_in_one_statement() {
        let (db, evaluation) = evaluation_with_two_ledger_rows().await;

        assert!(fold_shared_build_deltas(&db.connection()).await.unwrap());

        let ledger = db
            .texts("SELECT count(*)::text FROM evaluation_shared_build_delta")
            .await;
        let stored = db
            .texts(&format!(
                "SELECT concat_ws(',', named_shared_builds, active_shared_builds, \
                 failed_shared_builds, queued_shared_builds, building_shared_builds) \
                 FROM evaluation WHERE id = '{evaluation}'"
            ))
            .await;
        db.finish().await;
        assert_eq!(ledger, vec!["0"]);
        assert_eq!(stored, vec!["3,1,1,1,0"]);
    }

    #[tokio::test]
    async fn the_recount_clears_the_ledger_it_counted_past() {
        let (db, evaluation) = evaluation_with_two_ledger_rows().await;
        db.execute(&format!(
            "UPDATE evaluation SET named_shared_builds = 7 WHERE id = '{evaluation}'"
        ))
        .await;

        let drift = recount_evaluations(&db.connection(), &[evaluation])
            .await
            .unwrap();

        let ledger = db
            .texts("SELECT count(*)::text FROM evaluation_shared_build_delta")
            .await;
        let counters = eval_counters(&db.connection(), evaluation).await.unwrap();
        db.finish().await;
        assert_eq!(drift, 1);
        assert_eq!(ledger, vec!["0"]);
        assert_eq!(counters, Some(EvalCounters::default()));
    }

    #[tokio::test]
    async fn counters_are_one_read() {
        let row = BTreeMap::from([
            ("named".to_owned(), Value::BigInt(Some(3))),
            ("active".to_owned(), Value::BigInt(Some(1))),
            ("failed".to_owned(), Value::BigInt(Some(0))),
            ("queued".to_owned(), Value::BigInt(Some(1))),
            ("building".to_owned(), Value::BigInt(Some(0))),
        ]);
        let db = mock_db()
            .append_query_results([vec![row]])
            .into_connection();

        let c = eval_counters(&db, EvaluationId::now_v7())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            c,
            EvalCounters {
                named: 3,
                active: 1,
                queued: 1,
                ..Default::default()
            }
        );
        assert_eq!(db.into_transaction_log().len(), 1);
    }
}
