/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::{Duration, Instant};

use chrono::NaiveDateTime;
use gradient_pool::estimate::{DerivationTraits, Sample};
use gradient_pool::score::weights::REFERENCE_CORE_SCORE;
use gradient_types::ids::{DerivationId, ProjectId, TeamWorkerId, WorkerRegistrationId};
use gradient_wire::types::ResourceUsageSegment;
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};

use super::store::LoadedSample;

pub(super) const REFRESH_OVERLAP: chrono::Duration = chrono::Duration::minutes(5);
const SHORT_REFRESH_OVERLAP: chrono::Duration = chrono::Duration::seconds(5);
const LONG_OVERLAP_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

gradient_db::sql! {
    BUILD_SAMPLES_SINCE = r#"
SELECT m.id, m.created_at, m.derivation, m.architecture, coalesce(m.pname, '') AS pname,
       coalesce(m.input_pnames, '{}') AS input_pnames, m.build_cores, m.peak_ram_mb,
       m.build_time_ms, m.cpu_time_ms, m.concurrent_builds, m.cpu_core_score, m.oom_killed,
       m.worker_id, m.worker_registration, m.team_worker, m.project,
       m.required_features, m.prefer_local_build, m.output_count, m.output_nar_bytes,
       stored.output_compressed_nar_bytes, m.cpu_ram_phases,
       (job.worker_context->>'ram_available_mb')::bigint AS worker_ram_available_mb,
       (job.worker_context->>'ram_without_jobs_mb')::bigint AS worker_ram_without_jobs_mb,
       (job.worker_context->>'ram_total_mb')::bigint AS worker_ram_mb
FROM derivation_metric m
LEFT JOIN dispatched_job job ON job.id = m.dispatched_job AND m.oom_killed
LEFT JOIN LATERAL (
    SELECT sum(path.file_size)::bigint AS output_compressed_nar_bytes
    FROM derivation_output o
    CROSS JOIN LATERAL (SELECT max(c.file_size) AS file_size FROM cached_path c WHERE c.hash = o.hash) path
    WHERE o.derivation = m.derivation
    HAVING count(path.file_size) = m.output_count
) stored ON true
WHERE coalesce(m.completed_at, m.created_at) >= $1 AND m.output_count > 0
ORDER BY m.created_at
"#,
        params = [Now];
}

#[derive(FromQueryResult)]
struct SampleRow {
    id: uuid::Uuid,
    created_at: NaiveDateTime,
    derivation: uuid::Uuid,
    architecture: String,
    pname: String,
    input_pnames: Vec<String>,
    build_cores: Option<i32>,
    peak_ram_mb: Option<i64>,
    build_time_ms: Option<i64>,
    cpu_time_ms: Option<i64>,
    concurrent_builds: Option<i32>,
    cpu_core_score: Option<i32>,
    oom_killed: bool,
    worker_id: String,
    worker_registration: Option<WorkerRegistrationId>,
    team_worker: Option<TeamWorkerId>,
    project: Option<ProjectId>,
    output_nar_bytes: Option<i64>,
    output_compressed_nar_bytes: Option<i64>,
    output_count: i32,
    prefer_local_build: bool,
    required_features: Vec<String>,
    cpu_ram_phases: Option<serde_json::Value>,
    worker_ram_available_mb: Option<i64>,
    worker_ram_without_jobs_mb: Option<i64>,
    worker_ram_mb: Option<i64>,
}

pub(crate) async fn load_since(
    db: &impl ConnectionTrait,
    since: NaiveDateTime,
) -> Result<Vec<LoadedSample>, DbErr> {
    let rows = SampleRow::find_by_statement(BUILD_SAMPLES_SINCE.bind([since.into()]))
        .all(db)
        .await?;

    Ok(rows.into_iter().map(SampleRow::into_loaded).collect())
}

pub(super) fn read_since(
    newest: Option<NaiveDateTime>,
    oldest_sample_creation_time: NaiveDateTime,
    overlap: chrono::Duration,
) -> NaiveDateTime {
    newest.map_or(oldest_sample_creation_time, |t| t - overlap)
}

pub(super) fn choose_next_refresh_overlap(
    last_long_overlap_refresh_at: Option<Instant>,
    now: Instant,
) -> chrono::Duration {
    match last_long_overlap_refresh_at {
        Some(last) if now.duration_since(last) < LONG_OVERLAP_REFRESH_INTERVAL => {
            SHORT_REFRESH_OVERLAP
        }
        _ => REFRESH_OVERLAP,
    }
}

impl SampleRow {
    fn into_loaded(self) -> LoadedSample {
        let positive = |v: Option<i64>| v.and_then(|v| u64::try_from(v).ok()).filter(|v| *v > 0);
        LoadedSample {
            id: self.id,
            oom_killed: self.oom_killed,
            worker_registration_id: self.worker_registration,
            reporting_team_worker_id: self.team_worker,
            project: self.project,
            worker_id: self.worker_id,
            worker_ram_available_mb: positive(self.worker_ram_available_mb),
            worker_ram_without_jobs_mb: positive(self.worker_ram_without_jobs_mb),
            worker_ram_mb: positive(self.worker_ram_mb),
            build_ms_with_slowdown: self
                .build_time_ms
                .map(|ms| convert_to_reference_speed(ms, self.cpu_core_score)),
            sample: Sample {
                derivation: DerivationId::new(self.derivation),
                architecture: self.architecture,
                pname: self.pname,
                input_pnames: self.input_pnames,
                cores: self.build_cores.and_then(|c| u32::try_from(c).ok()),
                peak_ram_mb: positive(self.peak_ram_mb),
                build_ms: None,
                reported_build_ms: positive(self.build_time_ms).map(|ms| ms as f64),
                cpu_time_ms: positive(self.cpu_time_ms),
                other_builds_on_worker: self
                    .concurrent_builds
                    .and_then(|count| u32::try_from(count).ok())
                    .unwrap_or(0),
                output_nar_bytes: positive(self.output_nar_bytes),
                compressed_per_output_byte: positive(self.output_compressed_nar_bytes)
                    .zip(positive(self.output_nar_bytes))
                    .map(|(compressed, nar)| compressed as f64 / nar as f64),
                lower_bound: self.oom_killed || self.build_time_ms.is_none(),
                created_at: self.created_at,
                traits: DerivationTraits {
                    required_features: self.required_features,
                    prefer_local_build: self.prefer_local_build,
                    outputs: u32::try_from(self.output_count).unwrap_or_default(),
                },
                usage_phases: self
                    .cpu_ram_phases
                    .and_then(|json| serde_json::from_value::<Vec<ResourceUsageSegment>>(json).ok())
                    .unwrap_or_default(),
            },
        }
    }
}

fn convert_to_reference_speed(build_time_ms: i64, core_score: Option<i32>) -> f64 {
    let built_on = core_score
        .filter(|s| *s > 0)
        .map_or(REFERENCE_CORE_SCORE, f64::from);
    build_time_ms as f64 * built_on / REFERENCE_CORE_SCORE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_read_starts_at_the_history_window() {
        let newest = gradient_types::now();
        let kept_since = newest - chrono::Duration::days(30);

        assert_eq!(
            read_since(None, kept_since, SHORT_REFRESH_OVERLAP),
            kept_since
        );
        assert_eq!(
            read_since(Some(newest), kept_since, REFRESH_OVERLAP),
            newest - REFRESH_OVERLAP
        );
    }

    #[test]
    fn the_long_overlap_is_read_again_after_its_interval() {
        let last = Instant::now();
        let overlap_after = |waited| choose_next_refresh_overlap(Some(last), last + waited);

        assert_eq!(choose_next_refresh_overlap(None, last), REFRESH_OVERLAP);
        assert_eq!(overlap_after(Duration::ZERO), SHORT_REFRESH_OVERLAP);
        assert_eq!(
            overlap_after(LONG_OVERLAP_REFRESH_INTERVAL),
            REFRESH_OVERLAP
        );
    }

    #[test]
    fn a_build_time_is_moved_to_the_reference_core_score() {
        for (core_score, expected_ms) in [
            (Some(4_000), 100_000.0),
            (Some(8_000), 200_000.0),
            (None, 100_000.0),
        ] {
            assert_eq!(convert_to_reference_speed(100_000, core_score), expected_ms);
        }
    }

    #[tokio::test]
    async fn a_loaded_sample_carries_the_traits_output_size_and_upload_time_read_through_its_derivation_also_after_the_derivation_is_deleted()
     {
        use gradient_entity::dispatched_job::{DispatchedJobKind, DispatchedJobOutcome};
        use gradient_entity::feature::FeatureKind;
        use gradient_entity::ids::{
            CachedPathId, DerivationBuildId, DerivationFeatureId, DerivationMetricId,
            DispatchedJobId, DispatchedJobPhaseId, FeatureId,
        };
        use gradient_entity::{
            cached_path, derivation, derivation_build, derivation_feature, derivation_metric,
            derivation_output, dispatched_job, dispatched_job_phase, feature,
        };
        use gradient_fixtures::{rows, test_date};
        use gradient_wire::types::JobPhase;
        use sea_orm::EntityTrait;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        let (local, plain) = (DerivationId::now_v7(), DerivationId::now_v7());
        gradient_db::rows::insert::<derivation::Entity, _>(
            &conn,
            derivation::Model {
                prefer_local_build: true,
                ..rows::derivation_named(local, "local")
            },
        )
        .await
        .expect("the local derivation is written");
        gradient_db::rows::insert::<derivation::Entity, _>(
            &conn,
            rows::derivation_named(plain, "plain"),
        )
        .await
        .expect("the plain derivation is written");
        for name in ["kvm", "big-parallel"] {
            let required = gradient_db::rows::insert::<feature::Entity, _>(
                &conn,
                feature::Model {
                    id: FeatureId::now_v7(),
                    name: name.into(),
                    kind: FeatureKind::Feature,
                },
            )
            .await
            .expect("the feature is written");
            gradient_db::rows::insert::<derivation_feature::Entity, _>(
                &conn,
                derivation_feature::Model {
                    id: DerivationFeatureId::now_v7(),
                    derivation: local,
                    feature: required.id,
                },
            )
            .await
            .expect("the feature link is written");
        }
        for (derivation, name, hash, own_nar_size, stored_nar_size) in [
            (local, "out", "hash-out", Some(10), Some(10)),
            (local, "dev", "hash-dev", None, Some(25)),
            (plain, "out", "hash-plain", None, None),
        ] {
            gradient_db::rows::insert::<derivation_output::Entity, _>(
                &conn,
                derivation_output::Model {
                    name: name.into(),
                    ..rows::derivation_output(derivation, hash, own_nar_size)
                },
            )
            .await
            .expect("the output is written");
            let Some(stored_nar_size) = stored_nar_size else {
                continue;
            };
            gradient_db::rows::insert::<cached_path::Entity, _>(
                &conn,
                cached_path::Model {
                    id: CachedPathId::now_v7(),
                    hash: hash.into(),
                    package: name.into(),
                    nar_size: stored_nar_size,
                    file_size: Some(stored_nar_size / 5),
                    created_at: test_date(),
                    ..Default::default()
                },
            )
            .await
            .expect("the stored path is written");
        }
        for derivation in [local, plain] {
            gradient_db::rows::insert::<derivation_metric::Entity, _>(
                &conn,
                derivation_metric::Model {
                    id: DerivationMetricId::now_v7(),
                    derivation,
                    architecture: "x86_64-linux".into(),
                    worker_id: "measured-worker".into(),
                    created_at: test_date(),
                    ..Default::default()
                },
            )
            .await
            .expect("the metric row is written");
        }

        let build = DerivationBuildId::now_v7();
        gradient_db::rows::insert::<derivation_build::Entity, _>(
            &conn,
            derivation_build::Model {
                id: build,
                derivation: local,
                created_at: test_date(),
                updated_at: test_date(),
                ..Default::default()
            },
        )
        .await
        .expect("the build is written");
        let compress = JobPhase::Compress.as_i16();
        let hour = chrono::Duration::hours(1);
        for (worker_id, outcome, dispatched_at, compress_ms) in [
            (
                "measured-worker",
                DispatchedJobOutcome::Completed,
                test_date() - hour * 2,
                800,
            ),
            (
                "measured-worker",
                DispatchedJobOutcome::Completed,
                test_date() - hour,
                1_500,
            ),
            (
                "measured-worker",
                DispatchedJobOutcome::Failed,
                test_date(),
                4_000,
            ),
            (
                "other-worker",
                DispatchedJobOutcome::Completed,
                test_date() + hour,
                6_000,
            ),
        ] {
            let job = DispatchedJobId::now_v7();
            gradient_db::rows::insert::<dispatched_job::Entity, _>(
                &conn,
                dispatched_job::Model {
                    id: job,
                    kind: DispatchedJobKind::Compute,
                    job_id: Some(format!("build:{build}")),
                    worker_id: worker_id.into(),
                    outcome: Some(outcome),
                    queued_at: dispatched_at,
                    dispatched_at,
                    finished_at: Some(dispatched_at + chrono::Duration::minutes(10)),
                    created_at: dispatched_at,
                    ..Default::default()
                },
            )
            .await
            .expect("the job is written");
            for (seq, parent_seq, phase, end_ms) in [
                (0, None, JobPhase::Build.as_i16(), 9_000),
                (1, None, compress, compress_ms),
                (2, Some(1), compress, 700),
            ] {
                gradient_db::rows::insert::<dispatched_job_phase::Entity, _>(
                    &conn,
                    dispatched_job_phase::Model {
                        id: DispatchedJobPhaseId::now_v7(),
                        dispatched_job: job,
                        seq,
                        parent_seq,
                        phase,
                        end_ms,
                        created_at: dispatched_at,
                        ..Default::default()
                    },
                )
                .await
                .expect("the phase is written");
            }
        }

        conn.execute_unprepared(
            gradient_migration::COPY_DERIVATION_TRAITS_TO_OLD_DERIVATION_METRICS_SQL,
        )
        .await
        .expect("the traits of the old metric rows are copied");
        let mut completion: Vec<_> = derivation_metric::Entity::find()
            .all(&conn)
            .await
            .expect("the metric rows read")
            .into_iter()
            .map(|m| (m.derivation, m.completed_at, m.upload_ms))
            .collect();
        completion.sort_by_key(|(derivation, _, _)| *derivation);
        assert_eq!(
            completion,
            vec![(local, Some(test_date()), Some(1_500)), (plain, None, None)]
        );

        let samples_by_derivation = async |statement| {
            let mut samples: Vec<Sample> = SampleRow::find_by_statement(statement)
                .all(&conn)
                .await
                .expect("the samples load")
                .into_iter()
                .map(|row| row.into_loaded().sample)
                .collect();
            samples.sort_by_key(|sample| sample.derivation);
            samples
        };
        let since = chrono::DateTime::UNIX_EPOCH.naive_utc();
        let loaded = samples_by_derivation(BUILD_SAMPLES_SINCE.bind([since.into()])).await;
        let read_through_the_derivation =
            samples_by_derivation(SAMPLES_READ_THROUGH_THE_DERIVATION.bind([since.into()])).await;

        assert_eq!(loaded, read_through_the_derivation);
        let summary: Vec<_> = loaded
            .iter()
            .map(|s| {
                (
                    s.derivation,
                    s.traits.clone(),
                    s.output_nar_bytes,
                    s.compressed_per_output_byte,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    local,
                    DerivationTraits {
                        required_features: vec!["big-parallel".into(), "kvm".into()],
                        prefer_local_build: true,
                        outputs: 2,
                    },
                    Some(35),
                    Some(0.2),
                ),
                (
                    plain,
                    DerivationTraits {
                        outputs: 1,
                        ..DerivationTraits::default()
                    },
                    None,
                    None
                ),
            ]
        );

        let loaded_after_deletion: Vec<Sample> = loaded
            .into_iter()
            .map(|sample| Sample {
                compressed_per_output_byte: None,
                ..sample
            })
            .collect();
        derivation::Entity::delete_by_id(local)
            .exec(&conn)
            .await
            .expect("garbage collection deletes the derivation");
        let after_deletion = samples_by_derivation(BUILD_SAMPLES_SINCE.bind([since.into()])).await;
        assert_eq!(after_deletion, loaded_after_deletion);

        gradient_db::rows::insert::<derivation_metric::Entity, _>(
            &conn,
            derivation_metric::Model {
                id: DerivationMetricId::now_v7(),
                derivation: plain,
                architecture: "x86_64-linux".into(),
                worker_id: "measured-worker".into(),
                created_at: test_date(),
                ..Default::default()
            },
        )
        .await
        .expect("a row of an older server without copied derivation values is written");
        assert_eq!(
            samples_by_derivation(BUILD_SAMPLES_SINCE.bind([since.into()])).await,
            loaded_after_deletion
        );
        db.finish().await;
    }

    gradient_db::sql! {
        SAMPLES_READ_THROUGH_THE_DERIVATION = r#"
SELECT m.id, m.created_at, m.derivation, m.architecture, coalesce(m.pname, '') AS pname,
       coalesce(m.input_pnames, '{}') AS input_pnames, m.build_cores, m.peak_ram_mb,
       m.build_time_ms, m.cpu_time_ms, m.concurrent_builds, m.cpu_core_score, m.oom_killed,
       m.worker_id, m.worker_registration, m.team_worker, m.project,
       outputs.output_nar_bytes, outputs.output_compressed_nar_bytes, outputs.output_count, d.prefer_local_build,
       coalesce((SELECT array_agg(s.name ORDER BY s.name COLLATE "C")
                 FROM derivation_feature f JOIN system_requirement s ON s.id = f.feature
                 WHERE f.derivation = m.derivation AND s.kind = 'feature'),
                '{}') AS required_features,
       m.cpu_ram_phases
FROM derivation_metric m
JOIN derivation d ON d.id = m.derivation
CROSS JOIN LATERAL (
    SELECT sum(coalesce(o.nar_size,
                        (SELECT max(c.nar_size) FROM cached_path c WHERE c.hash = o.hash)))::bigint
               AS output_nar_bytes,
           sum((SELECT max(c.file_size) FROM cached_path c WHERE c.hash = o.hash))::bigint
               AS output_compressed_nar_bytes,
           count(*)::int AS output_count
    FROM derivation_output o WHERE o.derivation = m.derivation
) outputs
WHERE m.created_at >= $1
ORDER BY m.created_at
"#,
            params = [Now];
    }
}
