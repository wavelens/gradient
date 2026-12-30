/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_core::{ServerExtensions, init_state};
use gradient_types::Cli;
use gradient_types::cli::{EffectiveConfigOption, LogArgs, MetricsArgs};
use gradient_util::http_base_url::strip_url_credentials_query_and_fragment_from_text;
use gradient_util::logging::{LogSetup, LogWriter, NOISY_DEPS, TraceSetup};
use gradient_web::otlp::{
    OtlpTracerProviderShutdownOnDrop, build_otlp_http_span_export_layer_and_guard,
};
use std::sync::Arc;
use tracing::{info, warn};

fn log_overrides(log: &LogArgs) -> [(&'static str, Option<&str>); 8] {
    [
        ("sea_orm_migration", Some(&log.level_default)),
        ("gradient_web", log.level_web.as_deref()),
        ("gradient_cache", log.level_cache.as_deref()),
        ("gradient_proto", log.level_proto.as_deref()),
        ("gradient_wire", log.level_proto.as_deref()),
        ("gradient_storage::passthrough", log.level_proto.as_deref()),
        ("gradient_scheduler", log.level_scheduler.as_deref()),
        ("gradient_pool", log.level_scheduler.as_deref()),
    ]
}

fn init_logging(
    log: &LogArgs,
    metrics: &MetricsArgs,
) -> std::io::Result<Option<OtlpTracerProviderShutdownOnDrop>> {
    let overrides = log_overrides(log);
    let (otlp_span_export_layer, otlp_tracer_provider_shutdown_guard) =
        build_otlp_http_span_export_layer_and_guard(metrics)
            .map_err(|e| {
                std::io::Error::other(format!("failed to build the span exporter for OTLP: {e}"))
            })?
            .unzip();
    gradient_util::logging::init(
        &LogSetup {
            level: &log.level_default,
            overrides: &overrides,
            quiet: NOISY_DEPS,
            honor_rust_log: true,
            writer: LogWriter::Stdout,
            trace: log.trace_dir.as_deref().map(|dir| TraceSetup {
                dir,
                process: "server",
            }),
        },
        otlp_span_export_layer,
    );
    if otlp_tracer_provider_shutdown_guard.is_some() {
        info!("OTLP span export enabled");
    }
    Ok(otlp_tracer_provider_shutdown_guard)
}

fn crash_report_options() -> sentry::ClientOptions {
    sentry::ClientOptions::default()
        .server_name("gradient-server")
        .before_send(|mut event| {
            let texts = event
                .message
                .iter_mut()
                .chain(event.exception.iter_mut().filter_map(|e| e.value.as_mut()));
            for text in texts {
                *text = strip_url_credentials_query_and_fragment_from_text(text);
            }
            Some(event)
        })
}

pub async fn run(
    cli: Cli,
    effective_options: Vec<EffectiveConfigOption>,
    extensions: ServerExtensions,
) -> std::io::Result<()> {
    let otlp_tracer_provider_shutdown_guard = init_logging(&cli.log, &cli.metrics)?;

    if cli.state.validate {
        return validate_state_and_exit(cli.state.file.as_deref());
    }

    let _guard = if cli.sentry.enable {
        let dsn = gradient_types::cli::effective_sentry_dsn(&cli.sentry);
        info!("Error reporting enabled - initializing Sentry");
        Some(sentry::init((dsn.to_string(), crash_report_options())))
    } else {
        info!("Error reporting disabled");
        None
    };

    let gradient_core::ServerStateWithLock {
        state,
        server_instance,
    } = match init_state(cli, effective_options, extensions).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "server bootstrap failed");
            drop(otlp_tracer_provider_shutdown_guard);
            std::process::exit(1);
        }
    };

    info!(
        version = env!("CARGO_PKG_VERSION"),
        ip = %state.config.server.listen_addr,
        port = state.config.server.port,
        log_level = %state.config.log.level_default,
        web_log_level = state.config.log.level_web.as_deref().unwrap_or("(default)"),
        cache_log_level = state.config.log.level_cache.as_deref().unwrap_or("(default)"),
        proto_log_level = state.config.log.level_proto.as_deref().unwrap_or("(default)"),
        scheduler_log_level = state.config.log.level_scheduler.as_deref().unwrap_or("(default)"),
        "Starting Gradient server"
    );
    gradient_util::http_validation::read_network_interface_addresses_and_log_error_on_failure();

    gradient_db::sbom::compile_readers_in_background();
    let listener = gradient_web::bind_http_server_tcp_listener(&state).await?;
    let db = state.db();
    state.shutdown.spawn(async move {
        if let Err(e) = gradient_db::status::logging::store_and_delete_leftover_logs(&db).await {
            warn!(
                error = format!("{e:#}"),
                "storing the leftover local build logs failed"
            );
        }
    });
    state
        .shutdown
        .supervise_now(state.graph.child_spec(state.db()))
        .await
        .map_err(std::io::Error::other)?;
    let scheduler = Arc::new(gradient_scheduler::Scheduler::new(Arc::clone(&state)));
    for deliveries in
        gradient_effects::delivery_pool_children(Arc::clone(&state), Arc::clone(&scheduler))
    {
        state
            .shutdown
            .supervise_now(deliveries)
            .await
            .map_err(std::io::Error::other)?;
    }

    info!("Starting cache service");
    gradient_cache::start_cache(Arc::clone(&state)).await?;

    if state.config.ssh.enable {
        info!("Starting SSH service");
        gradient_ssh::start(Arc::clone(&state), Arc::clone(&scheduler)).await?;
    }

    info!("Starting web service");
    gradient_web::serve_web(Arc::clone(&state), scheduler, listener, server_instance).await?;

    Ok(())
}

fn validate_state_and_exit(state_file: Option<&str>) -> std::io::Result<()> {
    let Some(path) = state_file else {
        eprintln!("--state-validate requires --state-file");
        std::process::exit(2);
    };
    match gradient_state::validate_state_file(path) {
        Ok(errors) if errors.is_empty() => {
            println!("State configuration '{path}' is valid");
            Ok(())
        }
        Ok(errors) => {
            eprintln!("State configuration '{path}' is invalid:");
            for e in &errors {
                eprintln!("  - {e}");
            }
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("Failed to load state file '{path}': {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_directive(log: &LogArgs) -> String {
        let overrides = log_overrides(log);
        gradient_util::logging::directive(&LogSetup {
            level: &log.level_default,
            overrides: &overrides,
            quiet: NOISY_DEPS,
            honor_rust_log: true,
            writer: LogWriter::Stdout,
            trace: None,
        })
    }

    #[test]
    fn directive_targets_gradient_crates_and_suppresses_noise() {
        let logging = LogArgs {
            level_default: "info".into(),
            level_web: Some("debug".into()),
            level_scheduler: Some("trace".into()),
            ..Default::default()
        };
        let d = server_directive(&logging);
        assert!(d.starts_with("info,"));
        assert!(d.contains("hyper=warn"));
        assert!(d.contains("sqlx=warn"));
        assert!(d.contains("cranelift=warn,regalloc2=warn,wasmtime=warn"));
        assert!(d.contains("gradient_web=debug"));
        assert!(d.contains("gradient_scheduler=trace"));
        assert!(d.contains("gradient_pool=trace"));
        assert!(!d.contains("builder="));
    }

    #[test]
    fn the_proto_level_reaches_the_passed_through_nar_sender() {
        let logging = LogArgs {
            level_proto: Some("trace".into()),
            ..Default::default()
        };
        let d = server_directive(&logging);
        assert!(d.contains("gradient_storage::passthrough=trace"), "{d}");
    }

    #[test]
    fn crash_reports_carry_no_host_name_and_no_logins_of_urls() {
        let options = crash_report_options();
        let before_send = options.before_send.expect("reports are filtered");
        let event = sentry::protocol::Event {
            message: Some("no answer from https://ci:hunter2@git.example/x".into()),
            exception: vec![sentry::protocol::Exception {
                value: Some("open postgres://gradient:hunter2@db/gradient failed".into()),
                ..Default::default()
            }]
            .into(),
            ..Default::default()
        };

        let sent = before_send(event).expect("the report is sent");

        assert!(!format!("{sent:?}").contains("hunter2"), "{sent:?}");
        assert_eq!(options.server_name.as_deref(), Some("gradient-server"));
    }

    #[test]
    fn migration_progress_follows_the_global_level_despite_quiet_sea_orm() {
        let d = server_directive(&LogArgs::default());
        assert!(d.contains("sea_orm=warn"), "{d}");
        assert!(d.contains("sea_orm_migration=info"), "{d}");
    }

    #[test]
    fn directive_without_overrides_is_global_plus_noise() {
        let d = server_directive(&LogArgs::default());
        assert!(d.starts_with("info,"));
        assert!(d.contains("rustls=warn"));
        assert!(!d.contains("gradient_web="));
    }
}

#[cfg(test)]
mod scheduler_speed_test;
