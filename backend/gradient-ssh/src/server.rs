/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::auth::{authorize, check_session_access_still_matches_login, fingerprint};
use crate::gateway::{TerminalSize, run_forward, run_shell};
use crate::gateway_user::{GatewayTarget, gateway_shell_kind};
use crate::roots::Roots;
use crate::session::{Session, SshHandles};
use gradient_types::events::access_recheck::wait_until_access_check_fails;
use gradient_util::shutdown::CancellationToken;
use russh::keys::PrivateKey;
use russh::server::{
    Auth, ChannelOpenHandle, Handle, Msg, Session as SshSession, VerifiedPublicKey,
};
use russh::{Channel, ChannelId, ChannelOpenFailure, Disconnect, MethodKind, MethodSet, Pty};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

const MAX_OPEN_CHANNELS: usize = 256;

pub fn config(host_key: PrivateKey) -> russh::server::Config {
    russh::server::Config {
        methods: MethodSet::from(&[MethodKind::PublicKey][..]),
        keys: vec![host_key],
        auth_rejection_time: Duration::from_secs(1),
        auth_rejection_time_initial: Some(Duration::ZERO),
        inactivity_timeout: Some(Duration::from_secs(3600)),
        preferred: gradient_util::ssh::ALGORITHMS,
        ..Default::default()
    }
}

pub struct SshServer {
    handles: SshHandles,
    roots: Arc<Roots>,
}

impl SshServer {
    pub fn new(handles: SshHandles, roots: Arc<Roots>) -> Self {
        Self { handles, roots }
    }

    pub(crate) fn new_client_connection(&self) -> Connection {
        Connection {
            login_cancel_token: CancellationToken::new(),
            channel_limit: Arc::new(Semaphore::new(MAX_OPEN_CHANNELS)),
            handles: self.handles.clone(),
            roots: self.roots.clone(),
            session: None,
            fingerprint: String::new(),
            channels: HashMap::new(),
            sizes: HashMap::new(),
        }
    }
}

pub struct Connection {
    login_cancel_token: CancellationToken,
    channel_limit: Arc<Semaphore>,
    handles: SshHandles,
    roots: Arc<Roots>,
    session: Option<Arc<Session>>,
    fingerprint: String,
    channels: HashMap<ChannelId, (Channel<Msg>, OwnedSemaphorePermit)>,
    sizes: HashMap<ChannelId, watch::Sender<(u16, u16)>>,
}

fn terminal_size(cols: u32, rows: u32) -> (u16, u16) {
    let clamp = |value: u32| u16::try_from(value).unwrap_or(u16::MAX);
    (clamp(cols), clamp(rows))
}

impl Connection {
    pub(crate) fn login_cancel_token(&self) -> CancellationToken {
        self.login_cancel_token.clone()
    }

    async fn admit_channel(
        &self,
        reply: ChannelOpenHandle,
    ) -> Option<(ChannelOpenHandle, OwnedSemaphorePermit)> {
        match Arc::clone(&self.channel_limit).try_acquire_owned() {
            Ok(permit) => Some((reply, permit)),
            Err(_) => {
                reply.reject(ChannelOpenFailure::ResourceShortage).await;
                None
            }
        }
    }

    fn gateway_target(&self) -> Option<(Arc<Session>, GatewayTarget)> {
        let session = self.session.clone()?;
        let target = session.target.clone()?;
        Some((session, target))
    }

    fn start_gateway_shell(
        &mut self,
        id: ChannelId,
        command: Option<&[u8]>,
        session: &mut SshSession,
    ) -> Result<(), russh::Error> {
        let Some((user_session, target)) = self.gateway_target() else {
            return session.channel_failure(id);
        };
        let Some((channel, permit)) = self.channels.remove(&id) else {
            return session.channel_failure(id);
        };
        session.channel_success(id)?;
        let sizes: Option<TerminalSize> = self.sizes.get(&id).map(watch::Sender::subscribe);
        match gateway_shell_kind(command, sizes.is_some()) {
            Ok(kind) => {
                self.handles.db.shutdown.spawn(async move {
                    run_shell(channel, user_session, target, kind, sizes).await;
                    drop(permit);
                });
            }
            Err(message) => {
                self.handles.db.shutdown.spawn(crate::exec::refuse(
                    session.handle(),
                    id,
                    message.to_owned(),
                ));
            }
        }
        Ok(())
    }
}

async fn recheck_connection_access_and_disconnect_if_changed(
    session: Arc<Session>,
    fingerprint: String,
    connection: Handle,
) {
    let access_lost = wait_until_access_check_fails(
        session.handles.db.events.subscribe(),
        session.owner.user_id(),
        || {
            let session = Arc::clone(&session);
            let fingerprint = fingerprint.clone();
            async move {
                recheck_session_ssh_key_login_from_database_and_cancel_token_on_change_or_error(
                    &session,
                    &fingerprint,
                )
                .await
            }
        },
    );
    tokio::select! {
        () = session.closed.cancelled() => return,
        () = access_lost => {}
    }
    let _ = connection
        .disconnect(
            Disconnect::ByApplication,
            "The server failed to re-check this key's access to the project, or access changed. Reconnect.".to_owned(),
            String::new(),
        )
        .await;
}

pub(crate) async fn recheck_session_ssh_key_login_from_database_and_cancel_token_on_change_or_error(
    session: &Session,
    fingerprint: &str,
) -> bool {
    match check_session_access_still_matches_login(session, fingerprint).await {
        Ok(true) => return true,
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(
                %error,
                "Access recheck of the SSH session failed. Closing the connection."
            );
        }
    }
    session.closed.cancel();
    false
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(session) = &self.session {
            session.closed.cancel();
        }
    }
}

impl russh::server::Handler for Connection {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let fingerprint = fingerprint(key.public_key);
        match authorize(&self.handles, user, &fingerprint).await {
            Ok(session) => {
                self.session = Some(session);
                self.fingerprint = fingerprint;
                Ok(Auth::Accept)
            }
            Err(_) => Ok(Auth::reject()),
        }
    }

    async fn auth_succeeded(&mut self, session: &mut SshSession) -> Result<(), Self::Error> {
        self.login_cancel_token.cancel();
        if let Some(user_session) = self.session.clone() {
            self.handles
                .db
                .shutdown
                .spawn(recheck_connection_access_and_disconnect_if_changed(
                    user_session,
                    self.fingerprint.clone(),
                    session.handle(),
                ));
        }
        Ok(())
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        let Some((reply, permit)) = self.admit_channel(reply).await else {
            return Ok(());
        };
        self.channels.insert(channel.id(), (channel, permit));
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        if self.gateway_target().is_some() {
            return self.start_gateway_shell(id, Some(data), session);
        }
        let (Some((channel, permit)), Some(user_session)) =
            (self.channels.remove(&id), self.session.clone())
        else {
            return session.channel_failure(id);
        };

        session.channel_success(id)?;
        let handle = session.handle();
        let line = String::from_utf8_lossy(data).into_owned();
        let roots = self.roots.clone();
        match crate::commands::parse(&line) {
            Ok(command) => {
                self.handles.db.shutdown.spawn(async move {
                    crate::exec::run(command, channel, handle, user_session, roots).await;
                    drop(permit);
                });
            }
            Err(error) => {
                self.handles
                    .db
                    .shutdown
                    .spawn(crate::exec::refuse(handle, id, error.to_string()));
            }
        }

        Ok(())
    }

    async fn shell_request(
        &mut self,
        id: ChannelId,
        session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        self.start_gateway_shell(id, None, session)
    }

    async fn pty_request(
        &mut self,
        id: ChannelId,
        _term: &str,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        if self.gateway_target().is_none() {
            return Ok(());
        }
        let (sizes, _) = watch::channel(terminal_size(col_width, row_height));
        self.sizes.insert(id, sizes);
        session.channel_success(id)
    }

    async fn window_change_request(
        &mut self,
        id: ChannelId,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        if let Some(sizes) = self.sizes.get(&id) {
            sizes.send_replace(terminal_size(col_width, row_height));
        }
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        _host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        let Some((reply, permit)) = self.admit_channel(reply).await else {
            return Ok(());
        };
        let port = u16::try_from(port_to_connect).ok();
        match (self.gateway_target(), port) {
            (Some((user_session, target)), Some(port)) => {
                self.handles.db.shutdown.spawn(async move {
                    run_forward(channel, reply, user_session, target, port).await;
                    drop(permit);
                });
            }
            _ => {
                reply
                    .reject(ChannelOpenFailure::AdministrativelyProhibited)
                    .await
            }
        }
        Ok(())
    }

    async fn channel_close(
        &mut self,
        id: ChannelId,
        _session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        self.channels.remove(&id);
        self.sizes.remove(&id);
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        _name: &str,
        session: &mut SshSession,
    ) -> Result<(), Self::Error> {
        session.channel_failure(id)
    }
}
