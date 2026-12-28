/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::refusal::{Refusal, RefusalStatus};

#[derive(Debug, thiserror::Error)]
pub(crate) enum ProjectRefusal {
    #[error("Settings in the server configuration define this subscription. Make changes there.")]
    DeclaredInServerStateConfiguration,
    #[error("Project not subscribed to Cache")]
    NotSubscribedToCache,
    #[error(
        "You already have {max} open subscription requests. Wait for a decision or cancel a request first."
    )]
    CacheRequestLimitReached { max: u64 },
    #[error("A ReadOnly subscription can't sign outputs. Change the mode to ReadWrite first.")]
    SignOutputsRequestedForReadOnlyCacheSubscription,
    #[error("team workers are managed on the team page")]
    TeamWorkerManagedOnTeamPage,
    #[error("A project can't drain a worker. Drain it in the team or admin area.")]
    ProjectWorkerPageCannotDrainWorkerOnSharedMachine,
    #[error(
        "The proxy \"{proxy}\" of this worker is a team worker or can serve other projects too. Drain the worker in the Team area or the Admin area."
    )]
    ProjectCannotDrainWorkerOnSharedProxy { proxy: String },
    #[error("{reason}")]
    InvalidSecretName { reason: String },
    #[error("secret value is empty")]
    EmptySecretValue,
    #[error("secret value is larger than 65536 bytes")]
    SecretValueTooLarge,
    #[error("secret \"{name}\" is managed by the declarative state")]
    ManagedSecret { name: String },
    #[error("project key unusable for sops: {reason}")]
    UnusableSopsKey { reason: String },
    #[error("Invalid worker URL: {reason}")]
    InvalidWorkerUrl { reason: String },
    #[error("invalid SSH host key: {reason}")]
    InvalidSshHostPublicKey { reason: String },
    #[error("Host is empty")]
    EmptyGitServerHostName,
    #[error("failed to read host key: {reason}")]
    GitServerSshHostKeyReadFailed { reason: String },
    #[error(
        "\"{host}\" is not a host name with an optional port, like github.com or git.example:8443."
    )]
    GitCredentialHostIsNotBareHost { host: String },
    #[error("Username and password can't be empty.")]
    EmptyGitCredentialUserNameOrPassword,
    #[error(
        "Nix channels remain off for this project. Turn on `enable_nix_channels` in the project settings first."
    )]
    NixChannelsDisabled,
    #[error("a project can have at most {maximum} Nix channels")]
    NixChannelLimitReached { maximum: usize },
    #[error("{reason}")]
    InvalidChannelName { reason: String },
    #[error("{reason}")]
    InvalidChannelUrl { reason: String },
    #[error("Nix channel \"{name}\" is managed by the declarative state")]
    ChannelSetByStateFile { name: String },
    #[error(
        "A project needs a name and a display name. Send both, or send a repository URL to take them from."
    )]
    CreateProjectNameMissing,
    #[error("The sync of gradient.toml failed: {reason}")]
    GradientSyncFailed { reason: String },
    #[error("Repository `{repository}` is in the state file. Change the entry there.")]
    RepositorySetByStateFile { repository: String },
    #[error("A project can list at most {0} repositories.")]
    ListedRepositoryLimitReached(usize),
    #[error("Repository `{repository}` is already in this project.")]
    RepositoryAlreadyListed { repository: String },
    #[error(
        "The project already has `{repository}` registered with the same name `{name}`. Task names start with the repository name, so each repository needs a distinct name."
    )]
    DuplicateRepositoryName { repository: String, name: String },
}

impl Refusal for ProjectRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::NotSubscribedToCache
            | Self::SignOutputsRequestedForReadOnlyCacheSubscription
            | Self::InvalidSecretName { .. }
            | Self::EmptySecretValue
            | Self::SecretValueTooLarge
            | Self::InvalidWorkerUrl { .. }
            | Self::InvalidSshHostPublicKey { .. }
            | Self::EmptyGitServerHostName
            | Self::GitCredentialHostIsNotBareHost { .. }
            | Self::EmptyGitCredentialUserNameOrPassword
            | Self::InvalidChannelName { .. }
            | Self::InvalidChannelUrl { .. }
            | Self::CreateProjectNameMissing => RefusalStatus::BadRequest,
            Self::CacheRequestLimitReached { .. } => RefusalStatus::TooManyRequests,
            Self::GitServerSshHostKeyReadFailed { .. } => RefusalStatus::BadGateway,
            Self::TeamWorkerManagedOnTeamPage
            | Self::ProjectWorkerPageCannotDrainWorkerOnSharedMachine
            | Self::ProjectCannotDrainWorkerOnSharedProxy { .. }
            | Self::DeclaredInServerStateConfiguration
            | Self::ManagedSecret { .. }
            | Self::UnusableSopsKey { .. }
            | Self::NixChannelsDisabled
            | Self::NixChannelLimitReached { .. }
            | Self::ChannelSetByStateFile { .. }
            | Self::GradientSyncFailed { .. }
            | Self::RepositorySetByStateFile { .. }
            | Self::ListedRepositoryLimitReached(_)
            | Self::RepositoryAlreadyListed { .. }
            | Self::DuplicateRepositoryName { .. } => RefusalStatus::Conflict,
        }
    }
}
