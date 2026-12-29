/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod connection;
mod target;
#[cfg(test)]
pub(crate) mod tests;

use super::git_credentials::{CURRENT_THREAD_GIT_CREDENTIALS, CURRENT_THREAD_GIT_TRANSPORT_ERROR};
use super::git_network_limits::{
    GitNetworkStreamReadDeadlineAndByteLimitChecker, RefAdvertisementEnd,
};
use crate::SourceError;
pub(super) use connection::ProtocolVersion;
use connection::SshCommandStream;
use git2::transport::{Service, SmartSubtransport, SmartSubtransportStream, Transport};
use gradient_types::{RepositoryUrl, SecretString};
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_wire::messages::{GitServerSshHostKey, GitSshHostKeyObservation};
use russh::keys::PublicKey;
use std::sync::{Arc, Mutex, PoisonError};
use target::SshTarget;

pub use connection::fetch_ssh_host_key;

pub(super) const SCHEMES: [&str; 3] = ["ssh", "ssh+git", "git+ssh"];

pub(super) fn is_ssh_address(url: &str) -> bool {
    match url.split_once("://") {
        Some((scheme, _)) => SCHEMES.contains(&scheme),
        None => url.parse::<RepositoryUrl>().is_ok(),
    }
}

#[derive(Clone, Debug)]
pub struct SshGitPrivateKeyKnownHostsAndObservations {
    private_key: SecretString,
    host_keys: Vec<GitServerSshHostKey>,
    observations: Arc<Mutex<Vec<GitSshHostKeyObservation>>>,
}

impl SshGitPrivateKeyKnownHostsAndObservations {
    pub fn new(private_key: SecretString, host_keys: Vec<GitServerSshHostKey>) -> Self {
        Self {
            private_key,
            host_keys,
            observations: Arc::default(),
        }
    }

    pub fn observations(&self) -> Vec<GitSshHostKeyObservation> {
        std::mem::take(
            &mut *self
                .observations
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    fn record_host_key_observation(&self, observation: GitSshHostKeyObservation) {
        self.observations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(observation);
    }

    fn find_parsed_saved_host_public_key_for_host_and_port(
        &self,
        host: &str,
        port: u16,
    ) -> Result<Option<PublicKey>, String> {
        let host = host.to_lowercase();
        self.host_keys
            .iter()
            .find(|saved| saved.host.to_lowercase() == host && saved.port == port)
            .map(|saved| {
                PublicKey::from_openssh(&saved.public_key).map_err(|error| {
                    format!(
                        "Host key stored for {host}:{port} is not a valid OpenSSH public key ({error})."
                    )
                })
            })
            .transpose()
    }
}

pub(super) fn transport(remote: &git2::Remote<'_>) -> Result<Transport, git2::Error> {
    let subtransport = SshSubtransport::new_with_thread_credentials(remote.url()?)?;
    Transport::smart(remote, false, subtransport)
}

pub(super) struct SshSubtransport {
    credentials: Option<SshGitPrivateKeyKnownHostsAndObservations>,
    http_client_with_outbound_address_allowlist: HttpClientForUserSuppliedUrls,
}

impl SshSubtransport {
    pub(super) fn new_with_thread_credentials(url: &str) -> Result<Self, git2::Error> {
        CURRENT_THREAD_GIT_CREDENTIALS.with_borrow(|credentials| {
            if credentials.ssh_git_private_key_and_known_hosts.is_some()
                && !credentials.allows_url(url)
            {
                let refusal = SourceError::RepositoryNotInProjectTasksOrAllowedHosts {
                    url: url.to_owned(),
                };
                let message = refusal.to_string();
                CURRENT_THREAD_GIT_TRANSPORT_ERROR.set(Some(refusal));
                return Err(git2::Error::from_str(&message));
            }
            Ok(Self {
                credentials: credentials.ssh_git_private_key_and_known_hosts.clone(),
                http_client_with_outbound_address_allowlist: credentials.http_client().clone(),
            })
        })
    }

    pub(super) fn start_upload_pack(
        &self,
        url: &str,
        version: ProtocolVersion,
    ) -> Result<SshCommandStream, git2::Error> {
        self.start_git_program(url, "git-upload-pack", version)
    }

    fn start_git_program(
        &self,
        url: &str,
        program: &str,
        version: ProtocolVersion,
    ) -> Result<SshCommandStream, git2::Error> {
        let credentials = self
            .credentials
            .as_ref()
            .ok_or_else(|| git2::Error::from_str("SSH remote needs a private key"))?;
        let key = russh::keys::decode_secret_key(credentials.private_key.expose(), None)
            .map_err(|e| git2::Error::from_str(&format!("invalid SSH private key: {e}")))?;
        let target = SshTarget::parse(url).map_err(|e| git2::Error::from_str(&e.to_string()))?;
        let command = target.command(program);

        SshCommandStream::open(
            &target,
            key,
            command,
            version,
            credentials,
            &self.http_client_with_outbound_address_allowlist,
        )
        .map_err(|e| git2::Error::from_str(&format!("SSH to {}: {e}", target.host)))
    }
}

impl SmartSubtransport for SshSubtransport {
    fn action(
        &self,
        url: &str,
        action: Service,
    ) -> Result<Box<dyn SmartSubtransportStream>, git2::Error> {
        let program = match action {
            Service::UploadPackLs => "git-upload-pack",
            Service::ReceivePackLs => "git-receive-pack",
            Service::UploadPack | Service::ReceivePack => {
                return Err(git2::Error::from_str("SSH stream requested twice"));
            }
        };

        let stream = self.start_git_program(url, program, ProtocolVersion::Version0)?;
        Ok(Box::new(
            GitNetworkStreamReadDeadlineAndByteLimitChecker::new(
                stream,
                RefAdvertisementEnd::AdvertisementEndsAtFirstFlushPacket,
            ),
        ))
    }

    fn close(&self) -> Result<(), git2::Error> {
        Ok(())
    }
}
