/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod load;
mod store;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use arc_swap::ArcSwap;
use gradient_db::metrics::projects_trusting_worker_credentials::load_project_ids_trusting_worker_credentials;
use gradient_pool::estimate::{BuildEstimate, GroupKey, Model, Sample};
use gradient_types::ids::{DerivationId, ProjectId};
use gradient_types::memory_kill_retries::AttemptKilledForMemory;
use sea_orm::{ConnectionTrait, DbErr};
use tracing::warn;

pub use store::Changes;
use store::SampleStore;

const BUILD_HISTORY_DAYS_WITHOUT_RETENTION: u32 = 90;

fn build_history_window_days(retention_days: u32) -> u32 {
    match retention_days {
        0 => BUILD_HISTORY_DAYS_WITHOUT_RETENTION,
        days => days,
    }
}

#[derive(Default)]
pub struct BuildHistory {
    store: Mutex<SampleStore>,
    model: ArcSwap<Model>,
    fitted: AtomicBool,
    retention_days: u32,
}

impl BuildHistory {
    fn store(&self) -> MutexGuard<'_, SampleStore> {
        self.store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn new_with_retention_days(retention_days: u32) -> Self {
        Self {
            retention_days,
            ..Self::default()
        }
    }

    fn oldest_sample_creation_time(&self) -> chrono::NaiveDateTime {
        gradient_types::now()
            - chrono::Duration::days(i64::from(build_history_window_days(self.retention_days)))
    }

    pub async fn refresh(
        &self,
        db: &impl ConnectionTrait,
        slowdown_per_worker: &HashMap<String, f64>,
    ) -> Result<(), DbErr> {
        let started = Instant::now();
        let (newest, overlap) = {
            let store = self.store();
            (
                store.newest,
                load::choose_next_refresh_overlap(store.last_long_overlap_refresh_at, started),
            )
        };
        let since = load::read_since(newest, self.oldest_sample_creation_time(), overlap);
        let loaded = load::load_since(db, since).await?;
        let worker_credentials = {
            let mut store = self.store();
            if overlap == load::REFRESH_OVERLAP {
                store.last_long_overlap_refresh_at = Some(started);
            }
            store.set_worker_slowdowns(slowdown_per_worker);
            store.add(loaded);
            store.worker_credentials_of_samples.clone()
        };
        let trusted_projects_by_worker_credential =
            load_project_ids_trusting_worker_credentials(db, worker_credentials).await?;
        self.store().trusted_projects_by_worker_credential = trusted_projects_by_worker_credential;
        if !self.fitted.load(Ordering::Acquire) {
            self.refit().await;
        }
        Ok(())
    }

    pub async fn refit(&self) {
        let samples = {
            let mut store = self.store();
            store.prune_before(self.oldest_sample_creation_time());
            if self.fitted.load(Ordering::Acquire) && !store.samples_changed_since_last_fit {
                return;
            }
            store.samples_changed_since_last_fit = false;
            store.samples()
        };
        let model = match tokio::task::spawn_blocking(move || Model::fit(&samples)).await {
            Ok(model) => model,
            Err(e) => {
                warn!(error = %e, "fitting the build history model failed; keeping the last model");
                self.store().samples_changed_since_last_fit = true;
                return;
            }
        };
        self.model.store(Arc::new(model));
        self.fitted.store(true, Ordering::Release);
        self.store().changes = Changes::everything();
    }

    #[cfg(test)]
    pub fn with_out_of_memory_kill(
        key: GroupKey,
        derivation: DerivationId,
        kill: AttemptKilledForMemory,
    ) -> Self {
        let history = Self::default();
        let trusted_out_of_memory_worker_registration_id =
            gradient_types::ids::WorkerRegistrationId::new(uuid::Uuid::from_u128(1));
        history.store().trusted_projects_by_worker_credential = HashMap::from([(
            gradient_db::metrics::projects_trusting_worker_credentials::WorkerCredentialKey::ProjectRegisteredWorker(
                trusted_out_of_memory_worker_registration_id,
            ),
            std::collections::HashSet::from([gradient_fixtures::ids::project_id()]),
        )]);
        history.store().add(vec![store::LoadedSample {
            id: uuid::Uuid::now_v7(),
            oom_killed: true,
            worker_registration_id: Some(trusted_out_of_memory_worker_registration_id),
            reporting_team_worker_id: None,
            project: None,
            worker_id: "w1".into(),
            worker_ram_available_mb: kill.ram_available_mb,
            worker_ram_without_jobs_mb: kill.ram_without_jobs_mb,
            worker_ram_mb: kill.ram_total_mb,
            build_ms_with_slowdown: None,
            sample: gradient_pool::estimate::Sample {
                derivation,
                architecture: key.architecture,
                pname: key.pname,
                input_pnames: key.input_pnames,
                cores: Some(kill.cores),
                peak_ram_mb: kill.peak_ram_mb,
                build_ms: None,
                reported_build_ms: None,
                cpu_time_ms: None,
                other_builds_on_worker: 0,
                output_nar_bytes: None,
                compressed_per_output_byte: None,
                lower_bound: true,
                created_at: gradient_types::now(),
                traits: key.traits,
                usage_phases: Vec::new(),
            },
        }]);
        history
    }

    pub fn estimate(
        &self,
        key: &GroupKey,
        derivation: DerivationId,
        project: ProjectId,
    ) -> BuildEstimate {
        let store = self.store();
        let mut estimate = self.model.load().estimate(key, &store.own(key, project));
        estimate.attempts_killed_for_memory = store.allowed_oom_kills(derivation, project);
        estimate
    }

    pub fn take_changes(&self) -> Changes {
        std::mem::take(&mut self.store().changes)
    }

    pub fn estimate_all<K>(
        &self,
        wanted: Vec<(K, GroupKey, DerivationId, ProjectId)>,
    ) -> Vec<(K, BuildEstimate)> {
        let mut own: HashMap<(GroupKey, ProjectId), Vec<(f64, Sample)>> = HashMap::new();
        let wanted: Vec<(K, (GroupKey, ProjectId), Vec<AttemptKilledForMemory>)> = {
            let store = self.store();
            wanted
                .into_iter()
                .map(|(id, key, derivation, project)| {
                    let kills = store.allowed_oom_kills(derivation, project);
                    let scope = (key, project);
                    if !own.contains_key(&scope) {
                        let samples = store
                            .own(&scope.0, project)
                            .into_iter()
                            .map(|(overlap, sample)| (overlap, sample.clone()))
                            .collect();
                        own.insert(scope.clone(), samples);
                    }

                    (id, scope, kills)
                })
                .collect()
        };

        let model = self.model.load();
        let by_scope: HashMap<&(GroupKey, ProjectId), BuildEstimate> = own
            .iter()
            .map(|(scope, samples)| {
                let samples: Vec<(f64, &Sample)> = samples.iter().map(|(o, s)| (*o, s)).collect();
                (scope, model.estimate(&scope.0, &samples))
            })
            .collect();

        wanted
            .into_iter()
            .map(|(id, scope, kills)| {
                let estimate = BuildEstimate {
                    attempts_killed_for_memory: kills,
                    ..by_scope[&scope].clone()
                };
                (id, estimate)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_history_window_is_the_retention_or_ninety_days_without_retention() {
        assert_eq!(build_history_window_days(30), 30);
        assert_eq!(build_history_window_days(365), 365);
        assert_eq!(build_history_window_days(0), 90);
    }

    #[tokio::test]
    async fn history_and_estimate_use_the_same_slowdown_of_a_worker() {
        use gradient_entity::derivation_metric;
        use gradient_entity::ids::DerivationMetricId;
        use gradient_pool::score::{InstanceContext, contention_factor};

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        let row = derivation_metric::Model {
            id: DerivationMetricId::now_v7(),
            derivation: DerivationId::now_v7(),
            architecture: "x86_64-linux".into(),
            pname: Some("hello".into()),
            worker_id: "w1".into(),
            build_time_ms: Some(60_000),
            concurrent_builds: Some(10),
            output_count: 1,
            created_at: gradient_types::now(),
            ..Default::default()
        };
        gradient_db::rows::insert::<derivation_metric::Entity, _>(&conn, row)
            .await
            .expect("the metric row is written");
        let history = BuildHistory::new_with_retention_days(30);

        for learned in [None, Some(0.0), Some(0.2)] {
            let instance = InstanceContext {
                contention_per_worker: learned
                    .map(|slowdown| ("w1".to_owned(), slowdown))
                    .into_iter()
                    .collect(),
                ..Default::default()
            };
            history
                .refresh(&conn, &instance.contention_per_worker)
                .await
                .expect("the refresh runs");
            history.refit().await;

            let build_ms_alone = history.store().samples()[0]
                .build_ms
                .expect("the build time is known");
            let expected_beside_ten = build_ms_alone
                * contention_factor(10, instance.slowdown_per_extra_build(Some("w1")));
            assert!(
                (expected_beside_ten - 60_000.0).abs() < 1.0,
                "{expected_beside_ten} ms with a slowdown of {learned:?}"
            );
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn an_upload_that_ends_long_after_the_build_report_replaces_the_sample_at_the_next_refresh()
     {
        use gradient_entity::derivation_metric;
        use gradient_entity::ids::DerivationMetricId;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        let now =
            chrono::Timelike::with_nanosecond(&gradient_types::now(), 0).expect("a whole second");
        let metric_row = |created_at| derivation_metric::Model {
            id: DerivationMetricId::now_v7(),
            derivation: DerivationId::now_v7(),
            architecture: "x86_64-linux".into(),
            pname: Some("hello".into()),
            worker_id: "worker".into(),
            build_time_ms: Some(60_000),
            output_count: 1,
            created_at,
            ..Default::default()
        };
        let slow_upload = metric_row(now - chrono::Duration::minutes(10));
        for row in [slow_upload.clone(), metric_row(now)] {
            gradient_db::rows::insert::<derivation_metric::Entity, _>(&conn, row)
                .await
                .expect("the metric row is written");
        }
        let history = BuildHistory::new_with_retention_days(30);
        let values_known_after_upload = || {
            let mut values: Vec<_> = history
                .store()
                .samples()
                .into_iter()
                .map(|s| (s.created_at, s.output_nar_bytes))
                .collect();
            values.sort_by_key(|(created_at, _)| *created_at);
            values
        };
        history
            .refresh(&conn, &HashMap::new())
            .await
            .expect("the first refresh");
        assert_eq!(
            values_known_after_upload(),
            vec![(slow_upload.created_at, None), (now, None)]
        );

        conn.execute_unprepared(&format!(
            "UPDATE derivation_metric SET output_nar_bytes = 4096, \
             completed_at = now() AT TIME ZONE 'UTC' WHERE id = '{}'",
            slow_upload.id.into_inner()
        ))
        .await
        .expect("the slow upload completes");
        history
            .refresh(&conn, &HashMap::new())
            .await
            .expect("the next refresh");

        assert_eq!(
            values_known_after_upload(),
            vec![(slow_upload.created_at, Some(4096)), (now, None)]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_sample_saved_late_is_found_by_the_next_refresh_with_the_long_overlap() {
        use gradient_entity::derivation_metric;
        use gradient_entity::ids::DerivationMetricId;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        let now = gradient_types::now();
        let insert_metric_created_at = async |created_at| {
            let row = derivation_metric::Model {
                id: DerivationMetricId::now_v7(),
                derivation: DerivationId::now_v7(),
                architecture: "x86_64-linux".into(),
                worker_id: "worker".into(),
                build_time_ms: Some(60_000),
                output_count: 1,
                created_at,
                ..Default::default()
            };
            gradient_db::rows::insert::<derivation_metric::Entity, _>(&conn, row)
                .await
                .expect("the metric row is written");
        };
        let history = BuildHistory::new_with_retention_days(30);
        let sample_count_after_refresh = async || {
            history
                .refresh(&conn, &HashMap::new())
                .await
                .expect("the refresh runs");
            history.store().samples().len()
        };

        insert_metric_created_at(now).await;
        assert_eq!(sample_count_after_refresh().await, 1);

        insert_metric_created_at(now - chrono::Duration::minutes(1)).await;
        insert_metric_created_at(now - chrono::Duration::seconds(1)).await;
        assert_eq!(
            sample_count_after_refresh().await,
            2,
            "the short overlap finds only the sample of the last seconds"
        );

        history.store().last_long_overlap_refresh_at = None;
        assert_eq!(sample_count_after_refresh().await, 3);
        db.finish().await;
    }
}
