/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result};
use gradient_api_types::repository_login_removal::redact_credentials_in_text;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tracing::{debug, trace, warn};

use crate::ipc::{
    AttrError, DependencyDescriptionQuery, DerivationMetaReport, DiscoveryShard, EVAL_IPC_VERSION,
    EvalRequest, EvalResponse, FlakeEvalTarget, MAX_FRAME_BYTES, ResolvedItem, decode_response,
    encode_request, write_frame,
};
use crate::stats::StatsDelta;

use super::EvalPoolConfig;
use super::dependencies::{EvalDependencies, RefuseDependencies};
use super::derivation_folder::{EvaluatorDerivationFolder, PendingDerivationFolder};
use super::download::{DownloadSink, DownloadSlot, forward_nix_log};
use super::live_thunks::LiveThunks;
use super::lock;
use crate::nix_eval::EvalMode;

/// Match upstream Nix's `initNix` `setStackSize(64 MiB)`: 8 MiB stacks overflow in the libstdc++
/// `std::regex` executor behind `builtins.match`.
const EVAL_WORKER_STACK_BYTES: u64 = 64 * 1024 * 1024;

const EVAL_WORKER_OOM_SCORE_ADJ: &str = "600";

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

const EVALUATOR_READY_TIMEOUT: Duration = Duration::from_secs(120);

const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

const MAX_STDERR_LINES: usize = 20;

const EXIT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) const MAX_WORKER_AGE: Duration = Duration::from_secs(60 * 60);

#[derive(Debug)]
pub(super) struct SpawnConfig {
    pub(super) cache_dir: String,
    pub(super) trace_dir: Option<String>,
    pub(super) metrics: bool,
    pub(super) fetch_through_parent: bool,
    pub(super) daemon_socket_path: Option<String>,
    pub(super) eval_mode: EvalMode,
    pub(super) remove_worker_credentials: bool,
    pub(super) request_timeout: Option<Duration>,
}

const NIX_CONFIG_WITHOUT_LOGINS: &str = "\naccess-tokens =\nnetrc-file = /dev/null\n";

/// The subprocess is this binary re-executed, so the flags and the cache home form the contract
/// with `run_eval_worker`.
fn eval_subprocess_command(exe: &Path, config: &SpawnConfig) -> Command {
    let mut command = Command::new(exe);
    command.env_clear().envs(
        std::env::vars_os().filter(|(name, _)| is_env_var_allowed_in_nix_eval_subprocess(name)),
    );
    command.arg("--eval-subprocess");
    if config.metrics {
        command.arg("--eval-metrics");
    }
    command.env("NIX_CACHE_HOME", &config.cache_dir);
    if let Some(socket) = &config.daemon_socket_path {
        command.env("NIX_REMOTE", format!("unix://{socket}"));
    }
    if let Some(dir) = &config.trace_dir {
        command.env("GRADIENT_WORKER_LOG_TRACE_DIR", dir);
    }
    let mut extra_nix_config = String::new();
    if let Some(socket) = &config.daemon_socket_path {
        extra_nix_config.push_str(&format!("\nstore = unix://{socket}\n"));
    }
    if config.remove_worker_credentials {
        extra_nix_config.push_str(NIX_CONFIG_WITHOUT_LOGINS);
    }
    if !extra_nix_config.is_empty() {
        #[expect(
            clippy::disallowed_methods,
            reason = "NIX_CONFIG is a variable of Nix, not an option of Gradient."
        )]
        let mut nix_config = std::env::var_os("NIX_CONFIG").unwrap_or_default();
        nix_config.push(extra_nix_config);
        command.env("NIX_CONFIG", nix_config);
    }
    for &(k, v) in eval_worker_stats_env(config.metrics) {
        command.env(k, v);
    }
    command
}

#[cfg(unix)]
fn set_child_stack_and_thp(command: &mut Command) {
    // SAFETY: Only `setrlimit` and `prctl` syscalls run here, both safe between fork and `exec`.
    // Large pages stay off because evaluator had to wait on kernel compaction.
    unsafe {
        command.pre_exec(|| {
            let lim = libc::rlimit {
                rlim_cur: EVAL_WORKER_STACK_BYTES,
                rlim_max: EVAL_WORKER_STACK_BYTES,
            };
            if libc::setrlimit(libc::RLIMIT_STACK, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            let _ = nix::sys::prctl::set_thp_disable(true);
            Ok(())
        });
    }
}

fn is_env_var_allowed_in_nix_eval_subprocess(name: &std::ffi::OsStr) -> bool {
    const NAMES: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "TZ",
        "LANG",
        "LOCALE_ARCHIVE",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "CURL_CA_BUNDLE",
        "GIT_SSL_CAINFO",
        "SSH_AUTH_SOCK",
        "http_proxy",
        "https_proxy",
        "ftp_proxy",
        "all_proxy",
        "no_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "FTP_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "RUST_BACKTRACE",
    ];
    const PREFIXES: &[&str] = &["NIX_", "XDG_", "LC_", "GRADIENT_WORKER_LOG_"];
    name.to_str().is_some_and(|name| {
        NAMES.contains(&name) || PREFIXES.iter().any(|prefix| name.starts_with(prefix))
    })
}

/// libnixexpr's `Counter`s stay inert without `NIX_SHOW_STATS`: `total_thunks` and `fn_calls`
/// report 0. Route the dump to `/dev/null`, out of the parent's stderr.
fn eval_worker_stats_env(metrics: bool) -> &'static [(&'static str, &'static str)] {
    if metrics {
        &[
            ("NIX_SHOW_STATS", "1"),
            ("NIX_SHOW_STATS_PATH", "/dev/null"),
        ]
    } else {
        &[]
    }
}

#[derive(Debug)]
pub struct EvalErrorResponse(String);

impl std::fmt::Display for EvalErrorResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "eval worker: {}", self.0)
    }
}

impl std::error::Error for EvalErrorResponse {}

#[derive(Debug)]
pub struct EvalWorkerCrash(pub String);

impl std::fmt::Display for EvalWorkerCrash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EvalWorkerCrash {}

#[derive(Debug)]
pub(super) struct MemoryGuardKillError;

impl std::fmt::Display for MemoryGuardKillError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the memory guard of the worker stopped the evaluator")
    }
}

#[derive(Debug)]
pub struct EvalTimeout(Duration);

impl std::fmt::Display for EvalTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The evaluator stopped after {} seconds without a result. The limit is the worker \
             option `eval.request_timeout`.",
            self.0.as_secs()
        )
    }
}

impl std::error::Error for EvalTimeout {}

#[derive(Debug, Default)]
pub(super) struct Listing {
    pub(super) items: Vec<ResolvedItem>,
    pub(super) deferred: Vec<DiscoveryShard>,
    pub(super) warnings: Vec<String>,
    pub(super) errors: Vec<AttrError>,
    pub(super) stats: Option<StatsDelta>,
}

pub(super) struct EvalWorkerState {
    pub(super) eval_target: FlakeEvalTarget,
    pub(super) patterns: HashSet<String>,
    pub(super) evaluated_attribute: bool,
}

pub struct EvalWorker {
    pub(super) pid_guard: PidGuard,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Discard a worker dropped mid-exchange: its leftover frame on the wire is the next
    /// request's answer.
    in_flight: bool,
    served: bool,
    pub(super) state: Option<EvalWorkerState>,
    pub(super) request_timeout: Option<Duration>,
    pub(super) has_failed_import_or_fetch: bool,
    pub(super) started_at: Instant,
    pub(super) idle_since: Instant,
    pub(super) thunks: Arc<LiveThunks>,
    downloads: DownloadSlot,
    last_stderr_lines: Arc<Mutex<VecDeque<String>>>,
    stderr_forward_task: JoinHandle<()>,
    pub(super) derivation_folder: Option<EvaluatorDerivationFolder>,
}

pub(super) struct PidGuard {
    pub(super) live: Option<Arc<Mutex<HashSet<u32>>>>,
    pub(super) pid: Option<u32>,
    pub(super) process_group: Option<Pid>,
}

impl PidGuard {
    fn kill_process_group(&mut self) {
        if let Some(process_group) = self.process_group.take() {
            let _ = killpg(process_group, Signal::SIGKILL);
        }
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        self.kill_process_group();
        if let (Some(live), Some(pid)) = (&self.live, self.pid) {
            lock(live).remove(&pid);
        }
    }
}

impl EvalWorker {
    pub async fn spawn_for_fetch(config: &EvalPoolConfig, eval_mode: EvalMode) -> Result<Self> {
        let spawn = SpawnConfig {
            cache_dir: config.cache_dir.clone(),
            trace_dir: config.trace_dir.clone(),
            metrics: false,
            fetch_through_parent: false,
            daemon_socket_path: config.daemon_socket_path.clone(),
            eval_mode,
            remove_worker_credentials: true,
            request_timeout: None,
        };
        Self::spawn(&spawn, Arc::default(), None).await
    }

    pub(super) async fn spawn(
        config: &SpawnConfig,
        live: Arc<Mutex<HashSet<u32>>>,
        derivation_folder: Option<Arc<PendingDerivationFolder>>,
    ) -> Result<Self> {
        let exe = std::env::current_exe().context("locate current executable")?;
        trace!(exe = %exe.display(), "spawning eval worker subprocess");
        let mut command = eval_subprocess_command(&exe, config);

        #[cfg(unix)]
        set_child_stack_and_thp(&mut command);

        let mut worker = if config.remove_worker_credentials {
            Self::from_command_in_own_process_group(command)?
        } else {
            Self::from_command(command)?
        };

        #[cfg(target_os = "linux")]
        if let Some(pid) = worker.child.id() {
            let path = format!("/proc/{pid}/oom_score_adj");
            if let Err(e) = std::fs::write(&path, EVAL_WORKER_OOM_SCORE_ADJ) {
                warn!(pid, error = %e, "failed to set oom_score_adj for eval worker");
            }
        }

        worker.derivation_folder = derivation_folder.map(EvaluatorDerivationFolder);
        worker.expect_handshake().await?;
        let mut first_message = vec![
            u8::from(config.fetch_through_parent),
            u8::from(config.eval_mode == EvalMode::FetchUnlockedTarball),
        ];
        let folder_path = worker
            .derivation_folder
            .as_ref()
            .map_or_else(Default::default, |folder| folder.0.path().as_os_str());
        write_frame(&mut first_message, folder_path.as_encoded_bytes())?;
        worker
            .stdin
            .write_all(&first_message)
            .await
            .context("send the setup data to the eval worker")?;
        worker.wait_for_nix_setup().await?;
        worker.request_timeout = config.request_timeout;

        // Register the pid after the handshake: a kill mid-handshake is a spawn error, not an
        // attribute error.
        if let Some(pid) = worker.pid_guard.pid {
            lock(&live).insert(pid);
        }
        worker.pid_guard.live = Some(live);

        Ok(worker)
    }

    fn from_command_in_own_process_group(mut command: Command) -> Result<Self> {
        command.process_group(0);
        let mut worker = Self::from_command(command)?;
        worker.pid_guard.process_group = worker
            .child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .map(Pid::from_raw);
        Ok(worker)
    }

    pub(super) fn from_command(mut command: Command) -> Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().context("spawn eval worker subprocess")?;
        let pid = child.id();
        let stdin = child.stdin.take().context("worker stdin missing")?;
        let stdout = BufReader::new(child.stdout.take().context("worker stdout missing")?);
        let stderr = child.stderr.take().context("worker stderr missing")?;
        let downloads = DownloadSlot::default();
        let last_stderr_lines = Arc::default();
        let stderr_forward_task = forward_stderr(
            stderr,
            Arc::clone(&downloads),
            Arc::clone(&last_stderr_lines),
        );
        Ok(Self {
            child,
            stdin,
            stdout,
            in_flight: false,
            served: false,
            state: None,
            request_timeout: None,
            has_failed_import_or_fetch: false,
            started_at: Instant::now(),
            idle_since: Instant::now(),
            pid_guard: PidGuard {
                live: None,
                pid,
                process_group: None,
            },
            thunks: Arc::default(),
            downloads,
            last_stderr_lines,
            stderr_forward_task,
            derivation_folder: None,
        })
    }

    async fn expect_handshake(&mut self) -> Result<()> {
        let mut version = [0u8; 1];
        tokio::time::timeout(HANDSHAKE_TIMEOUT, self.stdout.read_exact(&mut version))
            .await
            .context("eval worker handshake timed out")?
            .context("read eval worker handshake")?;
        anyhow::ensure!(
            version[0] == EVAL_IPC_VERSION,
            "eval worker IPC version mismatch: parent {EVAL_IPC_VERSION}, subprocess {} (binary replaced mid-run?)",
            version[0]
        );
        Ok(())
    }

    async fn wait_for_nix_setup(&mut self) -> Result<()> {
        match tokio::time::timeout(EVALUATOR_READY_TIMEOUT, self.recv_frame())
            .await
            .context("the setup of the Nix evaluator timed out")??
        {
            EvalResponse::Ready => Ok(()),
            EvalResponse::Err { message } => {
                anyhow::bail!("The Nix evaluator failed to start: {message}")
            }
            other => anyhow::bail!("eval worker: unexpected first message: {other:?}"),
        }
    }

    fn was_killed_by_memory_guard(&self) -> bool {
        self.pid_guard
            .live
            .as_ref()
            .zip(self.pid_guard.pid)
            .is_some_and(|(live, pid)| !lock(live).contains(&pid))
    }

    pub(super) fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub(super) fn spawned_pid(&self) -> u32 {
        self.pid_guard.pid.unwrap_or_default()
    }

    pub(super) fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub(super) fn in_flight(&self) -> bool {
        self.in_flight
    }

    pub(super) fn is_fresh(&self) -> bool {
        !self.served
    }

    pub(super) fn is_flake_loaded(&self, eval_target: &FlakeEvalTarget) -> bool {
        self.state_of(eval_target).is_some()
    }

    pub(super) fn has_evaluated_attribute(&self, eval_target: &FlakeEvalTarget) -> bool {
        self.state_of(eval_target)
            .is_some_and(|state| state.evaluated_attribute)
    }

    pub(super) fn loaded_wildcard_patterns(
        &self,
        eval_target: &FlakeEvalTarget,
    ) -> Option<&HashSet<String>> {
        self.state_of(eval_target).map(|state| &state.patterns)
    }

    fn state_of(&self, eval_target: &FlakeEvalTarget) -> Option<&EvalWorkerState> {
        self.state
            .as_ref()
            .filter(|state| state.eval_target == *eval_target)
    }

    pub(super) fn record_loaded_patterns(
        &mut self,
        eval_target: &FlakeEvalTarget,
        patterns: impl IntoIterator<Item = String>,
    ) {
        match &mut self.state {
            Some(state) if state.eval_target == *eval_target => state.patterns.extend(patterns),
            other => {
                *other = Some(EvalWorkerState {
                    eval_target: eval_target.clone(),
                    patterns: patterns.into_iter().collect(),
                    evaluated_attribute: false,
                });
            }
        }
    }

    pub(super) fn needs_shutdown(&self, max_rss: u64) -> bool {
        self.has_failed_import_or_fetch
            || self.started_at.elapsed() >= MAX_WORKER_AGE
            || self.rss_bytes() > max_rss
    }

    pub(super) fn needs_derivation_folder_replacement(&self) -> bool {
        self.derivation_folder
            .as_ref()
            .is_some_and(|folder| folder.0.needs_replacement())
    }

    async fn send(&mut self, req: &EvalRequest) -> Result<()> {
        self.in_flight = true;
        let payload = encode_request(req).context("encode eval worker request")?;
        trace!(
            pid = self.child.id(),
            bytes = payload.len(),
            "sending eval worker request"
        );
        let len = u32::try_from(payload.len())?.to_le_bytes();
        let written = async {
            self.stdin.write_all(&len).await?;
            self.stdin.write_all(&payload).await?;
            self.stdin.flush().await
        };
        written
            .await
            .map_err(|e| EvalWorkerCrash(format!("write to eval worker stdin: {e}")).into())
    }

    async fn recv(&mut self, dependencies: &dyn EvalDependencies) -> Result<EvalResponse> {
        let mut time_left = self.request_timeout;
        loop {
            let started = Instant::now();
            let received = match time_left {
                None => self.recv_frame().await?,
                Some(left) => tokio::time::timeout(left, self.recv_frame())
                    .await
                    .map_err(|_| EvalTimeout(self.request_timeout.unwrap_or_default()))??,
            };
            time_left = time_left.map(|left| left.saturating_sub(started.elapsed()));
            match received {
                EvalResponse::Stats { delta } => {
                    self.thunks.tick(self.spawned_pid(), delta.nr_thunks)
                }
                EvalResponse::NeedsBuild {
                    derived_paths,
                    attribute_path,
                } => {
                    let error = tokio::select! {
                        built = dependencies.build_imports(derived_paths, attribute_path) => built.err(),
                        status = self.child.wait() => return Err(exited_during("an import", status).into()),
                    };
                    self.has_failed_import_or_fetch |= error.is_some();
                    self.send(&EvalRequest::BuildDone { error }).await?;
                }
                EvalResponse::NeedsInput { request } => {
                    let fetched = tokio::select! {
                        fetched = dependencies.fetch_input(request) => fetched,
                        status = self.child.wait() => return Err(exited_during("an input fetch", status).into()),
                    };
                    let (response, error) = match fetched {
                        Ok(response) => (Some(response), None),
                        Err(error) => (None, Some(error)),
                    };
                    self.has_failed_import_or_fetch |= error.is_some();
                    self.send(&EvalRequest::InputDone { response, error })
                        .await?;
                }
                other => return Ok(other),
            }
        }
    }

    async fn recv_frame(&mut self) -> Result<EvalResponse> {
        let mut len_buf = [0u8; 4];
        if let Err(e) = self.stdout.read_exact(&mut len_buf).await {
            let death = self.describe_death(e).await;
            return Err(EvalWorkerCrash(format!("eval worker closed pipe ({death})")).into());
        }

        let len = u32::from_le_bytes(len_buf);
        anyhow::ensure!(
            len <= MAX_FRAME_BYTES,
            "eval worker frame length {len} exceeds MAX_FRAME_BYTES (corrupt stream?)"
        );

        let mut payload = vec![0u8; len as usize];
        self.stdout
            .read_exact(&mut payload)
            .await
            .map_err(|e| EvalWorkerCrash(format!("read eval worker response frame: {e}")))?;

        trace!(
            pid = self.child.id(),
            bytes = payload.len(),
            "received eval worker response"
        );
        decode_response(&payload).context("decode eval worker response")
    }

    async fn describe_death(&mut self, read_err: std::io::Error) -> String {
        let pid = self.child.id();
        self.pid_guard.kill_process_group();
        let status = match tokio::time::timeout(EXIT_PROBE_TIMEOUT, self.child.wait()).await {
            Ok(Ok(s)) => format!("{s}"),
            Ok(Err(e)) => format!("wait error: {e}"),
            Err(_) => {
                let mut diag = String::from("still alive after 2s");
                if let Some(p) = pid {
                    if let Ok(target) = std::fs::read_link(format!("/proc/{p}/fd/1")) {
                        diag.push_str(&format!("; /proc/{p}/fd/1 -> {}", target.display()));
                    }
                    if let Ok(state) = std::fs::read_to_string(format!("/proc/{p}/status"))
                        && let Some(line) = state.lines().find(|l| l.starts_with("State:"))
                    {
                        diag.push_str(&format!("; {line}"));
                    }
                    if let Ok(wchan) = std::fs::read_to_string(format!("/proc/{p}/wchan")) {
                        diag.push_str(&format!("; wchan={}", wchan.trim()));
                    }
                }
                diag
            }
        };
        format!("pid={pid:?}, read error={read_err}, exit={status}")
    }

    async fn call<T>(
        &mut self,
        req: EvalRequest,
        what: &'static str,
        dependencies: &dyn EvalDependencies,
        extract: impl FnOnce(EvalResponse) -> std::result::Result<T, Box<EvalResponse>>,
    ) -> Result<T> {
        if let Some(folder) = &self.derivation_folder {
            dependencies.share_folder(&folder.0);
        }
        let exchanged = async {
            self.send(&req).await?;
            self.recv(dependencies).await
        }
        .await;
        let resp = exchanged.map_err(|error| {
            if error.is::<EvalWorkerCrash>() && self.was_killed_by_memory_guard() {
                error.context(MemoryGuardKillError)
            } else {
                error
            }
        })?;
        self.in_flight = false;
        match extract(resp) {
            Ok(v) => Ok(v),
            Err(other) => match *other {
                EvalResponse::Err { message } => Err(EvalErrorResponse(message).into()),
                other => anyhow::bail!("eval worker: unexpected response to {what}: {other:?}"),
            },
        }
    }

    pub(super) async fn plan(
        &mut self,
        eval_target: FlakeEvalTarget,
        wildcards: Vec<String>,
        dependencies: &dyn EvalDependencies,
    ) -> Result<(Vec<DiscoveryShard>, Vec<AttrError>)> {
        self.served = true;
        self.record_loaded_patterns(&eval_target, []);
        self.call(
            EvalRequest::Plan {
                eval_target,
                wildcards,
            },
            "Plan",
            dependencies,
            |resp| match resp {
                EvalResponse::PlanOk { shards, errors } => Ok((shards, errors)),
                other => Err(Box::new(other)),
            },
        )
        .await
    }

    pub(super) async fn list(
        &mut self,
        eval_target: FlakeEvalTarget,
        wildcards: Vec<String>,
        only: Option<Vec<String>>,
        run_overrides: Option<String>,
        dependencies: &dyn EvalDependencies,
    ) -> Result<Listing> {
        self.served = true;
        self.record_loaded_patterns(&eval_target, []);
        let pattern = wildcards.first().filter(|_| only.is_some()).cloned();
        let listing = self
            .call(
                EvalRequest::List {
                    eval_target: eval_target.clone(),
                    wildcards,
                    only,
                    run_overrides,
                },
                "List",
                dependencies,
                |resp| match resp {
                    EvalResponse::ListOk {
                        items,
                        deferred,
                        warnings,
                        errors,
                        stats,
                    } => Ok(Listing {
                        items,
                        deferred,
                        warnings,
                        errors,
                        stats,
                    }),
                    other => Err(Box::new(other)),
                },
            )
            .await?;
        let found = listing
            .deferred
            .iter()
            .filter(|shard| shard.only.is_some())
            .map(|shard| shard.pattern.clone());
        self.record_loaded_patterns(&eval_target, pattern.into_iter().chain(found));
        if let Some(state) = &mut self.state {
            state.evaluated_attribute |= !listing.items.is_empty();
        }
        Ok(listing)
    }

    pub(super) async fn fingerprint(
        &mut self,
        eval_target: FlakeEvalTarget,
    ) -> Result<Option<String>> {
        self.call(
            EvalRequest::Fingerprint { eval_target },
            "Fingerprint",
            &RefuseDependencies("the fingerprint"),
            |resp| match resp {
                EvalResponse::FingerprintOk { fingerprint } => Ok(fingerprint),
                other => Err(Box::new(other)),
            },
        )
        .await
    }

    pub(super) async fn compute_flake_lock(
        &mut self,
        eval_target: FlakeEvalTarget,
        updated_inputs: Vec<String>,
        dependencies: &dyn EvalDependencies,
    ) -> Result<String> {
        self.call(
            EvalRequest::UpdateNestedInputs {
                eval_target,
                updated_inputs,
            },
            "UpdateNestedInputs",
            dependencies,
            |resp| match resp {
                EvalResponse::LockNestedOk { flake_lock } => Ok(flake_lock),
                other => Err(Box::new(other)),
            },
        )
        .await
    }

    pub(super) async fn dependency_descriptions(
        &mut self,
        eval_target: FlakeEvalTarget,
        query: DependencyDescriptionQuery,
        dependencies: &dyn EvalDependencies,
    ) -> Result<Vec<DerivationMetaReport>> {
        self.served = true;
        self.call(
            EvalRequest::DependencyDescriptions { eval_target, query },
            "DependencyDescriptions",
            dependencies,
            |resp| match resp {
                EvalResponse::DependencyDescriptions(rows) => Ok(rows),
                other => Err(Box::new(other)),
            },
        )
        .await
    }

    pub async fn fetch_input_once(
        mut self,
        request: String,
        git_subprocess_environment: Vec<(String, String)>,
        allowed_fetch_uri_prefixes: Vec<String>,
        sink: Arc<dyn DownloadSink>,
    ) -> Result<String> {
        let fetched = self
            .fetch(
                request,
                git_subprocess_environment,
                allowed_fetch_uri_prefixes,
                sink,
            )
            .await;
        let last_stderr_lines = Arc::clone(&self.last_stderr_lines);
        self.pid_guard.kill_process_group();
        self.shutdown().await;
        fetched.map_err(|error| {
            let printed = Vec::from(std::mem::take(&mut *lock(&last_stderr_lines))).join("\n");
            match printed.is_empty() {
                true => error,
                false => error.context(format!(
                    "The fetch subprocess printed these lines before it failed.\n{printed}"
                )),
            }
        })
    }

    async fn fetch(
        &mut self,
        request: String,
        git_subprocess_environment: Vec<(String, String)>,
        allowed_fetch_uri_prefixes: Vec<String>,
        sink: Arc<dyn DownloadSink>,
    ) -> Result<String> {
        *lock(&self.downloads) = Some(sink);
        let fetched = self
            .call(
                EvalRequest::FetchInput {
                    request,
                    git_subprocess_environment,
                    allowed_fetch_uri_prefixes,
                },
                "FetchInput",
                &RefuseDependencies("an input fetch"),
                |resp| match resp {
                    EvalResponse::FetchOk { response } => Ok(response),
                    other => Err(Box::new(other)),
                },
            )
            .await;
        *lock(&self.downloads) = None;
        fetched
    }

    pub async fn shutdown(mut self) {
        if let Some(folder) = &self.derivation_folder {
            folder.0.create_gc_roots().await;
        }
        let pid = self.child.id();
        trace!(pid, "sending Shutdown to eval worker");
        if let Err(e) = self.send(&EvalRequest::Shutdown).await {
            debug!(pid, error = %e, "failed to write Shutdown to eval worker");
            if let Err(e) = self.child.start_kill() {
                trace!(pid, error = %e, "eval worker already gone");
            }
        } else {
            drop(self.stdin);
            trace!(pid, "Shutdown sent; waiting for eval worker to exit");
            match tokio::time::timeout(SHUTDOWN_GRACE, self.child.wait()).await {
                Ok(Ok(status)) => {
                    trace!(pid, ?status, "eval worker exited cleanly");
                }
                Ok(Err(e)) => debug!(pid, error = %e, "waiting on eval worker exit failed"),
                Err(_) => {
                    warn!(
                        pid,
                        "eval worker did not exit within the shutdown grace period; killing it"
                    );
                    if let Err(e) = self.child.start_kill() {
                        debug!(pid, error = %e, "failed to kill eval worker");
                    }
                }
            }
        }
        if tokio::time::timeout(SHUTDOWN_GRACE, self.stderr_forward_task)
            .await
            .is_err()
        {
            debug!(pid, "eval worker stderr stayed open after its exit");
        }
    }

    pub(super) fn rss_bytes(&self) -> u64 {
        self.child
            .id()
            .and_then(super::memory::rss_of_pid)
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(super) fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

fn exited_during(what: &str, status: std::io::Result<std::process::ExitStatus>) -> EvalWorkerCrash {
    EvalWorkerCrash(format!(
        "eval worker exited during {what}: {}",
        status.map_or_else(|e| e.to_string(), |s| s.to_string())
    ))
}

fn forward_stderr(
    stderr: ChildStderr,
    downloads: DownloadSlot,
    last_stderr_lines: Arc<Mutex<VecDeque<String>>>,
) -> JoinHandle<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "drains the child's stderr and ends at its EOF"
    )]
    tokio::spawn(forward_nix_log(
        BufReader::new(stderr),
        downloads,
        move |text| {
            let text = redact_credentials_in_text(text).into_owned();
            eprintln!("{text}");
            let mut lines = lock(&last_stderr_lines);
            if lines.len() == MAX_STDERR_LINES {
                lines.pop_front();
            }
            lines.push_back(text);
        },
    ))
}

impl std::fmt::Debug for EvalWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalWorker")
            .field("pid", &self.child.id())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncBufReadExt as _;

    use super::super::derivation_folder::FolderGcRootHolder;
    use super::super::derivation_folder::new_folder_directories;
    use super::super::derivation_folder::tests::{RecordingGcRoots, wait_until_folder_gone};
    use super::*;
    use crate::ipc::{decode_request, encode_response, placeholder_repo_eval_target};

    #[derive(Default)]
    struct RecordingDependencies {
        builds: Mutex<Vec<(Vec<String>, Vec<String>)>>,
        inputs: Mutex<Vec<String>>,
    }

    struct SlowBuilds(Duration);

    #[async_trait::async_trait]
    impl EvalDependencies for SlowBuilds {
        async fn build_imports(&self, _: Vec<String>, _: Vec<String>) -> Result<(), String> {
            tokio::time::sleep(self.0).await;
            Ok(())
        }

        async fn fetch_input(&self, _request: String) -> Result<String, String> {
            unreachable!()
        }

        fn share_folder(&self, _folder: &Arc<PendingDerivationFolder>) {}
    }

    #[derive(Default)]
    struct SharedFolderList(Mutex<Vec<Arc<PendingDerivationFolder>>>);

    #[async_trait::async_trait]
    impl EvalDependencies for SharedFolderList {
        async fn build_imports(&self, _: Vec<String>, _: Vec<String>) -> Result<(), String> {
            unreachable!()
        }

        async fn fetch_input(&self, _request: String) -> Result<String, String> {
            unreachable!()
        }

        fn share_folder(&self, folder: &Arc<PendingDerivationFolder>) {
            lock(&self.0).push(Arc::clone(folder));
        }
    }

    #[tokio::test]
    async fn eval_keeps_folder_after_process_ends() {
        let folder = PendingDerivationFolder::create_locked(&new_folder_directories()).unwrap();
        let path = folder.path().to_owned();
        let mut worker = worker_running("head -c 1 >/dev/null; kill -9 $$");
        worker.derivation_folder = Some(EvaluatorDerivationFolder(Arc::new(folder)));
        let evaluation = SharedFolderList::default();

        worker
            .plan(placeholder_repo_eval_target(), vec![], &evaluation)
            .await
            .expect_err("the evaluator is gone");
        drop(worker);
        assert!(path.exists());

        drop(evaluation);
        wait_until_folder_gone(&path).await;
    }

    fn worker_with_recorded_gc_roots(
        script: &str,
    ) -> (EvalWorker, std::sync::mpsc::Receiver<std::path::PathBuf>) {
        let (created, gc_roots) = std::sync::mpsc::channel();
        let folder = PendingDerivationFolder::create_locked(&new_folder_directories()).unwrap();
        folder.set_gc_roots_source(Arc::new(RecordingGcRoots(created)));
        let mut worker = worker_running(script);
        worker.derivation_folder = Some(EvaluatorDerivationFolder(Arc::new(folder)));
        (worker, gc_roots)
    }

    #[tokio::test]
    async fn gc_roots_exist_before_the_evaluator_ends() {
        #[derive(Debug)]
        struct ChecksEvaluator(u32, std::sync::mpsc::Sender<bool>);

        #[async_trait::async_trait]
        impl FolderGcRootHolder for ChecksEvaluator {
            async fn create_gc_roots_for_new_derivations(&self, _folder: &Path) {
                let running = std::fs::read_to_string(format!("/proc/{}/stat", self.0))
                    .is_ok_and(|stat| !stat.contains(") Z "));
                self.1.send(running).unwrap();
            }
        }

        let (created, evaluator_running) = std::sync::mpsc::channel();
        let folder = PendingDerivationFolder::create_locked(&new_folder_directories()).unwrap();
        let mut worker = worker_running("cat >/dev/null");
        folder.set_gc_roots_source(Arc::new(ChecksEvaluator(worker.spawned_pid(), created)));
        worker.derivation_folder = Some(EvaluatorDerivationFolder(Arc::new(folder)));

        worker.shutdown().await;

        assert_eq!(evaluator_running.try_recv(), Ok(true));
    }

    #[tokio::test]
    async fn a_killed_evaluator_leaves_gc_roots_and_releases_its_folder() {
        let (worker, gc_roots) = worker_with_recorded_gc_roots("cat >/dev/null");
        let folder = worker
            .derivation_folder
            .as_ref()
            .unwrap()
            .0
            .path()
            .to_owned();

        drop(worker);
        wait_until_folder_gone(&folder).await;

        assert_eq!(gc_roots.try_recv(), Ok(folder));
    }

    fn worker_running(script: &str) -> EvalWorker {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        EvalWorker::from_command(cmd).expect("spawn sh")
    }

    fn worker_printing(tag: &str, response: &EvalResponse) -> EvalWorker {
        let frame = temp_file(tag, &framed(&encode_response(response).unwrap()));
        worker_running(&format!("cat '{}'; cat >/dev/null", frame.display()))
    }

    #[tokio::test]
    async fn dropping_a_fetch_also_kills_the_programs_it_started() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 600 & echo $!; wait");
        let mut worker = EvalWorker::from_command_in_own_process_group(cmd).expect("spawn sh");
        let mut line = String::new();
        worker.stdout.read_line(&mut line).await.expect("read pid");
        let program = std::path::PathBuf::from(format!("/proc/{}/stat", line.trim()));
        let is_running =
            || std::fs::read_to_string(&program).is_ok_and(|stat| !stat.contains(") Z "));
        assert!(is_running());

        drop(worker);

        for _ in 0..100 {
            if !is_running() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("sleep is still running");
    }

    #[tokio::test]
    async fn a_failed_nix_setup_reports_the_nix_error() {
        worker_printing("setup-ready", &EvalResponse::Ready)
            .wait_for_nix_setup()
            .await
            .expect("ready");

        let message = "cannot connect to socket".to_owned();
        let error = worker_printing("setup-error", &EvalResponse::Err { message })
            .wait_for_nix_setup()
            .await
            .expect_err("the setup failed");
        assert!(
            error.to_string().contains("cannot connect to socket"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_evaluator_killed_by_the_memory_guard_names_the_guard() {
        let mut worker = worker_running("head -c 1 >/dev/null; kill -9 $$");
        worker.pid_guard.live = Some(Arc::default());

        let error = worker
            .plan(
                placeholder_repo_eval_target(),
                vec![],
                &RefuseDependencies("a test"),
            )
            .await
            .expect_err("the evaluator is gone");

        assert!(error.is::<EvalWorkerCrash>());
        assert!(error.to_string().contains("memory guard"), "{error}");
    }

    #[tokio::test]
    async fn the_request_timeout_leaves_out_the_wait_for_builds() {
        let answer = EvalRequest::BuildDone { error: None };
        let (mut worker, _) = asking_worker(
            "slow-build",
            &plan_request(),
            &EvalResponse::NeedsBuild {
                derived_paths: vec!["/nix/store/aaaa-src.drv^out".into()],
                attribute_path: vec!["packages".into()],
            },
            framed(&encode_request(&answer).unwrap()).len(),
            &plan_ok(),
        );
        let limit = Duration::from_secs(1);
        worker.request_timeout = Some(limit);

        worker
            .plan(
                placeholder_repo_eval_target(),
                vec![],
                &SlowBuilds(limit * 2),
            )
            .await
            .expect("only the evaluation counts");
        assert!(!worker.has_failed_import_or_fetch);
    }

    #[async_trait::async_trait]
    impl EvalDependencies for RecordingDependencies {
        async fn build_imports(
            &self,
            derived_paths: Vec<String>,
            attribute_path: Vec<String>,
        ) -> Result<(), String> {
            lock(&self.builds).push((derived_paths, attribute_path));
            Err("no builder here".into())
        }

        async fn fetch_input(&self, request: String) -> Result<String, String> {
            lock(&self.inputs).push(request);
            Ok(r#"{"storePath":"/nix/store/aaaa-source"}"#.into())
        }

        fn share_folder(&self, _folder: &Arc<PendingDerivationFolder>) {}
    }

    fn asking_worker(
        tag: &str,
        request: &EvalRequest,
        need: &EvalResponse,
        answer_len: usize,
        done: &EvalResponse,
    ) -> (EvalWorker, std::path::PathBuf) {
        let request_len = framed(&encode_request(request).unwrap()).len();
        let need = temp_file(
            &format!("{tag}-need"),
            &framed(&encode_response(need).unwrap()),
        );
        let done = temp_file(
            &format!("{tag}-done"),
            &framed(&encode_response(done).unwrap()),
        );
        let answer = std::env::temp_dir().join(format!(
            "gradient-transport-test-{}-{tag}-answer",
            std::process::id()
        ));
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!(
            "head -c {request_len} >/dev/null; cat '{}'; head -c {answer_len} >'{}'; cat '{}'; cat >/dev/null",
            need.display(),
            answer.display(),
            done.display()
        ));
        let worker = EvalWorker::from_command(cmd).expect("spawn sh");
        (worker, answer)
    }

    fn framed(payload: &[u8]) -> Vec<u8> {
        let mut frame = u32::try_from(payload.len())
            .expect("frame fits")
            .to_le_bytes()
            .to_vec();
        frame.extend_from_slice(payload);
        frame
    }

    fn temp_file(tag: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "gradient-transport-test-{}-{tag}",
            std::process::id()
        ));
        std::fs::write(&path, bytes).expect("write temp file");
        path
    }

    fn plan_request() -> EvalRequest {
        EvalRequest::Plan {
            eval_target: placeholder_repo_eval_target(),
            wildcards: vec![],
        }
    }

    fn plan_ok() -> EvalResponse {
        EvalResponse::PlanOk {
            shards: vec![],
            errors: vec![],
        }
    }

    #[tokio::test]
    async fn recv_answers_a_build_request_and_returns_the_final_frame() {
        let expected_answer = EvalRequest::BuildDone {
            error: Some("no builder here".into()),
        };
        let (mut worker, answer) = asking_worker(
            "build",
            &plan_request(),
            &EvalResponse::NeedsBuild {
                derived_paths: vec!["/nix/store/aaaa-src.drv^out".into()],
                attribute_path: vec!["packages".into()],
            },
            framed(&encode_request(&expected_answer).unwrap()).len(),
            &plan_ok(),
        );
        let dependencies = RecordingDependencies::default();

        let (shards, errors) = worker
            .plan(placeholder_repo_eval_target(), vec![], &dependencies)
            .await
            .expect("the final frame after the build request");

        assert!(shards.is_empty() && errors.is_empty());
        assert!(worker.has_failed_import_or_fetch);
        assert_eq!(
            dependencies.builds.into_inner().unwrap_or_default(),
            vec![(
                vec!["/nix/store/aaaa-src.drv^out".to_string()],
                vec!["packages".to_string()]
            )]
        );
        let written = std::fs::read(&answer).expect("the answer frame");
        let back = decode_request(&written[4..]).expect("a request frame");
        assert!(
            matches!(&back, EvalRequest::BuildDone { error } if error.as_deref() == Some("no builder here")),
            "{back:?}"
        );
        assert!(!worker.in_flight(), "the call ended in lockstep");
    }

    #[tokio::test]
    async fn recv_answers_an_input_request_through_the_dependencies() {
        let request = r#"{"builtin":"fetchTree","args":{"type":"tarball","url":"https://x"}}"#;
        let expected_answer = EvalRequest::InputDone {
            response: Some(r#"{"storePath":"/nix/store/aaaa-source"}"#.into()),
            error: None,
        };
        let (mut worker, answer) = asking_worker(
            "input",
            &plan_request(),
            &EvalResponse::NeedsInput {
                request: request.into(),
            },
            framed(&encode_request(&expected_answer).unwrap()).len(),
            &plan_ok(),
        );
        let dependencies = RecordingDependencies::default();

        worker
            .plan(placeholder_repo_eval_target(), vec![], &dependencies)
            .await
            .expect("the final frame after the input request");

        assert_eq!(
            dependencies.inputs.into_inner().unwrap_or_default(),
            vec![request.to_string()]
        );
        let written = std::fs::read(&answer).expect("the answer frame");
        let back = decode_request(&written[4..]).expect("a request frame");
        assert!(
            matches!(&back, EvalRequest::InputDone { response: Some(r), error: None } if r.contains("aaaa-source")),
            "{back:?}"
        );
        assert!(!worker.in_flight(), "the call ended in lockstep");
    }

    #[tokio::test]
    async fn a_failed_fetch_carries_what_git_printed_to_stderr() {
        let request = EvalRequest::FetchInput {
            request: r#"{"builtin":"fetchTree","args":{"type":"git","url":"https://x"}}"#.into(),
            git_subprocess_environment: vec![],
            allowed_fetch_uri_prefixes: vec![],
        };
        let request_len = framed(&encode_request(&request).unwrap()).len();
        let failure = temp_file(
            "fetch-failure",
            &framed(
                &encode_response(&EvalResponse::Err {
                    message: "Failed to fetch git repository 'https://x'".into(),
                })
                .unwrap(),
            ),
        );
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!(
            "head -c {request_len} >/dev/null; cat '{}'; cat >/dev/null; echo \"fatal: could not read Username for 'https://me:PW@x'\" >&2",
            failure.display()
        ));
        let worker = EvalWorker::from_command(cmd).expect("spawn sh");

        let EvalRequest::FetchInput {
            request,
            git_subprocess_environment,
            allowed_fetch_uri_prefixes,
        } = request
        else {
            unreachable!()
        };
        let error = worker
            .fetch_input_once(
                request,
                git_subprocess_environment,
                allowed_fetch_uri_prefixes,
                Arc::new(NoDownloads),
            )
            .await
            .expect_err("the subprocess answered with an error");

        let message = format!("{error:#}");
        assert!(
            message.contains("could not read Username for 'https://x'"),
            "{message}"
        );
        assert!(
            message.contains("Failed to fetch git repository"),
            "{message}"
        );
    }

    #[test]
    fn the_printed_output_of_a_fetch_hides_the_login() {
        let test = "pool::transport::tests::a_failed_fetch_carries_what_git_printed_to_stderr";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .output()
            .unwrap();

        let printed = String::from_utf8_lossy(&output.stderr);
        assert!(
            printed.contains("fatal: could not read Username for 'https://x'"),
            "{printed}"
        );
        assert!(!printed.contains("PW"), "{printed}");
    }

    struct NoDownloads;

    impl DownloadSink for NoDownloads {
        fn transfer(&self, _id: u64, _done: u64, _expected: u64) {}
    }

    #[test]
    fn worker_secrets_stay_out_of_the_eval_subprocess() {
        for kept in [
            "PATH",
            "HOME",
            "NIX_REMOTE",
            "XDG_CACHE_HOME",
            "SSL_CERT_FILE",
            "https_proxy",
            "GRADIENT_WORKER_LOG_LEVEL_DEFAULT",
        ] {
            assert!(
                is_env_var_allowed_in_nix_eval_subprocess(kept.as_ref()),
                "{kept}"
            );
        }
        for dropped in [
            "GRADIENT_WORKER_PEERS",
            "GRADIENT_WORKER_EXEC_SOPS_KEY_FILE",
            "CREDENTIALS_DIRECTORY",
            "AWS_SECRET_ACCESS_KEY",
            "LD_PRELOAD",
        ] {
            assert!(
                !is_env_var_allowed_in_nix_eval_subprocess(dropped.as_ref()),
                "{dropped}"
            );
        }
    }

    #[test]
    fn only_the_fetch_subprocess_clears_nix_logins_of_the_host() {
        let nix_config = |remove_worker_credentials| {
            eval_subprocess_command(
                Path::new("/usr/bin/gradient"),
                &SpawnConfig {
                    cache_dir: "/tmp/cache".into(),
                    trace_dir: None,
                    metrics: false,
                    fetch_through_parent: false,
                    daemon_socket_path: None,
                    eval_mode: EvalMode::PureEvalOn,
                    remove_worker_credentials,
                    request_timeout: None,
                },
            )
            .as_std()
            .get_envs()
            .find(|(name, _)| *name == "NIX_CONFIG")
            .and_then(|(_, value)| value)
            .map(|value| value.to_string_lossy().into_owned())
        };

        let cleared = nix_config(true).unwrap();
        assert!(
            cleared.ends_with("\naccess-tokens =\nnetrc-file = /dev/null\n"),
            "{cleared}"
        );
        assert_ne!(nix_config(false), Some(cleared));
    }

    #[test]
    fn eval_subprocess_connects_to_the_configured_daemon_socket() {
        let command = eval_subprocess_command(
            Path::new("/usr/bin/gradient"),
            &SpawnConfig {
                cache_dir: "/tmp/cache".into(),
                trace_dir: None,
                metrics: false,
                request_timeout: None,
                fetch_through_parent: false,
                daemon_socket_path: Some("/tmp/limited/daemon.sock".into()),
                eval_mode: EvalMode::PureEvalOn,
                remove_worker_credentials: false,
            },
        );
        let environment = |variable: &str| {
            command
                .as_std()
                .get_envs()
                .find(|(name, _)| *name == variable)
                .and_then(|(_, value)| value)
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        assert_eq!(environment("NIX_REMOTE"), "unix:///tmp/limited/daemon.sock");
        assert!(environment("NIX_CONFIG").ends_with("\nstore = unix:///tmp/limited/daemon.sock\n"));
    }

    #[test]
    fn the_spawned_command_asks_for_the_eval_subprocess() {
        let plain = eval_subprocess_command(
            Path::new("/usr/bin/gradient"),
            &SpawnConfig {
                cache_dir: "/tmp/cache".into(),
                trace_dir: None,
                metrics: false,
                fetch_through_parent: false,
                daemon_socket_path: None,
                eval_mode: EvalMode::PureEvalOn,
                remove_worker_credentials: false,
                request_timeout: None,
            },
        );
        let args: Vec<String> = plain
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, vec!["--eval-subprocess".to_string()]);
        assert!(
            plain.as_std().get_envs().any(
                |(k, v)| k == "NIX_CACHE_HOME" && v == Some(std::ffi::OsStr::new("/tmp/cache"))
            )
        );
        assert!(
            !plain
                .as_std()
                .get_envs()
                .any(|(k, _)| k == "NIX_SHOW_STATS")
        );

        let metrics = eval_subprocess_command(
            Path::new("/usr/bin/gradient"),
            &SpawnConfig {
                cache_dir: "/tmp/cache".into(),
                trace_dir: Some("/tmp/trace".into()),
                metrics: true,
                fetch_through_parent: true,
                daemon_socket_path: None,
                eval_mode: EvalMode::PureEvalOn,
                remove_worker_credentials: false,
                request_timeout: None,
            },
        );
        let args: Vec<String> = metrics
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--eval-subprocess".to_string(),
                "--eval-metrics".to_string()
            ]
        );
        assert!(
            metrics
                .as_std()
                .get_envs()
                .any(|(k, v)| k == "GRADIENT_WORKER_LOG_TRACE_DIR"
                    && v == Some(std::ffi::OsStr::new("/tmp/trace")))
        );
        assert!(
            metrics
                .as_std()
                .get_envs()
                .any(|(k, v)| k == "NIX_SHOW_STATS" && v == Some(std::ffi::OsStr::new("1")))
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn evaluator_subprocess_has_transparent_huge_pages_off() {
        let mut command = Command::new("cat");
        command.arg("/proc/self/status");
        set_child_stack_and_thp(&mut command);

        let status = command.output().await.expect("run cat").stdout;

        let status = String::from_utf8(status).expect("utf-8");
        assert!(
            status.lines().any(|line| line == "THP_enabled:\t0"),
            "{status}"
        );
    }
}
