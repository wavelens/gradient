/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod abort;
pub mod build;
mod capped_regular_file_below_trusted_root_reader;
pub mod compress;
mod dependencies;
pub(crate) mod download;
pub mod eval;
pub(crate) mod eval_cache_cleanup_by_size;
mod eval_cache_sharing;
pub mod eval_cache_sync;
mod eval_derivation_report_batches;
pub mod eval_split;
pub(crate) mod failure;
pub mod fetch;
pub mod graph;
pub(crate) mod input_fetch;
pub mod log_limit;
mod progress_report;
mod source;
mod substitute;
pub mod timeline;
#[cfg(feature = "exec")]
pub mod watchdog;

use std::sync::Arc;
use std::time::Instant;

#[cfg(feature = "exec")]
use anyhow::Context;
use anyhow::Result;
use gradient_util::sync::Mutex;
#[cfg(feature = "exec")]
use gradient_vm::wanted_warm_guests;
use gradient_wire::messages::{
    BuildJob, BuildOutput, BuildProgressPhase, BuildSpec, BuildSpecKind, BuildStage, FlakeJob,
    FlakeStep,
};
use gradient_wire::types::{ExecInventory, ExecJob, WarmGuests};
use tokio::sync::oneshot;
use tracing::instrument;

use gradient_wire::messages::JobPhase;

use crate::count::clamp_to_u32;
use crate::exec::exec_messages::ExecInbox;
#[cfg(feature = "exec")]
use crate::exec::host::ExecHost;
#[cfg(feature = "exec")]
use crate::exec::reattach::ResumedJob;
use crate::executor::timeline::PhaseGuard;
use crate::nix::evaluation_store_socket::LimitedEvaluationDaemon;
use crate::nix::store::LocalNixStore;
use crate::proto::progress::{Progress, Tally};
use crate::proto::{credentials::JobCredentials, job::JobUpdater};
use crate::traits::FsDrvReader;
use crate::worker::cluster::ClusterStart;
use gradient_wire::messages::CachedPath;
use gradient_wire::traits::WorkerStore;
use gradient_worker_client::nar;

pub use abort::AbortSignal;
pub use eval::WorkerEvaluator;
use graph::{GraphManager, MemberEvent, NshSettings};

async fn query_fetched_paths(
    updater: &JobUpdater,
    all_paths: Vec<String>,
    sizes: Vec<Option<u64>>,
) -> Result<Vec<CachedPath>> {
    if all_paths.is_empty() {
        return Ok(vec![]);
    }
    updater.query_push(all_paths, sizes).await
}

#[instrument(level = "debug", skip_all, fields(paths = paths.len()))]
pub(crate) async fn push_paths(
    paths: &[(String, Option<u64>)],
    updater: &JobUpdater,
    store: &LocalNixStore,
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }

    let updater = &updater.concurrent();
    let mut guard = updater.phase(JobPhase::DrvClosurePush);
    guard.record(clamp_to_u32(paths.len()), 0);
    let (paths, sizes): (Vec<String>, Vec<Option<u64>>) = paths.iter().cloned().unzip();
    let cache_entries = query_fetched_paths(updater, paths, sizes).await?;
    upload_all(updater, pair_with_store(cache_entries, store), None)
        .await
        .map_err(failure::classify_upload_failure)?;
    Ok(())
}

pub(crate) struct NarUpload<'a> {
    pub cached: CachedPath,
    pub source: nar::NarSource<'a>,
    pub tally: Tally,
}

fn pair_with_store<'a>(entries: Vec<CachedPath>, store: &'a LocalNixStore) -> Vec<NarUpload<'a>> {
    entries
        .into_iter()
        .map(|cached| NarUpload {
            cached,
            source: nar::NarSource::Path { meta: Some(store) },
            tally: Tally::default(),
        })
        .collect()
}

async fn upload_one_nar(
    updater: &JobUpdater,
    upload: NarUpload<'_>,
    spans: &PushSpans<'_>,
) -> Result<nar::UploadedNar> {
    let cp = &upload.cached;
    if cp.cached {
        tracing::debug!(store_path = %cp.path, "skipping NAR upload - already cached");
        return Ok(nar::UploadedNar::default());
    }
    let mut counted = Progress::counting(upload.tally);
    let uploaded = nar::upload_nar(
        &updater.uploads,
        &updater.job_id,
        &cp.path,
        upload.source,
        &mut |event| match event {
            nar::UploadEvent::Granted => spans.granted(),
            nar::UploadEvent::Read(read) => counted.at(read),
        },
    )
    .await?;
    counted.transfer_done();
    Ok(uploaded)
}

/// The batch is getting one span pair because the uploads overlap. Per-path spans would chart as
/// nested and double count.
struct PushSpans<'a> {
    updater: &'a JobUpdater,
    waiting: Mutex<Option<PhaseGuard>>,
    pushing: Mutex<Option<(PhaseGuard, Instant)>>,
}

impl<'a> PushSpans<'a> {
    fn start(updater: &'a JobUpdater) -> Self {
        Self {
            updater,
            waiting: Mutex::new(Some(updater.phase(JobPhase::UploadWait))),
            pushing: Mutex::new(None),
        }
    }

    fn granted(&self) {
        let Some(wait) = self.waiting.lock().take() else {
            return;
        };

        drop(wait);
        *self.pushing.lock() = Some((self.updater.phase(JobPhase::NarPush), Instant::now()));
    }

    fn finish(self, paths: usize, uploaded: nar::UploadedNar) {
        if let Some((mut push, started)) = self.pushing.into_inner() {
            gradient_worker_client::throughput::UPLOAD
                .observe_transfer(uploaded.nar_size, started.elapsed());
            push.record(clamp_to_u32(paths), uploaded.file_size);
        }
    }
}

pub(crate) async fn upload_all(
    updater: &JobUpdater,
    uploads: Vec<NarUpload<'_>>,
    abort: Option<&AbortSignal>,
) -> Result<nar::UploadedNar> {
    use futures::stream::{FuturesUnordered, StreamExt as _};

    let pending = uploads.iter().filter(|u| !u.cached.cached).count();
    if pending == 0 {
        return Ok(nar::UploadedNar::default());
    }

    let spans = PushSpans::start(updater);
    let mut uploaded = nar::UploadedNar::default();
    let mut running: FuturesUnordered<_> = uploads
        .into_iter()
        .map(|upload| upload_unless_aborted(updater, upload, abort, &spans))
        .collect();
    while let Some(result) = running.next().await {
        uploaded += result?;
    }

    drop(running);
    spans.finish(pending, uploaded);
    Ok(uploaded)
}

async fn upload_unless_aborted(
    updater: &JobUpdater,
    upload: NarUpload<'_>,
    abort: Option<&AbortSignal>,
    spans: &PushSpans<'_>,
) -> Result<nar::UploadedNar> {
    if let Some(abort) = abort {
        abort.check()?;
    }

    let result = upload_one_nar(updater, upload, spans).await;
    if result.is_err()
        && let Some(abort) = abort
    {
        abort.check()?;
    }
    result
}

async fn push_inputs(
    updater: JobUpdater,
    store: Arc<LocalNixStore>,
    input_paths: Vec<String>,
) -> Result<()> {
    let sizes = vec![None; input_paths.len()];
    let cache_entries = query_fetched_paths(&updater, input_paths, sizes).await?;
    let mut push = updater.phase(JobPhase::PushInputs);
    push.record(clamp_to_u32(cache_entries.len()), 0);
    upload_all(&updater, pair_with_store(cache_entries, &store), None)
        .await
        .map_err(failure::classify_upload_failure)?;
    Ok(())
}

/// The server's claim on a build job arrives with `InputsCommitted`; the job reports nothing
/// before that. The worker needs none of the committed paths: the NSH cluster builds from its
/// own stores.
pub(crate) struct EarlyBuildInputs {
    pub(crate) committed: oneshot::Receiver<Vec<CachedPath>>,
}

async fn wait_for_inputs_committed(
    updater: &JobUpdater,
    committed: oneshot::Receiver<Vec<CachedPath>>,
    abort: &mut AbortSignal,
) -> Result<Vec<CachedPath>> {
    let _wait = updater.phase(JobPhase::LastInputCommitWait);
    tokio::select! {
        Ok(paths) = committed => Ok(paths),
        () = abort.aborted() => Err(failure::JobAborted("job aborted by server".to_owned()).into()),
    }
}

async fn report_building_after_inputs(
    build: &BuildSpec,
    updater: &JobUpdater,
    abort: &mut AbortSignal,
    early_inputs: Option<EarlyBuildInputs>,
) -> Result<()> {
    if let Some(early_inputs) = early_inputs {
        let committed = wait_for_inputs_committed(updater, early_inputs.committed, abort).await?;
        tracing::debug!(build_id = %build.build_id, committed = committed.len(), "inputs committed; the cluster fetches them itself");
    }
    // The build must reach `Building` before anything that can fail. The server is only
    // accepting `Building -> Failed`. An earlier `JobFailed` would leave the build in
    // `Queued` forever.
    updater.report_building(build.build_id.clone()).await
}

fn named_outputs(task: &BuildSpec) -> Vec<(String, String)> {
    task.outputs
        .iter()
        .filter(|o| !o.path.is_empty())
        .map(|o| (o.name.clone(), o.path.clone()))
        .collect()
}

async fn split_already_realised<S: WorkerStore + ?Sized>(
    store: &S,
    wanted: Vec<(String, String)>,
) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let mut realised = Vec::new();
    let mut fetch = Vec::new();
    for (name, path) in wanted {
        if store.has_path(&path).await.unwrap_or(false) {
            realised.push((name, path));
        } else {
            fetch.push((name, path));
        }
    }

    (realised, fetch)
}

fn fully_realised(realised: &[(String, String)], missing: &[(String, String)]) -> bool {
    missing.is_empty() && !realised.is_empty()
}

async fn realised_outputs(realised: &[(String, String)]) -> Vec<BuildOutput> {
    let mut outputs = Vec::with_capacity(realised.len());
    for (name, store_path) in realised {
        outputs.push(realised_output(name, store_path).await);
    }
    outputs
}

async fn realised_output(name: &str, store_path: &str) -> BuildOutput {
    BuildOutput {
        name: name.to_owned(),
        store_path: store_path.to_owned(),
        hash: gradient_sources::get_hash_from_path(store_path.to_owned())
            .map(|(h, _)| h)
            .unwrap_or_default(),
        nar_size: None,
        nar_hash: None,
        products: build::load_products(store_path).await,
    }
}

const LOG_PAUSED: &[u8] =
    b"\x1b[0m[gradient: log paused, the build can write output faster than the rate limit for the log]\n";

fn log_resumed(skipped_lines: u64) -> String {
    format!(
        "\x1b[0m[gradient: log resumed, the rate limit for the log dropped {skipped_lines} lines]\n"
    )
}

fn building_on_note(host: &str) -> String {
    format!("\x1b[0m[gradient: building on '{host}']\n")
}

#[derive(Clone)]
pub struct JobExecutor {
    pub(crate) store: Arc<LocalNixStore>,
    pub(crate) evaluator: Arc<WorkerEvaluator>,
    pub(crate) binpath_ssh: String,
    pub(crate) log_limits: crate::executor::log_limit::LogRateLimits,
    pub(crate) graph: GraphManager,
    #[cfg(feature = "exec")]
    pub(crate) exec: Option<Arc<ExecHost>>,
}

impl JobExecutor {
    pub fn new(
        store: LocalNixStore,
        evaluator: WorkerEvaluator,
        binpath_ssh: String,
        log_limits: crate::executor::log_limit::LogRateLimits,
        nsh: NshSettings,
    ) -> Self {
        let store = Arc::new(store);
        Self {
            graph: GraphManager::new(nsh, Arc::clone(&store)),
            store,
            evaluator: Arc::new(evaluator),
            binpath_ssh,
            log_limits,
            #[cfg(feature = "exec")]
            exec: None,
        }
    }

    #[cfg(feature = "exec")]
    pub fn with_exec(self, exec: Option<Arc<ExecHost>>) -> Self {
        Self { exec, ..self }
    }

    #[cfg(feature = "exec")]
    pub fn exec_inventory(&self) -> Option<ExecInventory> {
        self.exec.as_deref().map(ExecHost::inventory)
    }

    #[cfg(not(feature = "exec"))]
    pub fn exec_inventory(&self) -> Option<ExecInventory> {
        None
    }

    pub fn start_exec_session(&self) {
        #[cfg(feature = "exec")]
        if let Some(exec) = &self.exec {
            exec.start_session();
        }
    }

    pub fn has_exec_host(&self) -> bool {
        #[cfg(feature = "exec")]
        return self.exec.is_some();
        #[cfg(not(feature = "exec"))]
        false
    }

    pub fn keeps_exec_jobs_running(&self) -> bool {
        #[cfg(feature = "exec")]
        return self
            .exec
            .as_ref()
            .is_some_and(|exec| exec.exec_jobs_survive_stop());
        #[cfg(not(feature = "exec"))]
        false
    }

    pub fn max_exec_jobs(&self) -> u32 {
        #[cfg(feature = "exec")]
        return self
            .exec
            .as_ref()
            .map_or(0, |exec| exec.max_concurrent_jobs());
        #[cfg(not(feature = "exec"))]
        0
    }

    #[cfg(feature = "exec")]
    fn guest_pool(&self) -> Option<&std::sync::Arc<gradient_vm::GuestPool>> {
        Some(&self.exec.as_ref()?.vm_resources()?.pool)
    }

    pub fn reopen_exec_pool(&self) {
        #[cfg(feature = "exec")]
        if let Some(pool) = self.guest_pool() {
            pool.reopen();
        }
    }

    pub fn drain_pool(&self) {
        #[cfg(feature = "exec")]
        if let Some(pool) = self.guest_pool() {
            pool.set_draining();
        }
    }

    pub fn stop_warm_vms(&self) {
        #[cfg(feature = "exec")]
        if let Some(pool) = self.guest_pool() {
            pool.stop_warm_in_background();
        }
    }

    pub fn pre_warm(&self, count: u32, sizes: Vec<WarmGuests>) {
        #[cfg(feature = "exec")]
        if let Some(pool) = self.guest_pool() {
            pool.want_warm_guests(wanted_warm_guests(count, sizes));
            return;
        }
        #[cfg(not(feature = "exec"))]
        let _ = sizes;
        tracing::debug!(
            count,
            "pre-warm request ignored, this worker runs no guests"
        );
    }

    pub async fn shutdown(&self) {
        self.graph.shutdown();
        self.evaluator.shutdown().await;
    }

    #[instrument(name = "job", skip_all, fields(job_id = %updater.job_id, steps = ?job.steps))]
    pub async fn execute_flake_job(
        &self,
        job: FlakeJob,
        updater: &mut JobUpdater,
        credentials: &JobCredentials,
        abort: AbortSignal,
        split: Option<eval_split::SplitMember>,
    ) -> Result<()> {
        let graph = self.graph.clone();
        updater.eval_result_observer = Some(Arc::new(move |evaluation, derivations| {
            graph.record_discovered(evaluation, derivations);
        }));
        if !job.hide_other_evaluations {
            return self
                .run_evaluation_job(job, updater, credentials, abort, split)
                .await;
        }

        let daemon =
            LimitedEvaluationDaemon::start(self.evaluator.resolver().eval_cache_dir()).await?;
        let limited = self.with_limited_daemon(&daemon)?;
        updater.store = Some(Arc::clone(&limited.store));
        let result = limited
            .run_evaluation_job(job, updater, credentials, abort, split)
            .await;
        limited.shutdown().await;
        result
    }

    fn with_limited_daemon(&self, daemon: &LimitedEvaluationDaemon) -> Result<Self> {
        let pool = daemon.evaluator_pool_config(self.evaluator.resolver().config());
        Ok(Self {
            store: Arc::new(daemon.store()?),
            evaluator: Arc::new(WorkerEvaluator::new_with_own_pool(pool)),
            ..self.clone()
        })
    }

    async fn run_evaluation_job(
        &self,
        job: FlakeJob,
        updater: &mut JobUpdater,
        credentials: &JobCredentials,
        abort: AbortSignal,
        split: Option<eval_split::SplitMember>,
    ) -> Result<()> {
        if let Some(member) = split {
            return self
                .execute_split_member(member, &job, updater, credentials, &abort)
                .await;
        }

        let fetches = job
            .steps
            .iter()
            .any(|step| matches!(step, FlakeStep::FetchFlake));
        if !fetches {
            return self.evaluate_steps(&job, None, updater, &abort).await;
        }

        let fetched = self.fetch_flake(&job, updater, credentials).await?;
        updater
            .report_fetch_result(
                Some(fetched.source_path.clone()),
                fetched.generated_flake_files,
                fetched.resolved_channel_pins.clone(),
            )
            .await?;
        let push = push_inputs(
            updater.concurrent(),
            Arc::clone(&self.store),
            fetched.input_paths,
        );

        let evaluates = job
            .steps
            .iter()
            .any(|step| !matches!(step, FlakeStep::FetchFlake));
        if evaluates {
            let evaluate = self.evaluate_steps(&job, Some(&fetched.source_path), updater, &abort);
            tokio::try_join!(push, evaluate)?;
            return Ok(());
        }

        let sink = gradient_wire::traits::JobReporter::eval_progress_sink(&*updater);
        progress_report::resend_during(&*sink, fetched.progress, push).await
    }

    async fn execute_split_member(
        &self,
        member: eval_split::SplitMember,
        job: &FlakeJob,
        updater: &mut JobUpdater,
        credentials: &JobCredentials,
        abort: &AbortSignal,
    ) -> Result<()> {
        let evaluator = self
            .evaluator
            .evaluator_for_single_evaluation_job_with_own_statistics();
        let drv_reader = FsDrvReader::new();
        let context = eval_split::SplitContext {
            evaluator: &evaluator,
            store: &self.store,
            drv_reader: &drv_reader,
            job,
            abort,
        };
        if member == eval_split::SplitMember::Companion {
            return eval_split::run_companion(context, updater).await;
        }

        let fetched = self.fetch_flake(job, updater, credentials).await?;
        updater
            .report_fetch_result(
                Some(fetched.source_path.clone()),
                fetched.generated_flake_files,
                fetched.resolved_channel_pins.clone(),
            )
            .await?;
        {
            let _g = updater.phase(JobPhase::EvalFlake);
            updater.report_evaluating_flake().await?;
        }

        let push = push_inputs(
            updater.concurrent(),
            Arc::clone(&self.store),
            fetched.input_paths,
        );
        let _g = updater.phase(JobPhase::EvalDerivations);
        eval_split::run_primary(context, &fetched.source_path, push, updater).await
    }

    async fn evaluate_steps(
        &self,
        job: &FlakeJob,
        local_flake_path: Option<&str>,
        updater: &mut JobUpdater,
        abort: &AbortSignal,
    ) -> Result<()> {
        for step in &job.steps {
            match step {
                FlakeStep::FetchFlake => {}
                FlakeStep::EvaluateFlake => {
                    let _g = updater.phase(JobPhase::EvalFlake);
                    updater.report_evaluating_flake().await?
                }
                FlakeStep::EvaluateDerivations => {
                    if local_flake_path.is_none()
                        && let Some(src) = eval::required_local_source(&job.source)
                    {
                        crate::proto::prefetch::ensure_path(&self.store, src, updater).await?;
                    }

                    let _g = updater.phase(JobPhase::EvalDerivations);
                    eval::evaluate_derivations(
                        &self
                            .evaluator
                            .evaluator_for_single_evaluation_job_with_own_statistics(),
                        &FsDrvReader::new(),
                        job,
                        local_flake_path,
                        updater,
                        &mut abort.clone(),
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    async fn fetch_flake(
        &self,
        job: &FlakeJob,
        updater: &mut JobUpdater,
        credentials: &JobCredentials,
    ) -> Result<fetch::FetchOutcome> {
        let _fetch = updater.phase(JobPhase::Fetch);
        if let Some(src) = eval::required_local_source(&job.source) {
            crate::proto::prefetch::ensure_path(&self.store, src, updater)
                .await
                .map_err(|e| failure::classify_prefetch_error(src, e))?;
        }

        fetch::fetch_repository(
            job,
            updater as &mut dyn gradient_wire::traits::JobReporter,
            credentials,
            &*self.store,
            &**self.evaluator.resolver(),
        )
        .await
    }

    async fn collect_outputs<'a>(
        &'a self,
        job: &BuildJob,
        updater: &mut JobUpdater,
        abort: &mut AbortSignal,
        early_inputs: Option<EarlyBuildInputs>,
    ) -> Result<Vec<compress::OutputNar<'a>>> {
        let build = &job.build;
        abort.check()?;
        report_building_after_inputs(build, updater, abort, early_inputs).await?;

        let (realised, missing) =
            split_already_realised(self.store.as_ref(), named_outputs(build)).await;
        if fully_realised(&realised, &missing) {
            return self.adopt_realised(build, realised, updater).await;
        }
        match build.kind {
            BuildSpecKind::Substitute => self.substitute(build, realised, &missing, updater).await,
            BuildSpecKind::Download => self.download(build, updater).await,
            BuildSpecKind::Build => self.build_on_cluster(job, updater, abort).await,
        }
    }

    /// Outputs the worker's store already holds: copied back by an earlier graph job of the
    /// same derivation, or substituted by a job before this one.
    async fn adopt_realised<'a>(
        &'a self,
        build: &BuildSpec,
        realised: Vec<(String, String)>,
        updater: &mut JobUpdater,
    ) -> Result<Vec<compress::OutputNar<'a>>> {
        let reported = realised_outputs(&realised).await;
        let substituted = match build.kind {
            BuildSpecKind::Build => self.graph.substituted(&build.drv_path),
            BuildSpecKind::Substitute | BuildSpecKind::Download => true,
        };
        updater
            .report_build_output(build.build_id.clone(), reported, None, substituted)
            .await?;
        Ok(self.output_nars(build, realised))
    }

    fn output_nars<'a>(
        &'a self,
        build: &BuildSpec,
        realised: Vec<(String, String)>,
    ) -> Vec<compress::OutputNar<'a>> {
        realised
            .into_iter()
            .map(|(_, store_path)| compress::OutputNar {
                build_id: build.build_id.clone(),
                store_path,
                source: nar::NarSource::Path {
                    meta: Some(&*self.store),
                },
            })
            .collect()
    }

    async fn substitute<'a>(
        &'a self,
        build: &BuildSpec,
        realised: Vec<(String, String)>,
        missing: &[(String, String)],
        updater: &mut JobUpdater,
    ) -> Result<Vec<compress::OutputNar<'a>>> {
        let mut progress =
            updater.build_progress(build.build_id.clone(), BuildProgressPhase::Download);
        let fetched = substitute::fetch_outputs(
            &mut substitute::JobUpdaterIo(updater),
            missing,
            &mut progress,
        )
        .await
        .map_err(|e| failure::classify_substitute_failure(&build.build_id, e))?;

        let mut reported = realised_outputs(&realised).await;
        reported.extend(fetched.iter().map(|f| {
            BuildOutput {
                name: f.name.clone(),
                store_path: f.store_path.clone(),
                hash: gradient_sources::get_hash_from_path(f.store_path.clone())
                    .map(|(h, _)| h)
                    .unwrap_or_default(),
                nar_size: f.nar.as_ref().map(|n| n.nar_size as i64),
                nar_hash: f.nar.as_ref().map(|n| n.nar_hash.clone()),
                products: Vec::new(),
            }
        }));
        updater
            .report_build_output(build.build_id.clone(), reported, None, true)
            .await?;

        let local = self.output_nars(build, realised);
        let streamed = fetched.into_iter().filter_map(|f| {
            f.nar.map(|raw| compress::OutputNar {
                build_id: build.build_id.clone(),
                store_path: f.store_path,
                source: nar::NarSource::Stream {
                    nar: raw.nar,
                    nar_size: raw.nar_size,
                    references: raw.references,
                    deriver: raw.deriver,
                    ca: raw.ca,
                },
            })
        });
        Ok(local.into_iter().chain(streamed).collect())
    }

    async fn download<'a>(
        &'a self,
        build: &BuildSpec,
        updater: &mut JobUpdater,
    ) -> Result<Vec<compress::OutputNar<'a>>> {
        let (store_path, raw) = {
            let _phase = updater.phase(JobPhase::Download);
            let mut progress =
                updater.build_progress(build.build_id.clone(), BuildProgressPhase::Download);
            download::download_output(&mut download::JobUpdaterIo(updater), build, &mut progress)
                .await
                .map_err(|e| failure::classify_download_failure(&build.build_id, e))?
        };
        let reported = vec![BuildOutput {
            name: "out".to_owned(),
            store_path: store_path.clone(),
            hash: gradient_sources::get_hash_from_path(store_path.clone())
                .map(|(h, _)| h)
                .unwrap_or_default(),
            nar_size: Some(raw.nar_size as i64),
            nar_hash: Some(raw.nar_hash.clone()),
            products: Vec::new(),
        }];
        updater
            .report_build_output(build.build_id.clone(), reported, None, false)
            .await?;
        Ok(vec![compress::OutputNar {
            build_id: build.build_id.clone(),
            store_path,
            source: nar::NarSource::Stream {
                nar: raw.nar,
                nar_size: raw.nar_size,
                references: raw.references,
                deriver: raw.deriver,
                ca: raw.ca,
            },
        }])
    }

    /// Joins the derivation's whole-graph build: the job is `Building` from here, reaches the
    /// `Build` stage when the derivation starts on a node, forwards that node's log, and reports
    /// the outputs once the graph manager copied them back.
    async fn build_on_cluster<'a>(
        &'a self,
        job: &BuildJob,
        updater: &mut JobUpdater,
        abort: &mut AbortSignal,
    ) -> Result<Vec<compress::OutputNar<'a>>> {
        use crate::executor::log_limit::{Admission, LogRateLimiter};

        let build = &job.build;
        let mut attachment = self.graph.attach(job);
        let mut limiter = LogRateLimiter::from(self.log_limits);
        let started = Instant::now();
        let mut building: Option<PhaseGuard> = None;
        loop {
            let event = tokio::select! {
                event = attachment.events.recv() => event,
                () = abort.aborted() => {
                    return Err(build::BuildError::aborted(&build.drv_path).into());
                }
            };
            let Some(event) = event else {
                return Err(build::BuildError::transient(anyhow::anyhow!(
                    "the graph manager dropped '{}' before it finished",
                    build.drv_path
                ))
                .into());
            };
            match event {
                MemberEvent::Started { host } => {
                    if building.is_none() {
                        updater.report_stage(BuildStage::Build).await?;
                        building = Some(updater.phase(JobPhase::Build));
                        if let Some(host) = host {
                            updater
                                .send_log_chunk(building_on_note(&host).into_bytes())
                                .await;
                        }
                    }
                }
                MemberEvent::Log(line) => {
                    let bytes = line.len() as u64 + 1;
                    match limiter.admit(bytes, started.elapsed().as_secs_f64()) {
                        Admission::Forward => {}
                        Admission::Skipped => continue,
                        Admission::Paused => {
                            updater.send_log_chunk(LOG_PAUSED.to_vec()).await;
                            continue;
                        }
                        Admission::Resumed { skipped_lines } => {
                            updater
                                .send_log_chunk(log_resumed(skipped_lines).into_bytes())
                                .await;
                        }
                    }
                    let mut chunk = line.into_bytes();
                    chunk.push(b'\n');
                    updater.send_log_chunk(chunk).await;
                }
                MemberEvent::Realised { substituted } => {
                    drop(building);
                    return self.adopt_copied_outputs(build, substituted, updater).await;
                }
                MemberEvent::Failed { kind, message } => {
                    drop(building);
                    return Err(build::graph_failure(&build.drv_path, kind, &message)
                        .await
                        .into());
                }
            }
        }
    }

    async fn adopt_copied_outputs<'a>(
        &'a self,
        build: &BuildSpec,
        substituted: bool,
        updater: &mut JobUpdater,
    ) -> Result<Vec<compress::OutputNar<'a>>> {
        let mut pairs = named_outputs(build);
        if pairs.is_empty() {
            let drv = build::read_drv(&build.drv_path)
                .await
                .map_err(build::BuildError::transient)?;
            pairs = build::output_pairs_from_spec_or_drv(build, &drv);
        }
        let paths: Vec<String> = pairs.iter().map(|(_, path)| path.clone()).collect();
        let valid = self
            .store
            .query_valid_paths(&paths)
            .await
            .map_err(build::BuildError::transient)?;
        let missing: Vec<&str> = paths
            .iter()
            .filter(|path| !valid.contains(*path))
            .map(String::as_str)
            .collect();
        if pairs.is_empty() || !missing.is_empty() {
            return Err(build::BuildError::transient(anyhow::anyhow!(
                "the outputs of '{}' are not in the worker's store after the copy-back: {}",
                build.drv_path,
                missing.join(", ")
            ))
            .into());
        }
        let reported = realised_outputs(&pairs).await;
        updater
            .report_build_output(build.build_id.clone(), reported, None, substituted)
            .await
            .map_err(build::BuildError::transient)?;
        Ok(self.output_nars(build, pairs))
    }

    #[instrument(skip_all)]
    pub async fn execute_build_job(
        &self,
        job: BuildJob,
        updater: &mut JobUpdater,
        mut abort: AbortSignal,
        early_inputs: Option<EarlyBuildInputs>,
    ) -> Result<()> {
        let outputs = self
            .collect_outputs(&job, updater, &mut abort, early_inputs)
            .await?;

        {
            let mut compress = updater.phase(JobPhase::Compress);
            compress.record(clamp_to_u32(outputs.len()), 0);
            let packed = compress::push_outputs(updater, outputs, &abort)
                .await
                .map_err(failure::classify_upload_failure)?;
            compress.record(0, packed.nar_size);
        }
        if job.build.kind == BuildSpecKind::Build {
            self.graph.uploaded(&job.build.drv_path);
        }
        Ok(())
    }

    #[cfg(not(feature = "exec"))]
    pub async fn execute_exec_job(
        &self,
        _job: ExecJob,
        _updater: &mut JobUpdater,
        _credentials: &JobCredentials,
        _abort: AbortSignal,
        _inbox: ExecInbox,
        _cluster: Option<ClusterStart>,
    ) -> Result<()> {
        anyhow::bail!("this worker runs no exec jobs")
    }

    #[cfg(feature = "exec")]
    #[instrument(skip_all, fields(job_id = %updater.job_id))]
    pub async fn execute_exec_job(
        &self,
        job: ExecJob,
        updater: &mut JobUpdater,
        credentials: &JobCredentials,
        abort: AbortSignal,
        inbox: ExecInbox,
        cluster: Option<ClusterStart>,
    ) -> Result<()> {
        let host = self
            .exec
            .as_deref()
            .context("this worker runs no exec jobs")?;
        crate::exec::job::execute(
            host,
            crate::exec::job::StoreAccess { store: &self.store },
            job,
            updater,
            credentials,
            abort,
            inbox,
            cluster,
        )
        .await
    }

    #[cfg(feature = "exec")]
    #[instrument(skip_all, fields(job_id = %updater.job_id))]
    pub async fn resume_exec_job(
        &self,
        resumed: ResumedJob,
        updater: &mut JobUpdater,
        abort: AbortSignal,
        inbox: ExecInbox,
    ) -> Result<()> {
        let host = self
            .exec
            .as_deref()
            .context("this worker runs no exec jobs")?;
        crate::exec::reattach::resume(host, resumed, updater, abort, inbox).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_test_support::fakes::worker_store::FakeWorkerStore;

    fn spec(kind: BuildSpecKind, outputs: &[(&str, &str)]) -> BuildSpec {
        BuildSpec {
            build_id: "b".to_owned(),
            drv_path: "/nix/store/x.drv".to_owned(),
            kind,
            is_fixed_output: false,
            outputs: outputs
                .iter()
                .map(|(name, path)| gradient_wire::messages::DerivationOutput {
                    name: (*name).to_owned(),
                    path: (*path).to_owned(),
                })
                .collect(),
            timeout_secs: None,
            max_silent_secs: None,
            build_cores: None,
            input_realisations: Vec::new(),
            ..Default::default()
        }
    }

    #[test]
    fn named_outputs_drops_the_ones_with_no_path() {
        let task = spec(
            BuildSpecKind::Substitute,
            &[("out", "/nix/store/a-out"), ("dev", "")],
        );

        assert_eq!(
            named_outputs(&task),
            vec![("out".to_owned(), "/nix/store/a-out".to_owned())]
        );
    }

    #[tokio::test]
    async fn what_the_store_already_holds_is_not_fetched() {
        let store = FakeWorkerStore::new().with_present_path("/nix/store/a-out");
        let wanted = vec![
            ("out".to_owned(), "/nix/store/a-out".to_owned()),
            ("dev".to_owned(), "/nix/store/b-dev".to_owned()),
        ];

        let (realised, missing) = split_already_realised(&store, wanted).await;

        assert_eq!(
            realised,
            vec![("out".to_owned(), "/nix/store/a-out".to_owned())]
        );
        assert_eq!(
            missing,
            vec![("dev".to_owned(), "/nix/store/b-dev".to_owned())]
        );
    }

    struct NoDaemon;

    #[async_trait::async_trait]
    impl WorkerStore for NoDaemon {
        async fn has_path(&self, _store_path: &str) -> Result<bool> {
            Err(anyhow::anyhow!("acquire daemon connection: no such file"))
        }

        async fn add_nar(
            &self,
            _name: &str,
            _nar: gradient_wire::traits::FinishedNarArchive,
        ) -> Result<String> {
            Err(anyhow::anyhow!("acquire daemon connection: no such file"))
        }

        async fn local_store_valid_path_hashes(&self) -> Result<Vec<String>> {
            Err(anyhow::anyhow!("acquire daemon connection: no such file"))
        }
    }

    #[tokio::test]
    async fn a_worker_without_a_daemon_fetches_everything() {
        let wanted = vec![("out".to_owned(), "/nix/store/a-out".to_owned())];

        let (realised, missing) = split_already_realised(&NoDaemon, wanted.clone()).await;

        assert!(realised.is_empty());
        assert_eq!(missing, wanted);
    }

    #[test]
    fn only_a_build_with_every_output_on_disk_is_skipped() {
        let out = || ("out".to_owned(), "/nix/store/a-out".to_owned());
        let dev = || ("dev".to_owned(), "/nix/store/b-dev".to_owned());

        assert!(fully_realised(&[out(), dev()], &[]));
        assert!(!fully_realised(&[out()], &[dev()]));
        assert!(!fully_realised(&[], &[]));
    }

    #[tokio::test]
    async fn a_realised_output_reports_its_hydra_products() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().to_str().unwrap();
        let tarball = dir.path().join("foo.tar.gz");
        std::fs::write(&tarball, b"tar").unwrap();
        std::fs::create_dir(dir.path().join("nix-support")).unwrap();
        std::fs::write(
            dir.path().join("nix-support/hydra-build-products"),
            format!("file binary-dist {}\n", tarball.display()),
        )
        .unwrap();

        let out = realised_output("out", store_path).await;

        assert_eq!(out.products.len(), 1);
        assert_eq!(out.products[0].name, "foo.tar.gz");
        assert_eq!(out.products[0].size, Some(3));
    }

    use crate::proto::prefetch::multi_nar_tests::{
        FakeGradientServer, start_fake_daemon_and_updater,
    };
    use gradient_wire::JOB_LIMITS_SINCE;

    #[tokio::test]
    async fn a_waiting_job_reports_building_only_after_its_inputs_are_committed() {
        let fixture = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, vec![]).await;
        let task = BuildSpec {
            build_id: "build-1".to_owned(),
            ..BuildSpec::default()
        };
        let (commit, committed) = oneshot::channel();
        let mut abort = AbortSignal::never();
        let run = report_building_after_inputs(
            &task,
            &fixture.updater,
            &mut abort,
            Some(EarlyBuildInputs { committed }),
        );
        tokio::pin!(run);

        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
            result = &mut run => panic!("the job reported before its inputs were committed: {result:?}"),
        }
        assert!(!fixture.server.build_started());

        commit.send(vec![]).unwrap();
        run.await.unwrap();

        fixture
            .server
            .wait_for_message_condition(FakeGradientServer::build_started)
            .await;
        assert!(recorded_phases(&fixture).contains(&JobPhase::LastInputCommitWait));
    }

    #[tokio::test]
    async fn a_job_without_uncommitted_inputs_records_no_commit_wait() {
        let fixture = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, vec![]).await;
        let task = BuildSpec {
            build_id: "build-1".to_owned(),
            ..BuildSpec::default()
        };
        let mut abort = AbortSignal::never();
        report_building_after_inputs(&task, &fixture.updater, &mut abort, None)
            .await
            .unwrap();

        assert!(!recorded_phases(&fixture).contains(&JobPhase::LastInputCommitWait));
    }

    fn recorded_phases(
        fixture: &crate::proto::prefetch::multi_nar_tests::PrefetchTestFixture,
    ) -> Vec<JobPhase> {
        fixture
            .updater
            .timeline
            .snapshot()
            .spans
            .iter()
            .map(|span| span.phase)
            .collect()
    }
}
