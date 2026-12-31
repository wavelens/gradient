/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod abort;
pub mod build;
mod build_metrics;
mod built_derivations_awaiting_output_upload;
mod capped_regular_file_below_trusted_root_reader;
mod compute;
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
pub(crate) mod hash;
pub(crate) mod input_fetch;
mod locked_input_downloader;
pub mod log_limit;
mod output_names;
mod prefetch;
mod progress_report;
mod read_outputs;
mod source;
mod ssh_client_config;
mod substitute;
#[cfg(test)]
mod substitute_job_tests;
pub mod timeline;
pub mod upload;
pub mod watchdog;
pub(crate) mod worker_unpack_dir;

use std::sync::Arc;

#[cfg(feature = "exec")]
use anyhow::Context;
use anyhow::Result;
use gradient_sources::RepositoryCache;
use gradient_util::sync::Mutex;
#[cfg(feature = "exec")]
use gradient_vm::wanted_warm_guests;
use gradient_wire::messages::{
    BuildOutput, BuildProgressPhase, BuildSpec, BuildSpecKind, BuildStage, FlakeJob, FlakeStep,
};
use gradient_wire::types::{ExecInventory, ExecJob, WarmGuests};
use gradient_worker_client::throughput::{ActiveTransfer, UPLOAD};
use tokio::sync::oneshot;
use tracing::instrument;

use gradient_wire::messages::JobPhase;

use crate::count::clamp_to_u32;
use crate::exec::exec_messages::ExecInbox;
#[cfg(feature = "exec")]
use crate::exec::host::ExecHost;
#[cfg(feature = "exec")]
use crate::exec::reattach::ResumedJob;
use crate::executor::timeline::{PendingUpload, PhaseGuard, PhaseSpan};
use crate::executor::worker_unpack_dir::WorkerUnpackDir;
use crate::nix::evaluation_store_socket::LimitedEvaluationDaemon;
use crate::nix::gcroots::{GcRootHandle, GcRootKeeper};
use crate::nix::store::LocalNixStore;
use crate::proto::progress::{Progress, Tally};
use crate::proto::{credentials::JobCredentials, job::JobUpdater};
use crate::traits::FsDrvReader;
use crate::worker::cluster::ClusterStart;
use gradient_wire::messages::CachedPath;
use gradient_wire::traits::WorkerStore;
use gradient_worker_client::nar;

use crate::compiler_cache::RustOutputFolder;
pub use abort::{AbortSignal, unless_aborted};
pub use build_metrics::BuildHost;
pub(crate) use build_metrics::{
    peak_ram_of_running_builds, running_build_samples,
    sample_running_build_unreclaimable_ram_maxima_from_nix_daemon_cgroup,
    worker_has_any_running_build,
};
use built_derivations_awaiting_output_upload::UnreportedBuildMetricsByDerivationPath;
pub use eval::WorkerEvaluator;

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
    let mut parts = ActiveUploadParts::new(spans);
    let mut timing = UploadTiming {
        pending: updater.timeline.track_unfinished_upload(),
        transfer: None,
    };
    let uploaded = nar::upload_nar(
        &updater.uploads,
        &updater.job_id,
        &cp.path,
        upload.source,
        &mut |event| match event {
            nar::UploadEvent::Granted => {
                spans.granted();
                timing
                    .transfer
                    .get_or_insert_with(|| UPLOAD.start_transfer());
                parts.end_all();
            }
            nar::UploadEvent::Read(read) => counted.at(read),
            nar::UploadEvent::PartStarted(part) => parts.start(part),
            nar::UploadEvent::PartEnded(part) => parts.end(part),
            nar::UploadEvent::WaitForDownload(waiting) => timing.set_waiting_for_download(waiting),
        },
    )
    .await?;
    if let Some(transfer) = timing.transfer {
        transfer.finish(uploaded.file_size);
    }
    counted.transfer_done();
    Ok(uploaded)
}

struct UploadTiming {
    pending: PendingUpload,
    transfer: Option<ActiveTransfer<'static>>,
}

impl UploadTiming {
    fn set_waiting_for_download(&mut self, waiting: bool) {
        self.pending.set_waiting_for_download(waiting);
        if let Some(transfer) = &mut self.transfer {
            transfer.set_waiting_for_download(waiting);
        }
    }
}

/// The batch is getting one span pair because the uploads overlap. Per-path spans would chart as
/// nested and double count.
struct PushSpans<'a> {
    updater: &'a JobUpdater,
    waiting: Mutex<Option<PhaseGuard>>,
    pushing: Mutex<Option<OpenUploadSpan>>,
}

struct OpenUploadSpan {
    phase_spans: Vec<(JobPhase, PhaseSpan)>,
    push: PhaseGuard,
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
        let push = self.updater.phase(JobPhase::NarPush);
        let phase_spans = [
            JobPhase::NarCompress,
            JobPhase::SendingNarBytes,
            JobPhase::NarStoreWait,
        ]
        .map(|part| (part, PhaseSpan::new(&self.updater.timeline, part)))
        .into();
        *self.pushing.lock() = Some(OpenUploadSpan { phase_spans, push });
    }

    fn change_part(&self, part: JobPhase, change: impl FnOnce(&mut PhaseSpan)) {
        if let Some(open) = &mut *self.pushing.lock()
            && let Some((_, span)) = open.phase_spans.iter_mut().find(|(p, _)| *p == part)
        {
            change(span);
        }
    }

    fn finish(self, paths: usize, uploaded: nar::UploadedNar) {
        if let Some(mut open) = self.pushing.into_inner() {
            open.push.record(clamp_to_u32(paths), uploaded.file_size);
        }
    }
}

struct ActiveUploadParts<'a> {
    spans: &'a PushSpans<'a>,
    active: Vec<JobPhase>,
}

impl<'a> ActiveUploadParts<'a> {
    fn new(spans: &'a PushSpans<'a>) -> Self {
        Self {
            spans,
            active: Vec::new(),
        }
    }

    fn start(&mut self, part: JobPhase) {
        if !self.active.contains(&part) {
            self.active.push(part);
            self.spans.change_part(part, PhaseSpan::begin_step);
        }
    }

    fn end(&mut self, part: JobPhase) {
        if let Some(index) = self.active.iter().position(|active| *active == part) {
            self.active.swap_remove(index);
            self.spans.change_part(part, |span| span.finish_step(1, 0));
        }
    }

    fn end_all(&mut self) {
        for part in std::mem::take(&mut self.active) {
            self.spans.change_part(part, |span| span.finish_step(0, 0));
        }
    }
}

impl Drop for ActiveUploadParts<'_> {
    fn drop(&mut self) {
        self.end_all();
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

pub(crate) struct EarlyBuildInputs {
    pub(crate) uncommitted_input_paths: Vec<String>,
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

async fn prefetch_inputs_before_and_after_commit(
    store: &LocalNixStore,
    build: &BuildSpec,
    updater: &JobUpdater,
    abort: &mut AbortSignal,
    early_inputs: EarlyBuildInputs,
) -> Result<()> {
    {
        let mut prefetch = updater.phase(JobPhase::Prefetch);
        match crate::proto::prefetch::prefetch_committed_inputs(
            store,
            build,
            updater,
            &early_inputs.uncommitted_input_paths,
        )
        .await
        {
            Ok(fetched) => prefetch.record(fetched.paths, fetched.bytes),
            Err(e) => {
                tracing::debug!(build_id = %build.build_id, error = format!("{e:#}"), "prefetch before the inputs commit failed; the build prefetch retries it");
            }
        }
    }
    let committed = wait_for_inputs_committed(updater, early_inputs.committed, abort).await?;
    if let Err(e) = crate::proto::prefetch::fetch_missing_paths(store, committed, updater).await {
        tracing::debug!(build_id = %build.build_id, error = format!("{e:#}"), "fetch of the committed inputs failed; the build prefetch retries it");
    }
    Ok(())
}

async fn report_building_after_inputs(
    store: &LocalNixStore,
    build: &BuildSpec,
    updater: &JobUpdater,
    abort: &mut AbortSignal,
    early_inputs: Option<EarlyBuildInputs>,
) -> Result<()> {
    if let Some(early_inputs) = early_inputs {
        prefetch_inputs_before_and_after_commit(store, build, updater, abort, early_inputs).await?;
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

#[derive(Clone)]
pub struct JobExecutor {
    pub(crate) store: Arc<LocalNixStore>,
    pub(crate) evaluator: Arc<WorkerEvaluator>,
    repository_cache: Arc<RepositoryCache>,
    pub(crate) gcroots: GcRootKeeper,
    pub(crate) binpath_ssh: String,
    pub(crate) log_limits: crate::executor::log_limit::LogRateLimits,
    pub(crate) log_fetch_from_store: bool,
    pub(crate) host: BuildHost,
    pub(crate) unpack_dir: Arc<WorkerUnpackDir>,
    pub(crate) rust_output_folder: Option<RustOutputFolder>,
    #[cfg(feature = "exec")]
    pub(crate) exec: Option<Arc<ExecHost>>,
    locally_built_unuploaded_derivations: UnreportedBuildMetricsByDerivationPath,
}

impl JobExecutor {
    #[allow(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    pub fn new(
        store: LocalNixStore,
        evaluator: WorkerEvaluator,
        repository_cache: RepositoryCache,
        gcroots: GcRootKeeper,
        binpath_ssh: String,
        log_limits: crate::executor::log_limit::LogRateLimits,
        log_fetch_from_store: bool,
        host: BuildHost,
        unpack_dir: WorkerUnpackDir,
        rust_output_folder: Option<RustOutputFolder>,
    ) -> Self {
        Self {
            store: Arc::new(store),
            evaluator: Arc::new(evaluator),
            repository_cache: Arc::new(repository_cache),
            gcroots,
            binpath_ssh,
            log_limits,
            log_fetch_from_store,
            host,
            unpack_dir: Arc::new(unpack_dir),
            rust_output_folder,
            #[cfg(feature = "exec")]
            exec: None,
            locally_built_unuploaded_derivations: UnreportedBuildMetricsByDerivationPath::default(),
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
        let _gc_root_handles = self.protect_sources_from_gc(&fetched).await;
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
        let drv_reader = self.create_derivation_reader();
        let evaluator = self
            .evaluator
            .evaluator_for_single_evaluation_job_with_own_statistics(Arc::clone(&drv_reader));
        let context = eval_split::SplitContext {
            evaluator: &evaluator,
            store: &self.store,
            gcroots: &self.gcroots,
            drv_reader: &drv_reader,
            job,
            abort,
        };
        if member == eval_split::SplitMember::Companion {
            return eval_split::run_companion(context, updater)
                .await
                .inspect_err(|error| drv_reader.exclude_folders_if_retryable(error));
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

        let _gc_root_handles = self.protect_sources_from_gc(&fetched).await;
        let push = push_inputs(
            updater.concurrent(),
            Arc::clone(&self.store),
            fetched.input_paths,
        );
        let _g = updater.phase(JobPhase::EvalDerivations);
        eval_split::run_primary(context, &fetched.source_path, push, updater)
            .await
            .inspect_err(|error| drv_reader.exclude_folders_if_retryable(error))
    }

    fn create_derivation_reader(&self) -> Arc<FsDrvReader> {
        Arc::new(FsDrvReader::new(
            self.gcroots.clone(),
            Arc::clone(&self.store),
        ))
    }

    async fn protect_sources_from_gc(&self, fetched: &fetch::FetchOutcome) -> Vec<GcRootHandle> {
        let mut gc_root_handles = vec![self.gcroots.add(&fetched.source_path).await];
        for path in &fetched.input_paths {
            gc_root_handles.push(self.gcroots.add(path).await);
        }
        gc_root_handles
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
                    self.ensure_source_in_store(job, local_flake_path, updater)
                        .await?;
                    let _g = updater.phase(JobPhase::EvalDerivations);
                    let drv_reader = self.create_derivation_reader();
                    eval::evaluate_derivations(
                        &self
                            .evaluator
                            .evaluator_for_single_evaluation_job_with_own_statistics(Arc::clone(
                                &drv_reader,
                            )),
                        &drv_reader,
                        job,
                        local_flake_path,
                        updater,
                        &mut abort.clone(),
                    )
                    .await
                    .inspect_err(|error| drv_reader.exclude_folders_if_retryable(error))?;
                }
                FlakeStep::EvaluateDependencyDescriptions(query) => {
                    self.ensure_source_in_store(job, local_flake_path, updater)
                        .await?;
                    let _g = updater.phase(JobPhase::EvalFlake);
                    let drv_reader = self.create_derivation_reader();
                    eval::evaluate_dependency_descriptions(
                        &self
                            .evaluator
                            .evaluator_for_single_evaluation_job_with_own_statistics(Arc::clone(
                                &drv_reader,
                            )),
                        &drv_reader,
                        job,
                        query,
                        local_flake_path,
                        updater,
                        &mut abort.clone(),
                    )
                    .await
                    .inspect_err(|error| drv_reader.exclude_folders_if_retryable(error))?;
                }
            }
        }
        Ok(())
    }

    async fn ensure_source_in_store(
        &self,
        job: &FlakeJob,
        local_flake_path: Option<&str>,
        updater: &mut JobUpdater,
    ) -> Result<()> {
        match eval::required_local_source(&job.source) {
            Some(source) if local_flake_path.is_none() => {
                crate::proto::prefetch::ensure_path(&self.store, source, updater).await
            }
            _ => Ok(()),
        }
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
            &self.repository_cache,
        )
        .await
    }

    pub(super) async fn adopt_realised<'a>(
        &'a self,
        build: &BuildSpec,
        realised: Vec<(String, String)>,
        updater: &mut JobUpdater,
        gc_handles: &mut Vec<GcRootHandle>,
    ) -> Result<Vec<upload::OutputNar<'a>>> {
        if self.log_fetch_from_store {
            build::forward_store_build_log(updater, &build.drv_path, self.log_limits).await;
        }
        for (_, path) in &realised {
            gc_handles.push(self.gcroots.add(path).await);
        }
        let reported = realised_outputs(&realised).await;
        let (metrics, substituted) = match build.kind {
            BuildSpecKind::Build => self
                .locally_built_unuploaded_derivations
                .report_for_outputs_already_in_store(&build.drv_path),
            BuildSpecKind::Substitute | BuildSpecKind::Download => (None, true),
        };
        updater
            .report_build_output(
                build.build_id.clone(),
                reported,
                metrics,
                substituted,
                false,
            )
            .await?;
        Ok(realised
            .into_iter()
            .map(|(_, store_path)| upload::OutputNar {
                build_id: build.build_id.clone(),
                store_path,
                source: nar::NarSource::Path {
                    meta: Some(&*self.store),
                },
            })
            .collect())
    }

    async fn substitute<'a>(
        &'a self,
        job: &mut compute::RunningComputeJob<'_>,
        realised: Vec<(String, String)>,
        missing: &[(String, String)],
    ) -> Result<Vec<upload::OutputNar<'a>>> {
        let build = job.build;
        for (_, path) in &realised {
            job.gc_handles.push(self.gcroots.add(path).await);
        }

        let lookup_wait = job.updater.phase(JobPhase::CacheQueryWait);
        let server_output_entries = job
            .wait_for_output_cache()
            .await
            .map_err(|e| failure::classify_substitute_failure(&build.build_id, e))?;
        drop(lookup_wait);
        let fetched = substitute::substitute_outputs(
            substitute::JobUpdaterIo(job.updater.concurrent()),
            missing,
            &server_output_entries,
            job.updater
                .build_progress(build.build_id.clone(), BuildProgressPhase::Download),
            &mut job.download_tasks,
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
        job.updater
            .report_build_output(build.build_id.clone(), reported, None, true, false)
            .await?;

        let local = realised
            .into_iter()
            .map(|(_, store_path)| upload::OutputNar {
                build_id: build.build_id.clone(),
                store_path,
                source: nar::NarSource::Path {
                    meta: Some(&*self.store),
                },
            });
        let streamed = fetched.into_iter().filter_map(|f| {
            f.nar.map(|raw| upload::OutputNar {
                build_id: build.build_id.clone(),
                store_path: f.store_path,
                source: nar::NarSource::Stream {
                    nar: raw.nar,
                    nar_size: raw.nar_size,
                    nar_hash: raw.nar_hash,
                    references: raw.references,
                    deriver: raw.deriver,
                    ca: raw.ca,
                },
            })
        });
        Ok(local.chain(streamed).collect())
    }

    pub(super) async fn download<'a>(
        &'a self,
        build: &BuildSpec,
        updater: &mut JobUpdater,
    ) -> Result<Vec<upload::OutputNar<'a>>> {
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
            .report_build_output(build.build_id.clone(), reported, None, false, false)
            .await?;
        Ok(vec![upload::OutputNar {
            build_id: build.build_id.clone(),
            store_path,
            source: nar::NarSource::Stream {
                nar: raw.nar,
                nar_size: raw.nar_size,
                nar_hash: raw.nar_hash,
                references: raw.references,
                deriver: raw.deriver,
                ca: raw.ca,
            },
        }])
    }

    pub(super) async fn build_locally<'a>(
        &'a self,
        build: &BuildSpec,
        updater: &mut JobUpdater,
        abort: &mut AbortSignal,
        gc_handles: &mut Vec<GcRootHandle>,
    ) -> Result<Vec<upload::OutputNar<'a>>> {
        updater.report_stage(BuildStage::Build).await?;
        let _build = updater.phase(JobPhase::Build);
        let built = build::build_derivation(
            &self.store,
            build,
            updater,
            abort,
            self.log_limits,
            self.log_fetch_from_store,
            self.host,
            self.rust_output_folder.as_ref(),
        )
        .await?;
        for o in &built.outputs {
            gc_handles.push(self.gcroots.add(&o.store_path).await);
        }
        if !built.substituted {
            self.locally_built_unuploaded_derivations
                .record_built_derivation(&build.drv_path, Some(built.metrics.clone()));
        }
        updater
            .report_build_output(
                build.build_id.clone(),
                built.outputs.clone(),
                Some(built.metrics),
                built.substituted,
                built.used_compile_cache,
            )
            .await
            .map_err(build::BuildError::transient)?;
        if !built.substituted {
            self.locally_built_unuploaded_derivations
                .record_built_derivation(&build.drv_path, None);
        }
        Ok(built
            .outputs
            .into_iter()
            .map(|o| upload::OutputNar {
                build_id: build.build_id.clone(),
                store_path: o.store_path,
                source: nar::NarSource::Path {
                    meta: Some(&*self.store),
                },
            })
            .collect())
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
            crate::exec::job::StoreAccess {
                store: &self.store,
                gcroots: &self.gcroots,
            },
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
            _nar: gradient_wire::traits::NarStream,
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

    fn cached_source_job() -> FlakeJob {
        FlakeJob {
            steps: vec![FlakeStep::EvaluateDependencyDescriptions(Default::default())],
            source: gradient_wire::messages::FlakeSource::Cached {
                store_path: B_OUT.to_owned(),
                commit: None,
            },
            wildcards: Vec::new(),
            timeout_secs: None,
            input_overrides: Vec::new(),
            input_update: None,
            flake_dir: None,
            run_overrides: None,
            nix_evaluation_fetch_url_access: Default::default(),
            nix_channels: None,
            hide_other_evaluations: false,
            project_id: None,
        }
    }

    #[tokio::test]
    async fn a_cached_source_is_downloaded_before_its_packages_are_described() {
        let mut fixture =
            start_fake_daemon_and_updater(*gradient_wire::PROTO_VERSIONS.end(), vec![]).await;
        let gcroots = tempfile::tempdir().unwrap();
        let error = crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone())
            .evaluate_steps(
                &cached_source_job(),
                None,
                &mut fixture.updater,
                &AbortSignal::never(),
            )
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains(B_OUT), "{error:#}");
        assert_eq!(fixture.server.cache_query_paths(), [B_OUT]);
    }

    #[tokio::test]
    async fn a_downloaded_cached_source_is_in_the_store() {
        let source = make_nar_with_cache_metadata(B_OUT, SMALL);
        let mut fixture =
            start_fake_daemon_and_updater(*gradient_wire::PROTO_VERSIONS.end(), vec![source]).await;
        let gcroots = tempfile::tempdir().unwrap();

        crate::worker::test_executor_with_store(gcroots.path(), fixture.store.clone())
            .ensure_source_in_store(&cached_source_job(), None, &mut fixture.updater)
            .await
            .unwrap();

        assert!(fixture.store.has_path(B_OUT).await.unwrap());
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
        B_OUT, C_OUT, FakeGradientServer, SMALL, drv_file, make_nar_with_cache_metadata,
        start_fake_daemon_and_updater, store_path,
    };
    use gradient_wire::JOB_LIMITS_SINCE;

    fn task_waiting_for(
        path: &str,
    ) -> (
        BuildSpec,
        EarlyBuildInputs,
        oneshot::Sender<Vec<CachedPath>>,
    ) {
        let waited_for = drv_file("waited-for", path, &[], &[]);
        let committed_dependency = drv_file("committed", C_OUT, &[], &[]);
        let target = drv_file(
            "target",
            &store_path('9', "target"),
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
        let (sender, committed) = oneshot::channel();
        let early = EarlyBuildInputs {
            uncommitted_input_paths: vec![path.to_owned()],
            committed,
        };
        (task, early, sender)
    }

    #[tokio::test]
    async fn a_waiting_job_prefetches_its_other_inputs_and_builds_after_inputs_committed() {
        let b = make_nar_with_cache_metadata(B_OUT, SMALL);
        let c = make_nar_with_cache_metadata(C_OUT, SMALL);
        let fixture = start_fake_daemon_and_updater(JOB_LIMITS_SINCE, vec![b.clone(), c]).await;
        let (task, early, commit) = task_waiting_for(B_OUT);
        let mut abort = AbortSignal::never();
        let run = report_building_after_inputs(
            &fixture.store,
            &task,
            &fixture.updater,
            &mut abort,
            Some(early),
        );
        tokio::pin!(run);

        tokio::select! {
            () = fixture.server.expect_fetched(&[C_OUT]) => {}
            result = &mut run => panic!("the build ran before its inputs were committed: {result:?}"),
        }
        assert!(!fixture.server.build_started());

        commit.send(vec![b.0]).unwrap();
        run.await.unwrap();

        fixture
            .server
            .wait_for_message_condition(FakeGradientServer::build_started)
            .await;
        assert!(fixture.store.has_path(B_OUT).await.unwrap());
        assert_eq!(fixture.server.cache_query_paths(), Vec::<String>::new());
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
        report_building_after_inputs(&fixture.store, &task, &fixture.updater, &mut abort, None)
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
