/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_pool::estimate::{DerivationTraits, Sample};
use gradient_pool::score::contention_factor;
use gradient_pool::score::weights::REFERENCE_CORE_SCORE;
use gradient_types::ids::{DerivationId, ProjectId, TeamWorkerId, WorkerRegistrationId};
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};

use super::store::LoadedSample;

const REFRESH_OVERLAP: chrono::Duration = chrono::Duration::minutes(5);

gradient_db::sql! {
    BUILD_SAMPLES_SINCE = r#"
SELECT m.id, m.created_at, m.derivation, m.architecture, coalesce(m.pname, '') AS pname,
       coalesce(m.input_pnames, '{}') AS input_pnames, m.build_cores, m.peak_ram_mb,
       m.build_time_ms, m.concurrent_builds, m.cpu_core_score, m.oom_killed,
       m.worker_registration, m.team_worker, m.project,
       outputs.output_nar_bytes, outputs.output_count, d.prefer_local_build,
       coalesce((SELECT array_agg(s.name ORDER BY s.name COLLATE "C")
                 FROM derivation_feature f JOIN system_requirement s ON s.id = f.feature
                 WHERE f.derivation = m.derivation AND s.kind = 'feature'),
                '{}') AS required_features
FROM derivation_metric m
JOIN derivation d ON d.id = m.derivation
CROSS JOIN LATERAL (
    SELECT sum(coalesce(o.nar_size,
                        (SELECT max(c.nar_size) FROM cached_path c WHERE c.hash = o.hash)))::bigint
               AS output_nar_bytes,
           count(*) AS output_count
    FROM derivation_output o WHERE o.derivation = m.derivation
) outputs
WHERE m.created_at >= $1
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
    concurrent_builds: Option<i32>,
    cpu_core_score: Option<i32>,
    oom_killed: bool,
    worker_registration: Option<WorkerRegistrationId>,
    team_worker: Option<TeamWorkerId>,
    project: Option<ProjectId>,
    output_nar_bytes: Option<i64>,
    output_count: i64,
    prefer_local_build: bool,
    required_features: Vec<String>,
}

pub(crate) async fn load_since(
    db: &impl ConnectionTrait,
    newest: Option<NaiveDateTime>,
    oldest_retained_sample_creation_time: Option<NaiveDateTime>,
) -> Result<Vec<LoadedSample>, DbErr> {
    let since = read_since(newest, oldest_retained_sample_creation_time);
    let rows = SampleRow::find_by_statement(BUILD_SAMPLES_SINCE.bind([since.into()]))
        .all(db)
        .await?;

    Ok(rows.into_iter().map(SampleRow::into_loaded).collect())
}

pub(super) fn read_since(
    newest: Option<NaiveDateTime>,
    oldest_retained_sample_creation_time: Option<NaiveDateTime>,
) -> NaiveDateTime {
    newest
        .map(|t| t - REFRESH_OVERLAP)
        .or(oldest_retained_sample_creation_time)
        .unwrap_or(chrono::DateTime::UNIX_EPOCH.naive_utc())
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
            sample: Sample {
                derivation: DerivationId::new(self.derivation),
                architecture: self.architecture,
                pname: self.pname,
                input_pnames: self.input_pnames,
                cores: self.build_cores.and_then(|c| u32::try_from(c).ok()),
                peak_ram_mb: positive(self.peak_ram_mb),
                build_ms: self
                    .build_time_ms
                    .map(|ms| normalized_build_ms(ms, self.concurrent_builds, self.cpu_core_score)),
                output_nar_bytes: positive(self.output_nar_bytes),
                lower_bound: self.oom_killed || self.build_time_ms.is_none(),
                created_at: self.created_at,
                traits: DerivationTraits {
                    required_features: self.required_features,
                    prefer_local_build: self.prefer_local_build,
                    outputs: u32::try_from(self.output_count).unwrap_or(u32::MAX),
                },
            },
        }
    }
}

fn normalized_build_ms(
    build_time_ms: i64,
    concurrent: Option<i32>,
    core_score: Option<i32>,
) -> f64 {
    let others = concurrent.and_then(|c| u32::try_from(c).ok()).unwrap_or(0);
    let uncontended = build_time_ms as f64 / contention_factor(others);
    let built_on = core_score
        .filter(|s| *s > 0)
        .map_or(REFERENCE_CORE_SCORE, f64::from);
    uncontended * built_on / REFERENCE_CORE_SCORE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_read_starts_inside_the_range_of_a_postgres_timestamp() {
        assert_eq!(
            read_since(None, None),
            chrono::DateTime::UNIX_EPOCH.naive_utc()
        );
        let newest = gradient_types::now();
        assert_eq!(read_since(Some(newest), None), newest - REFRESH_OVERLAP);
    }

    #[test]
    fn the_first_read_starts_at_the_retention_window() {
        let newest = gradient_types::now();
        let kept_since = newest - chrono::Duration::days(30);

        assert_eq!(read_since(None, Some(kept_since)), kept_since);
        assert_eq!(
            read_since(Some(newest), Some(kept_since)),
            newest - REFRESH_OVERLAP
        );
    }

    #[test]
    fn a_build_time_is_moved_to_the_reference_core_score_without_the_builds_beside_it() {
        let alone_on_reference = normalized_build_ms(100_000, Some(0), Some(4_000));
        let on_a_core_twice_as_fast = normalized_build_ms(100_000, None, Some(8_000));
        let beside_five = normalized_build_ms(100_000, Some(5), None);

        assert_eq!(alone_on_reference, 100_000.0);
        assert_eq!(on_a_core_twice_as_fast, 200_000.0);
        assert!(beside_five < 100_000.0);
    }

    #[tokio::test]
    async fn a_loaded_sample_carries_the_features_local_build_flag_and_output_count_of_its_derivation()
     {
        use gradient_entity::feature::FeatureKind;
        use gradient_entity::ids::{DerivationFeatureId, DerivationMetricId, FeatureId};
        use gradient_entity::{
            derivation, derivation_feature, derivation_metric, derivation_output, feature,
        };
        use gradient_fixtures::{rows, test_date};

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
        for (name, hash) in [("out", "hash-out"), ("dev", "hash-dev")] {
            gradient_db::rows::insert::<derivation_output::Entity, _>(
                &conn,
                derivation_output::Model {
                    name: name.into(),
                    ..rows::derivation_output(local, hash, Some(10))
                },
            )
            .await
            .expect("the output is written");
        }
        for derivation in [local, plain] {
            gradient_db::rows::insert::<derivation_metric::Entity, _>(
                &conn,
                derivation_metric::Model {
                    id: DerivationMetricId::now_v7(),
                    derivation,
                    architecture: "x86_64-linux".into(),
                    created_at: test_date(),
                    ..Default::default()
                },
            )
            .await
            .expect("the metric row is written");
        }

        let loaded = load_since(&conn, None, None)
            .await
            .expect("the samples load");

        let mut traits: Vec<(DerivationId, DerivationTraits)> = loaded
            .into_iter()
            .map(|l| (l.sample.derivation, l.sample.traits))
            .collect();
        traits.sort_by_key(|(derivation, _)| *derivation);
        assert_eq!(
            traits,
            vec![
                (
                    local,
                    DerivationTraits {
                        required_features: vec!["big-parallel".into(), "kvm".into()],
                        prefer_local_build: true,
                        outputs: 2,
                    }
                ),
                (plain, DerivationTraits::default()),
            ]
        );
        db.finish().await;
    }
}
