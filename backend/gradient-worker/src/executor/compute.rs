/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_wire::messages::JobPhase;
use gradient_wire::types::{ComputeJob, ComputeStep, HashAlgorithm};
use tracing::instrument;

use crate::count::clamp_to_u32;
use crate::nix::gcroots::GcRootHandle;
use crate::proto::job::JobUpdater;

use super::{AbortSignal, EarlyBuildInputs, JobExecutor, compress, failure, named_outputs};

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct StepFlags {
    pub(super) prefetch: bool,
    pub(super) build: bool,
    pub(super) upload: bool,
    pub(super) nar_algorithms: Vec<HashAlgorithm>,
    pub(super) file_algorithms: Vec<HashAlgorithm>,
}

impl StepFlags {
    fn hashes(&self) -> bool {
        !self.nar_algorithms.is_empty() || !self.file_algorithms.is_empty()
    }
}

impl From<&[ComputeStep]> for StepFlags {
    fn from(steps: &[ComputeStep]) -> Self {
        let mut flags = Self::default();
        for step in steps {
            match step {
                ComputeStep::Prefetch => flags.prefetch = true,
                ComputeStep::Build => flags.build = true,
                ComputeStep::Upload => flags.upload = true,
                ComputeStep::HashNarOutputs(algorithms) => {
                    flags.nar_algorithms.extend(algorithms);
                }
                ComputeStep::HashOutputFiles(algorithms) => {
                    flags.file_algorithms.extend(algorithms);
                }
            }
        }
        for algorithms in [&mut flags.nar_algorithms, &mut flags.file_algorithms] {
            algorithms.sort_unstable();
            algorithms.dedup();
        }
        flags
    }
}

impl JobExecutor {
    #[instrument(skip_all)]
    pub async fn execute_compute_job(
        &self,
        job: ComputeJob,
        updater: &mut JobUpdater,
        mut abort: AbortSignal,
        early_inputs: Option<EarlyBuildInputs>,
    ) -> Result<()> {
        let steps = StepFlags::from(job.steps.as_slice());
        let build = &job.build;
        let mut gc_handles: Vec<GcRootHandle> = Vec::new();
        let outputs = self
            .collect_outputs(
                build,
                &steps,
                updater,
                &mut abort,
                &mut gc_handles,
                early_inputs,
            )
            .await?;
        let hashed_paths: Vec<String> = match (steps.hashes(), steps.build) {
            (false, _) => Vec::new(),
            (true, true) => outputs.iter().map(|o| o.store_path.clone()).collect(),
            (true, false) => named_outputs(build)
                .into_iter()
                .map(|(_, path)| path)
                .collect(),
        };

        if steps.upload {
            let mut compress = updater.phase(JobPhase::Compress);
            compress.record(clamp_to_u32(outputs.len()), 0);
            let packed = compress::push_outputs(updater, outputs, &abort)
                .await
                .map_err(failure::classify_upload_failure)?;
            compress.record(0, packed.nar_size);
            drop(compress);
            self.locally_built_unuploaded_derivations
                .remove_derivation_with_uploaded_outputs(&build.drv_path);
        }

        self.run_hash_steps(
            &build.build_id,
            updater,
            &mut gc_handles,
            hashed_paths,
            &steps.nar_algorithms,
            &steps.file_algorithms,
        )
        .await?;

        drop(gc_handles);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::prefetch::multi_nar_tests::start_fake_daemon_and_updater;
    use gradient_wire::messages::{BuildJob, BuildSpec};

    #[test]
    fn a_build_job_runs_prefetch_build_and_upload() {
        let job = ComputeJob::from(BuildJob {
            build: BuildSpec::default(),
            requirement: Default::default(),
        });
        let steps = StepFlags::from(job.steps.as_slice());

        assert_eq!(
            steps,
            StepFlags {
                prefetch: true,
                build: true,
                upload: true,
                ..StepFlags::default()
            }
        );
    }

    #[test]
    fn hash_steps_merge_their_algorithms_once() {
        let steps = StepFlags::from(
            [
                ComputeStep::HashNarOutputs(vec![HashAlgorithm::Sha512, HashAlgorithm::Blake3]),
                ComputeStep::HashOutputFiles(vec![HashAlgorithm::Md5]),
                ComputeStep::HashNarOutputs(vec![HashAlgorithm::Blake3]),
            ]
            .as_slice(),
        );

        assert_eq!(
            steps,
            StepFlags {
                nar_algorithms: vec![HashAlgorithm::Blake3, HashAlgorithm::Sha512],
                file_algorithms: vec![HashAlgorithm::Md5],
                ..StepFlags::default()
            }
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
            steps: vec![ComputeStep::HashNarOutputs(vec![HashAlgorithm::Blake3])],
        };

        executor
            .execute_compute_job(job, &mut fixture.updater, AbortSignal::never(), None)
            .await
            .unwrap();

        assert!(!fixture.server.build_started());
    }
}
