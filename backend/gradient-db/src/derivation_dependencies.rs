/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::sea_query::Query;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter};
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
    FEWEST_OUT_OF_MEMORY_CORES = r#"
SELECT min(build_cores) AS cores
FROM derivation_metric
WHERE derivation = $1 AND project = $2 AND oom_killed AND build_cores IS NOT NULL
"#,
        params = [DerivationId, ProjectId];
}

pub async fn fewest_out_of_memory_cores<C: ConnectionTrait>(
    db: &C,
    derivation: DerivationId,
    project: ProjectId,
) -> Result<Option<u32>, DbErr> {
    let row = db
        .query_one_raw(FEWEST_OUT_OF_MEMORY_CORES.bind([
            sea_orm::Value::Uuid(Some(derivation.into_inner())),
            sea_orm::Value::Uuid(Some(project.into_inner())),
        ]))
        .await?;
    Ok(row
        .and_then(|r| r.try_get::<Option<i32>>("", "cores").ok().flatten())
        .and_then(|c| u32::try_from(c).ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::ids::DerivationMetricId;
    use gradient_entity::{derivation, derivation_metric, project, user, worker_registration};
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::ids::{project_id, user_id};
    use gradient_fixtures::{rows, test_date};
    use gradient_types::ids::WorkerRegistrationId;

    #[tokio::test]
    async fn test_out_of_memory_metric_without_worker_credentials_lowers_fewest_out_of_memory_cores_for_own_project_only()
     {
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
                   worker_registration: Option<WorkerRegistrationId>,
                   project: Option<ProjectId>| {
                crate::rows::insert::<derivation_metric::Entity, _>(
                    &conn,
                    derivation_metric::Model {
                        id: DerivationMetricId::now_v7(),
                        derivation: derivation_id,
                        architecture: "x86_64-linux".into(),
                        oom_killed: true,
                        build_cores: Some(build_cores),
                        worker_id: "worker".into(),
                        worker_registration,
                        project,
                        created_at: test_date(),
                        ..Default::default()
                    },
                )
                .await
                .expect("the metric row is written");
            };
        write_out_of_memory_killed_metric_row(
            32,
            Some(main_project_worker_registration.id),
            Some(project_id()),
        )
        .await;
        write_out_of_memory_killed_metric_row(16, None, Some(project_id())).await;
        write_out_of_memory_killed_metric_row(
            8,
            Some(second_project_worker_registration.id),
            Some(unrelated_project_with_own_worker_registration.id),
        )
        .await;
        write_out_of_memory_killed_metric_row(4, None, None).await;

        assert_eq!(
            fewest_out_of_memory_cores(&conn, derivation_id, project_id())
                .await
                .expect("the core count is read"),
            Some(16),
            "Project counts include every out-of-memory row that the server recorded for that project, with or without worker credentials. Rows from another project and old rows with no project don't count."
        );
        assert_eq!(
            fewest_out_of_memory_cores(&conn, derivation_id, ProjectId::now_v7())
                .await
                .expect("the core count is read"),
            None,
            "Projects without an out-of-memory line of their own receive no count, even when other projects contain one."
        );
        db.finish().await;
    }
}
