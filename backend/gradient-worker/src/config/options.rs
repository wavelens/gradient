/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::PathBuf;

use clap::{Args, Parser};
use gradient_derive::config_group;

#[cfg(feature = "exec")]
use super::exec::ExecArgs;

/// CLI arguments and environment variables for `gradient-worker`.
#[config_group(env = "worker", no_default)]
#[derive(Parser, Debug, Clone)]
#[command(name = "gradient-worker", about = "Gradient build worker")]
pub struct WorkerConfig {
    /// WebSocket URL of the Gradient server's `/proto` endpoint. `null` skips the outbound
    /// connection, leaving only incoming server connections through
    /// {option}`services.gradient.worker.discoverable`.
    pub server_url: Option<String>,

    /// Peer-to-token mappings for challenge-response authentication.
    /// Each line holds one `peer_id:token` pair.
    /// A `*:token` line answers every challenged peer UUID with `token`.
    /// Each named peer is a project, cache, or proxy UUID.
    /// Mutually exclusive with `--peers-file`.
    pub peers: Option<String>,

    /// File of peer tokens for challenge-response authentication with the server,
    /// with `peer_id:token` per line and `#` starting a comment.
    ///
    /// ```
    /// <uuid>:<token>
    /// *:<token>
    /// ```
    ///
    /// Use peer ID `*` to match any UUID in the server's challenge.
    /// Tokens are 48 byte random secrets, for example from {command}`openssl rand -base64 48`.
    /// Register them via the API through `POST /api/v1/projects/{project}/workers`.
    /// Set it to `null` for open mode without authentication; avoid that in a production setup.
    pub peers_file: Option<PathBuf>,

    /// Directory holding the worker's state.
    #[arg(default_value = "/var/lib/gradient-worker")]
    pub base_dir: PathBuf,

    /// Worker UUID. `null` generates one on first start and stores it in
    /// {file}`<services.gradient.worker.baseDir>/worker-id`. Set it when the UUID must be known
    /// in advance, for example to register the worker in
    /// {option}`services.gradient.state.workers`.
    pub id: Option<String>,

    /// Locality label advertised to the scheduler. A cluster job asking for one zone places
    /// every member on workers with the same label. `null` places the worker among the
    /// unlabelled workers.
    pub zone: Option<String>,

    /// Address at which other members of a cluster job connect to this worker, passed through
    /// verbatim in the cluster roster. `null` advertises none.
    pub endpoint: Option<String>,

    /// Path to the `ssh` binary, resolved via `PATH` by default.
    /// Nix uses it as `GIT_SSH_COMMAND` for private flake inputs.
    #[arg(default_value = "ssh")]
    pub ssh_bin: String,

    /// Directory for the indirect GC roots pinning each running build's inputs and outputs against
    /// a concurrent {command}`nix-collect-garbage`. An empty string disables pinning.
    #[arg(default_value = "/nix/var/nix/gcroots/gradient")]
    pub gcroots_dir: String,

    /// Whether to enable incoming server connections on `/proto`.
    #[arg(default_value = "false")]
    pub discoverable: bool,

    /// IP address the worker listens on for incoming server connections.
    #[arg(default_value = "127.0.0.1")]
    pub listen_addr: String,

    /// Port the worker listens on for incoming server connections.
    #[arg(default_value_t = 3100)]
    pub port: u16,

    /// File of token hashes required from connecting servers,
    /// with `peer_id:hash` per line and `#` starting a comment.
    /// A hash is an argon2 PHC string or the lowercase SHA-256 hex digest of the token itself,
    /// for example from {command}`printf %s "$TOKEN" | sha256sum`.
    /// Peer ID `*` matches any peer.
    /// The worker reads this file only with {env}`GRADIENT_WORKER_DISCOVERABLE`.
    /// Set it to `null` to accept every server; avoid that in a production setup.
    pub accepted_server_tokens_file: Option<PathBuf>,

    /// Workers stop accepting new jobs and exit with code 0 after this many seconds with no
    /// assigned jobs. Completed jobs with unsent results count as assigned. Use this option on
    /// hosts that are discarded after exit. The systemd unit doesn't restart the worker. Workers
    /// keep running with `null`.
    pub idle_timeout: Option<u64>,

    /// Number of seconds from start before the worker can drain, complete running jobs and exit
    /// with code 0. The worker discards running jobs if the worker loses the server connection at
    /// that point. The server queues them again. Hosts that get destroyed after exit can use this
    /// option. The systemd unit doesn't restart the worker. With `null`, the worker can run
    /// forever.
    pub max_lifetime: Option<u64>,

    /// Run configuration checks from flags and environment variables, then exit. Exit with code 0
    /// for a valid configuration. Print errors and exit with a non-zero code otherwise. Invalid
    /// exec mounts, port ranges, devices, or sops values stop the check on the first error. The
    /// worker doesn't connect, open files, or access the network. A build can run this check at
    /// build time with NixOS option `validate`. Environment variables don't exist by design. This
    /// check can never stop a running worker.
    #[flag_only]
    pub validate: bool,

    /// Re-exec as a Nix evaluator subprocess (internal - do not set manually).
    #[arg(hide = true)]
    pub eval_subprocess: bool,

    /// Drive one eval subprocess over the production rkyv transport from a JSONL request file.
    /// This internal harness serves the NixOS VM integration test.
    #[arg(hide = true)]
    pub eval_driver: Option<String>,

    /// Cap the highest version of the wire protocol that the worker offers during the handshake.
    /// Internal use only, for tests of protocol skew.
    #[arg(hide = true)]
    pub max_protocol_version: Option<u16>,

    #[cfg(feature = "exec")]
    /// Run as the root supervisor of the guest in this directory (internal - do not set manually).
    #[arg(hide = true)]
    pub guest_supervisor: Option<PathBuf>,

    #[cfg(feature = "exec")]
    /// Release the tap for the guest with this id after exit of the root supervisor and after a force-kill (internal - do not set manually).
    #[arg(hide = true)]
    pub release_guest_taps: Option<String>,

    #[command(flatten)]
    pub capabilities: CapabilitiesArgs,
    #[command(flatten)]
    pub system: SystemArgs,
    #[command(flatten)]
    pub nix_daemon: NixDaemonArgs,
    #[command(flatten)]
    pub eval: EvalArgs,
    #[command(flatten)]
    pub build: BuildArgs,
    #[command(flatten)]
    pub nar: NarArgs,
    #[command(flatten)]
    pub log: LogArgs,
    #[cfg(feature = "exec")]
    #[command(flatten)]
    pub exec: ExecArgs,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            server_url: None,
            peers: None,
            peers_file: None,
            base_dir: PathBuf::from("/var/lib/gradient-worker"),
            id: None,
            zone: None,
            endpoint: None,
            ssh_bin: "ssh".to_owned(),
            gcroots_dir: "/nix/var/nix/gcroots/gradient".to_owned(),
            discoverable: false,
            listen_addr: "127.0.0.1".to_owned(),
            port: 3100,
            accepted_server_tokens_file: None,
            idle_timeout: None,
            max_lifetime: None,
            validate: false,
            eval_subprocess: false,
            eval_driver: None,
            max_protocol_version: None,
            #[cfg(feature = "exec")]
            guest_supervisor: None,
            #[cfg(feature = "exec")]
            release_guest_taps: None,
            capabilities: CapabilitiesArgs::default(),
            system: SystemArgs::default(),
            nix_daemon: NixDaemonArgs::default(),
            eval: EvalArgs::default(),
            build: BuildArgs::default(),
            nar: NarArgs::default(),
            log: LogArgs::default(),
            #[cfg(feature = "exec")]
            exec: ExecArgs::default(),
        }
    }
}

#[config_group("capabilities", env = "worker_capabilities")]
#[derive(Args, Debug, Clone)]
pub struct CapabilitiesArgs {
    /// Whether to request the proxy `federate` feature. Only registrations with `can_manage_workers` can get this feature from the server. Workers with this feature receive no jobs and add no workers (`discoverable` required).
    #[arg(default_value = "false")]
    pub federate: bool,

    /// Whether to run Nix flake evaluation. The NixOS module can then set Gradient's Nix fork as the default for `nix.package`.
    #[arg(default_value = "true")]
    pub eval: bool,

    /// Whether to run Nix builds.
    #[arg(default_value = "true")]
    pub build: bool,

    /// Whether this worker may reach the internet. Cloning repositories, fetching flake inputs,
    /// substitutions, downloads and fixed-output builds run only on workers with it.
    #[arg(default_value = "true")]
    pub network: bool,

    /// Whether the server may send project credentials such as SSH keys to this worker.
    #[arg(default_value = "true")]
    pub secrets: bool,

    /// Whether this worker takes exec jobs. Exec jobs also need the server option `exec.enable`,
    /// `exec_enabled` on the task and `enable_exec` on the worker registration.
    #[arg(default_value = "false")]
    pub exec: bool,
}

#[config_group("system", env = "worker_system")]
#[derive(Args, Debug, Clone)]
pub struct SystemArgs {
    /// Nix system types this worker builds for.
    #[arg(value_delimiter = ',')]
    pub architectures: Vec<String>,

    /// Nix system features this worker advertises. An empty list uses the system features of
    /// the Nix store, including those that enabled experimental features imply, such as
    /// `recursive-nix`.
    #[arg(value_delimiter = ',')]
    pub features: Vec<String>,

    /// Single-core speed score advertised to the scheduler; higher is faster. `null`
    /// benchmarks the host at startup.
    pub cpu_core_score: Option<NonZeroU32>,

    /// Free memory in MiB below which the worker kills the one evaluation subprocess large
    /// enough to restore the margin and reports that evaluation as failed instead of letting
    /// the host freeze. `0` uses 10% of total memory, clamped to 128 MiB to 1 GiB.
    /// {option}`services.gradient.worker.eval.maxRss` still bounds steady-state memory.
    #[arg(default_value_t = 0)]
    pub min_free_ram_mb: u64,

    /// The maximum RAM (in MiB) that workers report to the server, reported as total RAM and as
    /// free RAM. The scheduler can leave the rest to other programs on the host. Setting `null`
    /// makes the worker report all RAM. The default for
    /// {option}`services.gradient.worker.exec.guestMemoryMb` is 80% of the reported RAM. This
    /// limit doesn't stop evaluations or builds from using more. Set
    /// {option}`services.gradient.worker.eval.maxMemory` to limit evaluation subprocesses.
    pub reported_ram_limit_mb: Option<NonZeroU64>,
}

impl SystemArgs {
    pub fn ram_to_report(&self, measured_mb: u64) -> u64 {
        self.reported_ram_limit_mb
            .map_or(measured_mb, |limit| measured_mb.min(limit.get()))
    }
}

#[config_group("nix_daemon", env = "worker_nix_daemon")]
#[derive(Args, Debug, Clone)]
pub struct NixDaemonArgs {
    /// Maximum number of connections to the local Nix daemon. At most one quarter of these
    /// connections can hold sandboxes prepared for the next build, capped at 16. The value for an
    /// unset option is 9 x {option}`services.gradient.worker.build.maxConcurrent` + 16 if
    /// {option}`services.gradient.worker.capabilities.build` is on and 16 otherwise. A build can
    /// keep one connection open for the whole run and open up to 8 more for parallel NAR imports.
    /// Short path lookups use up to 32 connections at once. The idle connections in the pool set
    /// the upper limit.
    pub max_connections: Option<NonZeroUsize>,
}

#[config_group("eval", env = "worker_eval")]
#[derive(Args, Debug, Clone)]
pub struct EvalArgs {
    /// The maximum number of concurrent evaluations. With the default (`null`), the worker can accept
    /// additional evaluations only while enough RAM, CPU cores, and evaluation subprocesses are
    /// available. A numeric value can set a fixed limit. `1` doesn't allow two concurrent evaluations.
    pub max_concurrent: Option<NonZeroU32>,

    /// Maximum number of evaluation subprocesses in the pool. Evaluation can start with 4
    /// subprocesses and add more for long-running work. The default `null` is the number of host
    /// cores, capped at 16.
    pub fork_workers: Option<NonZeroUsize>,

    /// Resident memory in bytes for an idle evaluation subprocess. Subprocesses above the limit
    /// restart after the call and free the Nix heap. A call growing past the limit is fine,
    /// with {option}`services.gradient.worker.system.minFreeRamMb` as the host's guard. Keep it
    /// above a typical evaluation's heap.
    #[arg(default_value = "2147483648")]
    pub max_rss: NonZeroU64,

    /// Whether to collect per-evaluation Nix statistics (thunks, heap, peak memory, hotspots,
    /// flake graph). Disable it to skip that overhead.
    #[arg(default_value = "true")]
    pub metrics: bool,

    /// Eval cache directory, exported to evaluation subprocesses as {env}`NIX_CACHE_HOME`.
    /// `null` uses {file}`<services.gradient.worker.baseDir>/eval-cache`.
    pub cache_dir: Option<String>,

    /// Maximum total size (MiB) of the evaluation cache on disk for this worker. Every 15 minutes, the worker can check the size and delete the least recently used files. Files that were used within the last hour stay. Set `0` to disable the limit.
    #[arg(default_value_t = 10 * 1024)]
    pub max_eval_cache_mb: u64,

    /// Whether to share the eval cache with other workers through the server. Evaluations pull
    /// the segments of other workers first and upload new rows as segments while they run.
    #[arg(default_value_t = true)]
    pub cache_share: bool,

    /// Ceiling in MiB for the resident memory of all evaluation subprocesses together.
    /// Subprocesses leave the pool largest first while the total exceeds the ceiling.
    /// Conflicts with {option}`services.gradient.worker.system.minFreeRamMb`.
    pub max_memory: Option<NonZeroU64>,

    /// The maximum time, in seconds, for one evaluator subprocess to compute one request. One
    /// request can target one attribute or a group of attributes. The limit doesn't include wait
    /// time for imported builds and input downloads. The worker stops a subprocess over the limit,
    /// evaluates the attributes of the group one by one and reports an attribute over the limit as
    /// a failure. Use `0` to disable the limit.
    #[arg(default_value_t = 3600)]
    pub request_timeout: u64,

    /// Maximum encoded size in bytes for each outbound batch of EvalResult messages, from 4 KiB to 4 MiB. EvalResult batches carry discovered derivations and inline .drv files up to this limit. Derivations with a .drv file larger than this limit use the normal path for NAR uploads instead of inline in EvalResult. Smaller chunks can prevent a bulk evaluation report from delaying control traffic on slow or high-latency links.
    #[arg(
        value_parser = clap::value_parser!(u64).range(gradient_types::EVAL_CHUNK_BYTES_RANGE),
        default_value_t = 512 * 1024,
    )]
    pub chunk_bytes: u64,
}

#[config_group("build", env = "worker_build")]
#[derive(Args, Debug, Clone)]
pub struct BuildArgs {
    /// Maximum simultaneous builds.
    #[arg(default_value = "32")]
    pub max_concurrent: NonZeroU32,

    /// CPU cores for a build, passed as `--cores`. `null` for every core.
    pub max_cores: Option<NonZeroU32>,

    /// Cgroup directory of {file}`nix-daemon.service`, the parent of the build cgroups, read for
    /// the peak memory of every running build and sent with the heartbeat. The larger of the
    /// predicted and the reported peak.
    /// The build cgroups need {option}`services.gradient.worker.build.metrics` and Gradient's
    /// Nix fork on the daemon. `null` reports nothing.
    pub cgroup: Option<PathBuf>,

    /// Folder for compiler files that are saved after a build. Builds of tasks with "Enable Compile
    /// Cache" set start from these files. All users need access to the parent folder because the
    /// Nix daemon can mount copies in the build sandbox. Set `null` to disable the compile cache for
    /// this worker.
    pub compile_cache_dir: Option<PathBuf>,

    /// Maximum total size of all saved compiler files (MiB). The worker can delete the least
    /// recently used files first and can delete files unused for 14 days. Set `0` to remove the
    /// size limit.
    #[arg(default_value_t = 100 * 1024)]
    pub max_compile_cache_mb: u64,
}

#[config_group("nar", env = "worker_nar")]
#[derive(Args, Debug, Clone)]
pub struct NarArgs {
    /// Upload requests over 1 MiB open at once, waiting for a server grant or transferring.
    /// Half of the limit for any job, a window of 128 for smaller uploads.
    /// The server's upload budget decides how many run and bounds the worker's memory.
    #[arg(default_value = "16")]
    pub max_concurrent_uploads: NonZeroU32,

    /// Seconds after the last write before the worker deletes an unfinished NAR download under
    /// {file}`<services.gradient.worker.baseDir>/nar-partial`. `0` for no cleanup.
    #[arg(default_value_t = 86400)]
    pub partial_ttl_secs: u64,

    /// Size in bytes of each outbound NAR upload chunk, from 4 KiB to 4 MiB.
    /// Smaller chunks can help slow or high-latency links like Tailscale over DERP.
    #[arg(
        value_parser = clap::value_parser!(u64).range(gradient_types::NAR_CHUNK_BYTES_RANGE),
        default_value_t = 512 * 1024,
    )]
    pub chunk_bytes: u64,
}

#[config_group("log", env = "worker_log")]
#[derive(Args, Debug, Clone)]
pub struct LogArgs {
    #[arg(default_value = "info")]
    pub level_default: String,

    pub level_eval: Option<String>,

    pub level_build: Option<String>,

    pub level_proto: Option<String>,

    /// The limit on bytes of build log that the worker can forward for each build in any one minute.
    /// The worker can pause the log for a build over this limit and resume it when the rate is lower.
    /// A note can give the number of skipped lines. The build itself can continue.
    #[arg(default_value_t = 32 * 1024 * 1024)]
    pub burst_bytes_per_min: u64,

    /// Build log bytes forwarded per build within any hour.
    #[arg(default_value_t = 512 * 1024 * 1024)]
    pub sustained_bytes_per_hour: u64,

    /// Whether to forward saved build logs for derivations that already built locally and produce no new logs. Forwarded logs get a cutoff at burstBytesPerMin.
    #[arg(default_value = "true")]
    pub fetch_from_store: bool,

    /// Directory receiving every closed stage span of the worker and its eval subprocesses as
    /// JSON lines, one file per process. `null` disables span tracing.
    pub trace_dir: Option<PathBuf>,
}
