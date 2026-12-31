/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::{ErrorCode, WebError};
use crate::resource::Resource;
use std::fmt::{self, Display};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalStatus {
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    Gone,
    PayloadTooLarge,
    UnprocessableEntity,
    TooManyRequests,
    BadGateway,
    ServiceUnavailable,
}

impl RefusalStatus {
    pub(crate) const fn default_code(self) -> ErrorCode {
        match self {
            Self::BadRequest => ErrorCode::BAD_REQUEST,
            Self::Unauthorized => ErrorCode::UNAUTHORIZED,
            Self::Forbidden => ErrorCode::FORBIDDEN,
            Self::NotFound => ErrorCode::NOT_FOUND,
            Self::Conflict => ErrorCode::CONFLICT,
            Self::Gone => ErrorCode::GONE,
            Self::PayloadTooLarge => ErrorCode::PAYLOAD_TOO_LARGE,
            Self::UnprocessableEntity => ErrorCode::UNPROCESSABLE_ENTITY,
            Self::TooManyRequests => ErrorCode::RATE_LIMIT_EXCEEDED,
            Self::BadGateway => ErrorCode::BAD_GATEWAY,
            Self::ServiceUnavailable => ErrorCode::SERVICE_UNAVAILABLE,
        }
    }
}

/// Implement this for the refusal enum of an endpoint area. Put an answer of several areas into
/// `SharedRefusal`, with the differing words as fields.
pub trait Refusal: Display {
    fn status(&self) -> RefusalStatus;

    fn code(&self) -> ErrorCode {
        self.status().default_code()
    }

    fn missing_permission_wire_names(&self) -> Vec<&'static str> {
        Vec::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Modify,
    Delete,
    Revoke,
}

impl Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Modify => "modify",
            Self::Delete => "delete",
            Self::Revoke => "revoke",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SharedRefusal {
    #[error("Cannot {0} a state-managed {1}.")]
    StateManaged(Change, Resource),
    #[error("Cannot {0} the built-in roles (Admin, Write, View).")]
    BuiltinRole(Change),
    #[error("Role is still assigned to members. Reassign them before deleting the role.")]
    RoleAssignedToMembers,
    #[error("Role is still granted to a team. Change the team grant before deleting the role.")]
    RoleGrantedToTeam,
    #[error("User not in {0}")]
    NotAMember(Resource),
    #[error("No pending invitation for this user")]
    NoPendingInvitation,
    #[error("Cannot remove the last Admin from the {0}.")]
    LastAdmin(Resource),
    #[error("worker is managed by server state")]
    WorkerManagedByState,
    #[error(
        "Proxy \"{proxy}\" registered this worker. The only change possible here is draining. Rename or delete the worker at the proxy instead."
    )]
    WorkerManagedByProxy { proxy: String },
    #[error("Keep max_added_workers between 0 and 1000")]
    MaxAddedWorkersOutOfRange,
    #[error(
        "This name belonged to another project or cache. Only its former members and superusers can use the name within 90 days after the rename or deletion."
    )]
    NameReservedForFormerMembers,
    #[error("{0} must not be empty")]
    EmptyField(&'static str),
    #[error("An upload can have at most {max} chunks. Send larger chunks.")]
    TooManyUploadChunks { max: usize },
    #[error(
        "The upload sent no data for 60 seconds, or it was slower than 16 KiB per second while other uploads waited. Try again."
    )]
    UploadTooSlow,
    #[error("The connection ended before the upload was complete. Try again.")]
    UploadIncomplete,
    #[error("The request body is larger than the limit of this endpoint.")]
    RequestBodyTooLarge,
    #[error("API key not allowed from this source IP")]
    SourceIpNotAllowed,
    #[error("invalid allowed_ips entry '{entry}': {reason}")]
    InvalidAllowedIp { entry: String, reason: String },
    #[error("Invalid token")]
    InvalidToken,
    #[error("Authorization required")]
    AuthorizationRequired,
    #[error("account is deactivated")]
    AccountDeactivated,
    #[error(
        "Nobody with an active account can start evaluations in this project. Ask an instance admin to activate an account or to add a member."
    )]
    NoActiveAccountCanStart,
    #[error("You do not have permission to perform this action.")]
    MissingPermission,
    #[error(
        "Gradient can't read the latest commit of the repository. {reason}. Check the repository URL and branch. Verify the access key of the project (deploy key). Then retry."
    )]
    RepositoryStateFetchFailed { reason: String },
    #[error(
        "Only a signed-in team administrator or instance administrator can set the team as the owner of a project or cache. API keys can't set an owner team."
    )]
    NotAllowedToSetOwnerTeam,
    #[error(
        "Only instance admins can add a member without an invitation, unless the person is in the owner team or already has access through a team. Send an invitation instead."
    )]
    AddingMemberWithoutInvitationNotAllowed,
}

impl SharedRefusal {
    pub fn repository_state_fetch_failed_from_git_source_error(
        error: &gradient_sources::SourceError,
    ) -> Self {
        let reason = error.short_reason_for_user();
        let mut chars = reason.trim_end_matches('.').chars();
        Self::RepositoryStateFetchFailed {
            reason: chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default(),
        }
    }
}

impl Refusal for SharedRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::StateManaged(..)
            | Self::BuiltinRole(_)
            | Self::SourceIpNotAllowed
            | Self::AccountDeactivated
            | Self::NoActiveAccountCanStart
            | Self::MissingPermission
            | Self::NotAllowedToSetOwnerTeam
            | Self::AddingMemberWithoutInvitationNotAllowed => RefusalStatus::Forbidden,
            Self::RoleAssignedToMembers
            | Self::RoleGrantedToTeam
            | Self::NotAMember(_)
            | Self::NoPendingInvitation
            | Self::EmptyField(_)
            | Self::MaxAddedWorkersOutOfRange
            | Self::InvalidAllowedIp { .. }
            | Self::UploadTooSlow
            | Self::UploadIncomplete
            | Self::RepositoryStateFetchFailed { .. } => RefusalStatus::BadRequest,
            Self::LastAdmin(_)
            | Self::WorkerManagedByState
            | Self::WorkerManagedByProxy { .. }
            | Self::NameReservedForFormerMembers => RefusalStatus::Conflict,
            Self::TooManyUploadChunks { .. } | Self::RequestBodyTooLarge => {
                RefusalStatus::PayloadTooLarge
            }
            Self::InvalidToken | Self::AuthorizationRequired => RefusalStatus::Unauthorized,
        }
    }

    fn code(&self) -> ErrorCode {
        match self {
            Self::SourceIpNotAllowed => ErrorCode::FORBIDDEN_SOURCE_IP,
            Self::InvalidAllowedIp { .. } => ErrorCode::INVALID_ALLOWED_IP,
            Self::RepositoryStateFetchFailed { .. } => ErrorCode::REPOSITORY_UNREACHABLE,
            Self::UploadTooSlow => ErrorCode::UPLOAD_TOO_SLOW,
            _ => self.status().default_code(),
        }
    }
}

impl<R: Refusal> From<R> for WebError {
    fn from(refusal: R) -> Self {
        let code = refusal.code();
        let message = refusal.to_string();
        match refusal.status() {
            RefusalStatus::BadRequest => Self::BadRequest(code, message),
            RefusalStatus::Unauthorized => {
                Self::Unauthorized(code, message, refusal.missing_permission_wire_names())
            }
            RefusalStatus::Forbidden => {
                Self::Forbidden(code, message, refusal.missing_permission_wire_names())
            }
            RefusalStatus::NotFound => Self::NotFound(code, message),
            RefusalStatus::Conflict => Self::Conflict(code, message),
            RefusalStatus::Gone => Self::Gone(code, message),
            RefusalStatus::PayloadTooLarge => Self::PayloadTooLarge(code, message),
            RefusalStatus::UnprocessableEntity => Self::UnprocessableEntity(code, message),
            RefusalStatus::TooManyRequests => Self::TooManyRequests(code, message),
            RefusalStatus::BadGateway => Self::BadGateway(code, message),
            RefusalStatus::ServiceUnavailable => Self::ServiceUnavailable(code, message),
        }
    }
}
