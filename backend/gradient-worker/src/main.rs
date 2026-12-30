/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "unused until a task setting can switch the compiler cache on"
    )
)]
mod compiler_cache;
mod config;
mod connection_state;
mod count;
mod exec;
mod executor;
mod exit_clock;
mod listener;
mod metrics;
mod nix;
mod proto;
mod traits;
mod worker;
mod worker_pool;

#[cfg(feature = "exec")]
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use listener::IncomingConnections;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use config::WorkerConfig;
use connection_state::Disconnected;
#[cfg(feature = "exec")]
use exec::host::ExecHost;
#[cfg(feature = "exec")]
use exec::reattach::ResumedJob;
#[cfg(feature = "exec")]
use exec::sops::WorkerSecrets;
use gradient_util::http_base_url::upstream_cache_url_for_display_without_username_password_query_and_fragment;
use gradient_util::logging::{LogSetup, LogWriter, TraceSetup};
use gradient_worker_client::reconnect::{
    RunOutcome, SessionEnd, backoff_after_session, retry_reconnect,
};
use worker::{JobSlotCounts, Worker};

const MAX_BACKOFF: Duration = Duration::from_secs(60);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);

fn main() -> Result<()> {
    let config = WorkerConfig::parse();
    if config.validate {
        validate_config_and_exit(&collect_worker_config_errors(&config));
    }

    // Logs are going to stderr because eval-worker subprocesses are using stdout for rkyv frames. A
    // tracing line on stdout would corrupt the frame stream.
    let overrides = log_overrides(&config);
    gradient_util::logging::init(
        &LogSetup {
            level: &config.log.level_default,
            overrides: &overrides,
            quiet: &[],
            honor_rust_log: false,
            writer: LogWriter::Stderr,
            trace: config.log.trace_dir.as_deref().map(|dir| TraceSetup {
                dir,
                process: if config.eval_subprocess {
                    "eval"
                } else {
                    "worker"
                },
            }),
        },
        None,
    );

    #[cfg(feature = "exec")]
    {
        if let Some(guest_id) = &config.release_guest_taps {
            return gradient_vm::release_guest_taps_and_sync_ipv6_neighbours_after_supervisor_stop(
                &guest_id.parse().map_err(anyhow::Error::msg)?,
                &config.exec.supervisor_config()?,
            );
        }

        if let Some(dir) = &config.guest_supervisor {
            return gradient_vm::run_supervisor(dir, config.exec.supervisor_config()?);
        }
    }

    if config.eval_subprocess {
        return nix::eval_worker::run_eval_worker(
            config.eval.metrics,
            Some(nix::check_flake_lock_with_allowlist),
        )
        .map_err(anyhow::Error::from);
    }

    if let Some(requests_path) = config.eval_driver.clone() {
        let rt = tokio::runtime::Runtime::new()?;
        let code = rt.block_on(gradient_eval::pool::run_eval_driver(
            &requests_path,
            &config.eval_cache_dir(),
            config.eval.metrics,
        ))?;
        std::process::exit(code);
    }

    let errors = collect_worker_config_errors(&config);
    anyhow::ensure!(errors.is_empty(), "{}", errors.join("\n"));
    gradient_util::http_validation::read_network_interface_addresses_and_log_error_on_failure();
    let server_url = config.outbound_server_url()?;
    config.peer_tokens()?;
    if config.discoverable {
        config.accepted_server_tokens()?;
    }
    exit_clock::clock();

    // The crypto provider, before the first TLS handshake, for rustls 0.23 (#232).
    gradient_util::http::init_crypto_provider();
    gradient_sources::initialize_libgit2_once();
    gradient_eval::pool::remove_unused_folders();

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let server_url_without_credentials_or_query_for_logging = server_url
            .as_deref()
            .and_then(upstream_cache_url_for_display_without_username_password_query_and_fragment)
            .map(|shown| shown.url);
        info!(
            server_url = server_url_without_credentials_or_query_for_logging.as_deref(),
            "gradient-worker starting"
        );

        if server_url.as_deref().is_some_and(|url| !url.contains("proto")) {
            warn!(
                server_url = server_url_without_credentials_or_query_for_logging.as_deref(),
                "server URL does not contain 'proto'; expected the server's /proto WebSocket endpoint (e.g. wss://gradient.example.com/proto)"
            );
        }

        let listener = match config.discoverable {
            true => Some(listener::bind_listener(&config).await?),
            false => None,
        };

        let stop = CancellationToken::new();
        install_signal_handler(stop.clone());
        #[cfg(feature = "exec")]
        let (exec, resumed) = start_exec_host(&config, &stop).await?;
        #[cfg(feature = "exec")]
        if let Some(exec) = &exec {
            install_reload_handler(Arc::clone(&exec.secrets));
        }
        #[cfg(feature = "exec")]
        let kept_logs: Vec<String> = resumed.iter().map(|job| job.stored.job_id.clone()).collect();
        #[cfg(not(feature = "exec"))]
        let kept_logs: Vec<String> = Vec::new();
        if let Err(e) = worker::clear_job_logs(&config, &kept_logs) {
            warn!(error = %e, "could not empty the job log directory");
        }

        let incoming = IncomingConnections::new(stop.clone());
        let executor = worker::build_executor(&config).await?;
        #[cfg(feature = "exec")]
        let executor = executor.with_exec(exec.clone());

        if config.nar.partial_ttl_secs > 0 {
            let gc_config = config.clone();
            let gc_stop = stop.clone();
            #[expect(clippy::disallowed_methods, reason = "returns once the worker stops")]
            tokio::spawn(async move {
                let ttl = std::time::Duration::from_secs(gc_config.nar.partial_ttl_secs);
                let store = match gradient_storage::PartialStore::new(gc_config.nar_partial_dir()) {
                    Ok(s) => s,
                    Err(e) => {
                        warn!(error = %e, "NAR partial GC: open failed");
                        return;
                    }
                };
                let period =
                    std::time::Duration::from_secs((gc_config.nar.partial_ttl_secs / 4).clamp(60, 3600));
                let mut tick = tokio::time::interval(period);
                loop {
                    tokio::select! {
                        _ = gc_stop.cancelled() => return,
                        _ = tick.tick() => {}
                    }
                    match store.gc(ttl).await {
                        Ok(n) if n > 0 => info!(removed = n, "swept stale NAR partials"),
                        Ok(_) => {}
                        Err(e) => warn!(error = %e, "NAR partial GC failed"),
                    }
                }
            });
        }

        let max_build = config.build.max_concurrent.get();
        let max_exec = executor.max_exec_jobs();
        let job_slot_counts = if let Some(max) = config.eval.max_concurrent {
            JobSlotCounts::new(max.get(), max_build, max_exec)
        } else {
            let pool = executor.evaluator.resolver().config().clone();
            let has_memory = worker::extra_eval_memory_check(pool.clone());
            let slot_counts = JobSlotCounts::new_without_evaluation_limit(
                max_build,
                max_exec,
                has_memory.clone(),
            );
            #[expect(clippy::disallowed_methods, reason = "returns once the worker stops")]
            tokio::spawn(stop.clone().run_until_cancelled_owned(
                worker::update_eval_limit_from_host_usage(slot_counts.clone(), pool, has_memory),
            ));
            slot_counts
        };

        if let Some(listener) = listener {
            if config.accepted_server_tokens_file.is_none() {
                warn!(
                    "discoverable without --accepted-server-tokens-file; any server reaching the listener is accepted"
                );
            }
            info!(addr = %config.listen_addr, port = config.port, "listening for incoming server connections");
            #[expect(clippy::disallowed_methods, reason = "returns once the worker stops")]
            tokio::spawn(listener::accept_connections(
                listener,
                incoming.clone(),
                config.clone(),
                executor.clone(),
                job_slot_counts.clone(),
            ));
        }

        sd_notify::notify(&[sd_notify::NotifyState::Ready])?;
        let served = match server_url {
            Some(server_url) => {
                let worker = Worker::start(config.clone(), executor.clone(), job_slot_counts);
                #[cfg(feature = "exec")]
                worker.register_resumed_jobs(resumed);
                run_outbound(worker, &server_url, stop, &incoming, config.exit_limits()).await
            }
            None => {
                #[cfg(feature = "exec")]
                if let Some(exec) = &exec {
                    exec.stop_resumed(resumed).await;
                }
                serve_incoming_only(&stop, &incoming, config.exit_limits()).await;
                Ok(())
            }
        };
        executor.shutdown().await;
        #[cfg(feature = "exec")]
        if let Some(exec) = &exec {
            exec.stop_with_worker().await;
        }
        served
    })
}

fn collect_worker_config_errors(config: &WorkerConfig) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(max) = config.max_protocol_version {
        let oldest = *gradient_wire::PROTO_VERSIONS.start();
        if max < oldest {
            errors.push(format!(
                "Maximum protocol version {max} is older than the oldest supported protocol version {oldest}."
            ));
        }
    }
    #[cfg(feature = "exec")]
    {
        #[expect(
            clippy::disallowed_methods,
            reason = "GRADIENT_WORKER_EXEC_SUBNET is a removed Gradient option. Workers read the variable only to refuse to start when the option is still set."
        )]
        let removed_exec_subnet_env_var_value =
            std::env::var_os(config::REMOVED_GRADIENT_WORKER_EXEC_SUBNET_ENV_VAR_NAME);
        errors.extend(
            config::fail_on_removed_exec_subnet_env_var(
                removed_exec_subnet_env_var_value.as_deref(),
            )
            .err()
            .map(|error| error.to_string()),
        );
    }
    errors.extend(config.validation_errors());
    errors
}

fn validate_config_and_exit(errors: &[String]) -> ! {
    if errors.is_empty() {
        println!("The worker configuration is valid.");
        std::process::exit(0);
    }
    eprintln!("Invalid worker configuration.");
    for error in errors {
        eprintln!("  - {error}");
    }
    std::process::exit(1);
}

#[cfg(feature = "exec")]
async fn start_exec_host(
    config: &WorkerConfig,
    stop: &CancellationToken,
) -> Result<(Option<Arc<ExecHost>>, Vec<ResumedJob>)> {
    if !config.capabilities.exec {
        return Ok((None, Vec::new()));
    }
    let worker_id = worker::load_or_generate_id(&config.base_dir, config.id.as_deref())?;
    let (exec, resumed) = ExecHost::start(config, worker_id, stop.clone()).await?;
    Ok((Some(exec), resumed))
}

async fn serve_incoming_only(
    stop: &CancellationToken,
    incoming: &IncomingConnections,
    limits: exit_clock::ExitLimits,
) {
    info!("no server URL; serving incoming server connections only");
    tokio::select! {
        _ = stop.cancelled() => {}
        () = exit_clock::clock().wait_for_exit_limit(&limits) => {}
    }
    info!("shutdown requested or exit limit reached");
    incoming.stop_accepting_and_wait_for_sessions().await;
    stop.cancel();
}

async fn run_outbound(
    worker: Worker<Disconnected>,
    server_url: &str,
    stop: CancellationToken,
    incoming: &IncomingConnections,
    limits: exit_clock::ExitLimits,
) -> Result<()> {
    let mut backoff = INITIAL_BACKOFF;

    let initial = tokio::select! {
        _ = stop.cancelled() => None,
        () = exit_clock::clock().wait_for_exit_limit(&limits) => None,
        conn = async {
            loop {
                match worker.connect(server_url).await {
                    Ok(conn) => break conn,
                    Err(e) => {
                        error!(
                            error = %format!("{e:#}"),
                            delay_secs = backoff.as_secs(),
                            "connection failed; retrying"
                        );
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                    }
                }
            }
        } => Some(conn),
    };
    let Some(conn) = initial else {
        info!("shutdown requested or exit limit reached during initial connect");
        drop(worker);
        incoming.stop_accepting_and_wait_for_sessions().await;
        stop.cancel();
        return Ok(());
    };
    let mut worker = worker.into_connected(conn);
    backoff = INITIAL_BACKOFF;

    loop {
        let (disconnected, outcome) = worker.run(stop.clone()).await;

        if stop.is_cancelled() {
            info!("worker stopped or reached an exit limit; tearing down");
            drop(disconnected);
            incoming.stop_accepting_and_wait_for_sessions().await;
            return Ok(());
        }

        let session_end = match outcome {
            Ok(outcome) => {
                match outcome {
                    RunOutcome::Drained => warn!(
                        delay_secs = backoff.as_secs(),
                        "server drained the session; reconnecting until it is back"
                    ),
                    RunOutcome::Refused => warn!(
                        delay_secs = backoff.as_secs(),
                        "server refused the session; backing off"
                    ),
                    RunOutcome::CleanDisconnect => {
                        warn!(
                            delay_secs = backoff.as_secs(),
                            "connection closed; reconnecting"
                        )
                    }
                }
                SessionEnd::from(outcome)
            }
            Err(e) => {
                error!(error = %format!("{e:#}"), delay_secs = backoff.as_secs(), "dispatch loop error; reconnecting");
                SessionEnd::Served
            }
        };

        let reconnected = tokio::select! {
            _ = stop.cancelled() => None,
            () = exit_clock::clock().wait_for_exit_limit(&limits) => None,
            conn = retry_reconnect(
                async || disconnected.connect(server_url).await,
                |delay| tokio::time::sleep(delay),
                backoff,
                MAX_BACKOFF,
            ) => Some(conn),
        };
        match reconnected {
            Some(conn) => {
                info!("reconnected successfully");
                worker = disconnected.into_connected(conn);
                backoff = backoff_after_session(backoff, session_end, INITIAL_BACKOFF, MAX_BACKOFF);
            }
            None => {
                info!("shutdown requested or exit limit reached during reconnect");
                drop(disconnected);
                incoming.stop_accepting_and_wait_for_sessions().await;
                stop.cancel();
                return Ok(());
            }
        }
    }
}

fn install_signal_handler(stop: CancellationToken) {
    #[expect(
        clippy::disallowed_methods,
        reason = "outlives every session; ends with the first stop signal"
    )]
    tokio::spawn(async move {
        next_stop_signal().await;
        info!("stop requested; aborting running jobs so the server queues them again");
        stop.cancel();
    });
}

#[cfg(feature = "exec")]
fn install_reload_handler(secrets: Arc<WorkerSecrets>) {
    use tokio::signal::unix::{SignalKind, signal};
    let mut hangup = match signal(SignalKind::hangup()) {
        Ok(hangup) => hangup,
        Err(e) => {
            error!(error = %e, "failed to install SIGHUP handler; worker sops secrets reload only on restart");
            return;
        }
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "outlives every session; ends with the process"
    )]
    tokio::spawn(async move {
        while hangup.recv().await.is_some() {
            match secrets.reload() {
                Ok(count) => info!(count, "reloaded worker sops secrets"),
                Err(e) => {
                    error!(error = %format!("{e:#}"), "worker sops secrets not reloaded; keeping the previous values")
                }
            }
        }
    });
}

async fn next_stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => tokio::select! {
                _ = tokio::signal::ctrl_c() => info!("received SIGINT"),
                _ = sigterm.recv() => info!("received SIGTERM"),
            },
            Err(e) => {
                error!(error = %e, "failed to install SIGTERM handler; SIGINT only");
                let _ = tokio::signal::ctrl_c().await;
                info!("received SIGINT");
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        info!("received Ctrl-C");
    }
}

fn log_overrides(config: &WorkerConfig) -> Vec<(&'static str, Option<&str>)> {
    const EVAL_TARGETS: &[&str] = &[
        "gradient_worker::nix",
        "gradient_worker::worker_pool",
        "gradient_worker::executor::eval",
    ];
    const BUILD_TARGETS: &[&str] = &[
        "gradient_worker::executor::build",
        "gradient_worker::executor::upload",
    ];
    const PROTO_TARGETS: &[&str] = &[
        "gradient_worker::proto",
        "gradient_worker::connection_state",
        "gradient_worker::listener",
        "gradient_worker_client",
        "gradient_wire",
    ];

    fn area<'a>(
        targets: &'static [&'static str],
        level: Option<&'a str>,
    ) -> impl Iterator<Item = (&'static str, Option<&'a str>)> {
        targets.iter().map(move |t| (*t, level))
    }

    area(EVAL_TARGETS, config.log.level_eval.as_deref())
        .chain(area(BUILD_TARGETS, config.log.level_build.as_deref()))
        .chain(area(PROTO_TARGETS, config.log.level_proto.as_deref()))
        .collect()
}
