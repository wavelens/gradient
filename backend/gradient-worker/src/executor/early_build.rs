/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use futures::future::try_join_all;
use gradient_derivation::Derivation;
use gradient_util::nix_hash::normalize_nar_hash;
use gradient_util::store_path::nix_store_path;
use gradient_wire::messages::{
    BuildSpec, BuildSpecKind, BuildStage, CachedPath, JobPhase, QueryMode,
};
use gradient_wire::types::WorkerBuildInput;
use tokio::sync::{oneshot, watch};
use tracing::{debug, warn};

use crate::nix::gcroots::GcRootHandle;
use crate::nix::store::{LocalNixStore, SandboxPreparation};
use crate::nix::untrusted_outputs::EarlyBuildOutputClaim;
use crate::proto::job::JobUpdater;
use crate::proto::prefetch;

use super::build::{self, LocalBuildResult, ParsedDerivation};
use super::failure::ReturnJobError;
use super::upload::OutputUploadState;
use super::{AbortSignal, JobExecutor, failure, named_outputs};

const MAX_REMEMBERED_OUTPUT_PATHS: usize = 1024;

const MAX_SANDBOX_PREPARATION_WAIT: Duration = Duration::from_millis(50);

pub(crate) struct EarlyBuildInputs {
    pub(crate) uncommitted_input_paths: Vec<String>,
    pub(crate) committed: oneshot::Receiver<Vec<CachedPath>>,
}

struct CheckedEarlyBuildInputs {
    used: Vec<WorkerBuildInput>,
    committed: oneshot::Receiver<Vec<CachedPath>>,
}

#[derive(Clone, Default)]
pub(super) struct ReadyOutputs(Arc<watch::Sender<VecDeque<String>>>);

impl ReadyOutputs {
    pub(super) fn record(&self, store_paths: Vec<String>) {
        self.0.send_modify(|recent| {
            recent.retain(|path| !store_paths.contains(path));
            recent.extend(store_paths);
            let excess = recent.len().saturating_sub(MAX_REMEMBERED_OUTPUT_PATHS);
            recent.drain(..excess);
        });
    }

    async fn wait_for_all(&self, store_paths: &[String]) {
        let mut changes = self.0.subscribe();
        let _ = changes
            .wait_for(|recent| store_paths.iter().all(|path| recent.contains(path)))
            .await;
    }
}

fn output_paths(build: &BuildSpec) -> Vec<String> {
    named_outputs(build)
        .into_iter()
        .map(|(_, path)| path)
        .collect()
}

fn early_build_output_paths(drv: &Derivation) -> Option<Vec<String>> {
    let recursive = drv
        .environment
        .values()
        .any(|value| value.contains("recursive-nix"));
    let paths: Vec<String> = drv.outputs.iter().map(|o| o.path.clone()).collect();
    let known = !paths.is_empty() && paths.iter().all(|path| !path.is_empty());
    (known && !recursive).then_some(paths)
}

async fn wait_for_inputs_committed(
    updater: &JobUpdater,
    committed: &mut oneshot::Receiver<Vec<CachedPath>>,
    abort: &mut AbortSignal,
) -> Result<Vec<CachedPath>> {
    let _wait = updater.phase(JobPhase::LastInputCommitWait);
    tokio::select! {
        Ok(paths) = committed => Ok(paths),
        () = abort.aborted() => Err(failure::JobAborted("job aborted by server".to_owned()).into()),
    }
}

async fn prefetch_committed_inputs(
    store: &LocalNixStore,
    build: &BuildSpec,
    updater: &JobUpdater,
    uncommitted_input_paths: &[String],
) -> bool {
    let mut phase = updater.phase(JobPhase::Prefetch);
    match prefetch::prefetch_committed_inputs(store, build, updater, uncommitted_input_paths).await
    {
        Ok(fetched) => {
            phase.record(fetched.paths, fetched.bytes);
            true
        }
        Err(e) => {
            debug!(build_id = %build.build_id, error = format!("{e:#}"), "prefetch before the inputs commit failed; the build prefetch retries it");
            false
        }
    }
}

struct ReservedOutputs {
    sandbox_preparation: SandboxPreparation,
    claim: EarlyBuildOutputClaim,
    gc_handles: Vec<GcRootHandle>,
}

impl JobExecutor {
    pub(super) async fn build_before_or_after_inputs_commit(
        &self,
        build: &BuildSpec,
        updater: &JobUpdater,
        abort: &mut AbortSignal,
        early_inputs: Option<EarlyBuildInputs>,
        gc_handles: &mut Vec<GcRootHandle>,
        output_upload: &mut OutputUploadState,
    ) -> Result<Option<LocalBuildResult>> {
        if let Some(mut early_inputs) = early_inputs {
            let uncommitted = &early_inputs.uncommitted_input_paths;
            let prefetched =
                prefetch_committed_inputs(&self.store, build, updater, uncommitted).await;
            let mut committed_inputs = None;
            if prefetched
                && let Some(mut reserved) = self
                    .try_reserve_outputs(build, gc_handles)
                    .await
                    .unwrap_or_else(|e| {
                        debug!(build_id = %build.build_id, error = format!("{e:#}"), "no early build; the build waits for the inputs commit");
                        None
                    })
            {
                for path in uncommitted {
                    gc_handles.push(self.gcroots.add(path).await);
                }
                tokio::select! {
                    biased;
                    () = self.worker_built_outputs.wait_for_all(uncommitted) => {}
                    committed = wait_for_inputs_committed(updater, &mut early_inputs.committed, abort) => {
                        committed_inputs = Some(committed?);
                    }
                }
                if committed_inputs.is_none()
                    && let Ok(used) = self
                        .check_and_record_uncommitted_inputs(uncommitted, &reserved.claim)
                        .await
                {
                    let output_gc_handles = std::mem::take(&mut reserved.gc_handles);
                    let checked_inputs = CheckedEarlyBuildInputs {
                        used,
                        committed: early_inputs.committed,
                    };
                    let built = self
                        .build_and_wait_for_inputs_committed(
                            build,
                            updater,
                            abort,
                            reserved,
                            checked_inputs,
                            output_upload,
                        )
                        .await?;
                    gc_handles.extend(output_gc_handles);
                    return Ok(built);
                }
            }
            let committed = match committed_inputs {
                Some(committed) => committed,
                None => {
                    wait_for_inputs_committed(updater, &mut early_inputs.committed, abort).await?
                }
            };
            let local = self.store.query_valid_paths(uncommitted).await;
            let local: Vec<String> = local.unwrap_or_default().into_iter().collect();
            self.verify_committed_inputs(&local, &committed).await?;
        }
        if let Err(e) = self.reuse_early_build_outputs(build, updater).await {
            warn!(build_id = %build.build_id, error = format!("{e:#}"), "Workers can't compare the inputs of a completed early build with the committed inputs. They build the output again.");
        }
        if build.kind == BuildSpecKind::Build {
            self.store
                .delete_early_build_outputs(&output_paths(build))
                .await?;
        }
        // The server can only accept Building -> Failed. So the worker must report Building
        // before every operation that can fail. A JobFailed report before that can leave the
        // build in Queued forever.
        updater.report_building(build.build_id.clone()).await?;
        Ok(None)
    }

    pub(super) async fn reuse_early_build_outputs(
        &self,
        build: &BuildSpec,
        updater: &JobUpdater,
    ) -> Result<()> {
        let untrusted_outputs = &self.store.untrusted_outputs;
        let mut outputs = output_paths(build);
        outputs.retain(|path| untrusted_outputs.is_from_stopped_build(path));
        if outputs.is_empty() {
            return Ok(());
        }
        self.store.delete_unbuilt_early_build_records().await?;
        outputs.retain(|path| untrusted_outputs.is_from_stopped_build(path));
        let mut inputs = BTreeSet::new();
        for path in &outputs {
            inputs.extend(untrusted_outputs.uncommitted_input_hashes(path)?);
        }
        if inputs.is_empty() {
            untrusted_outputs.remove_store_paths(&outputs);
            return Ok(());
        }
        let committed: BTreeSet<(String, String)> = updater
            .query_cache(
                inputs.iter().map(|(path, _)| path.clone()).collect(),
                QueryMode::Pull,
            )
            .await?
            .into_iter()
            .filter(|entry| entry.cached)
            .filter_map(|entry| {
                let nar_hash = normalize_nar_hash(&entry.nar_hash?);
                Some((nix_store_path(&entry.path), nar_hash))
            })
            .collect();
        if inputs.is_subset(&committed) {
            untrusted_outputs.remove_store_paths(&outputs);
        }
        Ok(())
    }

    async fn try_reserve_outputs(
        &self,
        build: &BuildSpec,
        gc_handles: &mut Vec<GcRootHandle>,
    ) -> Result<Option<ReservedOutputs>> {
        let use_compile_cache = build.compile_cache.is_some() && self.rust_output_folder.is_some();
        if build.kind != BuildSpecKind::Build || use_compile_cache {
            return Ok(None);
        }
        let parsed = ParsedDerivation::load(build).await?;
        let Some(outputs) = early_build_output_paths(&parsed.drv) else {
            return Ok(None);
        };
        let present = self.store.query_valid_paths_with_early_builds(&outputs);
        if !present.await?.is_empty() {
            return Ok(None);
        }
        gc_handles.push(self.gcroots.add(&build.drv_path).await);
        let claim = self.store.untrusted_outputs.claim(&outputs).await?;
        let mut reserved = ReservedOutputs {
            sandbox_preparation: self.store.prepare_sandbox_and_hold(
                build.drv_path.clone(),
                build::job_nix_client_options(build, self.host),
            ),
            claim,
            gc_handles: Vec::new(),
        };
        for path in &outputs {
            reserved.gc_handles.push(self.gcroots.add(path).await);
        }
        Ok(Some(reserved))
    }

    async fn check_and_record_uncommitted_inputs(
        &self,
        store_paths: &[String],
        claim: &EarlyBuildOutputClaim,
    ) -> Result<Vec<WorkerBuildInput>> {
        let used = try_join_all(store_paths.iter().map(async |path| {
            let nar_hash = self.store.nar_hash(path).await?;
            anyhow::Ok(WorkerBuildInput {
                store_path: path.clone(),
                nar_hash: normalize_nar_hash(&nar_hash),
            })
        }));
        let (valid, used) =
            tokio::try_join!(self.store.query_valid_early_build_inputs(store_paths), used)?;
        ensure!(valid.len() == store_paths.len());
        let nar_hashes = used
            .iter()
            .map(|input| (nix_store_path(&input.store_path), input.nar_hash.clone()))
            .collect();
        claim.save_input_nar_hashes(nar_hashes).await?;
        Ok(used)
    }

    async fn build_and_wait_for_inputs_committed(
        &self,
        build: &BuildSpec,
        updater: &JobUpdater,
        abort: &mut AbortSignal,
        reserved: ReservedOutputs,
        checked_inputs: CheckedEarlyBuildInputs,
        output_upload: &mut OutputUploadState,
    ) -> Result<Option<LocalBuildResult>> {
        let CheckedEarlyBuildInputs {
            used,
            mut committed,
        } = checked_inputs;
        let ReservedOutputs {
            sandbox_preparation,
            claim,
            ..
        } = reserved;
        let uncommitted_input_paths: Vec<String> =
            used.iter().map(|input| input.store_path.clone()).collect();
        let mut build_updater = updater.concurrent();
        let mut build_abort = abort.clone();
        let result = {
            let mut run = Box::pin(async {
                let _build = build_updater.phase(JobPhase::Build);
                let prepared_sandbox = sandbox_preparation
                    .start_build_and_take_connection(MAX_SANDBOX_PREPARATION_WAIT)
                    .await;
                build::build_derivation(
                    &self.store,
                    build,
                    &mut build_updater,
                    &mut build_abort,
                    self.log_limits,
                    self.log_fetch_from_store,
                    self.host,
                    None,
                    prepared_sandbox,
                )
                .await
            });
            let (finished, committed_inputs) = tokio::select! {
                result = &mut run => {
                    match &result {
                        Ok(built) if built.built_now => {
                            self.worker_built_outputs.record(built.output_paths());
                            self.locally_built_unuploaded_derivations
                                .record_built_derivation(&build.drv_path, Some(built.metrics.clone()));
                            updater
                                .report_early_build_output(
                                    built.outputs.clone(),
                                    built.metrics.clone(),
                                    used.clone(),
                                )
                                .await?;
                            output_upload.start_upload(
                                Arc::clone(&self.store),
                                &build.build_id,
                                built.output_paths(),
                                updater,
                                abort,
                            );
                        }
                        Ok(_) => {}
                        Err(_) => updater.report_early_build_failure().await?,
                    }
                    let committed = wait_for_inputs_committed(updater, &mut committed, abort).await?;
                    (Some(result), committed)
                }
                Ok(paths) = &mut committed => (None, paths),
            };
            self.verify_committed_inputs(&uncommitted_input_paths, &committed_inputs)
                .await?;
            updater.report_building(build.build_id.clone()).await?;
            match finished {
                Some(result) => result?,
                None => {
                    updater.report_stage(BuildStage::Build).await?;
                    run.await?
                }
            }
        };
        claim.commit_inputs();
        Ok(result.built_now.then_some(result))
    }

    async fn verify_committed_inputs(
        &self,
        used_inputs: &[String],
        committed: &[CachedPath],
    ) -> Result<(), ReturnJobError> {
        self.store
            .untrusted_outputs
            .wait_for_unused_early_build_store_paths(used_inputs)
            .await?;
        for path in used_inputs {
            let committed_hash = committed
                .iter()
                .find(|entry| nix_store_path(&entry.path) == nix_store_path(path))
                .and_then(|entry| entry.nar_hash.as_deref());
            let same_content = match committed_hash {
                Some(nar_hash) if !self.store.untrusted_outputs.contains(path) => {
                    self.store.has_nar_hash(path, nar_hash).await.ok()
                }
                _ => None,
            };
            if same_content != Some(true) {
                return Err(ReturnJobError::InputContentMismatch(path.clone()));
            }
            if let Some(nar_hash) = committed_hash {
                self.store
                    .untrusted_outputs
                    .remove_committed_input(path, &normalize_nar_hash(nar_hash));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::compiler_cache::RustOutputFolder;
    use crate::executor::compute::tests::store_path_from_process_maps;
    use crate::executor::failure::wire_failure;
    use crate::executor::timeline::JobTimeline;
    use crate::nix::worker_gc_roots::tests::sorted_gc_root_symlink_targets;
    use crate::proto::prefetch::multi_nar_tests::{
        B_OUT, BuildReply, C_OUT, FakeDaemon, PrefetchTestFixture, SMALL, SandboxPrepareReply,
        TEST_STORE_CONNECTION_POOL_SIZE, drv_file, fetch_missing_paths,
        make_nar_with_cache_metadata, start_fake_daemon_and_updater,
        start_fake_daemon_with_features, store_path,
    };
    use futures::FutureExt as _;
    use gradient_util::store_path::strip_store_prefix;
    use gradient_wire::PROTO_VERSIONS;
    use gradient_wire::messages::{BuildFailureKind, DerivationOutput};
    use gradient_wire::types::{CompileCache, ComputeJob, ComputeStep, JobUpdateKind};
    use harmonia_protocol::version::{FEATURE_PREPARE_SANDBOX, FeatureSet};
    use sha2::{Digest as _, Sha256};
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;
    use tokio::sync::Notify;

    const UPDATES_OF_A_BUILD: usize = 4;

    pub(crate) struct EarlyBuildTest {
        pub(crate) fixture: PrefetchTestFixture,
        pub(crate) executor: JobExecutor,
        gcroots: tempfile::TempDir,
    }

    pub(crate) fn target_output() -> String {
        store_path('9', "target")
    }

    pub(crate) fn build_of_target_with_input(input: &str) -> BuildSpec {
        let input_drv = drv_file("input", input, &[], &[]);
        let target = drv_file("target", &target_output(), &[&input_drv.path], &[]);
        BuildSpec {
            build_id: "build-1".to_owned(),
            drv_path: target.path,
            drv_bytes: Some(target.drv_bytes),
            missing_drv_files: vec![input_drv],
            outputs: vec![DerivationOutput {
                name: "out".to_owned(),
                path: target_output(),
            }],
            ..BuildSpec::default()
        }
    }

    fn compute_job(build: BuildSpec) -> ComputeJob {
        ComputeJob {
            build,
            requirement: Default::default(),
            steps: vec![ComputeStep::Prefetch, ComputeStep::Build].into(),
        }
    }

    fn early_inputs(path: &str) -> (EarlyBuildInputs, oneshot::Sender<Vec<CachedPath>>) {
        let (sender, committed) = oneshot::channel();
        let early_inputs = EarlyBuildInputs {
            uncommitted_input_paths: vec![path.to_owned()],
            committed,
        };
        (early_inputs, sender)
    }

    fn commit(sender: oneshot::Sender<Vec<CachedPath>>) {
        let entries = [B_OUT, C_OUT].map(committed_path_and_hash);
        sender.send(entries.into()).unwrap();
    }

    fn committed_path_and_hash(path: &str) -> CachedPath {
        CachedPath {
            path: path.to_owned(),
            cached: true,
            nar_hash: make_nar_with_cache_metadata(path, SMALL).0.nar_hash,
            ..CachedPath::default()
        }
    }

    fn assert_early_output_report(updates: &[JobUpdateKind]) {
        let used = WorkerBuildInput {
            store_path: B_OUT.to_owned(),
            nar_hash: normalize_nar_hash(&committed_path_and_hash(B_OUT).nar_hash.unwrap()),
        };
        assert!(
            matches!(
                updates,
                [JobUpdateKind::EarlyBuildOutput { outputs, metrics: Some(_), inputs }]
                    if outputs[0].store_path == target_output() && *inputs == [used]
            ),
            "{updates:?}"
        );
    }

    fn phases(updater: &JobUpdater) -> Vec<(JobPhase, Option<u32>)> {
        updater
            .timeline
            .snapshot()
            .spans
            .iter()
            .map(|span| (span.phase, span.parent))
            .collect()
    }

    impl EarlyBuildTest {
        pub(crate) async fn new() -> Self {
            Self::with_server_protocol(*PROTO_VERSIONS.end()).await
        }

        async fn with_server_protocol(version: u16) -> Self {
            Self::with_protocol_and_daemon_features(version, FeatureSet::new()).await
        }

        async fn with_daemon_that_prepares_sandboxes() -> Self {
            let features = [FEATURE_PREPARE_SANDBOX.to_owned()].into();
            Self::with_protocol_and_daemon_features(*PROTO_VERSIONS.end(), features).await
        }

        async fn with_protocol_and_daemon_features(version: u16, features: FeatureSet) -> Self {
            let nars = [B_OUT, C_OUT].map(|path| make_nar_with_cache_metadata(path, SMALL));
            Self::with_cached_nars(version, features, nars.into()).await
        }

        async fn with_server_protocol_and_cache(
            version: u16,
            nars: Vec<(CachedPath, Vec<u8>)>,
        ) -> Self {
            Self::with_cached_nars(version, FeatureSet::new(), nars).await
        }

        async fn with_cached_nars(
            version: u16,
            features: FeatureSet,
            nars: Vec<(CachedPath, Vec<u8>)>,
        ) -> Self {
            let fixture = start_fake_daemon_with_features(version, nars, features).await;
            let gcroots = tempfile::tempdir().unwrap();
            let executor =
                crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone());
            for path in [B_OUT, C_OUT] {
                let nar_hash = make_nar_with_cache_metadata(path, SMALL).0.nar_hash;
                fixture.set_nar_hash(path, &nar_hash.unwrap());
            }
            let test = Self {
                fixture,
                executor,
                gcroots,
            };
            test.build_input_on_worker().await;
            test.reply_to_target(BuildReply::default());
            test
        }

        async fn build_input_on_worker(&self) {
            let input_drv = drv_file("input", B_OUT, &[], &[]);
            let reply = BuildReply {
                output: B_OUT.to_owned(),
                ..BuildReply::default()
            };
            self.set_reply(&input_drv.path, reply);
            let build = BuildSpec {
                build_id: "build-of-input".to_owned(),
                drv_path: input_drv.path,
                drv_bytes: Some(input_drv.drv_bytes),
                outputs: vec![DerivationOutput {
                    name: "out".to_owned(),
                    path: B_OUT.to_owned(),
                }],
                ..BuildSpec::default()
            };
            self.executor
                .execute_compute_job(
                    compute_job(build),
                    &mut self.updater(),
                    AbortSignal::never(),
                    None,
                )
                .await
                .unwrap();
            self.updates_of_target(0).await;
        }

        fn set_reply(&self, drv_path: &str, reply: BuildReply) {
            self.fixture
                .daemon
                .build_replies
                .lock()
                .insert(drv_path.to_owned(), reply);
        }

        pub(crate) fn reply_to_target(&self, reply: BuildReply) {
            let reply = BuildReply {
                output: target_output(),
                ..reply
            };
            for input in [B_OUT, C_OUT] {
                self.set_reply(&build_of_target_with_input(input).drv_path, reply.clone());
            }
        }

        fn updater(&self) -> JobUpdater {
            JobUpdater {
                timeline: JobTimeline::new(),
                ..self.fixture.updater.concurrent()
            }
        }

        async fn run(
            &self,
            updater: &mut JobUpdater,
            build: BuildSpec,
            early_inputs: Option<EarlyBuildInputs>,
        ) -> Result<()> {
            self.executor
                .execute_compute_job(
                    compute_job(build),
                    updater,
                    AbortSignal::never(),
                    early_inputs,
                )
                .await
        }

        async fn updates_of_target(&self, count: usize) -> Vec<JobUpdateKind> {
            let expected = UPDATES_OF_A_BUILD + count;
            self.fixture
                .server
                .wait_for_message_condition(|server| {
                    server.sent_job_update_kinds().len() >= expected
                })
                .await;
            self.fixture
                .server
                .sent_job_update_kinds()
                .split_off(UPDATES_OF_A_BUILD)
        }

        pub(crate) fn build_requests(&self) -> usize {
            self.fixture.daemon.count("build_paths_with_results") - 1
        }

        pub(crate) async fn wait_for_received_build_requests(&self, count: usize) {
            self.fixture
                .server
                .wait_for_message_condition(|_| self.build_requests() >= count)
                .await;
        }

        pub(crate) fn target_in_daemon(&self) -> bool {
            self.fixture
                .fake_daemon_holds_store_path_as_valid(&target_output())
        }

        pub(crate) async fn wait_for_target_in_daemon(&self, present: bool) {
            self.fixture
                .server
                .wait_for_message_condition(|_| self.target_in_daemon() == present)
                .await;
        }

        pub(crate) async fn store_has_target(&self) -> bool {
            let store = &self.executor.store;
            let target = [target_output()];
            let hash = target[0]["/nix/store/".len()..][..32].to_owned();
            let has_path = store.has_path(&target[0]).await.unwrap();
            assert_eq!(
                store.query_valid_paths(&target).await.unwrap().len(),
                usize::from(has_path)
            );
            assert_eq!(
                store
                    .local_store_valid_path_hashes()
                    .await
                    .unwrap()
                    .contains(&hash),
                has_path
            );
            has_path
        }

        fn restart_worker(&mut self) {
            self.executor = crate::worker::test_executor_with_store(
                self.gcroots.path(),
                self.fixture.store.clone(),
            );
        }

        fn building_reported(&self) -> bool {
            self.fixture.server.sent_job_update_kinds()[UPDATES_OF_A_BUILD..]
                .iter()
                .any(|update| matches!(update, JobUpdateKind::Building { .. }))
        }

        async fn run_after_commit(&self) -> Result<()> {
            let build = build_of_target_with_input(B_OUT);
            self.run(&mut self.updater(), build, None).await
        }

        pub(crate) async fn stop_after_early_build(&self) {
            let (early, _commit) = early_inputs(B_OUT);
            let mut updater = self.updater();
            let built = [target_output()];
            tokio::select! {
                result = self.run(&mut updater, build_of_target_with_input(B_OUT), Some(early)) => {
                    panic!("the job ended before the commit of its inputs: {result:?}")
                }
                () = self.executor.worker_built_outputs.wait_for_all(&built) => {}
            }
        }
    }

    #[tokio::test]
    async fn a_build_runs_before_the_commit_of_its_input_and_reports_only_after_it() {
        let test = EarlyBuildTest::new().await;
        let sent_before = test.fixture.server.sent_message_variant_names();
        let (early, sender) = early_inputs(B_OUT);
        let mut updater = test.updater();
        {
            let mut run =
                Box::pin(test.run(&mut updater, build_of_target_with_input(B_OUT), Some(early)));
            tokio::select! {
                result = &mut run => panic!("the job ended before the commit: {result:?}"),
                () = async {
                    test.wait_for_target_in_daemon(true).await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                } => {}
            }
            assert_early_output_report(&test.updates_of_target(1).await);
            assert_eq!(
                test.fixture.server.sent_message_variant_names().len(),
                sent_before.len() + 1
            );
            assert!(!test.store_has_target().await);

            commit(sender);
            run.await.unwrap();
        }

        let updates = test.updates_of_target(3).await;
        assert!(
            matches!(
                updates.as_slice(),
                [
                    JobUpdateKind::EarlyBuildOutput { .. },
                    JobUpdateKind::Building { .. },
                    JobUpdateKind::BuildOutput { outputs, substituted: false, .. },
                ] if outputs[0].store_path == target_output()
            ),
            "{updates:?}"
        );
        assert!(test.store_has_target().await);
        assert_eq!(test.build_requests(), 1);
        assert_eq!(
            phases(&updater),
            vec![
                (JobPhase::Prefetch, None),
                (JobPhase::NarImport, Some(0)),
                (JobPhase::Build, None),
                (JobPhase::LastInputCommitWait, None),
            ]
        );
    }

    async fn run_early_build(test: &EarlyBuildTest) {
        let (early, sender) = early_inputs(B_OUT);
        commit(sender);
        test.run(
            &mut test.updater(),
            build_of_target_with_input(B_OUT),
            Some(early),
        )
        .await
        .unwrap();
        assert!(test.store_has_target().await);
        assert_eq!(test.build_requests(), 1);
    }

    #[tokio::test]
    async fn a_waiting_build_gets_its_sandbox_before_its_input_is_built() {
        let test = EarlyBuildTest::with_daemon_that_prepares_sandboxes().await;
        let daemon = &test.fixture.daemon;
        let drv_path = build_of_target_with_input(C_OUT).drv_path;
        let (early, sender) = early_inputs(C_OUT);
        let options_sent = daemon.client_options.lock().len();
        let mut updater = test.updater();
        let mut run =
            Box::pin(test.run(&mut updater, build_of_target_with_input(C_OUT), Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before its input was built: {result:?}"),
            () = wait_for_prepared_sandbox(daemon) => {}
        }
        assert_eq!(test.build_requests(), 0);

        test.fixture.mark_store_path_valid(C_OUT);
        test.executor
            .worker_built_outputs
            .record(vec![C_OUT.to_owned()]);
        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            () = test.wait_for_received_build_requests(1) => {}
        }
        assert_eq!(*daemon.builds_in_prepared_sandbox.lock(), [drv_path]);
        assert_eq!(daemon.client_options.lock().len(), options_sent + 1);
        drop((run, sender));
    }

    #[tokio::test]
    async fn a_build_starts_normally_if_the_daemon_prepares_no_sandbox() {
        for reply in [
            SandboxPrepareReply::SandboxLimitReached,
            SandboxPrepareReply::DaemonError,
        ] {
            let test = EarlyBuildTest::with_daemon_that_prepares_sandboxes().await;
            *test.fixture.daemon.prepare_sandbox_reply.lock() = reply;

            run_early_build(&test).await;

            assert_eq!(test.fixture.daemon.count("prepare_sandbox"), 1, "{reply:?}");
            assert_eq!(
                *test.fixture.daemon.builds_in_prepared_sandbox.lock(),
                [""; 0]
            );
        }
    }

    #[tokio::test]
    async fn build_starts_quickly_when_sandbox_request_is_unanswered() {
        let test = EarlyBuildTest::with_daemon_that_prepares_sandboxes().await;
        *test.fixture.daemon.prepare_sandbox_reply.lock() = SandboxPrepareReply::NeverAnswers;
        tokio::time::timeout(Duration::from_secs(2), run_early_build(&test))
            .await
            .unwrap();
        assert!(
            test.fixture
                .daemon
                .builds_in_prepared_sandbox
                .lock()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_daemon_without_the_feature_gets_no_request_for_a_sandbox() {
        let test = EarlyBuildTest::new().await;

        run_early_build(&test).await;

        assert_eq!(test.fixture.daemon.count("prepare_sandbox"), 0);
    }

    #[tokio::test]
    async fn a_stopped_waiting_build_closes_the_connection_of_its_sandbox() {
        for reply in [
            SandboxPrepareReply::Prepared,
            SandboxPrepareReply::NeverAnswers,
        ] {
            let test = EarlyBuildTest::with_daemon_that_prepares_sandboxes().await;
            let daemon = &test.fixture.daemon;
            *daemon.prepare_sandbox_reply.lock() = reply;
            let (early, _sender) = early_inputs(C_OUT);
            let mut updater = test.updater();
            tokio::select! {
                result = test.run(&mut updater, build_of_target_with_input(C_OUT), Some(early)) => {
                    panic!("the job ended without its input: {result:?}")
                }
                () = async {
                    while daemon.count("prepare_sandbox") == 0 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                } => {}
            }

            wait_for_no_prepared_sandbox(daemon).await;
            *daemon.prepare_sandbox_reply.lock() = SandboxPrepareReply::Prepared;
            let _preparation = start_sandbox_preparation(&test).await;
        }
    }

    async fn wait_for_prepared_sandbox(daemon: &FakeDaemon) {
        while daemon.prepared_sandboxes.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_for_no_prepared_sandbox(daemon: &FakeDaemon) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !daemon.prepared_sandboxes.lock().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the daemon still holds a prepared sandbox");
    }

    async fn start_sandbox_preparation(test: &EarlyBuildTest) -> SandboxPreparation {
        let drv_path = build_of_target_with_input(B_OUT).drv_path;
        let store = &test.executor.store;
        let preparation = store.prepare_sandbox_and_hold(drv_path, Default::default());
        let daemon = &test.fixture.daemon;
        tokio::time::timeout(Duration::from_secs(5), wait_for_prepared_sandbox(daemon))
            .await
            .expect("the daemon prepares a sandbox");
        preparation
    }

    #[tokio::test]
    async fn removes_unused_sandbox_after_build() {
        let test = EarlyBuildTest::with_daemon_that_prepares_sandboxes().await;
        let daemon = &test.fixture.daemon;
        let (early, _sender) = early_inputs(C_OUT);
        let mut updater = test.updater();
        let mut run =
            Box::pin(test.run(&mut updater, build_of_target_with_input(C_OUT), Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before its input was built: {result:?}"),
            () = wait_for_prepared_sandbox(daemon) => {}
        }

        test.fixture.mark_store_path_valid(&target_output());
        test.fixture.mark_store_path_valid(C_OUT);
        test.executor
            .worker_built_outputs
            .record(vec![C_OUT.to_owned()]);

        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            () = wait_for_no_prepared_sandbox(daemon) => {}
        }
        assert_eq!(test.build_requests(), 1);
        assert_eq!(*daemon.builds_in_prepared_sandbox.lock(), [""; 0]);
    }

    #[tokio::test]
    async fn successful_build_keeps_result_when_remove_request_unanswered() {
        let test = EarlyBuildTest::with_daemon_that_prepares_sandboxes().await;
        let daemon = &test.fixture.daemon;
        let (early, sender) = early_inputs(C_OUT);
        let mut updater = test.updater();
        let mut run =
            Box::pin(test.run(&mut updater, build_of_target_with_input(C_OUT), Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before its input was built: {result:?}"),
            () = wait_for_prepared_sandbox(daemon) => {}
        }

        *daemon.prepare_sandbox_reply.lock() = SandboxPrepareReply::NeverAnswers;
        test.fixture.mark_store_path_valid(C_OUT);
        test.executor
            .worker_built_outputs
            .record(vec![C_OUT.to_owned()]);
        commit(sender);

        tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .expect("the job waits for the removal of the sandbox")
            .unwrap();
        assert!(test.store_has_target().await);
        assert_eq!(test.build_requests(), 1);
        assert_eq!(daemon.builds_in_prepared_sandbox.lock().len(), 1);
    }

    #[tokio::test]
    async fn delete_outputs_after_waiting_build_closes_connection() {
        let test = EarlyBuildTest::with_daemon_that_prepares_sandboxes().await;
        test.stop_after_early_build().await;
        test.executor.store.reset_connection_pool().await;
        let preparation = start_sandbox_preparation(&test).await;
        let daemon = &test.fixture.daemon;
        let connection = *daemon.prepared_sandboxes.lock().keys().next().unwrap();
        daemon.protect_path(connection, strip_store_prefix(&target_output()));

        let store = &test.executor.store;
        store
            .delete_early_build_outputs(&[target_output()])
            .await
            .unwrap();

        assert!(!test.target_in_daemon());
        assert_eq!(daemon.count("collect_garbage"), 1);
        let max_wait = Duration::from_secs(5);
        let prepared = preparation.start_build_and_take_connection(max_wait).await;
        assert!(prepared.is_none());
        drop(start_sandbox_preparation(&test).await);
    }

    #[tokio::test]
    async fn call_takes_connection_from_waiting_sandbox() {
        let test = EarlyBuildTest::with_daemon_that_prepares_sandboxes().await;
        let _preparation = start_sandbox_preparation(&test).await;
        let store = &test.executor.store;
        let used = try_join_all((1..TEST_STORE_CONNECTION_POOL_SIZE).map(|_| store.acquire()));
        let _used = used.await.unwrap();
        let daemon = &test.fixture.daemon;
        assert_eq!(
            daemon.open_connection_count(),
            TEST_STORE_CONNECTION_POOL_SIZE
        );

        tokio::time::timeout(Duration::from_secs(5), store.acquire())
            .await
            .expect("the waiting build keeps its connection")
            .unwrap();

        wait_for_no_prepared_sandbox(daemon).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while daemon.open_connection_count() > TEST_STORE_CONNECTION_POOL_SIZE {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the store has more connections than its pool allows");
    }

    #[tokio::test]
    async fn a_closed_connection_leaves_the_build_without_a_prepared_sandbox() {
        let test = EarlyBuildTest::with_daemon_that_prepares_sandboxes().await;
        let prepared = start_sandbox_preparation(&test)
            .await
            .start_build_and_take_connection(Duration::from_secs(5))
            .await
            .unwrap();

        test.fixture.daemon.close_connections.notify_waiters();

        assert!(prepared.take_daemon_connection().await.is_none());
        run_early_build(&test).await;
    }

    #[tokio::test]
    async fn the_number_of_prepared_sandboxes_is_limited_and_free_again_after_use() {
        let test = EarlyBuildTest::with_daemon_that_prepares_sandboxes().await;
        let first = start_sandbox_preparation(&test).await;
        let store = &test.executor.store;
        let max_wait = Duration::from_secs(5);

        let over_limit = store
            .prepare_sandbox_and_hold(
                build_of_target_with_input(C_OUT).drv_path,
                Default::default(),
            )
            .start_build_and_take_connection(max_wait)
            .await;
        assert!(over_limit.is_none());
        assert_eq!(test.fixture.daemon.count("prepare_sandbox"), 1);

        drop(first);
        wait_for_no_prepared_sandbox(&test.fixture.daemon).await;
        let second = start_sandbox_preparation(&test).await;
        assert!(
            second
                .start_build_and_take_connection(max_wait)
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn the_cache_is_asked_for_the_outputs_before_the_commit() {
        let test = EarlyBuildTest::new().await;
        let (early, _commit) = early_inputs(B_OUT);
        let mut job = compute_job(build_of_target_with_input(B_OUT));
        job.steps = ComputeStep::BUILD_JOB.into();
        let mut updater = test.updater();
        tokio::select! {
            result = test.executor.execute_compute_job(
                job,
                &mut updater,
                AbortSignal::never(),
                Some(early),
            ) => panic!("the job ended before the commit: {result:?}"),
            () = test.fixture.server.wait_for_message_condition(|server| {
                server.cache_query_paths().contains(&target_output())
            }) => {}
        }
    }

    struct RunningUploadJob {
        test: EarlyBuildTest,
        commit: oneshot::Sender<Vec<CachedPath>>,
        job: tokio::task::JoinHandle<Result<()>>,
        timeline: Arc<JobTimeline>,
    }

    impl RunningUploadJob {
        #[expect(clippy::disallowed_methods, reason = "the test awaits the job by hand")]
        async fn start(protocol: u16) -> Self {
            let test = EarlyBuildTest::with_server_protocol(protocol).await;
            let output = store_path_from_process_maps("/libc.so");
            let nar_hash = make_nar_with_cache_metadata(&output, SMALL).0.nar_hash;
            test.fixture.set_nar_hash(&output, &nar_hash.unwrap());
            let input_drv = drv_file("input", B_OUT, &[], &[]);
            let target = drv_file("target", &output, &[&input_drv.path], &[]);
            test.set_reply(
                &target.path,
                BuildReply {
                    output: output.clone(),
                    ..BuildReply::default()
                },
            );
            let mut build = build_of_target_with_input(B_OUT);
            build.drv_path = target.path;
            build.drv_bytes = Some(target.drv_bytes);
            build.outputs[0].path = output;
            let mut job = compute_job(build);
            job.steps = ComputeStep::BUILD_JOB.into();
            let (early, commit) = early_inputs(B_OUT);
            let mut updater = test.updater();
            let timeline = Arc::clone(&updater.timeline);
            let executor = test.executor.clone();
            let job = tokio::spawn(async move {
                let abort = AbortSignal::never();
                executor
                    .execute_compute_job(job, &mut updater, abort, Some(early))
                    .await
            });
            test.wait_for_received_build_requests(1).await;
            Self {
                test,
                commit,
                job,
                timeline,
            }
        }

        async fn wait_for_uploads(&self, count: usize) {
            let server = &self.test.fixture.server;
            server
                .wait_for_message_condition(|server| server.count("UploadFinished") >= count)
                .await;
        }

        fn updates(&self) -> Vec<&'static str> {
            let sent = self.test.fixture.server.sent_job_update_kinds();
            let updates = sent[UPDATES_OF_A_BUILD..].iter();
            updates.map(JobUpdateKind::variant_name).collect()
        }
    }

    #[tokio::test]
    async fn the_output_is_uploaded_before_the_commit_and_the_job_ends_after_the_output_report() {
        let running = RunningUploadJob::start(*PROTO_VERSIONS.end()).await;
        running.wait_for_uploads(1).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(running.updates(), ["EarlyBuildOutput"]);
        assert_eq!(running.test.fixture.server.count("BuildProgress"), 0);

        let server = Arc::clone(&running.test.fixture.server);
        let timeline = Arc::clone(&running.timeline);
        commit(running.commit);
        running.job.await.unwrap().unwrap();

        assert_eq!(server.count("UploadRequest"), 1);
        let updates = server.sent_job_update_kinds().split_off(UPDATES_OF_A_BUILD);
        assert!(
            matches!(
                updates.as_slice(),
                [
                    JobUpdateKind::EarlyBuildOutput { .. },
                    JobUpdateKind::Building { .. },
                    JobUpdateKind::BuildOutput { .. },
                    JobUpdateKind::Stage(BuildStage::Upload),
                ]
            ),
            "{updates:?}"
        );
        for span in timeline.snapshot().spans {
            let waits_for_store = span.phase == JobPhase::NarStoreWait;
            assert!(
                !waits_for_store || span.end_ms - span.start_ms < 400,
                "{span:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_early_upload_ends_without_an_output_report_if_the_committed_input_differs() {
        let running = RunningUploadJob::start(*PROTO_VERSIONS.end()).await;
        running.wait_for_uploads(1).await;
        let server = Arc::clone(&running.test.fixture.server);
        let differing = make_nar_with_cache_metadata(B_OUT, SMALL + 1).0;
        running.commit.send(vec![differing]).unwrap();

        let error = running.job.await.unwrap().unwrap_err();
        assert!(
            ReturnJobError::find_error_in_chain(&error).is_some(),
            "{error:#}"
        );
        assert_eq!(server.count("UploadRequest"), 1);
        let updates = server.sent_job_update_kinds().split_off(UPDATES_OF_A_BUILD);
        assert!(
            matches!(updates.as_slice(), [JobUpdateKind::EarlyBuildOutput { .. }]),
            "{updates:?}"
        );
    }

    #[tokio::test]
    async fn an_output_is_uploaded_again_after_its_report_if_the_session_was_lost_before() {
        let running = RunningUploadJob::start(*PROTO_VERSIONS.end()).await;
        running.wait_for_uploads(1).await;
        running.test.fixture.reconnect_to_server().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let server = Arc::clone(&running.test.fixture.server);
        assert_eq!(server.count("UploadRequest"), 1);

        commit(running.commit);
        running.job.await.unwrap().unwrap();
        assert_eq!(server.count("UploadRequest"), 2);
    }

    #[tokio::test]
    async fn a_server_with_protocol_79_gets_no_upload_before_the_commit() {
        let running = RunningUploadJob::start(79).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let server = Arc::clone(&running.test.fixture.server);
        assert_eq!(server.count("UploadRequest"), 0);

        commit(running.commit);
        running.job.await.unwrap().unwrap();
        assert_eq!(server.count("UploadRequest"), 1);
    }

    #[tokio::test]
    async fn a_server_with_protocol_79_gets_no_report_before_the_commit() {
        let test = EarlyBuildTest::with_server_protocol(79).await;
        let (early, sender) = early_inputs(B_OUT);
        let mut updater = test.updater();
        let mut run =
            Box::pin(test.run(&mut updater, build_of_target_with_input(B_OUT), Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            () = async {
                test.wait_for_target_in_daemon(true).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            } => {}
        }

        commit(sender);
        run.await.unwrap();

        let updates = test.updates_of_target(2).await;
        assert!(
            matches!(
                updates.as_slice(),
                [
                    JobUpdateKind::Building { .. },
                    JobUpdateKind::BuildOutput { .. },
                ]
            ),
            "{updates:?}"
        );
    }

    #[tokio::test]
    async fn a_build_waits_for_an_input_that_this_worker_did_not_build() {
        let test = EarlyBuildTest::new().await;
        test.fixture.mark_store_path_valid(C_OUT);
        let (early, sender) = early_inputs(C_OUT);
        let mut updater = test.updater();
        let mut run =
            Box::pin(test.run(&mut updater, build_of_target_with_input(C_OUT), Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            () = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
        assert_eq!(test.build_requests(), 0);

        commit(sender);
        run.await.unwrap();
        assert_eq!(test.build_requests(), 1);
        assert!(test.store_has_target().await);
    }

    #[tokio::test]
    async fn worker_builds_output_when_input_is_unbuilt_and_server_has_older_copy() {
        let test = EarlyBuildTest::new().await;
        let unbuilt_input = store_path('7', "unbuilt");
        let (early, _commit) = early_inputs(&unbuilt_input);
        let mut updater = test.updater();
        tokio::select! {
            result = test.run(&mut updater, build_of_target_with_input(&unbuilt_input), Some(early)) => {
                panic!("the job ended before the commit of its input: {result:?}")
            }
            () = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
        assert!(!test.fixture.fake_daemon_holds_store_path_as_valid(C_OUT));
        assert_eq!(test.build_requests(), 0);

        let input_of_unbuilt_input = drv_file("indirect", C_OUT, &[], &[]);
        test.set_reply(
            &input_of_unbuilt_input.path,
            BuildReply {
                output: C_OUT.to_owned(),
                ..BuildReply::default()
            },
        );
        let build = BuildSpec {
            build_id: "build-of-indirect-input".to_owned(),
            drv_path: input_of_unbuilt_input.path,
            drv_bytes: Some(input_of_unbuilt_input.drv_bytes),
            outputs: vec![DerivationOutput {
                name: "out".to_owned(),
                path: C_OUT.to_owned(),
            }],
            ..BuildSpec::default()
        };
        let (early, _commit) = early_inputs(B_OUT);
        let mut updater = test.updater();
        tokio::select! {
            result = test.run(&mut updater, build, Some(early)) => {
                panic!("the job ended before the commit of its input: {result:?}")
            }
            () = test.wait_for_received_build_requests(1) => {}
        }
    }

    #[tokio::test]
    async fn gc_root_of_uncommitted_input_exists_during_wait() {
        let test = EarlyBuildTest::new().await;
        test.fixture.mark_store_path_valid(C_OUT);
        let (early, sender) = early_inputs(C_OUT);
        let mut updater = test.updater();
        let mut run =
            Box::pin(test.run(&mut updater, build_of_target_with_input(C_OUT), Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            () = async {
                test.fixture.server.wait_for_message_condition(|_| {
                    sorted_gc_root_symlink_targets(test.gcroots.path()).contains(&C_OUT.into())
                }).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            } => {}
        }
        assert_eq!(test.build_requests(), 0);

        let built_outputs = &test.executor.worker_built_outputs;
        built_outputs.record(vec![C_OUT.to_owned()]);
        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            () = test.wait_for_target_in_daemon(true) => {}
        }
        commit(sender);
    }

    #[tokio::test]
    async fn committed_input_is_checked_after_the_job_that_built_it_has_its_own_inputs() {
        let test = EarlyBuildTest::new().await;
        let outputs = &test.executor.store.untrusted_outputs;
        let used = [B_OUT.to_owned()];
        let input_build = outputs.claim(&used).await.unwrap();
        input_build
            .save_input_nar_hashes(BTreeMap::new())
            .await
            .unwrap();
        let committed = [make_nar_with_cache_metadata(B_OUT, SMALL).0];
        let mut check = Box::pin(test.executor.verify_committed_inputs(&used, &committed));
        assert!(check.as_mut().now_or_never().is_none());

        input_build.commit_inputs();

        check.await.unwrap();
    }

    #[tokio::test]
    async fn steps_committed_together_end_well_in_any_order_of_their_messages() {
        let test = EarlyBuildTest::new().await;
        let target = build_of_target_with_input(B_OUT);
        let last_output = store_path('8', "last");
        let last_drv = drv_file("last", &last_output, &[&target.drv_path], &[]);
        let target_drv = drv_file(
            "target",
            &target_output(),
            &[&target.missing_drv_files[0].path],
            &[],
        );
        let target_entry = committed_path_and_hash(&target_output());
        test.fixture
            .set_nar_hash(&target_output(), target_entry.nar_hash.as_deref().unwrap());
        let reply = BuildReply {
            output: last_output.clone(),
            ..BuildReply::default()
        };
        test.set_reply(&last_drv.path, reply);
        let last = BuildSpec {
            build_id: "build-2".to_owned(),
            drv_path: last_drv.path,
            drv_bytes: Some(last_drv.drv_bytes),
            missing_drv_files: vec![target_drv],
            outputs: vec![DerivationOutput {
                name: "out".to_owned(),
                path: last_output.clone(),
            }],
            ..BuildSpec::default()
        };
        let (target_inputs, commit_target) = early_inputs(B_OUT);
        let (last_inputs, commit_last) = early_inputs(&target_output());
        let (mut target_updater, mut last_updater) = (test.updater(), test.updater());
        let run_target = test.run(&mut target_updater, target, Some(target_inputs));
        let mut run_last = Box::pin(test.run(&mut last_updater, last, Some(last_inputs)));
        let commit_in_reverse_order = async {
            let built = [last_output];
            test.executor
                .worker_built_outputs
                .wait_for_all(&built)
                .await;
            commit_last.send(vec![target_entry]).unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            commit(commit_target);
        };

        let (target, last, ()) = tokio::join!(run_target, &mut run_last, commit_in_reverse_order);

        target.unwrap();
        last.unwrap();
        assert_eq!(test.build_requests(), 2);
    }

    #[tokio::test]
    async fn stopped_build_outputs_reused_when_inputs_committed_elsewhere() {
        let test = EarlyBuildTest::new().await;
        test.stop_after_early_build().await;
        let input = make_nar_with_cache_metadata(B_OUT, SMALL).0;
        test.executor
            .verify_committed_inputs(&[B_OUT.to_owned()], &[input])
            .await
            .unwrap();

        test.run_after_commit().await.unwrap();

        assert!(test.store_has_target().await);
        assert_eq!(test.build_requests(), 1);
    }

    #[tokio::test]
    async fn a_build_with_the_compile_cache_starts_only_after_the_commit() {
        let mut test = EarlyBuildTest::new().await;
        let folder = test.gcroots.path().join("compile-cache");
        test.executor.rust_output_folder = Some(RustOutputFolder::open(folder, 0).unwrap());
        let (early, sender) = early_inputs(B_OUT);
        let mut updater = test.updater();
        let build = BuildSpec {
            compile_cache: Some(CompileCache::default()),
            ..build_of_target_with_input(B_OUT)
        };
        let mut run = Box::pin(test.run(&mut updater, build, Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            () = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
        assert_eq!(test.build_requests(), 0);

        commit(sender);
        run.await.unwrap();
        assert_eq!(test.build_requests(), 1);
        assert!(test.store_has_target().await);
    }

    #[tokio::test]
    async fn an_input_missing_after_the_commit_is_downloaded_with_its_references() {
        let library = store_path('8', "library");
        let mut input = make_nar_with_cache_metadata(C_OUT, SMALL);
        input.0.references = Some(vec![library.clone()]);
        let nars = vec![
            make_nar_with_cache_metadata(B_OUT, SMALL),
            input,
            make_nar_with_cache_metadata(&library, SMALL),
        ];
        let test =
            EarlyBuildTest::with_server_protocol_and_cache(*PROTO_VERSIONS.end(), nars).await;
        let (early, sender) = early_inputs(C_OUT);
        sender.send(vec![committed_path_and_hash(C_OUT)]).unwrap();

        test.run(
            &mut test.updater(),
            build_of_target_with_input(C_OUT),
            Some(early),
        )
        .await
        .unwrap();

        assert_eq!(test.build_requests(), 1);
        for path in [C_OUT, &library] {
            let downloaded = test.fixture.fake_daemon_holds_store_path_as_valid(path);
            assert!(downloaded, "{path}");
        }
    }

    #[tokio::test]
    async fn a_build_waits_for_an_input_that_is_gone_from_the_local_store() {
        let test = EarlyBuildTest::new().await;
        test.executor
            .worker_built_outputs
            .record(vec![C_OUT.to_owned()]);
        let (early, sender) = early_inputs(C_OUT);
        let mut updater = test.updater();
        let mut run =
            Box::pin(test.run(&mut updater, build_of_target_with_input(C_OUT), Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            () = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
        assert_eq!(test.build_requests(), 0);

        sender.send(vec![committed_path_and_hash(C_OUT)]).unwrap();
        run.await.unwrap();
        assert_eq!(test.build_requests(), 1);
    }

    #[tokio::test]
    async fn a_build_still_running_at_the_commit_records_no_commit_wait() {
        let test = EarlyBuildTest::new().await;
        let end = Arc::new(Notify::new());
        test.reply_to_target(BuildReply {
            end: Some(Arc::clone(&end)),
            ..BuildReply::default()
        });
        let (early, sender) = early_inputs(B_OUT);
        let mut updater = test.updater();
        {
            let mut run =
                Box::pin(test.run(&mut updater, build_of_target_with_input(B_OUT), Some(early)));
            tokio::select! {
                result = &mut run => panic!("the job ended before the commit: {result:?}"),
                () = test.wait_for_received_build_requests(1) => {}
            }
            commit(sender);
            tokio::select! {
                result = &mut run => panic!("the job ended before its build: {result:?}"),
                updates = test.updates_of_target(2) => assert_eq!(
                    updates,
                    vec![
                        JobUpdateKind::Building { build_id: "build-1".to_owned() },
                        JobUpdateKind::Stage(BuildStage::Build),
                    ]
                ),
            }
            end.notify_one();
            run.await.unwrap();
        }
        assert_eq!(test.updates_of_target(3).await.len(), 3);
        assert!(
            !phases(&updater)
                .iter()
                .any(|(phase, _)| *phase == JobPhase::LastInputCommitWait)
        );
    }

    async fn failure_after_commit(
        test: &EarlyBuildTest,
        build: BuildSpec,
        ends_before_commit: Duration,
    ) -> anyhow::Error {
        let (early, sender) = early_inputs(B_OUT);
        let mut updater = test.updater();
        let mut run = Box::pin(test.run(&mut updater, build, Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            () = async {
                test.wait_for_received_build_requests(1).await;
                tokio::time::sleep(ends_before_commit).await;
            } => {}
        }
        assert_eq!(
            test.updates_of_target(1).await,
            vec![JobUpdateKind::EarlyBuildFailed]
        );
        commit(sender);
        run.await.unwrap_err()
    }

    async fn assert_building_reported(test: &EarlyBuildTest) {
        assert_eq!(
            test.updates_of_target(2).await,
            vec![
                JobUpdateKind::EarlyBuildFailed,
                JobUpdateKind::Building {
                    build_id: "build-1".to_owned()
                }
            ]
        );
    }

    #[tokio::test]
    async fn a_build_on_a_local_input_that_differs_from_the_committed_one_is_discarded() {
        let test = EarlyBuildTest::new().await;
        let (early, sender) = early_inputs(B_OUT);
        let mut committed = make_nar_with_cache_metadata(B_OUT, SMALL).0;
        committed.nar_hash = make_nar_with_cache_metadata(B_OUT, SMALL + 1).0.nar_hash;
        let mut updater = test.updater();
        let mut run =
            Box::pin(test.run(&mut updater, build_of_target_with_input(B_OUT), Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            updates = test.updates_of_target(1) => {
                assert_early_output_report(&updates);
            }
        }
        sender.send(vec![committed]).unwrap();

        let error = run.await.unwrap_err();
        assert!(
            matches!(
                ReturnJobError::find_error_in_chain(&error),
                Some(ReturnJobError::InputContentMismatch(_))
            ),
            "{error:#}"
        );
        assert_eq!(test.updates_of_target(1).await.len(), 1);
        assert!(!test.store_has_target().await);
        assert!(test.executor.store.has_path(B_OUT).await.unwrap());
    }

    async fn worker_with_other_confirmed_input_copy_and_referrer() -> EarlyBuildTest {
        let test = EarlyBuildTest::new().await;
        let other = make_nar_with_cache_metadata(B_OUT, SMALL + 1).0.nar_hash;
        test.fixture.set_nar_hash(B_OUT, &other.unwrap());
        add_referrer(&test, B_OUT, false).await;
        test
    }

    #[tokio::test]
    async fn a_build_after_the_commit_uses_a_differing_confirmed_copy_of_its_input() {
        let test = worker_with_other_confirmed_input_copy_and_referrer().await;

        test.run_after_commit().await.unwrap();

        assert_eq!(test.build_requests(), 1);
    }

    #[tokio::test]
    async fn a_job_returned_for_a_differing_confirmed_input_builds_at_the_next_attempt() {
        let test = worker_with_other_confirmed_input_copy_and_referrer().await;
        let (early, sender) = early_inputs(B_OUT);
        commit(sender);
        let build = build_of_target_with_input(B_OUT);
        let error = test
            .run(&mut test.updater(), build, Some(early))
            .await
            .unwrap_err();
        assert!(
            matches!(
                ReturnJobError::find_error_in_chain(&error),
                Some(ReturnJobError::InputContentMismatch(_))
            ),
            "{error:#}"
        );

        test.run_after_commit().await.unwrap();

        assert!(test.store_has_target().await);
        assert!(test.executor.store.has_path(B_OUT).await.unwrap());
    }

    #[tokio::test]
    async fn a_build_failing_before_the_commit_fails_the_job_after_it() {
        let test = EarlyBuildTest::new().await;
        test.reply_to_target(BuildReply {
            error: Some("builder failed with exit code 1"),
            ..BuildReply::default()
        });

        let error = failure_after_commit(
            &test,
            build_of_target_with_input(B_OUT),
            Duration::from_millis(50),
        )
        .await;

        assert_building_reported(&test).await;
        assert_eq!(
            wire_failure(&error).0,
            BuildFailureKind::Permanent,
            "{error:#}"
        );
        assert!(!test.store_has_target().await);
    }

    #[tokio::test]
    async fn a_build_timing_out_before_the_commit_fails_the_job_after_it() {
        let test = EarlyBuildTest::new().await;
        test.reply_to_target(BuildReply {
            end: Some(Arc::new(Notify::new())),
            ..BuildReply::default()
        });
        let build = BuildSpec {
            timeout_secs: Some(1),
            ..build_of_target_with_input(B_OUT)
        };

        let error = failure_after_commit(&test, build, Duration::from_millis(1200)).await;

        assert_building_reported(&test).await;
        assert_eq!(
            wire_failure(&error).0,
            BuildFailureKind::Timeout,
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn outputs_of_a_stopped_job_are_reused_after_the_commit_of_equal_inputs() {
        let test = EarlyBuildTest::new().await;
        test.stop_after_early_build().await;
        assert!(test.target_in_daemon());
        assert!(!test.store_has_target().await);

        test.run_after_commit().await.unwrap();

        assert!(test.store_has_target().await);
        assert_eq!(test.build_requests(), 1);
        assert_eq!(test.fixture.daemon.count("collect_garbage"), 0);
        let updates = test.updates_of_target(0).await;
        assert!(
            updates.iter().any(|update| matches!(
                update,
                JobUpdateKind::BuildOutput {
                    substituted: false,
                    metrics: Some(_),
                    ..
                }
            )),
            "{updates:?}"
        );
    }

    #[tokio::test]
    async fn outputs_of_a_stopped_job_are_built_again_if_the_committed_input_differs() {
        let test = EarlyBuildTest::new().await;
        let other = make_nar_with_cache_metadata(B_OUT, SMALL + 1).0.nar_hash;
        test.fixture.set_nar_hash(B_OUT, &other.unwrap());
        test.stop_after_early_build().await;

        test.run_after_commit().await.unwrap();

        assert_eq!(test.build_requests(), 2);
        assert!(test.fixture.daemon.count("collect_garbage") >= 1);
        assert!(test.store_has_target().await);
    }

    #[tokio::test]
    async fn outputs_are_built_again_if_an_input_of_their_uncommitted_input_differs() {
        let test = EarlyBuildTest::new().await;
        let untrusted_outputs = &test.executor.store.untrusted_outputs;
        let input = untrusted_outputs.claim(&[B_OUT.to_owned()]).await.unwrap();
        let other = make_nar_with_cache_metadata(C_OUT, SMALL + 1).0.nar_hash;
        let hashes = BTreeMap::from([(C_OUT.to_owned(), normalize_nar_hash(&other.unwrap()))]);
        input.save_input_nar_hashes(hashes).await.unwrap();
        test.stop_after_early_build().await;
        input.commit_inputs();

        test.run_after_commit().await.unwrap();

        assert_eq!(test.build_requests(), 2);
        assert!(test.store_has_target().await);
    }

    #[tokio::test]
    async fn an_input_committed_by_another_worker_is_not_used_before_its_own_inputs_are_checked() {
        let test = EarlyBuildTest::new().await;
        let untrusted_outputs = &test.executor.store.untrusted_outputs;
        let input = untrusted_outputs.claim(&[B_OUT.to_owned()]).await.unwrap();
        input.save_input_nar_hashes(BTreeMap::new()).await.unwrap();
        let (early, sender) = early_inputs(B_OUT);
        let mut updater = test.updater();
        let mut run =
            Box::pin(test.run(&mut updater, build_of_target_with_input(B_OUT), Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            () = test.wait_for_target_in_daemon(true) => {}
        }
        commit(sender);

        let error = run.await.unwrap_err();
        assert!(
            matches!(
                ReturnJobError::find_error_in_chain(&error),
                Some(ReturnJobError::StorePathStillHeld(path)) if path == B_OUT
            ),
            "{error:#}"
        );
        assert!(!test.store_has_target().await);
    }

    #[tokio::test]
    async fn an_early_build_that_never_started_leaves_nothing_to_compare() {
        let test = EarlyBuildTest::new().await;
        let untrusted_outputs = &test.executor.store.untrusted_outputs;
        drop(untrusted_outputs.claim(&[target_output()]).await.unwrap());

        test.executor
            .reuse_early_build_outputs(&build_of_target_with_input(B_OUT), &test.updater())
            .await
            .unwrap();

        assert!(!untrusted_outputs.contains(&target_output()));
    }

    #[tokio::test]
    async fn outputs_that_cannot_be_deleted_are_never_reused() {
        let test = EarlyBuildTest::new().await;
        let other = make_nar_with_cache_metadata(B_OUT, SMALL + 1).0.nar_hash;
        test.fixture.set_nar_hash(B_OUT, &other.unwrap());
        test.stop_after_early_build().await;
        let refuse_delete = &test.fixture.daemon.refuse_delete;
        refuse_delete.store(true, Ordering::Relaxed);

        let error = test.run_after_commit().await.unwrap_err();
        assert_delete_failed(&error);
        assert_eq!(test.build_requests(), 1);
        assert!(!test.store_has_target().await);
        assert!(!test.building_reported());

        refuse_delete.store(false, Ordering::Relaxed);
        test.run_after_commit().await.unwrap();
        assert_eq!(test.build_requests(), 2);
        assert!(test.store_has_target().await);
    }

    fn assert_delete_failed(error: &anyhow::Error) {
        assert!(
            matches!(
                ReturnJobError::find_error_in_chain(error),
                Some(ReturnJobError::EarlyOutputDeleteFailed(_))
            ),
            "{error:#}"
        );
    }

    async fn add_referrer(test: &EarlyBuildTest, path: &str, has_uncommitted_inputs: bool) {
        if has_uncommitted_inputs {
            let untrusted_outputs = &test.executor.store.untrusted_outputs;
            drop(untrusted_outputs.claim(&[referrer()]).await.unwrap());
        }
        test.fixture.mark_store_path_valid(&referrer());
        test.fixture.add_path_reference(&referrer(), path);
    }

    fn referrer() -> String {
        store_path('8', "referrer")
    }

    #[tokio::test]
    async fn outputs_are_deleted_together_with_unconfirmed_paths_that_refer_to_them() {
        let test = EarlyBuildTest::new().await;
        let other = make_nar_with_cache_metadata(B_OUT, SMALL + 1).0.nar_hash;
        test.fixture.set_nar_hash(B_OUT, &other.unwrap());
        test.stop_after_early_build().await;
        add_referrer(&test, &target_output(), true).await;

        test.run_after_commit().await.unwrap();

        assert_eq!(test.build_requests(), 2);
        assert!(test.store_has_target().await);
        let untrusted_outputs = &test.executor.store.untrusted_outputs;
        assert!(!untrusted_outputs.contains(&referrer()));
        assert!(
            !test
                .fixture
                .fake_daemon_holds_store_path_as_valid(&referrer())
        );
    }

    #[tokio::test]
    async fn a_confirmed_path_that_refers_to_the_outputs_is_never_deleted() {
        let test = EarlyBuildTest::new().await;
        let other = make_nar_with_cache_metadata(B_OUT, SMALL + 1).0.nar_hash;
        test.fixture.set_nar_hash(B_OUT, &other.unwrap());
        test.stop_after_early_build().await;
        add_referrer(&test, &target_output(), false).await;

        let error = test.run_after_commit().await.unwrap_err();

        assert_delete_failed(&error);
        assert_eq!(test.build_requests(), 1);
        assert!(!test.building_reported());
        assert!(!test.store_has_target().await);
        assert!(test.target_in_daemon());
        assert_eq!(test.fixture.daemon.count("collect_garbage"), 0);
        assert!(
            test.fixture
                .fake_daemon_holds_store_path_as_valid(&referrer())
        );
    }

    async fn import_input_over_other_unconfirmed_copy(
        test: &EarlyBuildTest,
        referrer_has_uncommitted_inputs: bool,
    ) -> Result<()> {
        let store = &test.executor.store;
        drop(
            store
                .untrusted_outputs
                .claim(&[C_OUT.to_owned()])
                .await
                .unwrap(),
        );
        let other = make_nar_with_cache_metadata(C_OUT, SMALL + 1).0.nar_hash;
        test.fixture.set_nar_hash(C_OUT, &other.unwrap());
        test.fixture.mark_store_path_valid(C_OUT);
        add_referrer(test, C_OUT, referrer_has_uncommitted_inputs).await;
        let committed = vec![make_nar_with_cache_metadata(C_OUT, SMALL).0];
        fetch_missing_paths(store, committed, &test.updater())
            .await
            .map(drop)
    }

    #[tokio::test]
    async fn a_committed_input_replaces_an_unconfirmed_copy_with_its_referrers() {
        let test = EarlyBuildTest::new().await;

        import_input_over_other_unconfirmed_copy(&test, true)
            .await
            .unwrap();

        assert!(test.executor.store.has_path(C_OUT).await.unwrap());
        assert!(
            !test
                .fixture
                .fake_daemon_holds_store_path_as_valid(&referrer())
        );
    }

    #[tokio::test]
    async fn a_committed_input_that_cannot_replace_the_unconfirmed_copy_returns_the_job() {
        let test = EarlyBuildTest::new().await;

        let error = import_input_over_other_unconfirmed_copy(&test, false)
            .await
            .unwrap_err();

        assert_delete_failed(&error);
        let classified = crate::executor::failure::classify_prefetch_error("build-1", error);
        assert_delete_failed(&classified.into());
        assert!(!test.executor.store.has_path(C_OUT).await.unwrap());
        assert!(
            test.fixture
                .fake_daemon_holds_store_path_as_valid(&referrer())
        );
    }

    async fn import_input_used_by_early_build(
        test: &EarlyBuildTest,
        end_early_build: impl FnOnce(EarlyBuildOutputClaim),
    ) -> Result<()> {
        let store = &test.executor.store;
        let input = [C_OUT.to_owned()];
        let early_build = store.untrusted_outputs.claim(&input).await.unwrap();
        test.fixture.mark_store_path_valid(C_OUT);
        let updater = test.updater();
        let committed = vec![make_nar_with_cache_metadata(C_OUT, SMALL).0];
        let import = fetch_missing_paths(store, committed, &updater);
        let end = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(store.untrusted_outputs.contains(C_OUT));
            end_early_build(early_build);
        };
        tokio::join!(import, end).0.map(drop)
    }

    #[tokio::test]
    async fn an_import_goes_on_after_the_end_of_an_early_build_of_the_same_path() {
        for end in [drop, EarlyBuildOutputClaim::commit_inputs] {
            let test = EarlyBuildTest::new().await;

            import_input_used_by_early_build(&test, end).await.unwrap();

            assert!(test.executor.store.has_path(C_OUT).await.unwrap());
            assert_eq!(test.fixture.daemon.count("collect_garbage"), 0);
        }
    }

    #[tokio::test]
    async fn an_import_returns_the_job_while_an_early_build_uses_the_path_for_long() {
        let test = EarlyBuildTest::new().await;
        let mut still_used = None;

        let error = import_input_used_by_early_build(&test, |claim| still_used = Some(claim))
            .await
            .unwrap_err();

        let classified = crate::executor::failure::classify_prefetch_error("build-1", error);
        assert!(
            matches!(
                ReturnJobError::find_error_in_chain(&classified.into()),
                Some(ReturnJobError::StorePathStillHeld(path)) if path == C_OUT
            ),
            "the job has to go back to the server"
        );
        assert!(!test.executor.store.has_path(C_OUT).await.unwrap());
    }

    #[tokio::test]
    async fn a_build_that_receives_the_output_of_an_early_build_waits_for_its_commit() {
        let test = EarlyBuildTest::new().await;
        let untrusted_outputs = &test.executor.store.untrusted_outputs;
        let early_build = untrusted_outputs.claim(&[target_output()]).await.unwrap();
        test.fixture.mark_store_path_valid(&target_output());
        let build = build_of_target_with_input(B_OUT);
        let (mut updater, mut gc_handles) = (test.updater(), Vec::new());
        let mut abort = AbortSignal::never();
        let run = test
            .executor
            .build_locally(&build, &mut updater, &mut abort, &mut gc_handles);
        let commit = async {
            test.wait_for_received_build_requests(1).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            early_build.commit_inputs();
        };

        let (built, ()) = tokio::join!(run, commit);

        assert_eq!(built.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn normal_build_output_still_held_after_wait_limit_returns_error_not_failed_attempt() {
        let test = EarlyBuildTest::new().await;
        let untrusted_outputs = &test.executor.store.untrusted_outputs;
        let _early_build = untrusted_outputs.claim(&[target_output()]).await.unwrap();
        test.fixture.mark_store_path_valid(&target_output());
        let build = build_of_target_with_input(B_OUT);
        let (mut updater, mut gc_handles) = (test.updater(), Vec::new());
        let mut abort = AbortSignal::never();

        let result = test
            .executor
            .build_locally(&build, &mut updater, &mut abort, &mut gc_handles)
            .await;

        let error = result.map(|outputs| outputs.len()).unwrap_err();
        assert!(
            matches!(
                ReturnJobError::find_error_in_chain(&error),
                Some(ReturnJobError::StorePathStillHeld(path)) if *path == target_output()
            ),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn connections_of_a_replaced_pool_close_as_soon_as_they_are_returned() {
        let test = EarlyBuildTest::new().await;
        test.stop_after_early_build().await;
        let store = &test.executor.store;
        let returned_first = store.acquire().await.unwrap();
        let returned_last = store.acquire().await.unwrap();
        let open_connections = async |count: usize| {
            let reached = test.fixture.server.wait_for_message_condition(|_| {
                test.fixture.daemon.open_connection_count() == count
            });
            tokio::time::timeout(Duration::from_secs(5), reached)
                .await
                .unwrap_or_else(|_| panic!("the daemon never had {count} open connections"));
        };

        store.reset_connection_pool().await;
        open_connections(2).await;

        drop(returned_first);
        open_connections(1).await;

        drop(returned_last);
        open_connections(0).await;
    }

    #[tokio::test]
    async fn an_output_confirmed_before_its_deletion_stays_in_the_store() {
        let test = EarlyBuildTest::new().await;
        test.stop_after_early_build().await;
        let store = &test.executor.store;
        let target = [target_output()];
        test.fixture.daemon.run_at_next_referrer_query({
            let outputs = store.untrusted_outputs.clone();
            let target = target.clone();
            move || outputs.remove_store_paths(&target)
        });

        store.delete_early_build_outputs(&target).await.unwrap();

        assert!(test.store_has_target().await);
        assert_eq!(test.fixture.daemon.count("collect_garbage"), 0);
    }

    #[tokio::test]
    async fn a_restarted_worker_reuses_the_outputs_only_after_the_commit() {
        let mut test = EarlyBuildTest::new().await;
        test.stop_after_early_build().await;
        let unbuilt = [store_path('8', "unbuilt")];
        let untrusted_outputs = &test.executor.store.untrusted_outputs;
        drop(untrusted_outputs.claim(&unbuilt).await.unwrap());

        test.restart_worker();
        let store = &test.executor.store;
        assert!(store.untrusted_outputs.contains(&unbuilt[0]));
        store.delete_unbuilt_early_build_records().await.unwrap();
        assert!(!store.untrusted_outputs.contains(&unbuilt[0]));
        assert!(!test.store_has_target().await);

        let (early, sender) = early_inputs(B_OUT);
        let mut updater = test.updater();
        let mut run =
            Box::pin(test.run(&mut updater, build_of_target_with_input(B_OUT), Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            () = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
        assert!(!test.store_has_target().await);
        commit(sender);
        run.await.unwrap();
        assert!(test.store_has_target().await);
        assert_eq!(test.build_requests(), 1);
        assert_eq!(test.fixture.daemon.count("collect_garbage"), 0);
    }

    #[tokio::test]
    async fn an_output_the_daemon_already_had_is_reused_after_the_commit() {
        let test = EarlyBuildTest::new().await;
        let end = Arc::new(Notify::new());
        test.reply_to_target(BuildReply {
            end: Some(Arc::clone(&end)),
            ..BuildReply::default()
        });
        let (early, sender) = early_inputs(B_OUT);
        let mut updater = test.updater();
        let mut run =
            Box::pin(test.run(&mut updater, build_of_target_with_input(B_OUT), Some(early)));
        tokio::select! {
            result = &mut run => panic!("the job ended before the commit: {result:?}"),
            () = test.wait_for_received_build_requests(1) => {}
        }
        test.fixture.mark_store_path_valid(&target_output());
        test.reply_to_target(BuildReply::default());
        end.notify_one();
        commit(sender);
        run.await.unwrap();

        assert_eq!(test.build_requests(), 1);
        assert!(test.store_has_target().await);
    }

    #[tokio::test]
    async fn a_download_replaces_the_output_of_a_stopped_early_build() {
        let test = EarlyBuildTest::new().await;
        test.stop_after_early_build().await;
        let drv = build_of_target_with_input(B_OUT);
        let claim = test
            .executor
            .store
            .untrusted_outputs
            .claim(std::slice::from_ref(&drv.drv_path))
            .await
            .unwrap();
        let drv_bytes = drv.drv_bytes.unwrap();
        assert!(
            test.executor
                .store
                .write_derivation(&drv.drv_path, &drv_bytes)
                .await
                .is_err()
        );
        drop(claim);
        assert!(!test.executor.store.has_path(&drv.drv_path).await.unwrap());
        let other = make_nar_with_cache_metadata(B_OUT, SMALL).0.nar_hash;
        test.fixture.set_nar_hash(&drv.drv_path, &other.unwrap());

        test.executor
            .store
            .write_derivation(&drv.drv_path, &drv_bytes)
            .await
            .unwrap();

        let store = &test.executor.store;
        assert!(store.has_path(&drv.drv_path).await.unwrap());
        let deletions = test.fixture.daemon.count("collect_garbage");
        assert!(deletions >= 1);

        let nar = gradient_util::nar::single_file_nar(&drv_bytes, false);
        let nar_hash = format!("sha256:{}", hex::encode(Sha256::digest(&nar)));
        test.fixture.set_nar_hash(&drv.drv_path, &nar_hash);
        let drv_paths = std::slice::from_ref(&drv.drv_path);
        drop(store.untrusted_outputs.claim(drv_paths).await.unwrap());
        assert!(!store.has_path(&drv.drv_path).await.unwrap());
        store
            .write_derivation(&drv.drv_path, &drv_bytes)
            .await
            .unwrap();
        assert!(store.has_path(&drv.drv_path).await.unwrap());
        assert_eq!(test.fixture.daemon.count("collect_garbage"), deletions);
    }

    #[test]
    fn only_derivations_with_known_output_paths_and_no_nested_builds_run_early() {
        let parse = |text: &str| gradient_derivation::parse_drv(text.as_bytes()).unwrap();
        let derivation = |outputs: &str, features: &str| {
            parse(&format!(
                r#"Derive([{outputs}],[],[],"x86_64-linux","/bin/sh",[],[("requiredSystemFeatures","{features}")])"#
            ))
        };
        let out = format!(r#"("out","{}","","")"#, target_output());
        let content_addressed = r#"("out","","r:sha256","")"#;

        assert_eq!(
            early_build_output_paths(&derivation(&out, "kvm")),
            Some(vec![target_output()])
        );
        assert_eq!(
            early_build_output_paths(&derivation(&out, "kvm recursive-nix")),
            None
        );
        assert_eq!(
            early_build_output_paths(&derivation(content_addressed, "")),
            None
        );
    }

    #[test]
    fn the_worker_forgets_the_oldest_outputs_it_built() {
        let built = ReadyOutputs::default();
        let path = |number: usize| vec![format!("/nix/store/output-{number}")];
        for number in 0..=MAX_REMEMBERED_OUTPUT_PATHS {
            built.record(path(number));
        }

        let is_remembered = |number| built.wait_for_all(&path(number)).now_or_never().is_some();
        assert!(!is_remembered(0));
        assert!(is_remembered(1));
        assert!(is_remembered(MAX_REMEMBERED_OUTPUT_PATHS));
    }

    #[tokio::test]
    async fn a_waiting_job_prefetches_its_other_inputs_and_builds_after_inputs_committed() {
        let test = EarlyBuildTest::new().await;
        let b = make_nar_with_cache_metadata(B_OUT, SMALL);
        let c = make_nar_with_cache_metadata(C_OUT, SMALL);
        let fixture =
            start_fake_daemon_and_updater(gradient_wire::JOB_LIMITS_SINCE, vec![b.clone(), c])
                .await;
        let executor =
            crate::worker::test_executor_with_store(test.gcroots.path(), fixture.store.clone());
        let waited_for = drv_file("waited-for", B_OUT, &[], &[]);
        let committed_dependency = drv_file("committed", C_OUT, &[], &[]);
        let target = drv_file(
            "target",
            &target_output(),
            &[&waited_for.path, &committed_dependency.path],
            &[],
        );
        let task = BuildSpec {
            build_id: "build-1".to_owned(),
            drv_path: target.path.clone(),
            drv_bytes: Some(target.drv_bytes),
            missing_input_paths: vec![make_nar_with_cache_metadata(C_OUT, SMALL).0],
            missing_drv_files: vec![waited_for, committed_dependency],
            ..BuildSpec::default()
        };
        let (early, sender) = early_inputs(B_OUT);
        let mut abort = AbortSignal::never();
        let mut gc_handles = Vec::new();
        let mut output_upload = OutputUploadState::default();
        let mut run = Box::pin(executor.build_before_or_after_inputs_commit(
            &task,
            &fixture.updater,
            &mut abort,
            Some(early),
            &mut gc_handles,
            &mut output_upload,
        ));

        tokio::select! {
            () = fixture.server.expect_fetched(&[C_OUT]) => {}
            result = &mut run => panic!("the job continued before its inputs were committed: {}", result.is_ok()),
        }
        assert!(!fixture.server.build_started());

        sender.send(vec![b.0]).unwrap();
        run.await.unwrap();

        fixture
            .server
            .wait_for_message_condition(|server| server.build_started())
            .await;
        assert_eq!(fixture.server.cache_query_paths(), Vec::<String>::new());
        assert!(
            phases(&fixture.updater)
                .iter()
                .any(|(phase, _)| *phase == JobPhase::LastInputCommitWait)
        );
    }

    #[tokio::test]
    async fn a_job_without_uncommitted_inputs_records_no_commit_wait() {
        let test = EarlyBuildTest::new().await;
        let mut updater = test.updater();
        test.run(&mut updater, build_of_target_with_input(B_OUT), None)
            .await
            .unwrap();

        assert!(
            !phases(&updater)
                .iter()
                .any(|(phase, _)| *phase == JobPhase::LastInputCommitWait)
        );
    }
}
