/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_wire::messages::BuildSpec;
use gradient_wire::types::{ComputeJob, ComputeStep, HashAlgorithm};
use tracing::instrument;

use crate::nix::gcroots::GcRootHandle;
use crate::proto::job::JobUpdater;

use super::{
    AbortSignal, EarlyBuildInputs, JobExecutor, build, hash, named_outputs, prefetch,
    report_building_after_inputs, split_already_realised, upload,
};

type NamedOutputs = Vec<(String, String)>;

pub(super) struct RunningComputeJob<'a> {
    pub(super) executor: &'a JobExecutor,
    pub(super) build: &'a BuildSpec,
    pub(super) updater: &'a mut JobUpdater,
    pub(super) abort: AbortSignal,
    pub(super) gc_handles: Vec<GcRootHandle>,
    pub(super) outputs: Vec<upload::OutputNar<'a>>,
    pub(super) output_store_paths: Option<Vec<String>>,
    pub(super) pending_hash_algorithms: Option<(Vec<HashAlgorithm>, Vec<HashAlgorithm>)>,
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
}

pub(super) fn requested_hash_algorithms(
    steps: &[ComputeStep],
) -> (Vec<HashAlgorithm>, Vec<HashAlgorithm>) {
    let mut nar = Vec::new();
    let mut files = Vec::new();
    for step in steps {
        match step {
            ComputeStep::HashNarOutputs(algorithms) => nar.extend(algorithms),
            ComputeStep::HashOutputFiles(algorithms) => files.extend(algorithms),
            ComputeStep::Prefetch | ComputeStep::Build | ComputeStep::Upload => {}
        }
    }
    for algorithms in [&mut nar, &mut files] {
        algorithms.sort_unstable();
        algorithms.dedup();
    }
    (nar, files)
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
        abort.check()?;
        if job.steps.contains(&ComputeStep::Build) {
            report_building_after_inputs(
                &self.store,
                &job.build,
                updater,
                &mut abort,
                early_inputs,
            )
            .await?;
        }
        let mut run = RunningComputeJob {
            executor: self,
            build: &job.build,
            updater,
            abort,
            gc_handles: Vec::new(),
            outputs: Vec::new(),
            output_store_paths: None,
            pending_hash_algorithms: Some(requested_hash_algorithms(&job.steps)),
            presence: None,
        };
        for step in &job.steps {
            match step {
                ComputeStep::Prefetch => prefetch::run_step(&mut run).await?,
                ComputeStep::Build => build::run_step(&mut run).await?,
                ComputeStep::Upload => upload::run_step(&mut run).await?,
                ComputeStep::HashNarOutputs(_) | ComputeStep::HashOutputFiles(_) => {
                    hash::run_step(&mut run).await?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::prefetch::multi_nar_tests::start_fake_daemon_and_updater;

    #[test]
    fn a_build_job_requests_no_hashes() {
        assert_eq!(
            requested_hash_algorithms(&ComputeStep::BUILD_JOB),
            (Vec::new(), Vec::new())
        );
    }

    #[test]
    fn hash_steps_merge_their_algorithms_once() {
        let steps = [
            ComputeStep::HashNarOutputs(vec![HashAlgorithm::Sha512, HashAlgorithm::Blake3]),
            ComputeStep::HashOutputFiles(vec![HashAlgorithm::Md5]),
            ComputeStep::HashNarOutputs(vec![HashAlgorithm::Blake3]),
        ];

        assert_eq!(
            requested_hash_algorithms(&steps),
            (
                vec![HashAlgorithm::Blake3, HashAlgorithm::Sha512],
                vec![HashAlgorithm::Md5]
            )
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
