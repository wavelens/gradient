/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::memory_kill_retries::AttemptKilledForMemory;
use gradient_types::*;
use sea_orm::sea_query::Query;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, QueryFilter};
use std::collections::HashSet;

pub async fn of_derivations<C: ConnectionTrait>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<Vec<MDerivationDependency>, DbErr> {
    crate::fetch_in_chunks(derivations, |chunk| {
        EDerivationDependency::find()
            .filter(CDerivationDependency::Derivation.is_in(chunk))
            .all(db)
    })
    .await
}

pub async fn build_inputs_of<C: ConnectionTrait>(
    db: &C,
    derivations: Vec<DerivationId>,
) -> Result<Vec<MDerivationDependency>, DbErr> {
    EDerivationDependency::find()
        .filter(CDerivationDependency::Derivation.is_in(derivations))
        .all(db)
        .await
}

pub async fn runtime_dependency_pairs<C: ConnectionTrait>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<HashSet<(DerivationId, DerivationId)>, DbErr> {
    if derivations.is_empty() {
        return Ok(HashSet::new());
    }

    let ids: Vec<sea_orm::prelude::Uuid> = derivations.iter().map(|d| d.into_inner()).collect();
    db.query_all_raw(RUNTIME_DEPENDENCY_PAIRS.bind([ids.into()]))
        .await?
        .iter()
        .map(|row| {
            Ok((
                DerivationId::new(row.try_get("", "derivation")?),
                DerivationId::new(row.try_get("", "dependency")?),
            ))
        })
        .collect()
}

pub async fn build_dependents_of<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    derivations: Vec<DerivationId>,
) -> Result<Vec<MDerivationDependency>, DbErr> {
    let evaluation_derivations = Query::select()
        .column(CBuildJob::Derivation)
        .from(gradient_entity::build_job::Entity)
        .and_where(CBuildJob::Evaluation.eq(evaluation))
        .to_owned();
    EDerivationDependency::find()
        .filter(CDerivationDependency::Dependency.is_in(derivations))
        .filter(CDerivationDependency::Derivation.in_subquery(evaluation_derivations))
        .all(db)
        .await
}

crate::sql! {
    RUNTIME_DEPENDENCY_PAIRS = "SELECT derivation, dependency FROM derivation_runtime_dependency \
     WHERE derivation = ANY($1::uuid[]) AND dependency = ANY($1::uuid[])",
        params = [DerivationIds(500)],
        tier = Bulk;

    BUILD_METRIC_VALUES_COPIED_FROM_DERIVATION = r#"
SELECT
    coalesce((SELECT array_agg(input.pname ORDER BY input.pname)
              FROM (SELECT DISTINCT coalesce(nullif(d.pname, ''),
                                             regexp_replace(d.name, '-[0-9][^-]*$', '')) COLLATE "C" AS pname
                    FROM derivation_dependency e JOIN derivation d ON d.id = e.dependency
                    WHERE e.derivation = $1) input),
             '{}') AS input_pnames,
    coalesce((SELECT array_agg(s.name::text ORDER BY s.name COLLATE "C")
              FROM derivation_feature f JOIN system_requirement s ON s.id = f.feature
              WHERE f.derivation = $1 AND s.kind = 'feature'),
             '{}') AS required_features,
    (SELECT count(*)::int FROM derivation_output o WHERE o.derivation = $1) AS output_count,
    coalesce((SELECT array_agg(o.hash ORDER BY o.name COLLATE "C") FILTER (WHERE o.hash IS NOT NULL)
              FROM derivation_output o WHERE o.derivation = $1),
             '{}') AS output_hashes
"#,
        params = [DerivationId];

    FILL_BUILD_METRIC_ROW_AFTER_UPLOAD = r#"
UPDATE derivation_metric m
SET output_nar_bytes = coalesce((
        SELECT CASE WHEN count(sized.nar_size) = m.output_count THEN sum(sized.nar_size)::bigint END
        FROM derivation_output o
        CROSS JOIN LATERAL (
            SELECT coalesce(o.nar_size,
                            (SELECT max(c.nar_size) FROM cached_path c WHERE c.hash = o.hash))
                       AS nar_size
        ) sized
        WHERE o.derivation = m.derivation), m.output_nar_bytes),
    upload_ms = CASE WHEN m.dispatched_job = $3 THEN $4::bigint END,
    completed_at = $5
WHERE m.id = (
    SELECT r.id FROM derivation_metric r
    WHERE r.derivation = (SELECT b.derivation FROM derivation_build b WHERE b.id = $1)
      AND r.worker_id = $2
      AND (r.dispatched_job = $3 OR (r.completed_at IS NULL AND NOT r.oom_killed))
    ORDER BY (r.dispatched_job = $3) IS TRUE DESC, r.created_at DESC
    LIMIT 1)
"#,
        params = [SharedBuildId, Text("worker"), NewUuid, Int(1_000), Now];
}

#[derive(Debug, Default, PartialEq, sea_orm::FromQueryResult)]
pub struct BuildMetricValuesCopiedFromDerivation {
    pub input_pnames: Vec<String>,
    pub required_features: Vec<String>,
    pub output_count: i32,
    pub output_hashes: Vec<String>,
}

pub async fn build_metric_values_copied_from_derivation<C: ConnectionTrait>(
    db: &C,
    derivation: DerivationId,
) -> Result<BuildMetricValuesCopiedFromDerivation, DbErr> {
    use sea_orm::FromQueryResult;
    Ok(BuildMetricValuesCopiedFromDerivation::find_by_statement(
        BUILD_METRIC_VALUES_COPIED_FROM_DERIVATION
            .bind([sea_orm::Value::Uuid(Some(derivation.into_inner()))]),
    )
    .one(db)
    .await?
    .unwrap_or_default())
}

pub async fn fill_build_metric_row_after_upload<C: ConnectionTrait>(
    db: &C,
    shared_build: DerivationBuildId,
    worker_id: &str,
    completed_job: DispatchedJobId,
    upload_ms: Option<i64>,
) -> Result<(), DbErr> {
    db.execute_raw(FILL_BUILD_METRIC_ROW_AFTER_UPLOAD.bind([
        sea_orm::Value::Uuid(Some(shared_build.into_inner())),
        worker_id.into(),
        sea_orm::Value::Uuid(Some(completed_job.into_inner())),
        upload_ms.into(),
        now().into(),
    ]))
    .await?;
    Ok(())
}

crate::sql! {
    OOM_KILLED_ATTEMPTS_QUERY = r#"
SELECT m.build_cores AS cores, m.peak_ram_mb,
       (job.worker_context->>'ram_available_mb')::bigint AS ram_available_mb,
       (job.worker_context->>'ram_without_jobs_mb')::bigint AS ram_without_jobs_mb,
       (job.worker_context->>'ram_total_mb')::bigint AS ram_total_mb,
       coalesce(m.dispatched_job = $3, false) AS current_dispatch
FROM derivation_metric m
LEFT JOIN dispatched_job job ON job.id = m.dispatched_job
WHERE m.derivation = $1 AND m.project = $2 AND m.oom_killed AND m.build_cores > 0
"#,
        params = [DerivationId, ProjectId, NewUuid];
}

#[derive(FromQueryResult)]
struct OutOfMemoryKillRow {
    cores: i32,
    peak_ram_mb: Option<i64>,
    ram_available_mb: Option<i64>,
    ram_without_jobs_mb: Option<i64>,
    ram_total_mb: Option<i64>,
    current_dispatch: bool,
}

pub async fn out_of_memory_kills_with_current_dispatch_flag<C: ConnectionTrait>(
    db: &C,
    derivation: DerivationId,
    project: ProjectId,
    current_dispatch: DispatchedJobId,
) -> Result<Vec<(AttemptKilledForMemory, bool)>, DbErr> {
    let rows = OutOfMemoryKillRow::find_by_statement(OOM_KILLED_ATTEMPTS_QUERY.bind([
        sea_orm::Value::Uuid(Some(derivation.into_inner())),
        sea_orm::Value::Uuid(Some(project.into_inner())),
        sea_orm::Value::Uuid(Some(current_dispatch.into_inner())),
    ]))
    .all(db)
    .await?;
    let positive = |mb: Option<i64>| {
        mb.and_then(|mb| u64::try_from(mb).ok())
            .filter(|mb| *mb > 0)
    };
    Ok(rows
        .into_iter()
        .map(|row| {
            let kill = AttemptKilledForMemory {
                cores: row.cores.unsigned_abs(),
                peak_ram_mb: positive(row.peak_ram_mb),
                ram_available_mb: positive(row.ram_available_mb),
                ram_without_jobs_mb: positive(row.ram_without_jobs_mb),
                ram_total_mb: positive(row.ram_total_mb),
            };
            (kill, row.current_dispatch)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::ids::DerivationMetricId;
    use gradient_entity::{
        derivation, derivation_metric, dispatched_job, project, user, worker_registration,
    };
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::ids::{project_id, user_id};
    use gradient_fixtures::{rows, test_date};
    use gradient_types::ids::WorkerRegistrationId;

    #[tokio::test]
    async fn oom_kills_only_own_project_with_worker_ram_and_current_attempt_marked() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        crate::rows::insert::<user::Entity, _>(&conn, rows::user())
            .await
            .expect("the owner is written");
        crate::rows::insert::<project::Entity, _>(&conn, rows::project())
            .await
            .expect("the project is written");
        let unrelated_project_with_own_worker_registration =
            crate::rows::insert::<project::Entity, _>(
                &conn,
                rows::project_with_id(ProjectId::now_v7(), "second-project"),
            )
            .await
            .expect("the second project is written");
        let main_project_worker_registration =
            crate::rows::insert::<worker_registration::Entity, _>(
                &conn,
                worker_registration::Model {
                    id: WorkerRegistrationId::now_v7(),
                    peer_id: project_id(),
                    worker_id: "main-worker".into(),
                    created_by: Some(user_id()),
                    ..rows::worker_registration(true, false)
                },
            )
            .await
            .expect("the main registration is written");
        let second_project_worker_registration =
            crate::rows::insert::<worker_registration::Entity, _>(
                &conn,
                worker_registration::Model {
                    id: WorkerRegistrationId::now_v7(),
                    peer_id: unrelated_project_with_own_worker_registration.id,
                    worker_id: "second-worker".into(),
                    created_by: Some(user_id()),
                    ..rows::worker_registration(true, false)
                },
            )
            .await
            .expect("the second registration is written");
        let derivation_id = DerivationId::now_v7();
        crate::rows::insert::<derivation::Entity, _>(
            &conn,
            rows::derivation_named(derivation_id, "sample"),
        )
        .await
        .expect("the derivation is written");
        let write_out_of_memory_killed_metric_row =
            async |build_cores: i32,
                   concurrent_builds: Option<i32>,
                   worker_registration: Option<WorkerRegistrationId>,
                   project: Option<ProjectId>,
                   worker_context: serde_json::Value| {
                let dispatched_job = DispatchedJobId::now_v7();
                crate::rows::insert::<dispatched_job::Entity, _>(
                    &conn,
                    dispatched_job::Model {
                        id: dispatched_job,
                        project: project.unwrap_or_default(),
                        worker_id: "worker".into(),
                        score_breakdown: serde_json::json!({}),
                        worker_context,
                        job_context: serde_json::json!({}),
                        ..Default::default()
                    },
                )
                .await
                .expect("the dispatch is written");
                crate::rows::insert::<derivation_metric::Entity, _>(
                    &conn,
                    derivation_metric::Model {
                        id: DerivationMetricId::now_v7(),
                        derivation: derivation_id,
                        architecture: "x86_64-linux".into(),
                        oom_killed: true,
                        build_cores: Some(build_cores),
                        concurrent_builds,
                        peak_ram_mb: Some(1_936),
                        dispatched_job: Some(dispatched_job),
                        worker_id: "worker".into(),
                        worker_registration,
                        project,
                        created_at: test_date(),
                        ..Default::default()
                    },
                )
                .await
                .expect("the metric row is written");
                dispatched_job
            };
        write_out_of_memory_killed_metric_row(
            32,
            Some(0),
            Some(main_project_worker_registration.id),
            Some(project_id()),
            serde_json::json!({ "ram_total_mb": 3_000, "ram_available_mb": 2_581, "ram_without_jobs_mb": 2_600 }),
        )
        .await;
        write_out_of_memory_killed_metric_row(
            24,
            Some(1),
            Some(main_project_worker_registration.id),
            Some(project_id()),
            serde_json::json!({ "ram_total_mb": 3_000, "ram_available_mb": 1_581, "ram_without_jobs_mb": 2_600 }),
        )
        .await;
        let current_dispatch = write_out_of_memory_killed_metric_row(
            16,
            None,
            None,
            Some(project_id()),
            serde_json::Value::Null,
        )
        .await;
        write_out_of_memory_killed_metric_row(
            8,
            None,
            Some(second_project_worker_registration.id),
            Some(unrelated_project_with_own_worker_registration.id),
            serde_json::json!({ "ram_total_mb": 3_000 }),
        )
        .await;
        write_out_of_memory_killed_metric_row(4, None, None, None, serde_json::json!({})).await;
        write_out_of_memory_killed_metric_row(
            0,
            None,
            None,
            Some(project_id()),
            serde_json::json!({}),
        )
        .await;

        let kill = |cores, ram_available_mb, ram_total_mb| AttemptKilledForMemory {
            cores,
            peak_ram_mb: Some(1_936),
            ram_available_mb,
            ram_without_jobs_mb: ram_available_mb.map(|_| 2_600),
            ram_total_mb,
        };
        for (project, expected) in [
            (
                project_id(),
                vec![
                    (kill(16, None, None), true),
                    (kill(24, Some(1_581), Some(3_000)), false),
                    (kill(32, Some(2_581), Some(3_000)), false),
                ],
            ),
            (ProjectId::now_v7(), Vec::new()),
        ] {
            let mut kills = out_of_memory_kills_with_current_dispatch_flag(
                &conn,
                derivation_id,
                project,
                current_dispatch,
            )
            .await
            .expect("the kills are read");
            kills.sort_by_key(|(kill, _)| kill.cores);
            assert_eq!(kills, expected);
        }
        db.finish().await;
    }
}
