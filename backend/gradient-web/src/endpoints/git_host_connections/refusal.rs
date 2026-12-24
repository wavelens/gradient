/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::refusal::{Refusal, RefusalStatus};
use gradient_db::git_host_connection_repository_grants::GitHostConnectionRepositoryGrantError;
use gradient_types::GitHostConnectionId;
use gradient_types::git_host::{
    AutoAddedTaskDefaultsCheckError, InvalidAllowedRepositoryHost, MIN_WEBHOOK_SECRET_LENGTH,
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum GitHostConnectionRefusal {
    #[error(
        "Invalid Git host type '{host_type}': expected 'gitea', 'forgejo', 'gitlab', or 'github'."
    )]
    InvalidGitHostType { host_type: String },
    #[error(
        "Create a connection of type GitHub with the ID of the installation of the GitHub App."
    )]
    InstallationIdRequired,
    #[error(
        "This server has no GitHub App. GitHub connections don't work. Ask the instance admin to set up a GitHub App."
    )]
    GitHubAppNotConfigured,
    #[error("GitHub cannot find the installation of this app: {reason}")]
    InvalidInstallationId { reason: String },
    #[error(
        "Installations manage connections to GitHub Apps. A request can change only auto_add_project and auto_add_task_defaults for this connection."
    )]
    GitHubConnectionNotEditable,
    #[error(
        "Only a connection to an installation of the GitHub App can add tasks for new repositories automatically."
    )]
    NewRepositoriesNeedGitHubApp,
    #[error(transparent)]
    InvalidAutoAddedTaskDefaults(#[from] AutoAddedTaskDefaultsCheckError),
    #[error(transparent)]
    InvalidAllowedRepositoryHost(#[from] InvalidAllowedRepositoryHost),
    #[error(
        "The connection type can't change to github. GitHub repositories connect through the GitHub App of this server."
    )]
    SwitchToGitHubNotAllowed,
    #[error(
        "GitHub repositories connect through the GitHub App on this server. Ask an instance admin to install the App. All projects see the installation as a connection. Tasks only use the installation with a repository grant that instance admins create for that project and that repository."
    )]
    GitHubNeedsInstanceApp,
    #[error(
        "Connections that receive events require a webhook secret. Enter a new webhook secret instead of clearing it."
    )]
    WebhookSecretRequired,
    #[error(
        "The webhook secret needs at least {MIN_WEBHOOK_SECRET_LENGTH} characters. Leave the field empty to get a generated secret."
    )]
    WebhookSecretTooShort,
    #[error("Use an http or https URL as the address of the Git host. Reason: {0}")]
    InvalidBaseUrl(String),
    #[error(
        "Connections to Gitea or Forgejo need `base_url`, the http or https address of the Git host."
    )]
    GitHostConnectionBaseUrlMissing,
    #[error("Enable receiving events, reporting commit status, or both.")]
    NoCapability,
    #[error("The Git host URL and access token are required to report commit status.")]
    StatusNeedsBaseUrlAndToken,
    #[error("This task can't use Git host connection {id}: {refusal}")]
    GitHostConnectionCannotActOnTaskRepository {
        id: GitHostConnectionId,
        refusal: GitHostConnectionRepositoryGrantError,
    },
    #[error(
        "Connection {name} doesn't report commit statuses. Turn on commit status reporting for this connection, or choose another connection."
    )]
    ConnectionCannotReportStatus { name: String },
    #[error("Select a connection to a Git host before enabling commit status reporting.")]
    ReportStatusNeedsConnection,
    #[error("Select a connection to a Git host on the task before adding a pull request action.")]
    OpenPullRequestNeedsConnection,
    #[error(
        "Pull request actions of this task need a connection to a Git host with Reports status. Remove those actions first or choose a connection with Reports status."
    )]
    OpenPullRequestNeedsReportStatus,
    #[error("{0}")]
    StatusTestNotPossible(String),
    #[error(
        "This commit status can't be resent. A previous send already completed, a send is in progress, or a newer status replaced this one."
    )]
    FailedMessageNotResendable,
    #[error("No Gitea or Forgejo OAuth2 application configured on this server")]
    GiteaOAuth2ApplicationNotConfigured,
    #[error("Connections to the Git host need a signed-in browser session.")]
    GitHostOAuthConnectNeedsSignedInBrowserSession,
    #[error(
        "The connection to this Git host either did not start in this browser session for this project, or it has expired. Start the connection again."
    )]
    GitHostOAuthConnectCookieMissingExpiredOrStartedByOtherSessionUserOrProject,
    #[error(
        "The Git host rejected the authorization code. Restart the connection from the beginning."
    )]
    GitHostRefusedOAuthAuthorizationCode,
    #[error(
        "Sign-in can't set the token of this connection. Sign-in needs a project connection with OAuth2 sign-in enabled on the Gitea or Forgejo instance of the OAuth2 application of this server."
    )]
    GitHostOAuthConnectionIneligible,
    #[error(
        "{field} '{value}' is not a single path segment. Use only letters, digits, '.', '_' and '-'. Don't use '.' or '..'."
    )]
    RepositoryGrantOwnerNotSingleUrlPathSegment { field: &'static str, value: String },
    #[error(
        "repository_name '{value}' is not a repository path. Combine path segments of letters, digits, '.', '_' and '-' with '/', exclude empty segments and exclude '.' or '..'."
    )]
    RepositoryGrantRepositoryNameNotValidRepositoryPath { value: String },
    #[error(
        "repository_name '{value}' ends with '.git'. Leave out '.git', because Gradient strips that suffix from the repository URL of a task."
    )]
    RepositoryGrantNameEndsInGit { value: String },
    #[error("{field} is longer than {max_length} characters.")]
    RepositoryGrantOwnerOrRepositoryNameExceedsMaximumLength {
        field: &'static str,
        max_length: usize,
    },
    #[error(
        "Project \"{project}\" does not belong to this team. Only projects of this team can get a team connection."
    )]
    RepositoryGrantProjectNotInTeam { project: String },
    #[error(
        "This connection can only grant access for GitHub account {account}. Grants for repositories in {owner} can't happen."
    )]
    GrantOwnerNotAppAccount { account: String, owner: String },
    #[error(
        "Only project admins and the GitHub user who installed the App can approve this installation."
    )]
    NotInstallerOrProjectAdmin,
    #[error(
        "This Gradient user has no linked GitHub account, so Gradient can't check push access to the repository. Connect a GitHub account under Settings > Profile > Connected Accounts, or ask the instance admin for a repository grant."
    )]
    GitHubAccountNotLinked,
    #[error(
        "Repository {repository} is not part of the GitHub App installation for {owner}. Add the repository to the installation in the GitHub settings for {owner}."
    )]
    RepositoryNotInInstallation { owner: String, repository: String },
    #[error(
        "The GitHub account cannot push to {repository}. Gradient can connect a project to the GitHub App only for repositories that the GitHub account can push to. Ask an instance admin for a repository grant."
    )]
    CannotPushToRepository { repository: String },
    #[error(
        "Gradient failed to query GitHub whether the user's GitHub account can push to the repository: {reason}"
    )]
    PushAccessCheckUnavailable { reason: String },
}

impl Refusal for GitHostConnectionRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::StatusTestNotPossible(_) | Self::FailedMessageNotResendable => {
                RefusalStatus::Conflict
            }
            Self::GitHostConnectionCannotActOnTaskRepository {
                refusal: GitHostConnectionRepositoryGrantError::RepositoryGrantMissingForTaskProject,
                ..
            }
            | Self::GitHubAccountNotLinked
            | Self::NotInstallerOrProjectAdmin
            | Self::CannotPushToRepository { .. } => RefusalStatus::Forbidden,
            Self::RepositoryNotInInstallation { .. } => RefusalStatus::UnprocessableEntity,
            Self::PushAccessCheckUnavailable { .. } => RefusalStatus::BadGateway,
            Self::GitHostOAuthConnectNeedsSignedInBrowserSession => RefusalStatus::Unauthorized,
            Self::GitHostConnectionBaseUrlMissing => RefusalStatus::UnprocessableEntity,
            Self::GitHostRefusedOAuthAuthorizationCode => RefusalStatus::BadGateway,
            _ => RefusalStatus::BadRequest,
        }
    }
}
