/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use async_trait::async_trait;
use gradient_wire::messages::{BuildProgressPhase, BuildSpec};
use gradient_wire::types::{ComputeJob, ComputeStep};
use tokio::task::JoinSet;
use tracing::instrument;

use crate::nix::gcroots::GcRootHandle;
use crate::proto::job::JobUpdater;
use crate::proto::prefetch::pull_cached;

use super::build::Build;
use super::hash::Hash;
use super::prefetch::Prefetch;
use super::upload::{self, Upload};
use super::{
    AbortSignal, EarlyBuildInputs, JobExecutor, failure, named_outputs, split_already_realised,
};

type NamedOutputs = Vec<(String, String)>;

pub(super) struct RunningComputeJob<'a> {
    pub(super) executor: &'a JobExecutor,
    pub(super) build: &'a BuildSpec,
    pub(super) updater: &'a mut JobUpdater,
    pub(super) abort: AbortSignal,
    pub(super) early_inputs: Option<EarlyBuildInputs>,
    pub(super) gc_handles: Vec<GcRootHandle>,
    pub(super) outputs: Vec<upload::OutputNar<'a>>,
    pub(super) output_store_paths: Option<Vec<String>>,
    pub(super) download_tasks: JoinSet<()>,
    presence: Option<(NamedOutputs, NamedOutputs)>,
}

impl RunningComputeJob<'_> {
    pub(super) async fn local_output_presence(&mut self) -> (NamedOutputs, NamedOutputs) {
        if self.presence.is_none() {
            let split =
                split_already_realised(self.executor.store.as_ref(), named_outputs(self.build))
                    .await;
            self.presence = Some(split);
        }
        self.presence.clone().unwrap_or_default()
    }

    pub(super) async fn fetch_outputs_with_gc_roots(&mut self) -> Result<Vec<String>> {
        let store_paths = self.output_store_paths.clone().unwrap_or_else(|| {
            named_outputs(self.build)
                .into_iter()
                .map(|(_, path)| path)
                .collect()
        });
        if store_paths.is_empty() {
            return Ok(store_paths);
        }
        let build_id = &self.build.build_id;
        let mut progress = self
            .updater
            .build_progress(build_id.clone(), BuildProgressPhase::Download);
        pull_cached(
            &self.executor.store,
            store_paths.clone(),
            self.updater,
            &mut progress,
        )
        .await
        .map_err(|e| failure::classify_prefetch_error(build_id, e))?;
        for store_path in &store_paths {
            self.gc_handles
                .push(self.executor.gcroots.add(store_path).await);
        }
        Ok(store_paths)
    }
}

#[async_trait]
pub(super) trait Step: Send + Sync {
    async fn before_first_step(&self, _job: &mut RunningComputeJob<'_>) -> Result<()> {
        Ok(())
    }

    async fn run(&self, job: &mut RunningComputeJob<'_>) -> Result<()>;
}

fn step_to_runner(step: &ComputeStep, all_steps: &[ComputeStep]) -> Option<Box<dyn Step>> {
    Some(match step {
        ComputeStep::Prefetch => Box::new(Prefetch),
        ComputeStep::Build => Box::new(Build),
        ComputeStep::Upload => Box::new(Upload),
        ComputeStep::HashNarOutputs(_) | ComputeStep::HashOutputFiles(_) => {
            Box::new(Hash::from_steps(step, all_steps)?)
        }
    })
}

impl JobExecutor {
    #[instrument(skip_all)]
    pub async fn execute_compute_job(
        &self,
        job: ComputeJob,
        updater: &mut JobUpdater,
        abort: AbortSignal,
        early_inputs: Option<EarlyBuildInputs>,
    ) -> Result<()> {
        abort.check()?;
        let steps: Vec<_> = job
            .steps
            .iter()
            .filter_map(|step| step_to_runner(step, &job.steps))
            .collect();
        let mut run = RunningComputeJob {
            executor: self,
            build: &job.build,
            updater,
            abort,
            early_inputs,
            gc_handles: Vec::new(),
            outputs: Vec::new(),
            output_store_paths: None,
            download_tasks: JoinSet::new(),
            presence: None,
        };
        for step in &steps {
            step.before_first_step(&mut run).await?;
        }
        for step in &steps {
            step.run(&mut run).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::failure::wire_failure;
    use crate::proto::prefetch::multi_nar_tests::{
        B_OUT, drv_file, start_fake_daemon_and_updater, store_path,
    };
    use gradient_wire::messages::{BuildFailureKind, BuildJob, BuildStage, DerivationOutput};
    use gradient_wire::types::{HashAlgorithm, JobPhase, JobUpdateKind, StepResult};
    use gradient_wire::{JOB_LIMITS_SINCE, PROTO_VERSIONS};

    fn job_hashing_output_nar(output: &str) -> ComputeJob {
        ComputeJob {
            build: BuildSpec {
                build_id: "build-1".to_owned(),
                outputs: vec![DerivationOutput {
                    name: "out".to_owned(),
                    path: output.to_owned(),
                }],
                ..BuildSpec::default()
            },
            requirement: Default::default(),
            steps: std::iter::once(ComputeStep::HashNarOutputs(vec![HashAlgorithm::Blake3]))
                .collect(),
        }
    }

    fn store_path_from_process_maps() -> String {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        maps.lines()
            .filter_map(|line| line.split_whitespace().nth(5))
            .find_map(|path| {
                let name = path.strip_prefix("/nix/store/")?.split('/').next()?;
                Some(format!("/nix/store/{name}"))
            })
            .expect("the test binary links a library from /nix/store")
    }

    #[test]
    fn hash_steps_merge_their_algorithms_once() {
        let steps = [
            ComputeStep::HashNarOutputs(vec![HashAlgorithm::Sha512, HashAlgorithm::Blake3]),
            ComputeStep::HashOutputFiles(vec![HashAlgorithm::Md5]),
            ComputeStep::HashNarOutputs(vec![HashAlgorithm::Blake3]),
        ];

        let runners: Vec<Option<Hash>> = steps
            .iter()
            .map(|step| Hash::from_steps(step, &steps))
            .collect();

        assert_eq!(
            runners,
            vec![
                Some(Hash {
                    nar: vec![HashAlgorithm::Blake3, HashAlgorithm::Sha512],
                    files: vec![HashAlgorithm::Md5],
                }),
                None,
                None,
            ]
        );
    }

    #[tokio::test]
    async fn a_job_without_build_step_sends_no_building_update() {
        let mut fixture =
            start_fake_daemon_and_updater(*gradient_wire::PROTO_VERSIONS.end(), vec![]).await;
        let gcroots = tempfile::tempdir().unwrap();
        let executor = crate::worker::test_executor(gcroots.path());
        let job = ComputeJob {
            build: BuildSpec {
                build_id: "build-1".to_owned(),
                ..BuildSpec::default()
            },
            requirement: Default::default(),
            steps: std::iter::once(ComputeStep::HashNarOutputs(vec![HashAlgorithm::Blake3]))
                .collect(),
        };

        executor
            .execute_compute_job(job, &mut fixture.updater, AbortSignal::never(), None)
            .await
            .unwrap();

        assert!(!fixture.server.build_started());
    }

    #[tokio::test]
    async fn hash_step_with_failed_output_pull_reports_transient_failure() {
        let mut fixture = start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![]).await;
        let gcroots = tempfile::tempdir().unwrap();
        let unreachable_store = crate::worker::test_executor(gcroots.path());

        let error = unreachable_store
            .execute_compute_job(
                job_hashing_output_nar(B_OUT),
                &mut fixture.updater,
                AbortSignal::never(),
                None,
            )
            .await
            .unwrap_err();

        assert_eq!(
            wire_failure(&error).0,
            BuildFailureKind::Transient,
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn a_hash_step_with_output_read_error_reports_transient_failure() {
        let mut fixture = start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![]).await;
        fixture.mark_store_path_valid(B_OUT);
        let gcroots = tempfile::tempdir().unwrap();
        let executor =
            crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());

        let error = executor
            .execute_compute_job(
                job_hashing_output_nar(B_OUT),
                &mut fixture.updater,
                AbortSignal::never(),
                None,
            )
            .await
            .unwrap_err();

        assert_eq!(
            wire_failure(&error).0,
            BuildFailureKind::Transient,
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn hash_step_missing_from_store_and_cache_reports_inputs_unavailable_with_path() {
        let mut fixture = start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![]).await;
        let gcroots = tempfile::tempdir().unwrap();
        let executor =
            crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());

        let error = executor
            .execute_compute_job(
                job_hashing_output_nar(B_OUT),
                &mut fixture.updater,
                AbortSignal::never(),
                None,
            )
            .await
            .unwrap_err();

        assert_eq!(
            wire_failure(&error),
            (BuildFailureKind::InputsUnavailable, vec![B_OUT.to_owned()])
        );
    }

    #[tokio::test]
    async fn old_server_build_job_runs_prefetch_then_build() {
        let mut fixture = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, vec![]).await;
        let gcroots = tempfile::tempdir().unwrap();
        let executor =
            crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());
        let output = store_path('9', "target");
        let target = drv_file("target", &output, &[], &[]);
        let job = BuildJob {
            build: BuildSpec {
                build_id: "build-1".to_owned(),
                drv_path: target.path,
                drv_bytes: Some(target.drv_bytes),
                outputs: vec![DerivationOutput {
                    name: "out".to_owned(),
                    path: output,
                }],
                ..BuildSpec::default()
            },
            requirement: Default::default(),
        };

        let error = executor
            .execute_compute_job(job.into(), &mut fixture.updater, AbortSignal::never(), None)
            .await
            .unwrap_err();

        fixture
            .server
            .wait_for_message_condition(|server| server.sent_job_update_kinds().len() >= 3)
            .await;
        assert_eq!(
            fixture.server.sent_job_update_kinds(),
            vec![
                JobUpdateKind::Building {
                    build_id: "build-1".to_owned()
                },
                JobUpdateKind::Stage(BuildStage::Prefetch),
                JobUpdateKind::Stage(BuildStage::Build),
            ]
        );
        let phases: Vec<JobPhase> = fixture
            .updater
            .timeline
            .snapshot()
            .spans
            .iter()
            .map(|span| span.phase)
            .collect();
        assert_eq!(
            phases,
            vec![JobPhase::Prefetch, JobPhase::NarImport, JobPhase::Build]
        );
        assert_eq!(
            wire_failure(&error).0,
            BuildFailureKind::Transient,
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn hash_only_job_reports_output_hashes_without_uploads_or_building_update() {
        let mut fixture = start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![]).await;
        let output = store_path_from_process_maps();
        fixture.mark_store_path_valid(&output);
        let gcroots = tempfile::tempdir().unwrap();
        let executor =
            crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());

        executor
            .execute_compute_job(
                job_hashing_output_nar(&output),
                &mut fixture.updater,
                AbortSignal::never(),
                None,
            )
            .await
            .unwrap();

        fixture
            .server
            .wait_for_message_condition(|server| !server.sent_job_update_kinds().is_empty())
            .await;
        let updates = fixture.server.sent_job_update_kinds();
        assert!(
            matches!(
                updates.as_slice(),
                [JobUpdateKind::StepResult(StepResult::OutputHashes(outputs))]
                    if outputs.len() == 1 && outputs[0].store_path == output
            ),
            "{updates:?}"
        );
        assert!(
            fixture
                .server
                .sent_message_variant_names()
                .iter()
                .all(|name| !name.starts_with("Upload")),
        );
        assert!(
            fixture
                .updater
                .timeline
                .snapshot()
                .spans
                .iter()
                .all(|span| span.phase != JobPhase::Compress)
        );
    }
}
