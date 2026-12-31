/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::path::PathBuf;

use anyhow::Result;
use async_trait::async_trait;
use gradient_util::store_path::strip_store_prefix;
use gradient_wire::messages::{BuildSpec, CachedPath};
use gradient_wire::types::{BuildProgressPhase, BuildSpecKind, ComputeJob, ComputeStep};
use tempfile::TempDir;
use tokio::task::JoinSet;
use tracing::instrument;

use crate::nix::gcroots::GcRootHandle;
use crate::proto::job::JobUpdater;
use crate::proto::prefetch::{pull_nar_to_temp, request_cached_path};
use crate::proto::progress::{BuildProgressSink, Progress};

use super::build::{Build, LocalBuildResult};
use super::hash::Hash;
use super::prefetch::Prefetch;
use super::read_outputs::ReadOutputFiles;
use super::upload::{self, Upload};
use super::{
    AbortSignal, EarlyBuildInputs, JobExecutor, failure, named_outputs, split_already_realised,
};

type NamedOutputs = Vec<(String, String)>;

struct OutputToRead {
    store_path: String,
    location: PathBuf,
    temp_dir: Option<TempDir>,
}

pub(super) struct RunningComputeJob<'a> {
    pub(super) executor: &'a JobExecutor,
    pub(super) build: &'a BuildSpec,
    pub(super) updater: &'a mut JobUpdater,
    pub(super) abort: AbortSignal,
    pub(super) early_inputs: Option<EarlyBuildInputs>,
    pub(super) prior_build_result: Option<LocalBuildResult>,
    pub(super) gc_handles: Vec<GcRootHandle>,
    pub(super) outputs: Vec<upload::OutputNar<'a>>,
    pub(super) output_store_paths: Option<Vec<String>>,
    pub(super) download_tasks: JoinSet<()>,
    output_cache_lookup: JoinSet<Result<Vec<CachedPath>>>,
    output_cache_entries: Vec<CachedPath>,
    presence: Option<(NamedOutputs, NamedOutputs)>,
    last_read_output: Option<OutputToRead>,
    output_download_progress: Progress<BuildProgressSink>,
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

    pub(super) fn start_output_cache_lookup(&mut self) {
        let paths: Vec<_> = named_outputs(self.build)
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        if !paths.is_empty() && self.output_cache_lookup.is_empty() {
            let updater = self.updater.concurrent();
            self.output_cache_lookup
                .spawn(async move { updater.query_cached_paths(paths, Vec::new()).await });
        }
    }

    pub(super) async fn wait_for_output_cache(&mut self) -> Result<Vec<CachedPath>> {
        if let Some(entries) = self.output_cache_lookup.join_next().await {
            self.output_cache_entries = entries??;
        }
        Ok(self.output_cache_entries.clone())
    }

    pub(super) fn read_output_paths(&self) -> Vec<String> {
        self.output_store_paths.clone().unwrap_or_else(|| {
            named_outputs(self.build)
                .into_iter()
                .map(|(_, path)| path)
                .collect()
        })
    }

    pub(super) async fn readable_output_path(&mut self, store_path: &str) -> Result<PathBuf> {
        if let Some(output) = &self.last_read_output
            && output.store_path == store_path
        {
            return Ok(output.location.clone());
        }
        self.delete_last_read_output_temp_dir().await;
        let output = self
            .ensure_output_readable(store_path)
            .await
            .map_err(|e| failure::classify_prefetch_error(&self.build.build_id, e))?;
        let location = output.location.clone();
        self.last_read_output = Some(output);
        Ok(location)
    }

    async fn ensure_output_readable(&mut self, store_path: &str) -> Result<OutputToRead> {
        let store = &self.executor.store;
        let is_local = store.has_path(store_path).await?;
        if is_local {
            self.gc_handles
                .push(self.executor.gcroots.add(store_path).await);
        }
        let local_copy = OutputToRead {
            store_path: store_path.to_owned(),
            location: PathBuf::from(store_path),
            temp_dir: None,
        };
        if is_local && self.build.kind != BuildSpecKind::Download {
            return Ok(local_copy);
        }

        let cached_path = request_cached_path(store_path, self.updater).await?;
        if is_local
            && let Some(nar_hash) = &cached_path.nar_hash
            && store.has_nar_hash(store_path, nar_hash).await?
        {
            return Ok(local_copy);
        }
        let temp_dir = pull_nar_to_temp(
            cached_path,
            self.executor.unpack_dir.path(),
            self.updater,
            &mut self.output_download_progress,
        )
        .await?;
        Ok(OutputToRead {
            location: temp_dir.path().join(strip_store_prefix(store_path)),
            temp_dir: Some(temp_dir),
            ..local_copy
        })
    }

    async fn delete_last_read_output_temp_dir(&mut self) {
        let Some(temp_dir) = self
            .last_read_output
            .take()
            .and_then(|output| output.temp_dir)
        else {
            return;
        };
        if let Ok(Err(e)) = tokio::task::spawn_blocking(move || temp_dir.close()).await {
            tracing::debug!(error = %e, "could not delete the temporary folder of an output");
        }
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
    match step {
        ComputeStep::Prefetch => Some(Box::new(Prefetch)),
        ComputeStep::Build => Some(Box::new(Build)),
        ComputeStep::Upload => Some(Box::new(Upload)),
        ComputeStep::HashNarOutputs(_) | ComputeStep::HashOutputFiles(_) => {
            Hash::from_steps(step, all_steps).map(|hash| Box::new(hash) as Box<dyn Step>)
        }
        ComputeStep::ReadOutputFiles(patterns) => Some(Box::new(ReadOutputFiles {
            patterns: patterns.clone(),
        })),
    }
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
        let output_download_progress =
            updater.build_progress(job.build.build_id.clone(), BuildProgressPhase::Download);
        let mut run = RunningComputeJob {
            executor: self,
            build: &job.build,
            updater,
            abort,
            early_inputs,
            prior_build_result: None,
            gc_handles: Vec::new(),
            outputs: Vec::new(),
            output_store_paths: None,
            download_tasks: JoinSet::new(),
            output_cache_lookup: JoinSet::new(),
            output_cache_entries: Vec::new(),
            presence: None,
            last_read_output: None,
            output_download_progress,
        };
        let result = async {
            // The upload step is last and can send a background query to the cache. The build step can wait here for the server to commit the inputs, so the query must go out first.
            for step in steps.iter().rev() {
                step.before_first_step(&mut run).await?;
            }
            for step in &steps {
                step.run(&mut run).await?;
            }
            Ok(())
        }
        .await;
        run.delete_last_read_output_temp_dir().await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::failure::wire_failure;
    use crate::proto::prefetch::multi_nar_tests::{
        B_OUT, FakeGradientServer, compress_nar_with_cache_metadata, drv_file,
        make_dir_nar_with_cache_metadata, make_nar_with_cache_metadata,
        make_nar_with_cache_metadata_for_contents, start_fake_daemon_and_updater, store_path,
    };
    use gradient_wire::messages::{
        BuildFailureKind, BuildJob, BuildSpecKind, BuildStage, DerivationOutput,
    };
    use gradient_wire::types::{
        HashAlgorithm, JobPhase, JobUpdateKind, OutputFileReport, OutputPathHashes, StepResult,
    };
    use gradient_wire::{JOB_LIMITS_SINCE, PROTO_VERSIONS};

    fn job_hashing_output_nar(output: &str) -> ComputeJob {
        job_with_steps_for_output(
            output,
            [ComputeStep::HashNarOutputs(vec![HashAlgorithm::Blake3])],
        )
    }

    fn job_with_steps_for_output(
        output: &str,
        steps: impl IntoIterator<Item = ComputeStep>,
    ) -> ComputeJob {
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
            steps: steps.into_iter().collect(),
        }
    }

    fn hash_and_read_output_steps() -> [ComputeStep; 3] {
        [
            ComputeStep::HashNarOutputs(vec![HashAlgorithm::Sha512]),
            ComputeStep::HashOutputFiles(vec![HashAlgorithm::Sha512]),
            ComputeStep::ReadOutputFiles(vec!["*.lock".to_owned()]),
        ]
    }

    async fn wait_for_worker_report(
        server: &FakeGradientServer,
    ) -> (Vec<OutputPathHashes>, Vec<OutputFileReport>) {
        server
            .wait_for_message_condition(|server| {
                server.sent_job_update_kinds().iter().any(|update| {
                    matches!(
                        update,
                        JobUpdateKind::StepResult(StepResult::OutputFiles(_))
                    )
                })
            })
            .await;
        let mut hashes = Vec::new();
        let mut files = Vec::new();
        for update in server.sent_job_update_kinds() {
            match update {
                JobUpdateKind::StepResult(StepResult::OutputHashes(result)) => {
                    hashes.extend(result)
                }
                JobUpdateKind::StepResult(StepResult::OutputFiles(result)) => files.extend(result),
                _ => {}
            }
        }
        (hashes, files)
    }

    fn assert_unpacked_output_temp_folders_deleted(executor: &JobExecutor) {
        let left: Vec<_> = std::fs::read_dir(executor.unpack_dir.path())
            .expect("an output was unpacked")
            .map(|entry| entry.unwrap().path())
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    async fn run_until_output_unpacked(
        executor: &JobExecutor,
        job: impl Future<Output = Result<()>>,
    ) {
        let unpacked = async {
            loop {
                let folder = std::fs::read_dir(executor.unpack_dir.path())
                    .ok()
                    .and_then(|mut folders| folders.next());
                if let Some(folder) = folder
                    && std::fs::read_dir(folder.unwrap().path())
                        .is_ok_and(|mut output| output.next().is_some())
                {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            result = job => panic!("the job ended before the check: {result:?}"),
            () = unpacked => {}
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
    async fn an_output_whose_references_are_not_cached_is_hashed_and_read() {
        let openssl = store_path('3', "openssl-3.6.0");
        let glibc = store_path('4', "glibc-2.42");
        let tree = tempfile::tempdir().unwrap();
        std::fs::create_dir(tree.path().join("lib")).unwrap();
        std::fs::write(tree.path().join("lib/libssl.so"), b"\x7fELF").unwrap();
        std::fs::write(tree.path().join("Cargo.lock"), "lock").unwrap();
        std::os::unix::fs::symlink(&glibc, tree.path().join("libc")).unwrap();
        let (mut cached, nar) = make_dir_nar_with_cache_metadata(&openssl, tree.path()).await;
        cached.references = Some(vec![strip_store_prefix(&glibc).to_owned()]);
        let nar_hash = cached.nar_hash.clone().unwrap();
        let mut fixture =
            start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![(cached, nar)]).await;
        let gcroots = tempfile::tempdir().unwrap();
        let executor =
            crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());

        executor
            .execute_compute_job(
                job_with_steps_for_output(&openssl, hash_and_read_output_steps()),
                &mut fixture.updater,
                AbortSignal::never(),
                None,
            )
            .await
            .unwrap();

        let (hashes, files) = wait_for_worker_report(&fixture.server).await;
        assert_eq!(hashes.len(), 1);
        assert_eq!(hashes[0].store_path, openssl);
        assert_eq!(hashes[0].nar_hash, nar_hash);
        let hashed: Vec<&str> = hashes[0].files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(hashed, ["Cargo.lock", "lib/libssl.so"]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].store_path, openssl);
        assert_eq!(files[0].nar_hash, nar_hash);
        assert_eq!(files[0].files[0].path, "lib/libssl.so");
        assert_eq!(files[0].texts[0].path, "Cargo.lock");
        assert_eq!(files[0].linked_store_paths, [glibc]);
        assert_eq!(
            fixture.server.cache_query_paths(),
            std::slice::from_ref(&openssl),
            "one download for all steps, no question for a reference"
        );
        assert!(!fixture.store.has_path(&openssl).await.unwrap());
    }

    #[tokio::test]
    async fn a_local_path_is_not_downloaded() {
        let mut fixture = start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![]).await;
        let output = store_path_from_process_maps();
        fixture.mark_store_path_valid(&output);
        let gcroots = tempfile::tempdir().unwrap();
        let executor =
            crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());

        executor
            .execute_compute_job(
                job_with_steps_for_output(&output, hash_and_read_output_steps()),
                &mut fixture.updater,
                AbortSignal::never(),
                None,
            )
            .await
            .unwrap();

        let (hashes, files) = wait_for_worker_report(&fixture.server).await;
        assert_eq!(hashes[0].nar_hash, files[0].nar_hash);
        assert_eq!(files[0].store_path, output);
        assert!(!files[0].files.is_empty());
        assert!(fixture.server.cache_query_paths().is_empty());
    }

    #[tokio::test]
    async fn a_cached_output_is_read_from_the_local_store_only_with_the_same_nar_hash() {
        let output = store_path_from_process_maps();
        for is_same_nar in [true, false] {
            let (cached, nar) = make_nar_with_cache_metadata_for_contents(&output, b"cached copy");
            let cached_nar_hash = cached.nar_hash.clone().unwrap();
            let local_nar_hash = if is_same_nar {
                cached_nar_hash.clone()
            } else {
                make_nar_with_cache_metadata_for_contents(&output, b"local copy")
                    .0
                    .nar_hash
                    .unwrap()
            };
            let mut fixture =
                start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![(cached, nar)]).await;
            fixture.mark_store_path_valid_with_nar_hash(&output, &local_nar_hash);
            let gcroots = tempfile::tempdir().unwrap();
            let executor =
                crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());
            let mut job = job_with_steps_for_output(&output, hash_and_read_output_steps());
            job.build.kind = BuildSpecKind::Download;

            executor
                .execute_compute_job(job, &mut fixture.updater, AbortSignal::never(), None)
                .await
                .unwrap();

            let (hashes, files) = wait_for_worker_report(&fixture.server).await;
            assert_eq!(hashes[0].nar_hash, files[0].nar_hash);
            assert_eq!(
                hashes[0].nar_hash == cached_nar_hash,
                !is_same_nar,
                "same NAR: {is_same_nar}, the files of the cached copy are read"
            );
            let downloaded: &[&str] = if is_same_nar { &[] } else { &[&output] };
            fixture.server.expect_fetched(downloaded).await;
        }
    }

    #[tokio::test]
    async fn an_output_of_a_build_with_uncommitted_inputs_is_read_from_the_cache() {
        let output = store_path_from_process_maps();
        let entry = make_nar_with_cache_metadata_for_contents(&output, b"committed copy");
        let mut fixture = start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![entry]).await;
        fixture.mark_store_path_valid(&output);
        let gcroots = tempfile::tempdir().unwrap();
        let executor =
            crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());
        let uncommitted = &executor.store.untrusted_outputs;
        let _claim = uncommitted
            .claim(std::slice::from_ref(&output))
            .await
            .unwrap();

        executor
            .execute_compute_job(
                job_with_steps_for_output(&output, hash_and_read_output_steps()),
                &mut fixture.updater,
                AbortSignal::never(),
                None,
            )
            .await
            .unwrap();

        fixture.server.expect_fetched(&[&output]).await;
    }

    #[tokio::test]
    async fn the_temporary_folder_is_gone_after_the_step() {
        let output = store_path('5', "removed-after-the-step");
        let entry = make_nar_with_cache_metadata_for_contents(&output, b"content");
        let mut fixture = start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![entry]).await;
        let gcroots = tempfile::tempdir().unwrap();
        let executor =
            crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());

        executor
            .execute_compute_job(
                job_with_steps_for_output(&output, hash_and_read_output_steps()),
                &mut fixture.updater,
                AbortSignal::never(),
                None,
            )
            .await
            .unwrap();

        assert_unpacked_output_temp_folders_deleted(&executor);
    }

    #[tokio::test]
    async fn the_temporary_folder_is_gone_after_a_failed_step() {
        let output = store_path('5', "removed-after-a-failure");
        let target = drv_file("target", &output, &[], &[]);
        let invalid_nar = compress_nar_with_cache_metadata(&output, b"no NAR");
        let valid_nar = make_nar_with_cache_metadata_for_contents(&output, b"content");
        for entry in [invalid_nar, valid_nar] {
            let mut fixture =
                start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![entry]).await;
            let gcroots = tempfile::tempdir().unwrap();
            let executor =
                crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());
            let mut job = job_with_steps_for_output(
                &output,
                [
                    ComputeStep::HashNarOutputs(vec![HashAlgorithm::Sha512]),
                    ComputeStep::Build,
                ],
            );
            job.build.drv_path = target.path.clone();
            job.build.drv_bytes = Some(target.drv_bytes.clone());

            executor
                .execute_compute_job(job, &mut fixture.updater, AbortSignal::never(), None)
                .await
                .unwrap_err();

            assert_unpacked_output_temp_folders_deleted(&executor);
        }
    }

    #[tokio::test]
    async fn the_temporary_folder_is_gone_after_an_abort() {
        let output = store_path('5', "removed-after-an-abort");
        let entry = make_nar_with_cache_metadata(&output, 32 * 1024 * 1024);
        let mut fixture = start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![entry]).await;
        let gcroots = tempfile::tempdir().unwrap();
        let executor =
            crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());
        let job = || job_with_steps_for_output(&output, hash_and_read_output_steps());

        let (abort, signal) = AbortSignal::channel();
        {
            let mut aborted = std::pin::pin!(executor.execute_compute_job(
                job(),
                &mut fixture.updater,
                signal,
                None
            ));
            run_until_output_unpacked(&executor, aborted.as_mut()).await;
            abort.send(true).unwrap();
            let error = aborted.await.unwrap_err();
            assert!(error.is::<failure::JobAborted>(), "{error:#}");
        }
        assert_unpacked_output_temp_folders_deleted(&executor);

        let dropped =
            executor.execute_compute_job(job(), &mut fixture.updater, AbortSignal::never(), None);
        run_until_output_unpacked(&executor, dropped).await;
        assert_unpacked_output_temp_folders_deleted(&executor);
    }

    #[tokio::test]
    async fn hashing_cached_outputs_reports_download_progress_and_nar_fetch() {
        let outputs = [store_path('7', "first"), store_path('8', "second")];
        let entries: Vec<_> = outputs
            .iter()
            .map(|output| make_nar_with_cache_metadata_for_contents(output, b"content"))
            .collect();
        let sizes = [entries[0].1.len() as u64, entries[1].1.len() as u64];
        let all_outputs = (sizes[0] + sizes[1], 2);
        let mut fixture = start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), entries).await;
        let gcroots = tempfile::tempdir().unwrap();
        let executor =
            crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());
        let mut job = job_hashing_output_nar(&outputs[0]);
        job.build.outputs.push(DerivationOutput {
            name: "dev".to_owned(),
            path: outputs[1].clone(),
        });

        executor
            .execute_compute_job(job, &mut fixture.updater, AbortSignal::never(), None)
            .await
            .unwrap();

        fixture
            .server
            .wait_for_message_condition(|server| {
                server.sent_download_progress().last() == Some(&all_outputs)
            })
            .await;
        let progress = fixture.server.sent_download_progress();
        let never_goes_down = progress.is_sorted_by(|a, b| a.0 <= b.0 && a.1 <= b.1);
        assert!(never_goes_down, "{progress:?}");
        assert!(progress.contains(&(sizes[0], 1)), "{progress:?}");
        let fetched: Vec<(u32, u64)> = fixture
            .updater
            .timeline
            .snapshot()
            .spans
            .iter()
            .filter(|span| span.phase == JobPhase::NarFetch)
            .map(|span| (span.paths, span.bytes))
            .collect();
        assert_eq!(fetched, [(1, sizes[0]), (1, sizes[1])]);
    }

    #[tokio::test]
    async fn a_substitute_whose_output_is_already_cached_still_hashes_it() {
        let output = store_path('6', "already-cached");
        let entry = make_nar_with_cache_metadata_for_contents(&output, b"content");
        let mut fixture = start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![entry]).await;
        let gcroots = tempfile::tempdir().unwrap();
        let executor =
            crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());
        let mut job = job_with_steps_for_output(
            &output,
            std::iter::once(ComputeStep::Build).chain(hash_and_read_output_steps()),
        );
        job.build.kind = BuildSpecKind::Substitute;

        executor
            .execute_compute_job(job, &mut fixture.updater, AbortSignal::never(), None)
            .await
            .unwrap();

        let (hashes, files) = wait_for_worker_report(&fixture.server).await;
        assert_eq!(hashes.len(), 1);
        assert_eq!(hashes[0].store_path, output);
        assert_eq!(files[0].store_path, output);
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
                    path: output.clone(),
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
        assert!(
            fixture.server.cache_query_paths().contains(&output),
            "the cache is asked for the output before the build ends"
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
