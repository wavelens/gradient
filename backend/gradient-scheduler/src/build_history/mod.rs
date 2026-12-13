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

use arc_swap::ArcSwap;
use gradient_db::metrics::projects_trusting_worker_credentials::load_project_ids_trusting_worker_credentials;
use gradient_pool::estimate::{BuildEstimate, GroupKey, Model, Sample};
use gradient_types::ids::{DerivationId, ProjectId};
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
        slowdown_per_extra_build: f64,
    ) -> Result<(), DbErr> {
        let newest = self.store().newest;
        let oldest = self.oldest_sample_creation_time();
        let loaded = load::load_since(db, newest, oldest, slowdown_per_extra_build).await?;
        let worker_credentials = {
            let mut store = self.store();
            store.recompute_normalized_build_times(slowdown_per_extra_build);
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
        cores: u32,
        peak_ram_mb: u64,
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
            reported_build_time: None,
            project: None,
            sample: gradient_pool::estimate::Sample {
                derivation,
                architecture: key.architecture,
                pname: key.pname,
                input_pnames: key.input_pnames,
                cores: Some(cores),
                peak_ram_mb: Some(peak_ram_mb),
                build_ms: None,
                reported_build_ms: None,
                cpu_time_ms: None,
                output_nar_bytes: None,
                upload_ms: None,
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
        estimate.max_cores = store.max_cores(derivation, project);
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
        let wanted: Vec<(K, (GroupKey, ProjectId), Option<u32>)> = {
            let store = self.store();
            wanted
                .into_iter()
                .map(|(id, key, derivation, project)| {
                    let max_cores = store.max_cores(derivation, project);
                    let scope = (key, project);
                    if !own.contains_key(&scope) {
                        let samples = store
                            .own(&scope.0, project)
                            .into_iter()
                            .map(|(overlap, sample)| (overlap, sample.clone()))
                            .collect();
                        own.insert(scope.clone(), samples);
                    }

                    (id, scope, max_cores)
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
            .map(|(id, scope, max_cores)| {
                let estimate = BuildEstimate {
                    max_cores,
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
    async fn a_new_slowdown_per_extra_build_renormalizes_the_samples_loaded_before() {
        use gradient_entity::derivation_metric;
        use gradient_entity::ids::DerivationMetricId;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        let now = gradient_types::now();
        let metric_row = |pname: &str, created_at| derivation_metric::Model {
            id: DerivationMetricId::now_v7(),
            derivation: DerivationId::now_v7(),
            architecture: "x86_64-linux".into(),
            pname: Some(pname.into()),
            worker_id: "worker".into(),
            build_time_ms: Some(180_000),
            concurrent_builds: Some(10),
            output_count: 1,
            created_at,
            ..Default::default()
        };
        for row in [
            metric_row("hello", now - chrono::Duration::hours(1)),
            metric_row("curl", now),
        ] {
            gradient_db::rows::insert::<derivation_metric::Entity, _>(&conn, row)
                .await
                .expect("the metric row is written");
        }
        let history = BuildHistory::new_with_retention_days(30);
        let hello_build_ms = || {
            history
                .store()
                .samples()
                .into_iter()
                .find(|s| s.pname == "hello")
                .and_then(|s| s.build_ms)
                .expect("the hello sample has a build time")
        };

        history
            .refresh(&conn, 0.04)
            .await
            .expect("the first refresh");
        let at_four_percent = hello_build_ms();
        let _ = history.take_changes();
        history
            .refresh(&conn, 0.08)
            .await
            .expect("the next refresh");

        assert!((at_four_percent - 180_000.0 / 1.4).abs() < 1e-6);
        assert!((hello_build_ms() - 100_000.0).abs() < 1e-6);
        assert!(!history.take_changes().is_empty());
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
                .map(|s| (s.created_at, s.output_nar_bytes, s.upload_ms))
                .collect();
            values.sort_by_key(|(created_at, _, _)| *created_at);
            values
        };
        history
            .refresh(
                &conn,
                gradient_pool::score::weights::BUILD_CONTENTION_PER_BUILD,
            )
            .await
            .expect("the first refresh");
        assert_eq!(
            values_known_after_upload(),
            vec![(slow_upload.created_at, None, None), (now, None, None)]
        );

        conn.execute_unprepared(&format!(
            "UPDATE derivation_metric SET output_nar_bytes = 4096, upload_ms = 900, \
             completed_at = now() AT TIME ZONE 'UTC' WHERE id = '{}'",
            slow_upload.id.into_inner()
        ))
        .await
        .expect("the slow upload completes");
        history
            .refresh(
                &conn,
                gradient_pool::score::weights::BUILD_CONTENTION_PER_BUILD,
            )
            .await
            .expect("the next refresh");

        assert_eq!(
            values_known_after_upload(),
            vec![
                (slow_upload.created_at, Some(4096), Some(900.0)),
                (now, None, None)
            ]
        );
        db.finish().await;
    }
}
