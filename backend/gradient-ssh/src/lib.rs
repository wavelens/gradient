/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod auth;
mod basic_derivation;
mod build_log;
mod build_request;
mod build_wait;
mod commands;
mod daemon_build;
mod exec;
mod gateway;
mod gateway_user;
mod host_key;
mod ingest;
mod listener;
mod read_log;
mod roots;
mod server;
mod session;
mod store;
mod store_paths;

pub use auth::{
    check_session_access_still_matches_api_key, open_project_store_backend_for_api_key,
};
use gradient_core::ServerState;
use gradient_scheduler::Scheduler;
pub use session::{SessionIdentity, SshHandles};
use std::sync::Arc;
use std::time::Duration;
pub use store::SshBackend;

const ROOTS_TTL: Duration = Duration::from_secs(3600);

pub async fn start(state: Arc<ServerState>, scheduler: Arc<Scheduler>) -> std::io::Result<()> {
    let ssh = &state.config.ssh;
    let key =
        host_key::load_or_generate(ssh.host_key_file.as_deref(), &state.config.server.base_dir)
            .await
            .map_err(std::io::Error::other)?;
    let config = Arc::new(server::config(key));
    let roots = Arc::new(roots::Roots::new(ROOTS_TTL));
    let handles = SshHandles::from_state(&state, scheduler);
    let connections_before_login = Arc::new(listener::ConnectionPermits::new());
    for host in &ssh.listen_addresses {
        let listener = listener::bind(host, ssh.port).await?;
        tracing::info!(%host, port = ssh.port, "ssh server listening");
        let server = server::SshServer::new(handles.clone(), roots.clone());
        handles.db.shutdown.spawn(listener::accept_connections(
            listener,
            config.clone(),
            server,
            connections_before_login.clone(),
            handles.db.shutdown.clone(),
        ));
    }

    Ok(())
}
