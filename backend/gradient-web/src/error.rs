/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::names::NameError;
use crate::resource::Resource;
use crate::upload_body::http_error_from_source;
use anyhow::Error as AnyhowError;
use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
pub use gradient_api_types::ErrorResponseBody;
use gradient_db::proxy_added_workers::WorkerRegistrationError;
use sea_orm::{DbErr, RuntimeErr, sqlx};
use serde::Serialize;
use std::fmt;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ErrorCode(pub &'static str);

impl ErrorCode {
    pub const BAD_REQUEST: Self = Self("bad_request");
    pub const VALIDATION: Self = Self("validation");
    pub const INPUT_VALIDATION: Self = Self("input_validation");
    pub const JSON_PARSING: Self = Self("json_parsing");
    pub const INVALID_NAME: Self = Self("invalid_name");
    pub const INVALID_EMAIL: Self = Self("invalid_email");
    pub const INVALID_PASSWORD: Self = Self("invalid_password");
    pub const INVALID_USERNAME: Self = Self("invalid_username");
    pub const INVALID_OAUTH_CODE: Self = Self("invalid_oauth_code");
    pub const OAUTH_DISABLED: Self = Self("oauth_disabled");
    pub const REGISTRATION_DISABLED: Self = Self("registration_disabled");
    pub const REPOSITORY_UNREACHABLE: Self = Self("repository_unreachable");
    pub const UPLOAD_TOO_SLOW: Self = Self("upload_too_slow");

    pub const UNAUTHORIZED: Self = Self("unauthorized");
    pub const INVALID_CREDENTIALS: Self = Self("invalid_credentials");
    pub const OAUTH_REQUIRED: Self = Self("oauth_required");
    pub const CLI_AUTH_PENDING: Self = Self("cli_auth_pending");
    pub const CLI_AUTH_EXPIRED: Self = Self("cli_auth_expired");
    pub const CLI_AUTH_DENIED: Self = Self("cli_auth_denied");

    pub const EMAIL_NOT_VERIFIED: Self = Self("email_not_verified");

    pub const FORBIDDEN: Self = Self("forbidden");
    pub const SUPERUSER_REQUIRED: Self = Self("superuser_required");
    pub const CLI_AUTH_NEEDS_BROWSER_SESSION: Self = Self("cli_auth_needs_browser_session");
    pub const CREATION_DISABLED: Self = Self("creation_disabled");
    pub const FORBIDDEN_SOURCE_IP: Self = Self("forbidden_source_ip");
    pub const CACHE_LIMIT_REACHED: Self = Self("cache_limit_reached");

    pub const INVALID_ALLOWED_IP: Self = Self("invalid_allowed_ip");

    pub const NOT_FOUND: Self = Self("not_found");

    pub const CONFLICT: Self = Self("conflict");
    pub const ALREADY_EXISTS: Self = Self("already_exists");
    pub const USERNAME_ALREADY_IN_USE: Self = Self("username_already_in_use");
    pub const EMAIL_ADDRESS_ALREADY_IN_USE: Self = Self("email_address_already_in_use");
    pub const NEXT_RELEASE: Self = Self("next_release");
    pub const RELEASE_STILL_READING: Self = Self("release_still_reading");
    pub const LOCK_FILES_NOT_READ: Self = Self("lock_files_not_read");
    pub const RELEASE_READ_FAILED: Self = Self("release_read_failed");
    pub const RELEASE_BUILD_REMOVED: Self = Self("release_build_removed");
    pub const RELEASE_CHANGED_MEANWHILE: Self = Self("release_changed_meanwhile");
    pub const DELETE_IN_PROGRESS: Self = Self("delete_in_progress");
    pub const COMMIT_MISMATCH: Self = Self("commit_mismatch");
    pub const MANUFACTURER_MISSING: Self = Self("manufacturer_missing");
    pub const PUBLISH_REASON_REQUIRED: Self = Self("publish_reason_required");
    pub const PUBLISH_ONLY_COMPLETE: Self = Self("publish_only_complete");
    pub const NOTHING_CHANGED: Self = Self("nothing_changed");
    pub const ANSWERS_ALREADY_UNDONE: Self = Self("answers_already_undone");
    pub const FILE_TOO_LARGE: Self = Self("file_too_large");

    pub const GONE: Self = Self("gone");

    pub const PAYLOAD_TOO_LARGE: Self = Self("payload_too_large");

    pub const UNPROCESSABLE_ENTITY: Self = Self("unprocessable_entity");

    pub const RATE_LIMIT_EXCEEDED: Self = Self("rate_limit_exceeded");

    pub const INTERNAL: Self = Self("internal");
    pub const TOKEN_GENERATION_FAILED: Self = Self("token_generation_failed");
    pub const USER_UPDATE_FAILED: Self = Self("user_update_failed");
    pub const SSH_KEY_GENERATION_FAILED: Self = Self("ssh_key_generation_failed");

    pub const BAD_GATEWAY: Self = Self("bad_gateway");

    pub const SERVICE_UNAVAILABLE: Self = Self("service_unavailable");

    #[inline]
    pub const fn as_str(&self) -> &'static str {
        self.0
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

#[derive(Debug, Error)]
pub enum WebError {
    #[error("Bad Request [{0}]: {1}")]
    BadRequest(ErrorCode, String),
    #[error("Unauthorized [{0}]: {1}")]
    Unauthorized(ErrorCode, String, Vec<&'static str>),
    #[error("Forbidden [{0}]: {1}")]
    Forbidden(ErrorCode, String, Vec<&'static str>),
    #[error("Not Found [{0}]: {1}")]
    NotFound(ErrorCode, String),
    #[error("Conflict [{0}]: {1}")]
    Conflict(ErrorCode, String),
    #[error("Conflict [already_exists]: {0}")]
    ExistingRelease(String, gradient_types::ProductReleaseId),
    #[error(
        "The published SBOMs of this {owner} block its deletion. Number of published SBOMs: {count}. Set `delete_published_sboms={count}` to delete them too."
    )]
    PublishedSbomsExist { owner: &'static str, count: u64 },
    #[error("Gone [{0}]: {1}")]
    Gone(ErrorCode, String),
    #[error("Payload Too Large [{0}]: {1}")]
    PayloadTooLarge(ErrorCode, String),
    #[error("Unprocessable Entity [{0}]: {1}")]
    UnprocessableEntity(ErrorCode, String),
    #[error("Too Many Requests [{0}]: {1}")]
    TooManyRequests(ErrorCode, String),
    #[error("Bad Gateway [{0}]: {1}")]
    BadGateway(ErrorCode, String),
    #[error("Service Unavailable [{0}]: {1}")]
    ServiceUnavailable(ErrorCode, String),
    #[error("Upload capacity exhausted; retry after {retry_after:?}")]
    UploadBusy { retry_after: std::time::Duration },
    #[error(
        "Too many wrong password attempts on this account. Password verification can continue in {retry_after:?}."
    )]
    SignInBusy { retry_after: std::time::Duration },
    #[error("Too many file downloads are running. Try again after {retry_after:?}.")]
    NarDownloadBusy { retry_after: std::time::Duration },
    #[error("Too many requests for dependency data are running. Try again after {retry_after:?}.")]
    DependencyWalkBusy { retry_after: std::time::Duration },
    #[error("The server is already checking another program. Try again after {retry_after:?}.")]
    ProgramCheckBusy { retry_after: std::time::Duration },
    #[error("An upstream cache did not answer. Try again after {retry_after:?}.")]
    CacheUnavailable { retry_after: std::time::Duration },
    #[error("All slots for password hashing remained in use. Retry after {retry_after:?}.")]
    PasswordHashBusy { retry_after: std::time::Duration },
    /// The rich-context warn line is emitted at the callsite. `IntoResponse` is silent for this
    /// variant.
    #[error("Data Inconsistency: {0}")]
    DataInconsistency(String),
    #[error(transparent)]
    Internal(AnyhowError),
}

pub type WebResult<T> = Result<T, WebError>;

impl WebError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(..) => StatusCode::BAD_REQUEST,
            Self::Unauthorized(..) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(..) => StatusCode::FORBIDDEN,
            Self::NotFound(..) => StatusCode::NOT_FOUND,
            Self::Conflict(..) | Self::ExistingRelease(..) | Self::PublishedSbomsExist { .. } => {
                StatusCode::CONFLICT
            }
            Self::Gone(..) => StatusCode::GONE,
            Self::PayloadTooLarge(..) => StatusCode::PAYLOAD_TOO_LARGE,
            Self::UnprocessableEntity(..) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::BadGateway(..) => StatusCode::BAD_GATEWAY,
            Self::TooManyRequests(..) | Self::SignInBusy { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::ServiceUnavailable(..)
            | Self::UploadBusy { .. }
            | Self::CacheUnavailable { .. }
            | Self::DependencyWalkBusy { .. }
            | Self::ProgramCheckBusy { .. }
            | Self::NarDownloadBusy { .. }
            | Self::PasswordHashBusy { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::DataInconsistency(_) | Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn code(&self) -> ErrorCode {
        match self {
            Self::BadRequest(c, _)
            | Self::Unauthorized(c, ..)
            | Self::Forbidden(c, ..)
            | Self::NotFound(c, _)
            | Self::Conflict(c, _)
            | Self::Gone(c, _)
            | Self::PayloadTooLarge(c, _)
            | Self::UnprocessableEntity(c, _)
            | Self::TooManyRequests(c, _)
            | Self::BadGateway(c, _)
            | Self::ServiceUnavailable(c, _) => *c,
            Self::ExistingRelease(..) => ErrorCode::ALREADY_EXISTS,
            Self::PublishedSbomsExist { .. } => ErrorCode::CONFLICT,
            Self::UploadBusy { .. }
            | Self::CacheUnavailable { .. }
            | Self::DependencyWalkBusy { .. }
            | Self::ProgramCheckBusy { .. }
            | Self::NarDownloadBusy { .. }
            | Self::PasswordHashBusy { .. } => ErrorCode::SERVICE_UNAVAILABLE,
            Self::SignInBusy { .. } => ErrorCode::RATE_LIMIT_EXCEEDED,
            Self::DataInconsistency(_) | Self::Internal(_) => ErrorCode::INTERNAL,
        }
    }
}

impl From<DbErr> for WebError {
    fn from(err: DbErr) -> Self {
        convert_anyhow_error_to_web_error_with_check_violation_conflict(AnyhowError::new(err))
    }
}

impl From<AnyhowError> for WebError {
    fn from(err: AnyhowError) -> Self {
        convert_anyhow_error_to_web_error_with_check_violation_conflict(err)
    }
}

pub(crate) fn convert_anyhow_error_to_web_error_with_check_violation_conflict(
    err: AnyhowError,
) -> WebError {
    let db_err = err.chain().find_map(|cause| cause.downcast_ref::<DbErr>());
    if db_err.is_some_and(null_character_violation) {
        return WebError::BadRequest(
            ErrorCode::INPUT_VALIDATION,
            "Text in the request can't contain null characters (`\\u0000`).".into(),
        );
    }
    let conflict_message = db_err
        .and_then(check_violation)
        .and_then(|db_err| match db_err.constraint() {
            None => Some(db_err.message().to_owned()),
            Some(name) => {
                tracing::warn!(
                    constraint = name,
                    database_message = db_err.message(),
                    "A named check constraint in the database rejected a write -> server bug, request can turn into an internal error"
                );
                None
            }
        });
    match conflict_message {
        Some(message) => WebError::Conflict(ErrorCode::CONFLICT, message),
        None => http_error_from_source(err.as_ref()).unwrap_or(WebError::Internal(err)),
    }
}

fn sqlx_database_error(err: &DbErr) -> Option<&dyn sqlx::error::DatabaseError> {
    match err {
        DbErr::Query(RuntimeErr::SqlxError(e)) | DbErr::Exec(RuntimeErr::SqlxError(e)) => {
            e.as_database_error()
        }
        _ => None,
    }
}

fn check_violation(err: &DbErr) -> Option<&dyn sqlx::error::DatabaseError> {
    sqlx_database_error(err).filter(|db_err| db_err.code().as_deref() == Some("23514"))
}

fn null_character_violation(err: &DbErr) -> bool {
    sqlx_database_error(err)
        .and_then(|db_err| db_err.code())
        .is_some_and(|code| matches!(code.as_ref(), "22021" | "22P05"))
}

pub(crate) fn unique_violation(err: &DbErr) -> Option<&str> {
    sqlx_database_error(err)
        .filter(|db_err| db_err.is_unique_violation())
        .map(|db_err| db_err.constraint().unwrap_or_default())
}

pub(crate) fn is_unique_violation(err: &DbErr) -> bool {
    unique_violation(err).is_some()
}

impl From<gradient_types::checked_uploader_stated_store_path_metadata::UploaderStatedFieldError>
    for WebError
{
    fn from(
        err: gradient_types::checked_uploader_stated_store_path_metadata::UploaderStatedFieldError,
    ) -> Self {
        Self::BadRequest(ErrorCode::INPUT_VALIDATION, err.to_string())
    }
}

impl From<gradient_types::input::InputError> for WebError {
    fn from(err: gradient_types::input::InputError) -> Self {
        Self::BadRequest(ErrorCode::INPUT_VALIDATION, err.to_string())
    }
}

impl From<WorkerRegistrationError> for WebError {
    fn from(err: WorkerRegistrationError) -> Self {
        match err {
            WorkerRegistrationError::WorkerIdAlreadyUsed => {
                Self::Conflict(ErrorCode::CONFLICT, err.to_string())
            }
            WorkerRegistrationError::Database(err) => err.into(),
        }
    }
}

impl From<gradient_db::status::BuildRefusal> for WebError {
    fn from(refusal: gradient_db::status::BuildRefusal) -> Self {
        Self::Conflict(ErrorCode::CONFLICT, refusal.to_string())
    }
}

impl From<gradient_db::exec_jobs::run_again::RunRefusal> for WebError {
    fn from(refusal: gradient_db::exec_jobs::run_again::RunRefusal) -> Self {
        Self::Conflict(ErrorCode::CONFLICT, refusal.to_string())
    }
}

impl From<gradient_db::products::LockError> for WebError {
    fn from(error: gradient_db::products::LockError) -> Self {
        use gradient_db::products::LockError;
        let code = match error {
            LockError::TaskInOtherProject => ErrorCode::RELEASE_CHANGED_MEANWHILE,
            LockError::DeleteInProgress => ErrorCode::DELETE_IN_PROGRESS,
            LockError::Database(error) => return error.into(),
        };
        Self::Conflict(code, error.to_string())
    }
}

impl From<gradient_sbom::SbomTooLargeError> for WebError {
    fn from(error: gradient_sbom::SbomTooLargeError) -> Self {
        Self::Conflict(ErrorCode::FILE_TOO_LARGE, error.to_string())
    }
}

impl From<gradient_types::MappingError> for WebError {
    fn from(err: gradient_types::MappingError) -> Self {
        Self::ServiceUnavailable(
            ErrorCode::SERVICE_UNAVAILABLE,
            format!("store paths of this project cannot be mapped: {err}"),
        )
    }
}

impl From<PathRejection> for WebError {
    fn from(err: PathRejection) -> Self {
        if err.status().is_server_error() {
            return Self::Internal(AnyhowError::new(err));
        }
        Self::BadRequest(ErrorCode::BAD_REQUEST, err.body_text())
    }
}

impl From<QueryRejection> for WebError {
    fn from(err: QueryRejection) -> Self {
        Self::BadRequest(ErrorCode::BAD_REQUEST, err.body_text())
    }
}

impl From<JsonRejection> for WebError {
    fn from(err: JsonRejection) -> Self {
        if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
            return Self::PayloadTooLarge(ErrorCode::PAYLOAD_TOO_LARGE, err.body_text());
        }
        let text = err.to_string();
        match NameError::find_in(&text) {
            Some(name_error) => name_error.into(),
            None => Self::BadRequest(ErrorCode::JSON_PARSING, format!("Invalid JSON: {}", text)),
        }
    }
}

impl WebError {
    pub fn public_message(&self) -> String {
        match self {
            Self::Internal(_) | Self::DataInconsistency(_) => "Internal server error".to_string(),
            Self::BadRequest(_, m)
            | Self::Unauthorized(_, m, _)
            | Self::Forbidden(_, m, _)
            | Self::NotFound(_, m)
            | Self::Conflict(_, m)
            | Self::ExistingRelease(m, _)
            | Self::Gone(_, m)
            | Self::PayloadTooLarge(_, m)
            | Self::UnprocessableEntity(_, m)
            | Self::TooManyRequests(_, m)
            | Self::BadGateway(_, m)
            | Self::ServiceUnavailable(_, m) => m.clone(),
            Self::PublishedSbomsExist { .. } => self.to_string(),
            Self::UploadBusy { .. } => "upload capacity exhausted".to_string(),
            Self::CacheUnavailable { .. } => "An upstream cache did not answer. Try again after the time in the Retry-After header.".to_string(),
            Self::DependencyWalkBusy { .. } => "Too many requests for dependency data are running. Try again after the time in the Retry-After header.".to_string(),
            Self::ProgramCheckBusy { .. } => "The server is already checking another program. Try again after the time in the Retry-After header.".to_string(),
            Self::NarDownloadBusy { .. } => "Too many file downloads are running. Try again after the time in the Retry-After header.".to_string(),
            Self::SignInBusy { .. } => "Too many incorrect password attempts for this account. Wait for the time in the Retry-After header. Then try again.".to_string(),
            Self::PasswordHashBusy { .. } => "The server is busy with password checks. Wait for the duration in the Retry-After header. Then try again.".to_string(),
        }
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let status = self.status();
        let code = self.code();
        let message = self.public_message();
        if let Self::Internal(err) = &self {
            tracing::error!(error = format!("{err:#}"), "Internal error");
        }

        let missing_permissions = match &self {
            Self::Unauthorized(.., missing) | Self::Forbidden(.., missing) => missing.as_slice(),
            _ => &[],
        };
        let existing_release = match &self {
            Self::ExistingRelease(_, release) => Some(*release),
            _ => None,
        };
        let published_sboms = match &self {
            Self::PublishedSbomsExist { count, .. } => Some(*count),
            _ => None,
        };
        let body = Json(ErrorResponseBody {
            existing_release,
            published_sboms,
            error: true,
            code: code.to_string(),
            message,
            missing_permissions: missing_permissions
                .iter()
                .map(|name| name.to_string())
                .collect(),
        });

        match self {
            Self::UploadBusy { retry_after } => (
                status,
                [(
                    axum::http::header::RETRY_AFTER,
                    retry_after.as_secs().max(1).to_string(),
                )],
                body,
            )
                .into_response(),
            Self::SignInBusy { retry_after }
            | Self::CacheUnavailable { retry_after }
            | Self::DependencyWalkBusy { retry_after }
            | Self::ProgramCheckBusy { retry_after }
            | Self::NarDownloadBusy { retry_after }
            | Self::PasswordHashBusy { retry_after } => (
                status,
                [(
                    axum::http::header::RETRY_AFTER,
                    (retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0))
                        .max(1)
                        .to_string(),
                )],
                body,
            )
                .into_response(),
            _ => (status, body).into_response(),
        }
    }
}

impl WebError {
    pub fn already_exists(resource: Resource) -> Self {
        let code = match resource {
            Resource::Username => ErrorCode::USERNAME_ALREADY_IN_USE,
            Resource::Email => ErrorCode::EMAIL_ADDRESS_ALREADY_IN_USE,
            _ => ErrorCode::ALREADY_EXISTS,
        };
        Self::Conflict(code, format!("{} already exists", resource))
    }

    pub fn not_found(resource: Resource) -> Self {
        Self::NotFound(ErrorCode::NOT_FOUND, format!("{} not found", resource))
    }

    pub fn data_inconsistency(resource: Resource) -> Self {
        Self::DataInconsistency(format!("{} data inconsistency", resource))
    }

    pub fn invalid_credentials() -> Self {
        Self::Unauthorized(
            ErrorCode::INVALID_CREDENTIALS,
            "Invalid credentials".to_string(),
            Vec::new(),
        )
    }

    pub fn oauth_disabled() -> Self {
        Self::BadRequest(
            ErrorCode::OAUTH_DISABLED,
            "OAuth login is disabled".to_string(),
        )
    }

    pub fn oauth_required() -> Self {
        Self::Unauthorized(
            ErrorCode::OAUTH_REQUIRED,
            "Please login via OAuth".to_string(),
            Vec::new(),
        )
    }

    pub fn registration_disabled() -> Self {
        Self::BadRequest(
            ErrorCode::REGISTRATION_DISABLED,
            "Registration is disabled".to_string(),
        )
    }

    pub fn invalid_email() -> Self {
        Self::BadRequest(ErrorCode::INVALID_EMAIL, "Invalid Email".to_string())
    }

    pub fn failed_to_generate_token() -> Self {
        Self::Internal(AnyhowError::msg(format!(
            "[{}] Failed to generate token",
            ErrorCode::TOKEN_GENERATION_FAILED
        )))
    }

    pub fn failed_to_update_user() -> Self {
        Self::Internal(AnyhowError::msg(format!(
            "[{}] Failed to update user",
            ErrorCode::USER_UPDATE_FAILED
        )))
    }

    pub fn invalid_oauth_code() -> Self {
        Self::BadRequest(
            ErrorCode::INVALID_OAUTH_CODE,
            "Invalid OAuth Code".to_string(),
        )
    }

    pub fn failed_ssh_key_generation() -> Self {
        Self::Internal(AnyhowError::msg(format!(
            "[{}] Failed to generate SSH key",
            ErrorCode::SSH_KEY_GENERATION_FAILED
        )))
    }

    pub fn invalid_password(reason: String) -> Self {
        Self::BadRequest(
            ErrorCode::INVALID_PASSWORD,
            format!("Invalid password: {}", reason),
        )
    }

    pub fn invalid_username(reason: String) -> Self {
        Self::BadRequest(
            ErrorCode::INVALID_USERNAME,
            format!("Invalid username: {}", reason),
        )
    }

    pub(crate) fn from_unique_violation(err: DbErr, conflict: impl Into<Self>) -> Self {
        if is_unique_violation(&err) {
            return conflict.into();
        }
        Self::from(err)
    }

    pub(crate) fn from_db_err(err: DbErr, label: Resource) -> Self {
        Self::from_unique_violation(err, Self::already_exists(label))
    }

    pub(crate) fn user_write_error(err: DbErr) -> Self {
        let taken = match unique_violation(&err) {
            Some(constraint) if constraint.contains("email") => Resource::Email,
            _ => Resource::Username,
        };
        Self::from_db_err(err, taken)
    }
}

pub fn require_superuser(
    user: &gradient_types::MUser,
    needed: gradient_types::permissions::Permission,
) -> Result<(), WebError> {
    if user.superuser {
        Ok(())
    } else {
        Err(WebError::Forbidden(
            ErrorCode::SUPERUSER_REQUIRED,
            "superuser required. Sessions from `gradient login` also need the \"Allow superuser actions\" option, which a superuser selects in the browser on approval of the login."
                .into(),
            vec![needed.as_wire_name()],
        ))
    }
}

pub fn require_create_permission(
    permission: gradient_types::CreatePermission,
    user: &gradient_types::MUser,
) -> Result<(), WebError> {
    use gradient_types::CreatePermission;
    match permission {
        CreatePermission::Everyone => Ok(()),
        CreatePermission::Superusers => require_superuser(
            user,
            gradient_types::permissions::Permission::WriteSuperuser,
        ),
        CreatePermission::None => Err(WebError::Forbidden(
            ErrorCode::CREATION_DISABLED,
            "creation is managed by the declarative state".into(),
            Vec::new(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::DbErr;

    #[test]
    fn from_db_err_passes_through_non_db_errors() {
        let err = DbErr::Custom("boom".into());
        let mapped = WebError::from_db_err(err, Resource::Project);
        assert!(matches!(mapped, WebError::Internal(_)));
    }

    #[tokio::test]
    async fn a_race_for_a_user_row_names_the_taken_field() {
        use gradient_fixtures::rows;
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let insert = |username: &str, email: &str| {
            let user = gradient_types::MUser {
                id: gradient_types::UserId::now_v7(),
                username: username.into(),
                email: email.into(),
                ..rows::user()
            };
            let conn = db.connection();
            async move { gradient_db::rows::insert::<gradient_types::EUser, _>(&conn, user).await }
        };
        insert("ada", "ada@example.com")
            .await
            .expect("the user is written");
        for (username, email, code) in [
            (
                "bob",
                "ada@example.com",
                ErrorCode::EMAIL_ADDRESS_ALREADY_IN_USE,
            ),
            ("ada", "bob@example.com", ErrorCode::USERNAME_ALREADY_IN_USE),
        ] {
            let error = insert(username, email).await.expect_err("taken");
            let mapped = WebError::user_write_error(error);
            assert_eq!(mapped.code(), code, "{username} {email}");
        }
        db.finish().await;
    }

    #[derive(Debug)]
    struct FixedSqlStateDatabaseError {
        code: &'static str,
        message: &'static str,
        constraint: Option<&'static str>,
    }

    impl fmt::Display for FixedSqlStateDatabaseError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.message)
        }
    }

    impl std::error::Error for FixedSqlStateDatabaseError {}

    impl sqlx::error::DatabaseError for FixedSqlStateDatabaseError {
        fn message(&self) -> &str {
            self.message
        }

        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(std::borrow::Cow::Borrowed(self.code))
        }

        fn constraint(&self) -> Option<&str> {
            self.constraint
        }

        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }

        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::CheckViolation
        }
    }

    fn build_exec_error_with_sqlstate_23514_message_and_optional_constraint(
        message: &'static str,
        constraint: Option<&'static str>,
    ) -> DbErr {
        DbErr::Exec(RuntimeErr::SqlxError(std::sync::Arc::new(
            sqlx::Error::Database(Box::new(FixedSqlStateDatabaseError {
                code: "23514",
                message,
                constraint,
            })),
        )))
    }

    #[test]
    fn trigger_check_violation_returns_conflict_with_database_message() {
        let mapped = WebError::from(
            build_exec_error_with_sqlstate_23514_message_and_optional_constraint(
                "user u reached the limit of 1 caches",
                None,
            ),
        );
        assert_eq!(mapped.status(), StatusCode::CONFLICT);
        assert_eq!(
            mapped.public_message(),
            "user u reached the limit of 1 caches"
        );
    }

    #[test]
    fn check_violation_with_constraint_name_maps_to_internal_server_error() {
        let mapped = WebError::from(
            build_exec_error_with_sqlstate_23514_message_and_optional_constraint(
                "new row violates check constraint",
                Some("chk-webhook-scope"),
            ),
        );
        assert_eq!(mapped.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn null_characters_in_text_and_json_become_400() {
        use sea_orm::ConnectionTrait;
        let db = gradient_fixtures::database::TestDatabase::create().await;
        for query in [
            r"SELECT E'a\000b'",
            r#"SELECT '{"name":"a\u0000b"}'::jsonb"#,
        ] {
            let error = db
                .connection()
                .execute_unprepared(query)
                .await
                .expect_err("PostgreSQL refuses null characters");
            assert_eq!(WebError::from(error).status(), StatusCode::BAD_REQUEST);
        }
        db.finish().await;
    }

    #[test]
    fn check_violation_in_anyhow_with_context_becomes_409() {
        let db_err = build_exec_error_with_sqlstate_23514_message_and_optional_constraint(
            "user u reached the limit of 1 caches",
            None,
        );
        let mapped = WebError::from(
            anyhow::Error::new(db_err)
                .context("insert cache")
                .context("create cache"),
        );
        assert_eq!(mapped.status(), StatusCode::CONFLICT);
    }
}
