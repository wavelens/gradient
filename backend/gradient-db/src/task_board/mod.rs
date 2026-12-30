/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod dep_counts;

use crate::fetch_in_chunks;
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation_message::MessageLevel;
use gradient_entity::ids::{EntryPointId, EvaluationId, TaskId};
use gradient_util::latest::Latest;
use sea_orm::{
    ActiveEnum, ConnectionTrait, DatabaseTransaction, DbErr, FromQueryResult, TransactionTrait,
};
use std::collections::HashMap;
use std::time::Instant;
use uuid::Uuid;

pub type BuildStatusCounts = HashMap<BuildStatus, i64>;
pub type BuildStatusCountsCache = Latest<EvaluationId, (i64, BuildStatusCounts)>;
pub type BuildingDependencyCountCache = Latest<EvaluationId, (i64, i64)>;

#[derive(Debug, FromQueryResult)]
struct EvalStatusCountRow {
    evaluation: Uuid,
    status: i32,
    cnt: i64,
}

crate::sql! {
    BUILD_STATUS_COUNTS_BY_EVALUATION = "SELECT bj.evaluation AS evaluation, \
                COALESCE(bj.status_at_evaluation_end, db.status) AS status, COUNT(*) AS cnt \
         FROM build_job bj JOIN derivation_build db ON db.id = bj.derivation_build \
         WHERE bj.evaluation = ANY($1) \
         GROUP BY 1, 2",
        params = [EvaluationIds(64)],
        tier = Bulk;
}

async fn build_status_counts_by_evaluation<C: ConnectionTrait>(
    db: &C,
    eval_ids: &[EvaluationId],
) -> Result<HashMap<EvaluationId, HashMap<BuildStatus, i64>>, DbErr> {
    let rows = fetch_in_chunks(eval_ids, |chunk| async move {
        let ids: Vec<Uuid> = chunk.iter().map(|id| id.into_inner()).collect();
        EvalStatusCountRow::find_by_statement(BUILD_STATUS_COUNTS_BY_EVALUATION.bind([ids.into()]))
            .all(db)
            .await
    })
    .await?;

    let mut out: HashMap<EvaluationId, HashMap<BuildStatus, i64>> = HashMap::new();
    for r in rows {
        if let Ok(status) = BuildStatus::try_from(r.status) {
            *out.entry(EvaluationId(r.evaluation))
                .or_default()
                .entry(status)
                .or_insert(0) += r.cnt;
        }
    }

    Ok(out)
}

#[derive(Debug, FromQueryResult)]
struct EvalCountRow {
    evaluation: Uuid,
    cnt: i64,
}

crate::sql! {
    BUILDING_DEPENDENCY_COUNTS_BY_EVALUATION = "SELECT bj.evaluation AS evaluation, COUNT(*) AS cnt \
         FROM build_job bj \
         WHERE bj.evaluation = ANY($1) AND bj.status_at_evaluation_end IS NULL \
           AND (bj.derivation_build IN (SELECT id FROM derivation_build WHERE status = 2)) IS TRUE \
           AND bj.evaluation <> ALL (ARRAY( \
               SELECT ep.evaluation FROM derivation_build db \
               JOIN entry_point ep ON ep.derivation = db.derivation \
               WHERE db.id = bj.derivation_build)) \
         GROUP BY 1",
        params = [EvaluationIds(64)],
        tier = Bulk;
}

async fn uncached_building_dependency_counts<C: ConnectionTrait>(
    db: &C,
    eval_ids: &[EvaluationId],
) -> Result<HashMap<EvaluationId, i64>, DbErr> {
    if eval_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = fetch_in_chunks(eval_ids, |chunk| async move {
        let ids: Vec<Uuid> = chunk.iter().map(|id| id.into_inner()).collect();
        EvalCountRow::find_by_statement(BUILDING_DEPENDENCY_COUNTS_BY_EVALUATION.bind([ids.into()]))
            .all(db)
            .await
    })
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| (EvaluationId(r.evaluation), r.cnt))
        .collect())
}

/// Status changes, new build jobs and new entry points advance `graph_version`. The counts stay valid
/// while the evaluation version is unchanged.
async fn cached_counts_with_version_check<T: Clone + Default>(
    cache: &Latest<EvaluationId, (i64, T)>,
    evaluations_with_graph_version: &[(EvaluationId, i64)],
    count: impl AsyncFnOnce(&[EvaluationId]) -> Result<HashMap<EvaluationId, T>, DbErr>,
) -> Result<HashMap<EvaluationId, T>, DbErr> {
    let now = Instant::now();
    let mut out = HashMap::with_capacity(evaluations_with_graph_version.len());
    let mut stale = Vec::new();
    for &(id, graph_version) in evaluations_with_graph_version {
        match cache.get(&id, now) {
            Some((version, counts)) if version == graph_version => {
                out.insert(id, counts);
            }
            _ => stale.push((id, graph_version)),
        }
    }

    let stale_ids: Vec<EvaluationId> = stale.iter().map(|(id, _)| *id).collect();
    let mut counted = count(&stale_ids).await?;
    for (id, graph_version) in stale {
        let counts = counted.remove(&id).unwrap_or_default();
        cache.set(id, (graph_version, counts.clone()), now);
        out.insert(id, counts);
    }

    Ok(out)
}

pub async fn cached_build_status_counts<C: ConnectionTrait>(
    db: &C,
    cache: &BuildStatusCountsCache,
    evaluations_with_graph_version: &[(EvaluationId, i64)],
) -> Result<HashMap<EvaluationId, BuildStatusCounts>, DbErr> {
    cached_counts_with_version_check(cache, evaluations_with_graph_version, async |stale| {
        build_status_counts_by_evaluation(db, stale).await
    })
    .await
}

pub async fn cached_building_dependency_counts<C: ConnectionTrait>(
    db: &C,
    cache: &BuildingDependencyCountCache,
    evaluations_with_graph_version: &[(EvaluationId, i64)],
) -> Result<HashMap<EvaluationId, i64>, DbErr> {
    cached_counts_with_version_check(cache, evaluations_with_graph_version, async |stale| {
        uncached_building_dependency_counts(db, stale).await
    })
    .await
}

#[derive(Debug, FromQueryResult)]
struct EvalLevelCountRow {
    evaluation: Uuid,
    level: i32,
    cnt: i64,
}

crate::sql! {
    EVALUATION_MESSAGE_COUNTS = "SELECT evaluation, level, COUNT(*) AS cnt \
         FROM evaluation_message WHERE evaluation = ANY($1) \
         GROUP BY evaluation, level",
        params = [EvaluationIds(64)];
}

pub async fn evaluation_message_counts<C: ConnectionTrait>(
    db: &C,
    eval_ids: &[EvaluationId],
) -> Result<HashMap<EvaluationId, HashMap<MessageLevel, i64>>, DbErr> {
    let rows = fetch_in_chunks(eval_ids, |chunk| async move {
        let ids: Vec<Uuid> = chunk.iter().map(|id| id.into_inner()).collect();
        EvalLevelCountRow::find_by_statement(EVALUATION_MESSAGE_COUNTS.bind([ids.into()]))
            .all(db)
            .await
    })
    .await?;

    let mut out: HashMap<EvaluationId, HashMap<MessageLevel, i64>> = HashMap::new();
    for r in rows {
        if let Ok(level) = MessageLevel::try_from_value(&r.level) {
            *out.entry(EvaluationId(r.evaluation))
                .or_default()
                .entry(level)
                .or_insert(0) += r.cnt;
        }
    }

    Ok(out)
}

#[derive(Debug, FromQueryResult)]
struct StatusCountRow {
    status: i32,
    cnt: i64,
}

fn task_queue_summary_sql() -> String {
    format!(
        "SELECT b.status AS status, COUNT(*) AS cnt \
         FROM build_job bj \
         JOIN evaluation e ON e.id = bj.evaluation \
         JOIN derivation_build b ON b.id = bj.derivation_build \
         WHERE e.task = $1 AND e.status NOT IN ({eval_terminal}) \
           AND b.status IN ({live}) \
         GROUP BY b.status",
        eval_terminal =
            crate::sql::status::eval_in(&gradient_entity::evaluation::EvaluationStatus::TERMINAL),
        live = crate::sql::status::build_in(&[
            BuildStatus::Created,
            BuildStatus::Queued,
            BuildStatus::Building,
            BuildStatus::FailedTransient,
        ]),
    )
}

crate::sql_fn! {
    TASK_QUEUE_SUMMARY = task_queue_summary_sql,
        params = [TaskId],
        tier = Bulk;
}

pub async fn task_queue_summary<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<(i64, i64), DbErr> {
    let rows =
        StatusCountRow::find_by_statement(TASK_QUEUE_SUMMARY.bind([task.into_inner().into()]))
            .all(db)
            .await?;

    let mut building = 0i64;
    let mut queued = 0i64;
    for r in rows {
        match BuildStatus::try_from(r.status) {
            Ok(BuildStatus::Building) => building += r.cnt,
            Ok(BuildStatus::Created | BuildStatus::Queued | BuildStatus::FailedTransient) => {
                queued += r.cnt
            }
            _ => {}
        }
    }

    Ok((building, queued))
}

#[derive(Debug, FromQueryResult)]
struct DepCountRow {
    entry_point: Uuid,
    status: i32,
    cnt: i64,
}

/// `MATERIALIZED` is stopping the planner from inlining the jobs and the edge set. The closure
/// joins the jobs by hash: the planner is underestimating a recursive closure and a probe of
/// `build_job` per closure row cost up to five buffers per job.
const DEP_COUNTS_SQL: &str = "WITH RECURSIVE seeds(ep, root_drv) AS (SELECT * FROM unnest($1::uuid[], $2::uuid[])), \
    jobs AS MATERIALIZED ( \
       SELECT bj.derivation, COALESCE(bj.status_at_evaluation_end, b.status) AS status FROM build_job bj \
       JOIN derivation_build b ON b.id = bj.derivation_build \
       WHERE bj.evaluation = $3 \
    ), \
    edges AS MATERIALIZED ( \
       SELECT dd.derivation, dd.dependency FROM derivation_dependency dd \
       WHERE dd.derivation IN (SELECT derivation FROM jobs UNION SELECT root_drv FROM seeds) \
    ), \
    closure(ep, drv) AS ( \
       SELECT ep, root_drv FROM seeds \
       UNION \
       SELECT c.ep, e.dependency FROM closure c JOIN edges e ON e.derivation = c.drv \
    ) \
    SELECT c.ep AS entry_point, j.status AS status, COUNT(*) AS cnt \
    FROM closure c \
    JOIN seeds s ON s.ep = c.ep \
    JOIN jobs j ON j.derivation = c.drv \
    WHERE c.drv <> s.root_drv \
    GROUP BY c.ep, j.status";

crate::sql! {
    DEP_COUNTS_SQL_QUERY = DEP_COUNTS_SQL,
        params = [
            EntryPointIds(64),
            DerivationIds(64),
            EvaluationId,
        ],
        tier = Bulk,
        budget = crate::sql::Budget::bulk().buffers(800_000).because(
            "The planner can estimate an unanalyzed evaluation of 98,000 `build_job` rows at one row. Jobs then probe `derivation_build` and walk `derivation_dependency` edges. Jobs touch up to 7 buffers each."
        ),
        flags = [Walk];
}

pub async fn entry_point_dep_counts<C>(
    db: &C,
    evaluation: EvaluationId,
    seeds: &[(EntryPointId, Uuid)],
) -> Result<HashMap<EntryPointId, HashMap<BuildStatus, i64>>, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    if seeds.is_empty() {
        return Ok(HashMap::new());
    }

    let (eps, drvs): (Vec<Uuid>, Vec<Uuid>) = seeds
        .iter()
        .map(|(ep, drv)| (ep.into_inner(), *drv))
        .unzip();
    let walk = crate::graph::walks::begin_walk(db, &DEP_COUNTS_SQL_QUERY).await?;
    let rows = DepCountRow::find_by_statement(DEP_COUNTS_SQL_QUERY.bind([
        eps.into(),
        drvs.into(),
        evaluation.into_inner().into(),
    ]))
    .all(&*walk)
    .await?;
    walk.commit().await?;

    let mut out: HashMap<EntryPointId, HashMap<BuildStatus, i64>> = HashMap::new();
    for r in rows {
        if let Ok(status) = BuildStatus::try_from(r.status) {
            *out.entry(EntryPointId(r.entry_point))
                .or_default()
                .entry(status)
                .or_insert(0) += r.cnt;
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::mock_db;
    use sea_orm::Value;
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn counted(
        evaluation: EvaluationId,
        status: BuildStatus,
        cnt: i64,
    ) -> BTreeMap<&'static str, Value> {
        BTreeMap::from([
            ("evaluation", Value::Uuid(Some(evaluation.into_inner()))),
            ("status", Value::Int(Some(status as i32))),
            ("cnt", Value::BigInt(Some(cnt))),
        ])
    }

    #[tokio::test]
    async fn counts_are_reread_only_after_the_graph_version_moves() {
        let id = EvaluationId::now_v7();
        let at = |graph_version: i64| (id, graph_version);
        let db = mock_db()
            .append_query_results([vec![counted(id, BuildStatus::Queued, 3)]])
            .append_query_results([vec![counted(id, BuildStatus::Completed, 3)]])
            .into_connection();
        let cache = BuildStatusCountsCache::new(Duration::from_secs(600));

        let first = cached_build_status_counts(&db, &cache, &[at(7)])
            .await
            .unwrap();
        let same = cached_build_status_counts(&db, &cache, &[at(7)])
            .await
            .unwrap();
        let moved = cached_build_status_counts(&db, &cache, &[at(8)])
            .await
            .unwrap();

        assert_eq!(first[&id][&BuildStatus::Queued], 3);
        assert_eq!(
            same, first,
            "an unchanged graph version must not query again"
        );
        assert_eq!(moved[&id].get(&BuildStatus::Completed), Some(&3));
        assert_eq!(db.into_transaction_log().len(), 2);
    }

    #[tokio::test]
    async fn building_dependencies_exclude_own_entry_points_and_builds_not_running_now() {
        use gradient_fixtures::shape::shape;

        let (evaluation, other_evaluation) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let drv = |letter: &str| format!("{}-{letter}.drv", letter.repeat(32));
        let db = shape()
            .evaluation(evaluation)
            .derivation(&drv("a"))
            .build_status(BuildStatus::Building)
            .job()
            .entry_point("package")
            .derivation(&drv("b"))
            .build_status(BuildStatus::Building)
            .job()
            .derivation(&drv("c"))
            .build_status(BuildStatus::Building)
            .job()
            .derivation(&drv("d"))
            .build_status(BuildStatus::Queued)
            .job()
            .derivation(&drv("f"))
            .build_status(BuildStatus::Building)
            .job()
            .job_option(|job| job.status_at_evaluation_end = Some(BuildStatus::Building))
            .evaluation(other_evaluation)
            .derivation(&drv("a"))
            .job()
            .into_database()
            .await;
        let cache = BuildingDependencyCountCache::new(Duration::from_secs(600));

        let counts = cached_building_dependency_counts(
            &db.connection(),
            &cache,
            &[(evaluation, 1), (other_evaluation, 1)],
        )
        .await
        .unwrap();
        db.finish().await;

        assert_eq!(
            counts,
            HashMap::from([(evaluation, 2), (other_evaluation, 1)])
        );
    }

    #[tokio::test]
    async fn test_entry_point_dep_counts_counts_closure_job_statuses_excluding_root() {
        use gradient_fixtures::shape::shape;

        let (evaluation, other_evaluation) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let drv = |letter: &str| format!("{}-{letter}.drv", letter.repeat(32));
        let db = shape()
            .evaluation(evaluation)
            .derivation(&drv("a"))
            .build_status(BuildStatus::Queued)
            .job()
            .entry_point("root")
            .derivation(&drv("b"))
            .build_status(BuildStatus::Completed)
            .job()
            .derivation(&drv("c"))
            .build_status(BuildStatus::Completed)
            .job()
            .derivation(&drv("d"))
            .build_status(BuildStatus::Building)
            .job()
            .derivation(&drv("g"))
            .build_status(BuildStatus::FailedPermanent)
            .derivation(&drv("f"))
            .build_status(BuildStatus::Queued)
            .derivation(&drv("a"))
            .depends_on(&drv("b"))
            .depends_on(&drv("c"))
            .derivation(&drv("c"))
            .depends_on(&drv("d"))
            .depends_on(&drv("g"))
            .depends_on(&drv("f"))
            .evaluation(other_evaluation)
            .derivation(&drv("f"))
            .job()
            .into_database()
            .await;
        let root = db.entry_points(evaluation).await[0].id;
        let root_drv = db.id_of(&drv("a")).await.into_inner();

        let counts = entry_point_dep_counts(&db.connection(), evaluation, &[(root, root_drv)])
            .await
            .unwrap();
        let none = entry_point_dep_counts(&db.connection(), evaluation, &[])
            .await
            .unwrap();
        db.finish().await;

        assert_eq!(
            counts[&root],
            HashMap::from([(BuildStatus::Completed, 2), (BuildStatus::Building, 1)]),
            "the root, a dependency without a job and a job of another evaluation are not counted"
        );
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn a_failed_evaluation_keeps_its_counts_after_another_evaluation_requeues_its_builds() {
        use crate::status::{build_change, evaluation_change};
        use gradient_entity::evaluation::EvaluationStatus;
        use gradient_fixtures::shape::shape;
        use gradient_types::CEvaluation;
        use sea_orm::{ColumnTrait, QueryFilter};

        const FAILED: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-keyutils.drv";
        const BLOCKED: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-hello.drv";
        let (failed, retry) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = shape()
            .evaluation(failed)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(FAILED)
            .build_status(BuildStatus::FailedPermanent)
            .job()
            .derivation(BLOCKED)
            .build_status(BuildStatus::DependencyFailed)
            .depends_on(FAILED)
            .job()
            .evaluation(retry)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(FAILED)
            .job()
            .derivation(BLOCKED)
            .job()
            .into_database()
            .await;
        let conn = db.connection();
        evaluation_change(EvaluationStatus::Failed.report())
            .filter(CEvaluation::Id.eq(failed))
            .exec(&conn)
            .await
            .expect("the evaluation fails");
        let at_end = build_status_counts_by_evaluation(&conn, &[failed])
            .await
            .unwrap();

        build_change(BuildStatus::REQUEUE)
            .exec(&conn)
            .await
            .expect("the retry requeues the shared builds");
        let after_retry = build_status_counts_by_evaluation(&conn, &[failed, retry])
            .await
            .unwrap();
        db.finish().await;

        let expected = HashMap::from([
            (BuildStatus::FailedPermanent, 1),
            (BuildStatus::DependencyFailed, 1),
        ]);
        assert_eq!(at_end[&failed], expected);
        assert_eq!(after_retry[&failed], expected);
        assert_eq!(
            after_retry[&retry],
            HashMap::from([(BuildStatus::Created, 2)])
        );
    }
}
