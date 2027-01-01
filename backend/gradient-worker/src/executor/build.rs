/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result};
use async_trait::async_trait;
use gradient_derivation::parse_drv;
use gradient_sources::{StoreDaemonError, get_hash_from_path};
use gradient_util::hydra::parse_hydra_product_line;
use gradient_util::store_path::{nix_store_path, strip_store_prefix};
use gradient_wire::messages::{
    BuildFailureKind, BuildOutput, BuildProduct, BuildSpec, BuildSpecKind,
};
use gradient_wire::types::{BuildMetrics, CompileCache};
use harmonia_protocol::daemon::{DaemonError, DaemonResult, ResultLog};
use harmonia_protocol::daemon_wire::types2::{
    BuildMode, BuildResult, BuildResultInner, KeyedBuildResult, SuccessStatus,
};
use harmonia_protocol::log::{ActivityType, Field, LogMessage, ResultType, Verbosity};
use harmonia_protocol::types::ClientOptions;
use harmonia_store_derivation::derivation::BasicDerivation;
use harmonia_store_derivation::derived_path::{DerivedPath, OutputSpec, SingleDerivedPath};
use harmonia_store_path::StorePath;
use harmonia_store_remote::DaemonStore as _;
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::Path;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

use crate::compiler_cache::{
    COMPILER_OUTPUT_MOUNT_PATH, CompilerOutputCopy, RustOutputFolder, cargo_saved_output_script,
    hash_without_source_version, input_store_paths, is_valid_folder_name, with_post_hook,
};
use crate::executor::watchdog::{Watchdog, Watched};
use crate::nix::store::{LocalNixStore, PreparedSandboxConnection};
use crate::proto::job::JobUpdater;

use super::build_metrics::{
    BuildHost, RUNNING_BUILDS, ResourceUsage, build_cores_for, build_metrics,
};
use super::capped_regular_file_below_trusted_root_reader::{
    SizeCappedNoFollowReadError, open_regular_file_below_root_and_read_at_most_max_bytes,
};
use super::compute::{RunningComputeJob, Step};
pub use super::failure::BuildError;
use super::failure::{classify_build_error, upload_to_cache_hint};
use super::fully_realised;
use crate::executor::unless_aborted;

const SANDBOX_REMOVAL_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

fn build_local_nix_daemon_client_options(build_cores: Option<NonZeroU32>) -> ClientOptions {
    let mut opts = ClientOptions::default();
    opts.verbose_build = Verbosity::Talkative;
    opts.verbosity = Verbosity::Notice;
    opts.use_substitutes = false;
    opts.build_cores = build_cores.map_or(0, NonZeroU32::get);
    opts.other_settings.insert("builders".into(), "".into());
    opts.other_settings.insert("build-hook".into(), "".into());
    opts
}

fn job_core_count(task: &BuildSpec, host: BuildHost) -> u32 {
    build_cores_for(
        task.build_cores,
        host.build_cores,
        crate::metrics::host_static().cpu_count,
    )
}

pub(super) fn job_nix_client_options(task: &BuildSpec, host: BuildHost) -> ClientOptions {
    build_local_nix_daemon_client_options(NonZeroU32::new(job_core_count(task, host)))
}

pub(super) struct IncrementalBuildInputs {
    drv_store_path: StorePath,
    drv: BasicDerivation,
    copy: CompilerOutputCopy,
    save_to: Option<String>,
}

pub(super) struct ParsedDerivation {
    pub(super) drv: gradient_derivation::Derivation,
    request: [DerivedPath; 1],
}

impl ParsedDerivation {
    pub(super) async fn load(task: &BuildSpec) -> Result<Self> {
        let path = nix_store_path(&task.drv_path);
        debug!(drv = %path, "building derivation locally");

        let drv_bytes = match &task.drv_bytes {
            Some(drv_bytes) => drv_bytes.clone(),
            None => tokio::fs::read(&path)
                .await
                .with_context(|| format!("read .drv file: {}", path))?,
        };

        let drv = parse_drv(&drv_bytes).with_context(|| format!("parse .drv file: {}", path))?;

        let drv_store_path = StorePath::from_base_path(strip_store_prefix(&path))
            .map_err(|cause| StoreDaemonError::InvalidStorePath { path, cause })?;

        Ok(Self {
            drv,
            request: [DerivedPath::Built {
                drv_path: Arc::new(SingleDerivedPath::Opaque(drv_store_path)),
                outputs: OutputSpec::All,
            }],
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    pub(super) async fn realize(
        &self,
        store: &LocalNixStore,
        updater: &mut JobUpdater,
        drv_path: &str,
        max_silent_secs: Option<u64>,
        abort: &mut super::AbortSignal,
        log_limits: crate::executor::log_limit::LogRateLimits,
        options: &ClientOptions,
        prepared_sandbox: Option<PreparedSandboxConnection>,
    ) -> Result<BuildResult, BuildError> {
        let has_prepared_sandbox = prepared_sandbox.is_some();
        let prepared_connection = match prepared_sandbox {
            Some(prepared) => prepared.take_daemon_connection().await,
            None => None,
        };

        debug!(
            drv = %drv_path,
            platform = %self.drv.system,
            builder = %self.drv.builder,
            outputs = ?self.drv.outputs.iter().map(|o| &o.name).collect::<Vec<_>>(),
            input_drvs = self.drv.input_derivations.len(),
            input_srcs = self.drv.input_sources.len(),
            env_keys = ?self.drv.environment.keys().collect::<Vec<_>>(),
            "asking nix-daemon to build derivation"
        );

        let mut guard = match prepared_connection {
            Some(connection) => connection,
            None => {
                let mut connection = store.acquire().await.map_err(BuildError::transient)?;
                connection
                    .execute(|client| async move { client.set_options(options).await })
                    .await
                    .map_err(|e| {
                        BuildError::transient(anyhow::anyhow!(
                            "set_options failed for {}: {}",
                            drv_path,
                            e
                        ))
                    })?;
                connection
            }
        };

        // The connection is marked broken on abort or timeout. The nix-daemon is killing the
        // in-flight build only once its socket closes.
        let request = &self.request;
        let end = guard
            .execute(|client| async move {
                let logs = client.build_paths_with_results(request, BuildMode::Normal);
                forward_build_logs_until_done(
                    logs,
                    updater,
                    drv_path,
                    max_silent_secs,
                    abort,
                    log_limits,
                )
                .await
            })
            .await
            .map_err(|e| {
                BuildError::transient(anyhow::anyhow!(
                    "build_paths_with_results failed for {}: {}",
                    drv_path,
                    e
                ))
            })?;
        if !matches!(end, BuildEnd::Completed(_)) {
            guard.mark_broken();
        } else if has_prepared_sandbox {
            let removed = guard.execute(|client| async move { client.prepare_sandbox(None).await });
            let removed = tokio::time::timeout(SANDBOX_REMOVAL_TIMEOUT, removed).await;
            if !matches!(removed, Ok(Ok(_))) {
                debug!(drv = %drv_path, ?removed, "the daemon did not confirm the removal of the unused sandbox; its connection is closed");
            }
        }
        single_result(end.build_end_to_result(drv_path)?, drv_path)
    }

    pub(super) async fn rewrite_with_saved_output(
        &self,
        output_folder: &RustOutputFolder,
        cache: &CompileCache,
        drv_path: &str,
        abort: &super::AbortSignal,
    ) -> Result<Option<IncrementalBuildInputs>, BuildError> {
        let mut folder_names = cache.read_folder_names.iter().chain(&cache.save_folder);
        if !folder_names.all(|name| is_valid_folder_name(name)) {
            warn!(drv = %drv_path, "the server sent an invalid folder name for the compile cache, building without it");
            return Ok(None);
        }
        let drv_store_path = StorePath::from_base_path(strip_store_prefix(drv_path))
            .map_err(BuildError::transient)?;
        let drv_name = drv_store_path.name().to_string();
        let name = drv_name.strip_suffix(".drv").unwrap_or(&drv_name);
        let inputs = input_store_paths(&self.drv, |path| {
            parse_drv(&std::fs::read(path).with_context(|| format!("read .drv file: {path}"))?)
        })
        .map_err(BuildError::transient)?;
        let Some(inputs) = inputs else {
            return Ok(None);
        };
        let script = cargo_saved_output_script(COMPILER_OUTPUT_MOUNT_PATH, cache.incremental);
        let package = hash_without_source_version(&self.drv, name, &inputs, &script);
        let Some(drv) =
            with_post_hook(&self.drv, name, inputs, &script).map_err(BuildError::transient)?
        else {
            return Ok(None);
        };
        let folder_of = |name: &String| format!("{name}-{package}");
        let start_from: Vec<String> = cache.read_folder_names.iter().map(folder_of).collect();
        let save_to = cache.save_folder.as_ref().map(folder_of);
        let copy = unless_aborted(
            abort,
            output_folder.copy_latest_saved_output(&start_from, save_to.as_deref()),
        )
        .await
        .map_err(|_| BuildError::aborted(drv_path))?
        .map_err(BuildError::transient)?;
        Ok(Some(IncrementalBuildInputs {
            drv_store_path,
            drv,
            copy,
            save_to,
        }))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    pub(super) async fn realize_with_saved_output(
        &self,
        inputs: &IncrementalBuildInputs,
        store: &LocalNixStore,
        updater: &mut JobUpdater,
        drv_path: &str,
        max_silent_secs: Option<u64>,
        abort: &mut super::AbortSignal,
        log_limits: crate::executor::log_limit::LogRateLimits,
        mut options: ClientOptions,
    ) -> Result<BuildResult, BuildError> {
        let IncrementalBuildInputs {
            drv_store_path,
            drv,
            copy,
            ..
        } = inputs;
        options.other_settings.insert(
            "extra-sandbox-paths".into(),
            format!(
                "{COMPILER_OUTPUT_MOUNT_PATH}={}",
                copy.mounted_folder().display()
            )
            .into(),
        );
        let end = async {
            let mut client = store.open_unshared_connection().await?;
            client.set_options(&options).await?;
            for input in &drv.inputs {
                client.add_temp_root(input).await?;
            }
            forward_build_logs_until_done(
                client.build_derivation(drv_store_path, drv, BuildMode::Normal),
                updater,
                drv_path,
                max_silent_secs,
                abort,
                log_limits,
            )
            .await
        }
        .await
        .map_err(|e: DaemonError| {
            BuildError::transient(anyhow::anyhow!(
                "build_derivation failed for {drv_path}: {e}"
            ))
        })?;

        end.build_end_to_result(drv_path)
    }

    pub(super) async fn outputs(
        &self,
        result: BuildResultInner,
        oom_kills: Option<u64>,
        updater: &mut JobUpdater,
        drv_path: &str,
        log_fetch_from_store: bool,
        log_limits: crate::executor::log_limit::LogRateLimits,
    ) -> Result<(Vec<BuildOutput>, bool), BuildError> {
        match result {
            BuildResultInner::Success(s) => {
                info!(drv = %drv_path, "build succeeded");
                let pairs = output_pairs_from_built_or_drv(&s.built_outputs, &self.drv);
                if pairs.is_empty() {
                    return Err(BuildError::permanent(anyhow::anyhow!(
                        "build of {} reported success but produced no recordable outputs - \
                         the daemon returned no built_outputs and the .drv carries no \
                         input-addressed paths to recover (likely a content-addressed or \
                         deferred-output derivation built against an old protocol)",
                        drv_path
                    )));
                }
                let substituted = s.built_outputs.is_empty();
                if substituted {
                    debug!(
                        drv = %drv_path,
                        recovered = pairs.len(),
                        "daemon returned empty built_outputs (output already valid or legacy \
                         protocol); recovering input-addressed/FOD paths from .drv"
                    );
                    if log_fetch_from_store {
                        forward_store_build_log(updater, drv_path, log_limits).await;
                    }
                }
                let mut outputs = Vec::with_capacity(pairs.len());
                for (output_name, store_path_str) in pairs {
                    let (hash, _package) = get_hash_from_path(store_path_str.clone())
                        .with_context(|| format!("parse output path: {}", store_path_str))
                        .map_err(BuildError::permanent)?;
                    let products = load_products(&store_path_str).await;
                    outputs.push(BuildOutput {
                        name: output_name,
                        store_path: store_path_str,
                        hash,
                        nar_size: None,
                        nar_hash: None,
                        products,
                    });
                }
                Ok((outputs, substituted))
            }

            BuildResultInner::Failure(f) => {
                let msg = String::from_utf8_lossy(&f.error_msg).to_string();
                warn!(drv = %drv_path, error = %msg, "build failed");
                let kind = classify_build_error(&msg, oom_kills);
                let mut error = gradient_sources::strip_nix_log_tail(&msg);
                if let Some(file) = self.drv.manual_file() {
                    error = format!("{}\n\n{}", error.trim_end(), upload_to_cache_hint(&file));
                }
                Err(BuildError::new(kind, anyhow::anyhow!("{error}")))
            }
        }
    }
}

fn single_result(
    results: Vec<KeyedBuildResult>,
    drv_path: &str,
) -> Result<BuildResult, BuildError> {
    results
        .into_iter()
        .next()
        .map(|keyed| keyed.result)
        .ok_or_else(|| {
            BuildError::transient(anyhow::anyhow!(
                "nix-daemon returned no build result for {drv_path}"
            ))
        })
}

/// The daemon's `built_outputs` is authoritative for CA and deferred outputs. An empty map is
/// falling back to the `.drv` output paths, which is correct for input-addressed drvs and FODs.
/// Old protocols and already-valid FOD outputs are both producing an empty map. Empty CA paths
/// are skipped, and the caller is failing the build when no pairs survive.
fn output_pairs_from_built_or_drv(
    built_outputs: &BTreeMap<
        harmonia_store_derivation::derived_path::OutputName,
        harmonia_store_derivation::realisation::UnkeyedRealisation,
    >,
    drv: &gradient_derivation::Derivation,
) -> Vec<(String, String)> {
    if !built_outputs.is_empty() {
        return built_outputs
            .iter()
            .map(|(name, real)| (name.to_string(), format!("/nix/store/{}", real.out_path)))
            .collect();
    }
    drv.outputs
        .iter()
        .filter(|o| !o.path.is_empty())
        .map(|o| (o.name.clone(), o.path.clone()))
        .collect()
}

const MAX_HYDRA_BUILD_PRODUCTS_SIZE_BYTES: u64 = 1024 * 1024;

pub(super) async fn load_products(store_path: &str) -> Vec<BuildProduct> {
    let read = open_regular_file_below_root_and_read_at_most_max_bytes(
        Path::new(store_path),
        Path::new("nix-support/hydra-build-products"),
        MAX_HYDRA_BUILD_PRODUCTS_SIZE_BYTES,
    )
    .await;
    let content = match read {
        Ok(bytes) => String::from_utf8(bytes).map_err(|error| error.to_string()),
        Err(SizeCappedNoFollowReadError::FileOrAncestorDirectoryNotFound { .. }) => {
            return Vec::new();
        }
        Err(error) => Err(error.to_string()),
    };
    let content = match content {
        Ok(content) => content,
        Err(error) => {
            warn!(output = %store_path, %error, "Ignoring the file for the build artifact of the output");
            return Vec::new();
        }
    };
    let mut products = Vec::new();
    for line in content.lines() {
        if let Some((file_type, subtype, path)) = parse_hydra_product_line(line) {
            if !is_build_product_path_inside_build_output_store_path(store_path, &path).await {
                warn!(output = %store_path, product = %path, "Ignore a build artifact outside the output.");
                continue;
            }
            let name = std::path::Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_owned)
                .unwrap_or_else(|| path.clone());
            let size = tokio::fs::metadata(&path).await.ok().map(|m| m.len());
            products.push(BuildProduct {
                file_type,
                subtype,
                name,
                path,
                size,
            });
        }
    }
    products
}

async fn is_build_product_path_inside_build_output_store_path(output: &str, path: &str) -> bool {
    let product = std::path::Path::new(path);
    let lexically_inside = product.starts_with(output)
        && !product
            .components()
            .any(|c| c == std::path::Component::ParentDir);
    if !lexically_inside {
        return false;
    }
    match (
        tokio::fs::canonicalize(output).await,
        tokio::fs::canonicalize(product).await,
    ) {
        (Ok(output), Ok(product)) => product.starts_with(output),
        (_, Err(e)) => e.kind() == std::io::ErrorKind::NotFound,
        (Err(_), Ok(_)) => false,
    }
}

pub struct LocalBuildResult {
    pub outputs: Vec<BuildOutput>,
    pub metrics: BuildMetrics,
    pub substituted: bool,
    pub used_compile_cache: bool,
    pub built_now: bool,
}

impl LocalBuildResult {
    pub(super) fn output_paths(&self) -> Vec<String> {
        self.outputs
            .iter()
            .map(|output| output.store_path.clone())
            .collect()
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "arg-heavy; refactor tracked in #503"
)]
pub async fn build_derivation(
    store: &LocalNixStore,
    task: &BuildSpec,
    updater: &mut JobUpdater,
    abort: &mut super::AbortSignal,
    log_limits: crate::executor::log_limit::LogRateLimits,
    log_fetch_from_store: bool,
    host: BuildHost,
    rust_output_folder: Option<&RustOutputFolder>,
    prepared_sandbox: Option<PreparedSandboxConnection>,
) -> Result<LocalBuildResult, BuildError> {
    let parsed = ParsedDerivation::load(task)
        .await
        .map_err(BuildError::transient)?;
    SharedLocalBuildInputs {
        parsed,
        store,
        task,
        log_limits,
        log_fetch_from_store,
        host,
        rust_output_folder,
    }
    .build_with_cached_retry(prepared_sandbox, updater, abort)
    .await
}

struct SharedLocalBuildInputs<'a> {
    parsed: ParsedDerivation,
    store: &'a LocalNixStore,
    task: &'a BuildSpec,
    log_limits: crate::executor::log_limit::LogRateLimits,
    log_fetch_from_store: bool,
    host: BuildHost,
    rust_output_folder: Option<&'a RustOutputFolder>,
}

impl SharedLocalBuildInputs<'_> {
    async fn build_with_cached_retry(
        &self,
        prepared_sandbox: Option<PreparedSandboxConnection>,
        updater: &mut JobUpdater,
        abort: &mut super::AbortSignal,
    ) -> Result<LocalBuildResult, BuildError> {
        let drv_path = &self.task.drv_path;
        let (Some(output_folder), Some(cache)) =
            (self.rust_output_folder, &self.task.compile_cache)
        else {
            return self
                .build_package_once(None, prepared_sandbox, updater, abort)
                .await;
        };
        let inputs = match self
            .parsed
            .rewrite_with_saved_output(output_folder, cache, drv_path, abort)
            .await
        {
            Err(error) if error.kind != BuildFailureKind::Aborted => {
                warn!(drv = %drv_path, %error, "failed to prepare the saved compiler files, building without them");
                None
            }
            inputs => inputs?,
        };
        let Some(inputs) = inputs else {
            return self
                .build_package_once(None, prepared_sandbox, updater, abort)
                .await;
        };
        drop(prepared_sandbox);

        let result = self
            .build_package_once(Some(&inputs), None, updater, abort)
            .await;
        let IncrementalBuildInputs { copy, save_to, .. } = inputs;
        let untouched = copy.compile_cache_untouched();
        match result {
            Ok(mut built) if built.used_compile_cache && !untouched => {
                built.used_compile_cache = copy.was_restored_from_saved_build();
                if let Err(error) = copy.save().await {
                    warn!(drv = %drv_path, error = %format!("{error:#}"), "failed to save the compiler files of the build");
                }
                return Ok(built);
            }
            Ok(mut built) => {
                copy.discard_private_copy().await;
                built.used_compile_cache = false;
                return Ok(built);
            }
            Err(error) => {
                copy.discard_private_copy().await;
                if untouched || error.kind == BuildFailureKind::Aborted {
                    return Err(error);
                }
            }
        }

        updater
            .send_log_chunk(LOG_SAVED_COMPILER_FILES_FAILED_REBUILD.to_vec())
            .await;
        let built = self.build_package_once(None, None, updater, abort).await?;
        if let Some(save_to) = save_to
            && let Err(error) = output_folder.delete_saved_output(&save_to).await
        {
            warn!(drv = %drv_path, error = %format!("{error:#}"), "failed to delete the saved compiler files that made a build fail");
        }
        Ok(built)
    }

    async fn build_package_once(
        &self,
        inputs: Option<&IncrementalBuildInputs>,
        prepared_sandbox: Option<PreparedSandboxConnection>,
        updater: &mut JobUpdater,
        abort: &mut super::AbortSignal,
    ) -> Result<LocalBuildResult, BuildError> {
        let task = self.task;
        let cores = job_core_count(task, self.host);
        let options = job_nix_client_options(task, self.host);
        let running = RUNNING_BUILDS.start(&updater.job_id, &task.drv_path);
        let realize = async {
            match inputs {
                Some(inputs) => {
                    self.parsed
                        .realize_with_saved_output(
                            inputs,
                            self.store,
                            updater,
                            &task.drv_path,
                            task.max_silent_secs,
                            abort,
                            self.log_limits,
                            options,
                        )
                        .await
                }
                None => {
                    self.parsed
                        .realize(
                            self.store,
                            updater,
                            &task.drv_path,
                            task.max_silent_secs,
                            abort,
                            self.log_limits,
                            &options,
                            prepared_sandbox,
                        )
                        .await
                }
            }
        };

        let started = std::time::Instant::now();
        let realized = match task.timeout_secs.map(std::time::Duration::from_secs) {
            Some(d) => tokio::time::timeout(d, realize).await.unwrap_or_else(|_| {
                Err(BuildError::timeout(anyhow::anyhow!(
                    "build exceeded wall-clock timeout of {}s",
                    d.as_secs()
                )))
            }),
            None => realize.await,
        };

        let usage = realized
            .as_ref()
            .map(ResourceUsage::from)
            .unwrap_or_default();
        let metrics = build_metrics(
            usage,
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            self.host,
            cores,
            &running,
        );
        drop(running);
        let result = realized.map_err(|e| e.with_metrics(metrics.clone()))?;
        let built_now = matches!(
            &result.inner,
            BuildResultInner::Success(success) if success.status == SuccessStatus::Built
        );
        let (outputs, substituted) = self
            .parsed
            .outputs(
                result.inner,
                result.oom_kills,
                updater,
                &task.drv_path,
                self.log_fetch_from_store,
                self.log_limits,
            )
            .await
            .map_err(|e| e.with_metrics(metrics.clone()))?;
        Ok(LocalBuildResult {
            outputs,
            metrics,
            substituted,
            used_compile_cache: inputs.is_some() && built_now,
            built_now,
        })
    }
}

pub(super) async fn forward_store_build_log(
    updater: &mut JobUpdater,
    drv_path: &str,
    log_limits: crate::executor::log_limit::LogRateLimits,
) {
    let max_bytes = log_limits.burst_bytes_per_min;
    let drv = drv_path.to_owned();
    let read = tokio::task::spawn_blocking(move || {
        crate::nix::log::read_store_build_log(&crate::nix::log::nix_log_dir(), &drv, max_bytes)
    })
    .await;
    let log = match read {
        Ok(Ok(Some(log))) if !log.text.is_empty() => log,
        Ok(Ok(_)) => {
            debug!(drv = %drv_path, "no stored nix build log for already-built derivation");
            return;
        }
        Ok(Err(e)) => {
            debug!(drv = %drv_path, error = %e, "failed to read stored nix build log");
            return;
        }
        Err(e) => {
            debug!(drv = %drv_path, error = %e, "stored nix build log reader ended early");
            return;
        }
    };
    updater.send_log_chunk(log.text).await;
    if log.truncated {
        let note = format!(
            "\x1b[0m[gradient: stored build log truncated at {max_bytes} bytes (rate limit for the log)]\n"
        );
        updater.send_log_chunk(note.into_bytes()).await;
    }
    debug!(drv = %drv_path, truncated = log.truncated, "forwarded stored nix build log for already-built derivation");
}

const LOG_SAVED_COMPILER_FILES_FAILED_REBUILD: &[u8] =
    b"\x1b[0m[gradient: the build with the compile cache failed, building again without the cache]\n";

const LOG_PAUSED: &[u8] =
    b"\x1b[0m[gradient: log paused, the build can write output faster than the rate limit for the log]\n";

fn log_resumed(skipped_lines: u64) -> String {
    format!(
        "\x1b[0m[gradient: log resumed, the rate limit for the log dropped {skipped_lines} lines]\n"
    )
}

#[derive(Default)]
struct LogStreamStats {
    total_msgs: u64,
    forwarded_lines: u64,
    forwarded_bytes: u64,
}

enum BuildEnd<T> {
    Completed(T),
    Aborted,
    Timeout(anyhow::Error),
}

impl<T> BuildEnd<T> {
    fn build_end_to_result(self, drv_path: &str) -> Result<T, BuildError> {
        match self {
            Self::Completed(value) => Ok(value),
            Self::Aborted => Err(BuildError::aborted(drv_path)),
            Self::Timeout(e) => Err(BuildError::timeout(e)),
        }
    }
}

async fn forward_build_logs_until_done<T>(
    logs: impl ResultLog<Output = DaemonResult<T>>,
    updater: &mut JobUpdater,
    drv_path: &str,
    max_silent_secs: Option<u64>,
    abort: &mut super::AbortSignal,
    log_limits: crate::executor::log_limit::LogRateLimits,
) -> DaemonResult<BuildEnd<T>> {
    let silent = max_silent_secs.map(std::time::Duration::from_secs);
    let mut logs = pin!(logs);
    match drain_build_logs_with_timeout(logs.as_mut(), updater, silent, abort, log_limits).await {
        Ok(DrainOutcome::Completed(stats)) => {
            log_stream_summary(&stats, drv_path);
            Ok(BuildEnd::Completed(logs.await?))
        }
        Ok(DrainOutcome::Aborted) => Ok(BuildEnd::Aborted),
        Err(e) => Ok(BuildEnd::Timeout(e)),
    }
}

enum DrainOutcome {
    Completed(LogStreamStats),
    Aborted,
}

async fn drain_build_logs_with_timeout<S>(
    mut logs: Pin<&mut S>,
    updater: &mut JobUpdater,
    silent: Option<std::time::Duration>,
    abort: &mut super::AbortSignal,
    log_limits: crate::executor::log_limit::LogRateLimits,
) -> Result<DrainOutcome>
where
    S: futures::Stream<Item = LogMessage>,
{
    use crate::executor::log_limit::{Admission, LogRateLimiter};
    let mut stats = LogStreamStats::default();
    let mut limiter = LogRateLimiter::from(log_limits);
    let started = std::time::Instant::now();
    let mut watchdog = Watchdog::new(tokio::time::Instant::now(), None, silent);
    loop {
        let msg = match watchdog.next(&mut logs, abort).await {
            Watched::Item(msg) => msg,
            Watched::End => break,
            Watched::Aborted => return Ok(DrainOutcome::Aborted),
            Watched::Silent(silent) => anyhow::bail!(
                "build produced no output for {}s (maxSilent exceeded)",
                silent.as_secs()
            ),
            Watched::TotalExceeded(total) => {
                anyhow::bail!("build exceeded wall-clock timeout of {}s", total.as_secs())
            }
        };
        stats.total_msgs += 1;
        if let Some(line) = log_message_to_text(&msg) {
            watchdog.saw_output();
            let len = line.len();
            match limiter.admit(len as u64, started.elapsed().as_secs_f64()) {
                Admission::Forward => {}
                Admission::Skipped => continue,
                Admission::Paused => {
                    updater.send_log_chunk(LOG_PAUSED.to_vec()).await;
                    warn!("build log rate limit exceeded; pausing the log");
                    continue;
                }
                Admission::Resumed { skipped_lines } => {
                    updater
                        .send_log_chunk(log_resumed(skipped_lines).into_bytes())
                        .await;
                }
            }
            updater.send_log_chunk(line.into_bytes()).await;
            stats.forwarded_lines += 1;
            stats.forwarded_bytes += len as u64;
        }
    }
    Ok(DrainOutcome::Completed(stats))
}

fn log_stream_summary(stats: &LogStreamStats, drv_path: &str) {
    info!(
        drv = %drv_path,
        daemon_messages = stats.total_msgs,
        forwarded_lines = stats.forwarded_lines,
        forwarded_bytes = stats.forwarded_bytes,
        "build log stream drained"
    );

    if stats.total_msgs == 0 {
        warn!(drv = %drv_path, "daemon emitted zero LogMessages during build");
    }
}

fn is_orchestration_activity(activity_type: ActivityType, text: &str) -> bool {
    match activity_type {
        ActivityType::Build | ActivityType::Builds => true,
        ActivityType::Unknown => text.starts_with("querying info about missing paths"),
        _ => false,
    }
}

fn log_message_to_text(msg: &LogMessage) -> Option<String> {
    match msg {
        LogMessage::Message(m) => {
            let s = String::from_utf8_lossy(&m.text);
            if s.is_empty() {
                return None;
            }
            Some(format!("{s}\n"))
        }

        LogMessage::StartActivity(a) => {
            let s = String::from_utf8_lossy(&a.text);
            if s.is_empty() || is_orchestration_activity(a.activity_type, &s) {
                return None;
            }
            Some(format!("{s}\n"))
        }

        LogMessage::Result(r)
            if matches!(
                r.result_type,
                ResultType::BuildLogLine | ResultType::PostBuildLogLine
            ) =>
        {
            r.fields.iter().find_map(|f| match f {
                Field::String(b) => {
                    let s = String::from_utf8_lossy(b);
                    if s.is_empty() {
                        return None;
                    }
                    Some(format!("{s}\n"))
                }
                _ => None,
            })
        }
        _ => None,
    }
}

pub(super) struct Build;

#[async_trait]
impl Step for Build {
    async fn before_first_step(&self, job: &mut RunningComputeJob<'_>) -> Result<()> {
        if job.build.kind == BuildSpecKind::Substitute {
            job.start_output_cache_lookup();
        }
        let early_inputs = job.early_inputs.take();
        job.prior_build_result = job
            .executor
            .build_before_or_after_inputs_commit(
                job.build,
                job.updater,
                &mut job.abort,
                early_inputs,
                &mut job.gc_handles,
                &mut job.output_upload,
            )
            .await?;
        Ok(())
    }

    async fn run(&self, job: &mut RunningComputeJob<'_>) -> Result<()> {
        let (executor, build) = (job.executor, job.build);
        let prior_build_result = job.prior_build_result.take();
        let (realised, missing) = job.local_output_presence().await;
        let outputs = if let Some(built) = prior_build_result {
            executor
                .finish_local_build(build, built, job.updater, &mut job.gc_handles)
                .await?
        } else if fully_realised(&realised, &missing) {
            executor
                .adopt_realised(build, realised, job.updater, &mut job.gc_handles)
                .await?
        } else {
            match build.kind {
                BuildSpecKind::Substitute => executor.substitute(job, realised, &missing).await?,
                BuildSpecKind::Download => executor.download(build, job.updater).await?,
                BuildSpecKind::Build => {
                    executor
                        .build_locally(build, job.updater, &mut job.abort, &mut job.gc_handles)
                        .await?
                }
            }
        };
        job.output_store_paths = (build.kind != BuildSpecKind::Substitute)
            .then(|| outputs.iter().map(|o| o.store_path.clone()).collect());
        job.outputs = outputs;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harmonia_protocol::log::{Activity, ActivityResult, Message};

    fn start_activity(activity_type: ActivityType, text: &'static str) -> LogMessage {
        LogMessage::StartActivity(Activity {
            fields: vec![],
            id: 1,
            level: Verbosity::Info,
            parent: 0,
            text: text.into(),
            activity_type,
        })
    }

    #[test]
    fn daemon_build_options_clear_builders_and_build_hook() {
        let opts = build_local_nix_daemon_client_options(NonZeroU32::new(4));
        for setting in ["builders", "build-hook"] {
            assert_eq!(
                opts.other_settings.get(setting),
                Some(&harmonia_protocol::types::DaemonString::new()),
                "{setting}"
            );
        }
        assert_eq!(opts.build_cores, 4);
        assert!(!opts.use_substitutes);
    }

    #[test]
    fn drops_build_announcement_activity() {
        let msg = start_activity(ActivityType::Build, "building '/nix/store/xxxx-foo.drv'");
        assert_eq!(log_message_to_text(&msg), None);
    }

    #[test]
    fn drops_missing_paths_query_summary() {
        let msg = start_activity(ActivityType::Unknown, "querying info about missing paths");
        assert_eq!(log_message_to_text(&msg), None);
    }

    #[test]
    fn keeps_copy_to_store_activity() {
        let msg = start_activity(
            ActivityType::Unknown,
            "copying '/nix/store/xxxx' to the store",
        );
        assert_eq!(
            log_message_to_text(&msg).as_deref(),
            Some("copying '/nix/store/xxxx' to the store\n")
        );
    }

    #[test]
    fn keeps_builder_output_line() {
        let msg = LogMessage::Result(ActivityResult {
            fields: vec![Field::String("hello from builder".into())],
            id: 1,
            result_type: ResultType::BuildLogLine,
        });
        assert_eq!(
            log_message_to_text(&msg).as_deref(),
            Some("hello from builder\n")
        );
    }

    #[test]
    fn keeps_error_messages() {
        let msg = LogMessage::Message(Message {
            level: Verbosity::Error,
            text: "error: build failed".into(),
        });
        assert_eq!(
            log_message_to_text(&msg).as_deref(),
            Some("error: build failed\n")
        );
    }

    fn drv_with_outputs(outputs: Vec<(&str, &str)>) -> gradient_derivation::Derivation {
        gradient_derivation::Derivation {
            outputs: outputs
                .into_iter()
                .map(|(name, path)| gradient_derivation::DerivationOutput {
                    name: name.to_string(),
                    path: path.to_string(),
                    hash_algo: String::new(),
                    hash: String::new(),
                })
                .collect(),
            input_derivations: vec![],
            input_sources: vec![],
            system: String::new(),
            builder: String::new(),
            args: vec![],
            environment: std::collections::HashMap::new(),
        }
    }

    fn realisation(out_path: &str) -> harmonia_store_derivation::realisation::UnkeyedRealisation {
        let base = out_path.strip_prefix("/nix/store/").unwrap_or(out_path);
        harmonia_store_derivation::realisation::UnkeyedRealisation {
            out_path: harmonia_store_path::StorePath::from_base_path(base).unwrap(),
            signatures: std::collections::BTreeSet::new(),
        }
    }

    #[test]
    fn output_pairs_use_built_outputs_when_daemon_returned_them() {
        let mut built = BTreeMap::new();
        built.insert(
            "out".parse().unwrap(),
            realisation("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo"),
        );
        let drv = drv_with_outputs(vec![(
            "out",
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-foo",
        )]);

        let pairs = output_pairs_from_built_or_drv(&built, &drv);
        assert_eq!(
            pairs,
            vec![(
                "out".to_string(),
                "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo".to_string()
            )]
        );
    }

    #[test]
    fn output_pairs_recover_from_drv_when_built_outputs_empty() {
        let built = BTreeMap::new();
        let drv = drv_with_outputs(vec![
            ("out", "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo"),
            ("dev", "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-foo-dev"),
        ]);

        let mut pairs = output_pairs_from_built_or_drv(&built, &drv);
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                (
                    "dev".to_string(),
                    "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-foo-dev".to_string()
                ),
                (
                    "out".to_string(),
                    "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo".to_string()
                ),
            ]
        );
    }

    #[test]
    fn output_pairs_skip_drv_outputs_with_empty_path() {
        let built = BTreeMap::new();
        let drv = drv_with_outputs(vec![
            ("out", "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo"),
            ("ca-out", ""),
        ]);

        let pairs = output_pairs_from_built_or_drv(&built, &drv);
        assert_eq!(
            pairs,
            vec![(
                "out".to_string(),
                "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo".to_string()
            )]
        );
    }

    #[test]
    fn output_pairs_returns_empty_for_pure_ca_drv_without_realisation() {
        let built = BTreeMap::new();
        let drv = drv_with_outputs(vec![("out", ""), ("dev", "")]);

        let pairs = output_pairs_from_built_or_drv(&built, &drv);
        assert!(pairs.is_empty());
    }

    #[tokio::test]
    async fn load_products_returns_empty_when_file_absent() {
        let dir = tempfile::tempdir().unwrap();
        let products = load_products(dir.path().to_str().unwrap()).await;
        assert!(products.is_empty());
    }

    #[tokio::test]
    async fn load_products_returns_no_products_when_hydra_build_products_is_symlink_to_dev_zero() {
        let dir = tempfile::tempdir().unwrap();
        let support = dir.path().join("nix-support");
        tokio::fs::create_dir_all(&support).await.unwrap();
        tokio::fs::symlink("/dev/zero", support.join("hydra-build-products"))
            .await
            .unwrap();

        let products = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            load_products(dir.path().to_str().unwrap()),
        )
        .await
        .expect("a device is refused without reading it");

        assert!(products.is_empty(), "{products:?}");
    }

    #[tokio::test]
    async fn load_products_returns_no_products_when_nix_support_symlink_target_directory_has_valid_products_file()
     {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let report_path = dir.path().join("index.html");
        tokio::fs::write(&report_path, b"<html></html>")
            .await
            .unwrap();
        tokio::fs::write(
            elsewhere.path().join("hydra-build-products"),
            format!("file html {}", report_path.display()),
        )
        .await
        .unwrap();
        tokio::fs::symlink(elsewhere.path(), dir.path().join("nix-support"))
            .await
            .unwrap();

        let products = load_products(dir.path().to_str().unwrap()).await;

        assert!(products.is_empty(), "{products:?}");
    }

    #[tokio::test]
    async fn load_products_parses_hydra_lines() {
        let dir = tempfile::tempdir().unwrap();
        let support = dir.path().join("nix-support");
        tokio::fs::create_dir_all(&support).await.unwrap();
        let report_path = dir.path().join("index.html");
        tokio::fs::write(&report_path, b"<html></html>")
            .await
            .unwrap();

        let products_file = support.join("hydra-build-products");
        let line = format!("file html {}", report_path.display());
        tokio::fs::write(&products_file, line).await.unwrap();

        let products = load_products(dir.path().to_str().unwrap()).await;
        assert_eq!(products.len(), 1);
        assert_eq!(products[0].file_type, "file");
        assert_eq!(products[0].subtype, "html");
        assert_eq!(products[0].name, "index.html");
        assert_eq!(products[0].size, Some(13));
    }

    #[tokio::test]
    async fn load_products_reports_a_missing_artefact_without_size() {
        let dir = tempfile::tempdir().unwrap();
        let support = dir.path().join("nix-support");
        tokio::fs::create_dir_all(&support).await.unwrap();
        let line = format!("file iso {}", dir.path().join("image.iso").display());
        tokio::fs::write(support.join("hydra-build-products"), line)
            .await
            .unwrap();

        let products = load_products(dir.path().to_str().unwrap()).await;
        assert_eq!(products.len(), 1);
        assert_eq!(products[0].name, "image.iso");
        assert_eq!(products[0].size, None);
    }

    #[tokio::test]
    async fn load_products_skips_paths_outside_the_output() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("output");
        let support = output.join("nix-support");
        tokio::fs::create_dir_all(&support).await.unwrap();
        let secret = root.path().join("secret");
        tokio::fs::write(&secret, b"hidden").await.unwrap();
        tokio::fs::symlink(&secret, output.join("link"))
            .await
            .unwrap();
        let lines = [
            format!("file doc {}", secret.display()),
            format!("file doc {}/../secret", output.display()),
            format!("file doc {}", output.join("link").display()),
        ]
        .join("\n");
        tokio::fs::write(support.join("hydra-build-products"), lines)
            .await
            .unwrap();

        let products = load_products(output.to_str().unwrap()).await;

        assert!(products.is_empty(), "{products:?}");
    }

    mod saved_output {
        use super::*;
        use crate::executor::AbortSignal;
        use crate::executor::log_limit::LogRateLimits;
        use crate::proto::prefetch::multi_nar_tests::{
            PrefetchTestFixture, start_fake_daemon_and_updater, store_path,
        };
        use gradient_derivation::DerivationOutput;
        use gradient_wire::JOB_LIMITS_SINCE;
        use harmonia_protocol::daemon_wire::types2::{
            BuildResultFailure, BuildResultSuccess, FailureStatus,
        };
        use harmonia_store_derivation::derivation::DerivationOutput as DaemonOutput;
        use std::collections::HashMap;
        use std::path::PathBuf;

        struct SavedOutputTest {
            dir: tempfile::TempDir,
            daemon: PrefetchTestFixture,
            output_folder: RustOutputFolder,
            drv: gradient_derivation::Derivation,
            task: BuildSpec,
        }

        fn result(inner: BuildResultInner) -> BuildResult {
            BuildResult {
                inner,
                times_built: 1,
                start_time: 0,
                stop_time: 0,
                cpu_user: None,
                cpu_system: None,
                memory_peak: None,
                oom_kills: None,
                io_read_bytes: None,
                io_write_bytes: None,
            }
        }

        fn success(status: SuccessStatus) -> BuildResult {
            result(BuildResultInner::Success(BuildResultSuccess {
                status,
                built_outputs: BTreeMap::new(),
            }))
        }

        fn failure(message: &str) -> BuildResult {
            result(BuildResultInner::Failure(BuildResultFailure {
                status: FailureStatus::PermanentFailure,
                error_msg: message.as_bytes().to_vec(),
                is_non_deterministic: false,
            }))
        }

        impl SavedOutputTest {
            async fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let source = store_path('b', "source");
                let drv = gradient_derivation::Derivation {
                    outputs: vec![DerivationOutput {
                        name: "out".to_owned(),
                        path: store_path('a', "hello-1.0"),
                        hash_algo: String::new(),
                        hash: String::new(),
                    }],
                    input_derivations: vec![],
                    input_sources: vec![source],
                    system: "x86_64-linux".to_owned(),
                    builder: "/bin/sh".to_owned(),
                    args: vec![],
                    environment: HashMap::from([("stdenv".to_owned(), store_path('c', "stdenv"))]),
                };
                Self {
                    daemon: start_fake_daemon_and_updater(JOB_LIMITS_SINCE, vec![]).await,
                    output_folder: RustOutputFolder::open(dir.path().join("cache"), 0).unwrap(),
                    dir,
                    drv,
                    task: BuildSpec {
                        drv_path: store_path('d', "hello-1.0.drv"),
                        compile_cache: Some(CompileCache {
                            read_folder_names: vec!["pr1".to_owned(), "main".to_owned()],
                            save_folder: Some("pr1".to_owned()),
                            incremental: true,
                        }),
                        ..BuildSpec::default()
                    },
                }
            }

            async fn save_as(&mut self, folder: &str) {
                let cache = self.task.compile_cache.as_mut().unwrap();
                let earlier = cache.save_folder.replace(folder.to_owned());
                self.finish(success(SuccessStatus::Built)).await.unwrap();
                self.task.compile_cache.as_mut().unwrap().save_folder = earlier;
            }

            async fn build(
                &mut self,
                result: Option<BuildResult>,
                abort: &mut AbortSignal,
            ) -> Result<LocalBuildResult, BuildError> {
                *self.daemon.daemon.build_result.lock() = result;
                let drv_store_path =
                    StorePath::from_base_path(strip_store_prefix(&self.task.drv_path)).unwrap();
                SharedLocalBuildInputs {
                    parsed: ParsedDerivation {
                        drv: self.drv.clone(),
                        request: [DerivedPath::Built {
                            drv_path: Arc::new(SingleDerivedPath::Opaque(drv_store_path)),
                            outputs: OutputSpec::All,
                        }],
                    },
                    store: &self.daemon.store,
                    task: &self.task,
                    log_limits: LogRateLimits {
                        burst_bytes_per_min: u64::MAX,
                        sustained_bytes_per_hour: u64::MAX,
                    },
                    log_fetch_from_store: false,
                    host: BuildHost {
                        build_cores: None,
                        cpu_core_score: 0,
                    },
                    rust_output_folder: Some(&self.output_folder),
                }
                .build_with_cached_retry(None, &mut self.daemon.updater, abort)
                .await
            }

            async fn finish(
                &mut self,
                result: BuildResult,
            ) -> Result<LocalBuildResult, BuildError> {
                self.build(Some(result), &mut AbortSignal::never()).await
            }

            async fn finish_twice(
                &mut self,
                cached: BuildResult,
                normal: BuildResult,
            ) -> Result<LocalBuildResult, BuildError> {
                *self.daemon.daemon.normal_build_result.lock() = Some(normal);
                self.finish(cached).await
            }

            fn requests(&self) -> (usize, usize) {
                let count = |name| self.daemon.daemon.count(name);
                (count("build_derivation"), count("build_paths_with_results"))
            }

            fn saved_folder_names(&self) -> Vec<String> {
                let mut names: Vec<String> = std::fs::read_dir(self.dir.path().join("cache/saved"))
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .map(|name| name.split_once('-').unwrap().0.to_owned())
                    .collect();
                names.sort();
                names
            }

            fn saved_builds(&self) -> Vec<String> {
                let saved = self.dir.path().join("cache/saved");
                let mut builds = Vec::new();
                for package in std::fs::read_dir(saved).unwrap() {
                    for version in std::fs::read_dir(package.unwrap().path()).unwrap() {
                        let file = version.unwrap().path().join("files/build");
                        builds.push(std::fs::read_to_string(file).unwrap());
                    }
                }
                builds
            }

            fn building(&self) -> usize {
                std::fs::read_dir(self.dir.path().join("cache/building"))
                    .unwrap()
                    .count()
            }

            fn mounts(&self) -> Vec<Option<PathBuf>> {
                self.daemon
                    .daemon
                    .client_options
                    .lock()
                    .iter()
                    .map(|options| {
                        let mount = options.other_settings.get("extra-sandbox-paths")?;
                        let mount = std::str::from_utf8(mount).unwrap();
                        Some(mount.strip_prefix("/gradient-cache=").unwrap().into())
                    })
                    .collect()
            }
        }

        #[tokio::test]
        async fn build_mounts_copy_and_sends_script() {
            let mut test = SavedOutputTest::new().await;
            test.finish(success(SuccessStatus::Built)).await.unwrap();

            let mounts = test.mounts();
            let [Some(mount)] = mounts.as_slice() else {
                panic!("one connection with a mounted folder: {mounts:?}");
            };
            assert!(mount.starts_with(test.dir.path().join("cache/building")));

            let built = test.daemon.daemon.built_derivations.lock();
            let [drv] = built.as_slice() else {
                panic!("one derivation: {built:?}");
            };
            let script = std::str::from_utf8(&drv.env["postHook".as_bytes()]).unwrap();
            assert!(script.contains("compilerCacheFolder=/gradient-cache\n"));
            assert!(script.contains("compilerCacheIncremental=1\n"));
            assert_eq!(
                drv.outputs[&"out".parse().unwrap()],
                DaemonOutput::InputAddressed(
                    StorePath::from_base_path(strip_store_prefix(&store_path('a', "hello-1.0")))
                        .unwrap()
                )
            );
            assert_eq!(test.daemon.daemon.count("add_temp_root"), 1);
        }

        #[tokio::test]
        async fn only_a_build_with_files_of_an_earlier_build_reports_the_cache() {
            let mut test = SavedOutputTest::new().await;
            for (expected, used) in [("1", false), ("12", true)] {
                let built = test.finish(success(SuccessStatus::Built)).await.unwrap();
                assert_eq!(built.used_compile_cache, used);
                assert_eq!(test.saved_builds(), [expected]);
                assert_eq!(test.building(), 0);
            }
            assert_eq!(test.saved_folder_names(), ["pr1"]);
            assert_eq!(test.requests(), (2, 0));
        }

        #[tokio::test]
        async fn build_without_own_files_starts_from_the_next_folder() {
            let mut test = SavedOutputTest::new().await;
            test.save_as("main").await;
            test.finish(success(SuccessStatus::Built)).await.unwrap();
            let mut saved = test.saved_builds();
            saved.sort();
            assert_eq!(saved, ["1", "12"]);
        }

        #[tokio::test]
        async fn build_without_a_folder_to_save_to_saves_nothing() {
            let mut test = SavedOutputTest::new().await;
            test.save_as("main").await;
            test.task.compile_cache.as_mut().unwrap().save_folder = None;
            let built = test.finish(success(SuccessStatus::Built)).await.unwrap();
            assert!(built.used_compile_cache);
            assert_eq!(test.saved_builds(), ["1"]);
            assert_eq!(test.saved_folder_names(), ["main"]);
            assert_eq!(test.building(), 0);
        }

        #[tokio::test]
        async fn already_valid_result_does_not_report_the_cache() {
            let mut test = SavedOutputTest::new().await;
            test.finish(success(SuccessStatus::Built)).await.unwrap();
            let valid = test.finish(success(SuccessStatus::AlreadyValid)).await;
            assert!(!valid.unwrap().used_compile_cache);
            assert_eq!(test.saved_builds(), ["1"]);
            assert_eq!(test.building(), 0);
            assert_eq!(test.requests(), (2, 0));
        }

        #[tokio::test]
        async fn failed_cached_build_passes_without_the_cache() {
            let mut test = SavedOutputTest::new().await;
            test.save_as("main").await;
            test.save_as("pr1").await;
            assert_eq!(test.saved_folder_names(), ["main", "pr1"]);

            let built = test
                .finish_twice(failure("a"), success(SuccessStatus::Built))
                .await
                .unwrap();
            assert!(!built.used_compile_cache);
            assert_eq!(test.saved_folder_names(), ["main"]);
            assert_eq!(test.building(), 0);
            assert_eq!(test.requests(), (3, 1));
            let mounts = test.mounts();
            let (cached, normal) = mounts.split_at(3);
            assert!(cached.iter().all(Option::is_some), "{mounts:?}");
            assert!(!normal.is_empty());
            assert!(normal.iter().all(Option::is_none), "{mounts:?}");
        }

        #[tokio::test]
        async fn a_build_that_never_touched_the_cache_fails_after_one_build() {
            let mut test = SavedOutputTest::new().await;
            test.daemon
                .daemon
                .compile_cache_untouched
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let error = test
                .finish_twice(failure("a"), success(SuccessStatus::Built))
                .await
                .err()
                .unwrap();
            assert_eq!(error.to_string(), "a");
            assert_eq!(test.requests(), (1, 0));
            assert_eq!(test.building(), 0);
        }

        #[tokio::test]
        async fn a_build_that_never_touched_the_cache_saves_nothing() {
            let mut test = SavedOutputTest::new().await;
            test.daemon
                .daemon
                .compile_cache_untouched
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let built = test.finish(success(SuccessStatus::Built)).await.unwrap();
            assert!(!built.used_compile_cache);
            assert!(test.saved_builds().is_empty());
            assert_eq!(test.requests(), (1, 0));
            assert_eq!(test.building(), 0);
        }

        #[tokio::test]
        async fn failure_without_the_cache_is_the_result() {
            let mut test = SavedOutputTest::new().await;
            test.save_as("pr1").await;
            let error = test
                .finish_twice(failure("a"), failure("b"))
                .await
                .err()
                .unwrap();
            assert_eq!(error.to_string(), "b");
            assert!(error.metrics.is_some());
            assert_eq!(test.saved_builds(), ["1"]);
            assert_eq!(test.building(), 0);
        }

        #[tokio::test]
        async fn timeout_of_the_cached_build_gets_a_new_time_limit() {
            let mut test = SavedOutputTest::new().await;
            test.task.timeout_secs = Some(1);
            *test.daemon.daemon.normal_build_result.lock() = Some(success(SuccessStatus::Built));
            let built = test.build(None, &mut AbortSignal::never()).await.unwrap();
            assert!(!built.used_compile_cache);
            assert_eq!(test.requests(), (1, 1));
            assert_eq!(test.building(), 0);
        }

        #[tokio::test]
        async fn retry_is_announced_in_the_log() {
            let announcements = |test: &SavedOutputTest| {
                let log = test.daemon.server.sent_build_log();
                log.matches("building again without the cache").count()
            };
            let mut test = SavedOutputTest::new().await;
            test.finish(success(SuccessStatus::Built)).await.unwrap();
            assert_eq!(announcements(&test), 0);
            test.finish_twice(failure("a"), success(SuccessStatus::Built))
                .await
                .unwrap();
            test.daemon
                .server
                .wait_for_message_condition(|server| !server.sent_build_log().is_empty())
                .await;
            assert_eq!(announcements(&test), 1);
        }

        #[tokio::test]
        async fn failed_copy_builds_without_the_cache() {
            let mut test = SavedOutputTest::new().await;
            let root = test.dir.path().join("cache");
            std::fs::remove_dir_all(&root).unwrap();
            std::fs::write(&root, "").unwrap();
            let built = test.finish(success(SuccessStatus::Built)).await.unwrap();
            assert!(!built.used_compile_cache);
            assert_eq!(test.requests(), (0, 1));
        }

        #[tokio::test]
        async fn invalid_folder_names_turn_the_cache_off() {
            for (name, save_folder) in [("../x", Some("main")), ("main", Some("../x"))] {
                let mut test = SavedOutputTest::new().await;
                test.task.compile_cache = Some(CompileCache {
                    read_folder_names: vec![name.to_owned()],
                    save_folder: save_folder.map(str::to_owned),
                    incremental: false,
                });
                let built = test.finish(success(SuccessStatus::Built)).await.unwrap();
                assert!(!built.used_compile_cache);
                assert_eq!(test.requests(), (0, 1));
                assert!(test.mounts().iter().all(Option::is_none));
            }
        }

        #[tokio::test]
        async fn build_order_without_the_cache_builds_once() {
            let mut test = SavedOutputTest::new().await;
            test.task.compile_cache = None;
            assert!(test.finish(failure("a")).await.is_err());
            assert_eq!(test.requests(), (0, 1));
            assert!(test.saved_builds().is_empty());
        }

        #[tokio::test]
        async fn unsupported_derivation_builds_without_the_cache() {
            let mut test = SavedOutputTest::new().await;
            test.drv.outputs[0].hash_algo = "sha256".to_owned();
            test.drv.outputs[0].hash = "2cf24dba".to_owned();
            let built = test.finish(success(SuccessStatus::Built)).await.unwrap();
            assert!(!built.used_compile_cache);
            assert_eq!(test.requests(), (0, 1));
            assert_eq!(test.building(), 0);
        }

        #[tokio::test]
        async fn abort_stops_the_copy() {
            let mut test = SavedOutputTest::new().await;
            let (sender, mut abort) = AbortSignal::channel();
            sender.send(true).unwrap();
            let error = test
                .build(Some(success(SuccessStatus::Built)), &mut abort)
                .await
                .err()
                .unwrap();
            assert_eq!(error.kind, BuildFailureKind::Aborted);
            assert_eq!(test.requests(), (0, 0));
            assert_eq!(test.building(), 0);
        }

        #[tokio::test]
        async fn abort_is_not_retried() {
            let mut test = SavedOutputTest::new().await;
            let (sender, mut abort) = AbortSignal::channel();
            let daemon = Arc::clone(&test.daemon.daemon);
            let abort_running_build = async {
                while daemon.built_derivations.lock().is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                sender.send(true).unwrap();
            };
            let (result, ()) = tokio::join!(test.build(None, &mut abort), abort_running_build);
            assert_eq!(result.err().unwrap().kind, BuildFailureKind::Aborted);
            assert_eq!(test.requests(), (1, 0));
            assert!(test.saved_builds().is_empty());
            assert_eq!(test.building(), 0);
        }
    }
}
