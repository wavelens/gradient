/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::actions::MIN_ACTION_TEST_INTERVAL;
use crate::error::ErrorCode;
use crate::refusal::{Refusal, RefusalStatus};
use gradient_db::sbom::copy_sbom_to_project::MoveExceedsMaximumError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum TaskRefusal {
    #[error("input_name may contain letters, digits, _ - and glob chars * ? [ ]")]
    InvalidInputNameCharacters,
    #[error("input_name must match ^[A-Za-z_][A-Za-z0-9_-]*$")]
    InvalidInputNameStart,
    #[error("override for input '{input_name}' already exists")]
    OverrideExists { input_name: String },
    #[error("{0}")]
    InvalidTriggerConfig(String),
    #[error("'{branch}' isn't a valid name for a Git branch")]
    InvalidBranchName { branch: String },
    #[error("a task can have at most {maximum} triggers")]
    TooManyTriggers { maximum: usize },
    #[error("This attribute already has {maximum} stored paths. Remove another rule first.")]
    TooManyStoredPaths { maximum: usize },
    #[error(
        "The path needs to be a relative path inside the repository (for example, `nixos/modules`)."
    )]
    InvalidRulePath,
    #[error(
        "This task has its own rule for `{path}` in `skip_path_rules`. Change or remove that rule first."
    )]
    PathAlreadyHasSkipRule { path: String },
    #[error("trigger is inactive")]
    InactiveTrigger,
    #[error("the default trigger cannot be deleted, make another trigger the default first")]
    DefaultTriggerDeletion,
    #[error("Only post_request triggers accept new secrets")]
    TriggerSecretReplacementNeedsPostRequestTrigger,
    #[error("{0}")]
    InvalidRepositoryUrl(String),
    #[error("{0}")]
    InvalidWildcard(String),
    #[error(transparent)]
    ChannelBranchMissing(#[from] gradient_types::MissingChannelBranchError),
    #[error("Keep Evaluations must be at least 1")]
    KeepEvaluationsBelowMinimum,
    #[error("Keep Evaluations cannot exceed the server maximum {maximum}")]
    KeepEvaluationsAboveMaximum { maximum: i32 },
    #[error("Failed to access the repository: {reason}")]
    RepositoryCheckFailed { reason: String },
    #[error(
        "The task has a running evaluation or exec job. Wait for the evaluation or exec job to finish, or cancel it. Then move the task."
    )]
    TaskCannotMoveProjectWhileRunningEvaluationsOrExecJobs,
    #[error("Task is already in this project.")]
    AlreadyInProject,
    #[error(
        "The task uses a connection to a Git host that the destination project can't use. Select another connection in the settings of the task repository or in the actions that open pull requests, then move the task."
    )]
    TaskUsesGitHostConnectionTargetProjectCannotUse,
    #[error("team '{team}' has no access to this project")]
    TeamWithoutProjectAccess { team: String },
    #[error("{0}")]
    InvalidWebhookUrl(String),
    #[error("access_token must not be empty")]
    EmptyAccessToken,
    #[error(
        "Send the access_token again if the homeserver URL moves to another scheme, host, or port."
    )]
    StoredAccessTokenWouldBeSentToNewMatrixHomeserver,
    #[error(
        "Send the signing token again to change the URL to a different host. The stored token only signs requests to the current host."
    )]
    WebRequestUrlChangedWithoutNewSigningToken,
    #[error(
        "This delivery can't be resent because the previous send already completed, a send is in progress, the delivery was deleted, or the action is inactive."
    )]
    FailedMessageNotResendable,
    #[error("room_id must be a Matrix room ID like !abc123 or !abc:example.org")]
    InvalidMatrixRoomId,
    #[error("SMTP is not configured on this server")]
    SmtpNotConfigured,
    #[error("Select at least one event. The action does not run without an event.")]
    ActionHasNoEvents,
    #[error("{action_type} requires {secret_field}")]
    MissingSecret {
        action_type: String,
        secret_field: String,
    },
    #[error("send_mail requires at least one recipient")]
    NoMailRecipients,
    #[error("'{recipient}' isn't a valid email address")]
    InvalidMailRecipient { recipient: String },
    #[error(
        "This server doesn't allow email to these recipients: {addresses}. Use a team, a confirmed email address for an account on this server, or a domain that an administrator allowed."
    )]
    UnconfirmedRecipientOutsideDomains { addresses: String },
    #[error("a mail action can have at most {maximum} recipients")]
    TooManyMailRecipients { maximum: usize },
    #[error("the subject template can have at most {maximum} characters")]
    SubjectTemplateTooLong { maximum: usize },
    #[error("This action was active less than {} seconds ago. Try again later.", MIN_ACTION_TEST_INTERVAL.as_secs())]
    TestTooSoon,
    #[error("action with this name already exists")]
    ActionNameTaken,
    #[error("action_type cannot be changed")]
    ActionTypeChange,
    #[error("The action is not active. Turn the action on before a test.")]
    ActionSwitchedOff,
    #[error("open_pr actions cannot carry custom events")]
    CustomEventsNotAllowed,
    #[error("regenerate-token is only valid for send_web_request actions")]
    TokenRegenerationNotSupported,
    #[error("`commit` must be a 40-character hex hash")]
    InvalidCommitHash,
    #[error("Invalid `attr`: {reason}")]
    InvalidAttr { reason: String },
    #[error(
        "The repository has no such commit. Check the commit hash and confirm that Gradient can read the repository."
    )]
    CommitLookupFailed,
    #[error("Evaluation already in progress")]
    EvaluationInProgress,
    #[error("`attr` must be a concrete attribute path, without wildcard syntax")]
    AttrNotConcrete,
    #[error("Unknown evaluation status `{name}`; expected `active`, `terminal`, or a status name")]
    UnknownEvaluationStatus { name: String },
    #[error("the task to start belongs to another project")]
    StartTaskInOtherProject,
    #[error(
        "That action can start the same task again, either directly or through the start_evaluation action of another task."
    )]
    StartEvaluationStartsOwnTask,
    #[error(
        "the task already has an active open_pr action for flake.lock updates. Turn that action off first."
    )]
    TaskAlreadyHasActiveFlakeLockUpdateAction,
    #[error("start_evaluation actions can't use build events")]
    EvaluationActionHasNoBuildEvents,
    #[error(
        "Other evaluations started {maximum} evaluations in a row. Start the next evaluation manually."
    )]
    TooManyEvaluationsInRow { maximum: i16 },
    #[error("the task already has {maximum} unfinished evaluations of requested commits")]
    TooManyUnfinishedEvaluations { maximum: u64 },
    #[error(transparent)]
    MoveExceedsMaximum(MoveExceedsMaximumError),
    #[error("Select a Git host connection first on the repository page for the task.")]
    GitHostConnectionMissing,
    #[error(
        "The connection to the Git host for this task has no access token. Add a token with admin rights on the repository to the connection."
    )]
    ProvisionTokenMissing,
    #[error(
        "The task's connection to the Git host doesn't have a webhook secret or receive events. Turn on receives_events for the connection first."
    )]
    ProvisionSecretMissing,
    #[error("{0}")]
    OAuthConnectionBaseUrlMissingOrDifferent(String),
    #[error("{0}")]
    ProvisionUnsupported(String),
    #[error("git host did not accept the request: {reason}")]
    ProvisionRefused { reason: String },
    #[error(
        "The gradient.toml of `{repository}` is where `{setting}` for this task is defined. Change that file. Then push to the default branch or sync the repository in Self-Managed Repositories."
    )]
    DefinedInGradientToml {
        repository: String,
        setting: &'static str,
    },
    #[error(
        "This task always uses `{repository}` because its gradient.toml contains the task definition. Add other repositories in Self-Managed Repositories."
    )]
    RepositoryChangeOnRepositoriesPageOnly { repository: String },
    #[error(
        "The gradient.toml of `{repository}` controls if this task is active. Add the task to the file or remove it there. Then push to the default branch or sync the repository in Self-Managed Repositories."
    )]
    RemovedTaskRequiresFile { repository: String },
    #[error(
        "The task definitions in gradient.toml still include this task. Remove it from the file and sync the repository, or remove the repository from the project. Then delete the task."
    )]
    TaskStillDefined,
    #[error(
        "The task can't move to another project. The source of the task's definition is the gradient.toml in the repository listed by this project."
    )]
    TaskCannotMove,
    #[error(
        "Task definitions for the project come from `{repository}`. Change the connection to the Git host for that repository in Self-Managed Repositories. All tasks from that gradient.toml use that connection."
    )]
    TaskHostOnlyAtRepository { repository: String },
}

impl Refusal for TaskRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::InvalidInputNameCharacters
            | Self::InvalidInputNameStart
            | Self::OverrideExists { .. }
            | Self::InvalidTriggerConfig(_)
            | Self::InvalidBranchName { .. }
            | Self::InvalidRulePath
            | Self::InactiveTrigger
            | Self::TriggerSecretReplacementNeedsPostRequestTrigger
            | Self::InvalidRepositoryUrl(_)
            | Self::InvalidWildcard(_)
            | Self::KeepEvaluationsBelowMinimum
            | Self::ChannelBranchMissing(_)
            | Self::KeepEvaluationsAboveMaximum { .. }
            | Self::RepositoryCheckFailed { .. }
            | Self::AlreadyInProject
            | Self::InvalidCommitHash
            | Self::StartTaskInOtherProject
            | Self::StartEvaluationStartsOwnTask
            | Self::InvalidAttr { .. }
            | Self::CommitLookupFailed
            | Self::EvaluationInProgress
            | Self::AttrNotConcrete
            | Self::UnknownEvaluationStatus { .. }
            | Self::GitHostConnectionMissing
            | Self::WebRequestUrlChangedWithoutNewSigningToken
            | Self::StoredAccessTokenWouldBeSentToNewMatrixHomeserver => RefusalStatus::BadRequest,
            Self::ActionNameTaken
            | Self::FailedMessageNotResendable
            | Self::DefaultTriggerDeletion
            | Self::TooManyTriggers { .. }
            | Self::TooManyStoredPaths { .. }
            | Self::PathAlreadyHasSkipRule { .. }
            | Self::TaskAlreadyHasActiveFlakeLockUpdateAction
            | Self::TooManyEvaluationsInRow { .. }
            | Self::TooManyUnfinishedEvaluations { .. }
            | Self::DefinedInGradientToml { .. }
            | Self::RepositoryChangeOnRepositoriesPageOnly { .. }
            | Self::RemovedTaskRequiresFile { .. }
            | Self::TaskStillDefined
            | Self::TaskCannotMove
            | Self::TaskHostOnlyAtRepository { .. }
            | Self::TaskUsesGitHostConnectionTargetProjectCannotUse
            | Self::MoveExceedsMaximum(_)
            | Self::TaskCannotMoveProjectWhileRunningEvaluationsOrExecJobs => {
                RefusalStatus::Conflict
            }
            Self::TeamWithoutProjectAccess { .. }
            | Self::InvalidWebhookUrl(_)
            | Self::EmptyAccessToken
            | Self::InvalidMatrixRoomId
            | Self::SmtpNotConfigured
            | Self::ActionHasNoEvents
            | Self::EvaluationActionHasNoBuildEvents
            | Self::MissingSecret { .. }
            | Self::NoMailRecipients
            | Self::InvalidMailRecipient { .. }
            | Self::UnconfirmedRecipientOutsideDomains { .. }
            | Self::TooManyMailRecipients { .. }
            | Self::SubjectTemplateTooLong { .. }
            | Self::ActionTypeChange
            | Self::ActionSwitchedOff
            | Self::CustomEventsNotAllowed
            | Self::TokenRegenerationNotSupported
            | Self::ProvisionTokenMissing
            | Self::ProvisionSecretMissing
            | Self::OAuthConnectionBaseUrlMissingOrDifferent(_)
            | Self::ProvisionUnsupported(_) => RefusalStatus::UnprocessableEntity,
            Self::TestTooSoon => RefusalStatus::TooManyRequests,
            Self::ProvisionRefused { .. } => RefusalStatus::BadGateway,
        }
    }

    fn code(&self) -> ErrorCode {
        match self {
            Self::RepositoryCheckFailed { .. } | Self::CommitLookupFailed => {
                ErrorCode::REPOSITORY_UNREACHABLE
            }
            Self::ActionNameTaken => ErrorCode::ALREADY_EXISTS,
            _ => self.status().default_code(),
        }
    }
}
