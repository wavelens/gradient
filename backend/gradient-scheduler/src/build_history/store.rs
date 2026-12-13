/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use gradient_db::metrics::projects_trusting_worker_credentials::WorkerCredentialKey;
use gradient_pool::estimate::{GroupKey, Sample, fewer_cores, input_overlap};
use gradient_pool::score::weights::{MIN_INPUT_OVERLAP, OWN_SAMPLE_WINDOW};
use gradient_types::ids::{DerivationId, ProjectId, TeamWorkerId, WorkerRegistrationId};
use uuid::Uuid;

const SLOWDOWN_CHANGE_RENORMALIZE_THRESHOLD: f64 = 0.002;

pub(crate) struct LoadedSample {
    pub id: Uuid,
    pub oom_killed: bool,
    pub worker_registration_id: Option<WorkerRegistrationId>,
    pub reporting_team_worker_id: Option<TeamWorkerId>,
    pub project: Option<ProjectId>,
    pub reported_build_time: Option<BuildTimeInputs>,
    pub sample: Sample,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BuildTimeInputs {
    pub build_time_ms: i64,
    pub concurrent_builds: Option<i32>,
    pub cpu_core_score: Option<i32>,
}

impl BuildTimeInputs {
    pub fn normalized_ms(self, slowdown_per_extra_build: f64) -> f64 {
        super::load::normalized_build_ms(
            self.build_time_ms,
            self.concurrent_builds,
            self.cpu_core_score,
            slowdown_per_extra_build,
        )
    }
}

#[derive(Default)]
pub struct Changes {
    everything: bool,
    pnames: HashSet<(String, String)>,
    derivations: HashSet<DerivationId>,
}

impl Changes {
    pub fn everything() -> Self {
        Self {
            everything: true,
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.everything && self.pnames.is_empty() && self.derivations.is_empty()
    }

    pub fn touches(&self, key: &GroupKey, derivation: DerivationId) -> bool {
        self.everything
            || self.derivations.contains(&derivation)
            || self
                .pnames
                .contains(&(key.architecture.clone(), key.pname.clone()))
    }

    fn record(&mut self, sample: &Sample) {
        self.pnames
            .insert((sample.architecture.clone(), sample.pname.clone()));
        self.derivations.insert(sample.derivation);
    }
}

#[derive(Default)]
pub(crate) struct SampleStore {
    row_positions_by_id: HashMap<Uuid, usize>,
    rows: Vec<LoadedSample>,
    by_pname: HashMap<(String, String), Vec<usize>>,
    out_of_memory_sample_row_positions_by_derivation: HashMap<DerivationId, Vec<usize>>,
    pub newest: Option<NaiveDateTime>,
    slowdown_per_build: f64,
    pub samples_changed_since_last_fit: bool,
    pub changes: Changes,
    pub worker_credentials_of_samples: HashSet<WorkerCredentialKey>,
    pub trusted_projects_by_worker_credential: HashMap<WorkerCredentialKey, HashSet<ProjectId>>,
}

impl SampleStore {
    pub fn add(&mut self, loaded: Vec<LoadedSample>) {
        for row in loaded {
            if let Some(&position) = self.row_positions_by_id.get(&row.id) {
                self.replace_changed_sample(position, row.sample);
                continue;
            }
            self.worker_credentials_of_samples
                .extend(worker_credentials_of(&row));
            self.row_positions_by_id.insert(row.id, self.rows.len());
            self.changes.record(&row.sample);
            self.samples_changed_since_last_fit = true;
            self.newest = self.newest.max(Some(row.sample.created_at));
            if row.oom_killed && row.sample.cores.is_some() {
                self.out_of_memory_sample_row_positions_by_derivation
                    .entry(row.sample.derivation)
                    .or_default()
                    .push(self.rows.len());
            }
            self.by_pname
                .entry((row.sample.architecture.clone(), row.sample.pname.clone()))
                .or_default()
                .push(self.rows.len());
            self.rows.push(row);
        }
    }

    fn replace_changed_sample(&mut self, position: usize, reread: Sample) {
        if self.rows[position].sample == reread {
            return;
        }
        self.changes.record(&reread);
        self.rows[position].sample = reread;
        self.samples_changed_since_last_fit = true;
    }

    pub fn recompute_normalized_build_times(&mut self, slowdown_per_extra_build: f64) {
        if (self.slowdown_per_build - slowdown_per_extra_build).abs()
            < SLOWDOWN_CHANGE_RENORMALIZE_THRESHOLD
        {
            return;
        }
        self.slowdown_per_build = slowdown_per_extra_build;
        for row in &mut self.rows {
            if let Some(reported) = row.reported_build_time {
                row.sample.build_ms = Some(reported.normalized_ms(slowdown_per_extra_build));
            }
        }
        self.changes = Changes::everything();
        self.samples_changed_since_last_fit = true;
    }

    pub fn samples(&self) -> Vec<Sample> {
        self.rows.iter().map(|r| r.sample.clone()).collect()
    }

    fn rows_with_worker_credential_trusted_by_project<'a>(
        &'a self,
        positions: &'a [usize],
        project: ProjectId,
    ) -> impl DoubleEndedIterator<Item = &'a LoadedSample> {
        positions
            .iter()
            .map(|&i| &self.rows[i])
            .filter(move |row| self.project_trusts_sample_worker_credentials(row, project))
    }

    pub fn own(&self, key: &GroupKey, project: ProjectId) -> Vec<(f64, &Sample)> {
        let Some(rows) = self
            .by_pname
            .get(&(key.architecture.clone(), key.pname.clone()))
        else {
            return Vec::new();
        };
        self.rows_with_worker_credential_trusted_by_project(rows, project)
            .rev()
            .map(|row| &row.sample)
            .map(|sample| {
                (
                    input_overlap(&key.input_pnames, &sample.input_pnames),
                    sample,
                )
            })
            .filter(|(overlap, _)| *overlap >= MIN_INPUT_OVERLAP)
            .take(OWN_SAMPLE_WINDOW)
            .collect()
    }

    pub fn project_trusts_sample_worker_credentials(
        &self,
        sample: &LoadedSample,
        project: ProjectId,
    ) -> bool {
        worker_credentials_of(sample).any(|credential| {
            self.trusted_projects_by_worker_credential
                .get(&credential)
                .is_some_and(|projects| projects.contains(&project))
        })
    }

    pub fn max_cores(&self, derivation: DerivationId, project: ProjectId) -> Option<u32> {
        let positions = self
            .out_of_memory_sample_row_positions_by_derivation
            .get(&derivation)?;
        positions
            .iter()
            .map(|&i| &self.rows[i])
            .filter(|row| {
                row.project == Some(project)
                    || self.project_trusts_sample_worker_credentials(row, project)
            })
            .filter_map(|row| row.sample.cores)
            .min()
            .map(fewer_cores)
    }

    pub fn prune_before(&mut self, oldest: NaiveDateTime) {
        if self.rows.iter().all(|r| r.sample.created_at >= oldest) {
            return;
        }
        let newest = self.newest;
        let kept: Vec<LoadedSample> = std::mem::take(&mut self.rows)
            .into_iter()
            .filter(|r| r.sample.created_at >= oldest)
            .collect();
        *self = Self {
            trusted_projects_by_worker_credential: std::mem::take(
                &mut self.trusted_projects_by_worker_credential,
            ),
            slowdown_per_build: self.slowdown_per_build,
            ..Self::default()
        };
        self.add(kept);
        self.newest = newest;
        self.samples_changed_since_last_fit = true;
    }
}

fn worker_credentials_of(sample: &LoadedSample) -> impl Iterator<Item = WorkerCredentialKey> {
    [
        sample
            .worker_registration_id
            .map(WorkerCredentialKey::ProjectRegisteredWorker),
        sample
            .reporting_team_worker_id
            .map(WorkerCredentialKey::TeamWorkerId),
    ]
    .into_iter()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::ids::project_id;

    fn trusted_worker_registration_id() -> WorkerRegistrationId {
        WorkerRegistrationId::new(Uuid::from_u128(1))
    }

    fn empty_sample_store_trusting_fixed_test_worker_for_fixture_project() -> SampleStore {
        SampleStore {
            trusted_projects_by_worker_credential: HashMap::from([(
                WorkerCredentialKey::ProjectRegisteredWorker(trusted_worker_registration_id()),
                HashSet::from([project_id()]),
            )]),
            ..SampleStore::default()
        }
    }

    fn row(id: Uuid, derivation: DerivationId, cores: u32, oom: bool) -> LoadedSample {
        LoadedSample {
            id,
            oom_killed: oom,
            worker_registration_id: Some(trusted_worker_registration_id()),
            reporting_team_worker_id: None,
            reported_build_time: None,
            project: None,
            sample: Sample {
                derivation,
                architecture: "x86_64-linux".into(),
                pname: "torch".into(),
                input_pnames: vec!["cmake".into()],
                cores: Some(cores),
                peak_ram_mb: Some(100_000),
                build_ms: (!oom).then_some(1.0),
                reported_build_ms: (!oom).then_some(1.0),
                cpu_time_ms: None,
                output_nar_bytes: None,
                upload_ms: None,
                lower_bound: oom,
                created_at: gradient_types::now(),
                traits: Default::default(),
                usage_phases: Vec::new(),
            },
        }
    }

    #[test]
    fn only_a_slowdown_change_of_at_least_two_thousandths_renormalizes_every_sample() {
        let mut store = SampleStore::default();
        let mut reported = row(Uuid::now_v7(), DerivationId::now_v7(), 4, false);
        reported.reported_build_time = Some(BuildTimeInputs {
            build_time_ms: 18_000,
            concurrent_builds: Some(10),
            cpu_core_score: None,
        });
        store.add(vec![reported]);
        store.recompute_normalized_build_times(0.08);
        let normalized_at_eight_percent = store.samples()[0].build_ms;
        let unrelated = GroupKey {
            architecture: "aarch64-linux".into(),
            pname: "zlib".into(),
            input_pnames: Vec::new(),
            traits: Default::default(),
        };
        store.changes = Changes::default();
        store.samples_changed_since_last_fit = false;

        store.recompute_normalized_build_times(0.0815);
        assert!(store.changes.is_empty());
        assert!(!store.samples_changed_since_last_fit);
        assert_eq!(store.samples()[0].build_ms, normalized_at_eight_percent);

        store.recompute_normalized_build_times(0.1);
        assert!(store.changes.touches(&unrelated, DerivationId::now_v7()));
        assert!(store.samples_changed_since_last_fit);
        assert_ne!(store.samples()[0].build_ms, normalized_at_eight_percent);
    }

    #[test]
    fn a_row_read_twice_counts_once() {
        let mut store = SampleStore::default();
        let id = Uuid::now_v7();
        let derivation = DerivationId::now_v7();
        store.add(vec![row(id, derivation, 64, false)]);
        store.add(vec![row(id, derivation, 64, false)]);
        assert_eq!(store.samples().len(), 1);
    }

    #[test]
    fn a_row_read_again_with_new_values_replaces_its_sample() {
        let mut store = SampleStore::default();
        let id = Uuid::now_v7();
        let derivation = DerivationId::now_v7();
        let built = row(id, derivation, 64, false);
        let created_at = built.sample.created_at;
        store.add(vec![built]);
        store.samples_changed_since_last_fit = false;
        let mut uploaded = row(id, derivation, 64, false);
        uploaded.sample.created_at = created_at;
        uploaded.sample.output_nar_bytes = Some(4_096);
        uploaded.sample.upload_ms = Some(800.0);
        let expected = uploaded.sample.clone();

        store.add(vec![uploaded]);

        assert_eq!(store.samples(), vec![expected.clone()]);
        assert!(store.samples_changed_since_last_fit);
        store.samples_changed_since_last_fit = false;
        let mut unchanged = row(id, derivation, 64, false);
        unchanged.sample = expected.clone();
        store.add(vec![unchanged]);
        assert_eq!(store.samples(), vec![expected]);
        assert!(!store.samples_changed_since_last_fit);
    }

    #[test]
    fn only_upload_times_from_trusted_workers_reach_the_project_estimate() {
        let mut store = empty_sample_store_trusting_fixed_test_worker_for_fixture_project();
        let mut trusted = with_inputs(&["cmake"]);
        trusted.sample.upload_ms = Some(2_000.0);
        let mut untrusted = with_inputs(&["cmake"]);
        untrusted.sample.upload_ms = Some(90_000.0);
        untrusted.worker_registration_id = Some(WorkerRegistrationId::new(Uuid::from_u128(2)));
        store.add(vec![trusted, untrusted]);
        let model = gradient_pool::estimate::Model::fit(&store.samples());
        let key = key(&["cmake"]);

        let upload = |project| {
            model
                .estimate(&key, &store.own(&key, project))
                .own_upload_time
                .map(|time| time.ms().round())
        };

        assert_eq!(upload(project_id()), Some(2_000.0));
        assert_eq!(upload(ProjectId::now_v7()), None);
    }

    #[test]
    fn the_core_cap_follows_the_fewest_cores_a_derivation_ran_out_of_memory_with() {
        let mut store = empty_sample_store_trusting_fixed_test_worker_for_fixture_project();
        let derivation = DerivationId::now_v7();
        store.add(vec![
            row(Uuid::now_v7(), derivation, 64, true),
            row(Uuid::now_v7(), derivation, 43, true),
        ]);
        assert_eq!(store.max_cores(derivation, project_id()), Some(29));
        assert_eq!(store.max_cores(DerivationId::now_v7(), project_id()), None);
    }

    #[test]
    fn a_row_without_a_build_time_that_was_not_killed_caps_nothing() {
        let mut store = empty_sample_store_trusting_fixed_test_worker_for_fixture_project();
        let derivation = DerivationId::now_v7();
        let mut lost = row(Uuid::now_v7(), derivation, 64, false);
        lost.sample.build_ms = None;
        lost.sample.lower_bound = true;
        store.add(vec![lost]);

        assert_eq!(store.max_cores(derivation, project_id()), None);
    }

    #[test]
    fn test_untrusted_worker_out_of_memory_row_gives_no_own_sample_but_caps_cores_only_for_project()
    {
        let mut store = empty_sample_store_trusting_fixed_test_worker_for_fixture_project();
        let derivation = DerivationId::now_v7();
        let mut untrusted = row(Uuid::now_v7(), derivation, 16, true);
        untrusted.worker_registration_id = None;
        untrusted.project = Some(project_id());
        store.add(vec![untrusted]);

        assert!(store.own(&key(&["cmake"]), project_id()).is_empty());
        assert_eq!(store.max_cores(derivation, project_id()), Some(11));
        assert_eq!(store.max_cores(derivation, ProjectId::now_v7()), None);
        assert_eq!(store.max_cores(DerivationId::now_v7(), project_id()), None);
    }

    fn with_inputs(inputs: &[&str]) -> LoadedSample {
        let mut sample = row(Uuid::now_v7(), DerivationId::now_v7(), 16, false);
        sample.sample.input_pnames = inputs.iter().map(|i| (*i).to_owned()).collect();
        sample
    }

    fn key(inputs: &[&str]) -> GroupKey {
        with_inputs(inputs).sample.group()
    }

    #[test]
    fn a_build_with_other_inputs_under_the_same_pname_is_not_an_own_build() {
        let mut store = empty_sample_store_trusting_fixed_test_worker_for_fixture_project();
        store.add(vec![with_inputs(&["cmake", "cudatoolkit"])]);

        assert!(
            store
                .own(&key(&["autoPatchelfHook", "python3-wheel"]), project_id())
                .is_empty()
        );
    }

    #[test]
    fn an_own_build_counts_by_the_share_of_inputs_both_have() {
        let mut store = empty_sample_store_trusting_fixed_test_worker_for_fixture_project();
        store.add(vec![with_inputs(&["a", "b", "c", "d"])]);

        let own = store.own(&key(&["a", "b", "c", "e"]), project_id());
        assert_eq!(own.len(), 1);
        assert!((own[0].0 - 0.6).abs() < 1e-9, "{}", own[0].0);
    }

    #[test]
    fn newer_builds_of_another_variant_do_not_push_out_the_matching_history() {
        let mut store = empty_sample_store_trusting_fixed_test_worker_for_fixture_project();
        store.add(vec![with_inputs(&["cmake", "cudatoolkit"])]);
        store.add(
            (0..OWN_SAMPLE_WINDOW)
                .map(|_| with_inputs(&["autoPatchelfHook", "python3-wheel"]))
                .collect(),
        );

        assert_eq!(
            store
                .own(&key(&["cmake", "cudatoolkit"]), project_id())
                .len(),
            1
        );
    }

    fn build_sample_row_with_worker_registration_and_out_of_memory_core_count(
        worker_registration_id: Option<WorkerRegistrationId>,
        derivation: DerivationId,
        cores: u32,
    ) -> LoadedSample {
        LoadedSample {
            worker_registration_id,
            ..row(Uuid::now_v7(), derivation, cores, true)
        }
    }

    #[test]
    fn project_build_samples_and_out_of_memory_core_cap_include_trusted_credential_samples_exclude_untrusted_credential_samples_and_pooled_architecture_fit_includes_samples_without_credentials()
     {
        let worker_registration_id_trusted_only_by_other_project =
            WorkerRegistrationId::new(Uuid::from_u128(2));
        let mut store = empty_sample_store_trusting_fixed_test_worker_for_fixture_project();
        store.trusted_projects_by_worker_credential.insert(
            WorkerCredentialKey::ProjectRegisteredWorker(
                worker_registration_id_trusted_only_by_other_project,
            ),
            HashSet::from([ProjectId::new(Uuid::from_u128(3))]),
        );
        let derivation = DerivationId::now_v7();
        store.add(vec![
            build_sample_row_with_worker_registration_and_out_of_memory_core_count(
                Some(trusted_worker_registration_id()),
                derivation,
                64,
            ),
            build_sample_row_with_worker_registration_and_out_of_memory_core_count(
                Some(worker_registration_id_trusted_only_by_other_project),
                derivation,
                8,
            ),
            build_sample_row_with_worker_registration_and_out_of_memory_core_count(
                None, derivation, 4,
            ),
        ]);

        let own_build_sample_counts: Vec<Option<u32>> = store
            .own(&key(&["cmake"]), project_id())
            .into_iter()
            .map(|(_, sample)| sample.cores)
            .collect();
        assert_eq!(
            (
                own_build_sample_counts,
                store.max_cores(derivation, project_id())
            ),
            (vec![Some(64)], Some(43)),
            "Only trusted workers supply the project with its own samples and core cap."
        );
        assert_eq!(
            store.samples().len(),
            3,
            "Samples without worker credentials still go into the pooled fit for each architecture."
        );
    }

    #[tokio::test]
    async fn build_history_refresh_carries_derivation_metric_worker_registration_team_worker_project_and_trust_into_sample()
     {
        use gradient_entity::{derivation, derivation_metric, project, user, worker_registration};
        use gradient_fixtures::ids::{project_id, user_id};
        use gradient_fixtures::rows;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        gradient_db::rows::insert::<user::Entity, _>(&conn, rows::user())
            .await
            .expect("the owner is written");
        gradient_db::rows::insert::<project::Entity, _>(&conn, rows::project())
            .await
            .expect("the project is written");
        let main_project_worker_registration =
            gradient_db::rows::insert::<worker_registration::Entity, _>(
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
            .expect("the registration is written");
        let derivation_id = DerivationId::now_v7();
        gradient_db::rows::insert::<derivation::Entity, _>(
            &conn,
            rows::derivation_named(derivation_id, "sample"),
        )
        .await
        .expect("the derivation is written");
        gradient_db::rows::insert::<derivation_metric::Entity, _>(
            &conn,
            derivation_metric::Model {
                id: gradient_entity::ids::DerivationMetricId::now_v7(),
                derivation: derivation_id,
                architecture: "x86_64-linux".into(),
                peak_ram_mb: Some(512),
                worker_id: "main-worker".into(),
                worker_registration: Some(main_project_worker_registration.id),
                project: Some(project_id()),
                output_count: 1,
                created_at: gradient_types::now(),
                ..Default::default()
            },
        )
        .await
        .expect("the metric row is written");

        let history = super::super::BuildHistory::default();
        history
            .refresh(
                &conn,
                gradient_pool::score::weights::BUILD_CONTENTION_PER_BUILD,
            )
            .await
            .expect("the history is loaded");

        {
            let store = history.store();
            assert_eq!(
                store
                    .rows
                    .iter()
                    .map(|row| (
                        row.worker_registration_id,
                        row.reporting_team_worker_id,
                        row.project
                    ))
                    .collect::<Vec<_>>(),
                vec![(
                    Some(main_project_worker_registration.id),
                    None,
                    Some(project_id())
                )],
                "Refresh operations copy the worker registration and project of stored metric rows into the loaded samples."
            );
            assert!(
                store.project_trusts_sample_worker_credentials(&store.rows[0], project_id()),
                "Projects that registered the reporting worker trust the sample after the refresh."
            );
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn a_build_history_loaded_after_garbage_collection_of_the_derivation_estimates_the_same_build_time()
     {
        use gradient_entity::{derivation, derivation_metric, project, user, worker_registration};
        use gradient_fixtures::ids::{project_id, user_id};
        use gradient_fixtures::rows;
        use sea_orm::EntityTrait;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        gradient_db::rows::insert::<user::Entity, _>(&conn, rows::user())
            .await
            .expect("the owner is written");
        gradient_db::rows::insert::<project::Entity, _>(&conn, rows::project())
            .await
            .expect("the project is written");
        let registration = gradient_db::rows::insert::<worker_registration::Entity, _>(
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
        .expect("the registration is written");
        let collected = DerivationId::now_v7();
        gradient_db::rows::insert::<derivation::Entity, _>(
            &conn,
            rows::derivation_named(collected, "hello"),
        )
        .await
        .expect("the derivation is written");
        gradient_db::rows::insert::<derivation_metric::Entity, _>(
            &conn,
            derivation_metric::Model {
                id: gradient_entity::ids::DerivationMetricId::now_v7(),
                derivation: collected,
                pname: Some("hello".into()),
                architecture: "x86_64-linux".into(),
                build_time_ms: Some(600_000),
                worker_id: "main-worker".into(),
                worker_registration: Some(registration.id),
                project: Some(project_id()),
                output_count: 1,
                created_at: gradient_types::now(),
                ..Default::default()
            },
        )
        .await
        .expect("the metric row is written");
        let key = GroupKey {
            architecture: "x86_64-linux".into(),
            pname: "hello".into(),
            input_pnames: Vec::new(),
            traits: Default::default(),
        };
        let estimate_of_next_build = async || {
            let history = super::super::BuildHistory::new_with_retention_days(90);
            history
                .refresh(
                    &conn,
                    gradient_pool::score::weights::BUILD_CONTENTION_PER_BUILD,
                )
                .await
                .expect("the history is loaded");
            history.estimate(&key, DerivationId::now_v7(), project_id())
        };

        let before = estimate_of_next_build().await;
        derivation::Entity::delete_by_id(collected)
            .exec(&conn)
            .await
            .expect("garbage collection deletes the derivation");
        let after = estimate_of_next_build().await;

        assert_eq!((before.own_samples, before.build_time.is_some()), (1, true));
        assert_eq!(after, before);
        db.finish().await;
    }
}
