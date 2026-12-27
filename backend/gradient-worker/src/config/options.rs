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
    #[command(flatten)]
    pub nsh: NshArgs,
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
            nsh: NshArgs::default(),
            #[cfg(feature = "exec")]
            exec: ExecArgs::default(),
        }
    }
}

#[config_group("capabilities", env = "worker_capabilities")]
#[derive(Args, Debug, Clone)]
pub struct CapabilitiesArgs {
    /// Whether to forward work and NARs between workers and servers (requires `discoverable`).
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
}

#[config_group("nix_daemon", env = "worker_nix_daemon")]
#[derive(Args, Debug, Clone)]
pub struct NixDaemonArgs {
    /// Maximum number of connections to the local Nix daemon. The value for an unset option is
    /// 48. Evaluations, output uploads and short path lookups share the pool; builds run on the
    /// NSH cluster and hold no daemon connection. The idle connections in the pool set the upper
    /// limit.
    pub max_connections: Option<NonZeroUsize>,
}

#[config_group("eval", env = "worker_eval")]
#[derive(Args, Debug, Clone)]
pub struct EvalArgs {
    /// Maximum simultaneous evaluations.
    #[arg(default_value = "1")]
    pub max_concurrent: NonZeroU32,

    /// Evaluation subprocesses in the pool, equal to the evaluation concurrency. `null` sizes
    /// the pool to the host's core count, capped at 16.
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
    /// Maximum simultaneous build jobs the worker accepts from the server. Every accepted build
    /// job joins a whole-graph NSH build, so the worker itself runs no builder; the limit only
    /// bounds the number of build jobs the server assigns at once.
    #[arg(default_value = "512")]
    pub max_concurrent: NonZeroU32,

    /// CPU cores per build advertised to the server. `null` for every core. The NSH cluster
    /// decides the cores of a build; the value only informs the scheduler.
    pub max_cores: Option<NonZeroU32>,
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

    /// Directory receiving every closed stage span of the worker and its eval subprocesses as
    /// JSON lines, one file per process. `null` disables span tracing.
    pub trace_dir: Option<PathBuf>,
}

#[config_group("nsh", env = "worker_nsh")]
#[derive(Args, Debug, Clone)]
pub struct NshArgs {
    /// Nix store URI of the NSH cluster that builds every derivation, passed as `--store` to the
    /// whole-graph {command}`nix build` of each evaluation.
    #[arg(default_value = "nsh://")]
    pub store_uri: String,

    /// Path to the `nix` binary used for the whole-graph build, the aggregate derivation, the
    /// copy-back of outputs and the scratch-store cleanup; resolved via `PATH` by default.
    #[arg(default_value = "nix")]
    pub nix_bin: String,

    /// User for the `ssh-ng://` copy-back of built outputs from the cluster node that built them.
    /// An empty string uses the SSH default. SSH options come from `NIX_SSHOPTS` in the
    /// worker's environment.
    #[arg(default_value = "")]
    pub ssh_user: String,

    /// Whether to pass `--option remote-building true` so the cluster nodes build in place
    /// and the worker only copies back the outputs of the derivations it reports.
    #[arg(default_value = "true")]
    pub remote_building: bool,

    /// `--option node-max-jobs` of the whole-graph build. `0` leaves it to the node's CPU count.
    #[arg(default_value_t = 0)]
    pub node_max_jobs: u32,

    /// Extra arguments appended to every whole-graph {command}`nix build`, such as
    /// `--option`s of the NSH store.
    #[arg(value_delimiter = ',')]
    pub extra_nix_args: Vec<String>,

    /// Seconds the worker collects build jobs of derivations outside any evaluation it ran into
    /// one ad-hoc whole-graph build before starting it.
    #[arg(default_value_t = 5)]
    pub batch_window_secs: u64,

    /// Maximum simultaneous {command}`nix copy` runs fetching built outputs back from the cluster.
    #[arg(default_value = "8")]
    pub copy_concurrency: NonZeroU32,

    /// Whether to delete the copied outputs from the worker's store after the upload to the
    /// Gradient cache.
    #[arg(default_value = "true")]
    pub delete_after_upload: bool,
}
