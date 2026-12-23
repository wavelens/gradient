/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::user::is_managed_by_scim_or_state_file;
use crate::audit::Audit;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::ok_json;
use crate::password_hashing_and_wrong_sign_in_attempts::{
    WrongPasswordAttemptCountsAndLastAttemptTimesByUserId,
    acquire_password_hashing_slot_with_five_second_timeout,
    compute_argon2_hash_for_new_password_on_blocking_pool_with_limited_semaphore_permit,
    password_matches_account_hash_or_dummy_hash,
};
use crate::refusal::{Change, Refusal, RefusalStatus, SharedRefusal};
use crate::resource::Resource;
use axum::extract::State;
use axum::{Extension, Json};
pub use gradient_api_types::{
    ChangeUserPasswordRequest, PasswordResetRequest, ResetPasswordRequest,
};
use gradient_core::ServerState;
use gradient_db::users::{
    find_active_user_by_reset_token_hash_for_update, find_user_for_password_login,
    lock_user_row_for_update, set_password_hash, store_reset_token,
};
use gradient_notify::{EmailSender, generate_token};
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::frontend_page_urls::password_reset_page_url;
use gradient_types::input::validate_password;
use gradient_types::*;
use sea_orm::TransactionTrait;
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
enum PasswordRefusal {
    #[error("Password confirmation required")]
    ConfirmationRequired,
    #[error("Password confirmation invalid")]
    ConfirmationInvalid,
    #[error("This account has no password.")]
    NoPassword,
    #[error("This server cannot send email. Password reset is not available.")]
    MailNotConfigured,
    #[error("The password reset link is invalid or expired. Request a new one.")]
    InvalidResetToken,
}

impl Refusal for PasswordRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::ConfirmationRequired | Self::ConfirmationInvalid | Self::NoPassword => {
                RefusalStatus::Forbidden
            }
            Self::MailNotConfigured | Self::InvalidResetToken => RefusalStatus::BadRequest,
        }
    }
}

fn hash_reset_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

pub(super) async fn verify_current_password(
    state: &ServerState,
    wrong_password_counts_by_account: &WrongPasswordAttemptCountsAndLastAttemptTimesByUserId,
    audit: &Audit,
    user: &MUser,
    provided: Option<String>,
) -> WebResult<()> {
    let provided = provided.ok_or(PasswordRefusal::ConfirmationRequired)?;
    let password_hashing_slot = acquire_password_hashing_slot_with_five_second_timeout().await?;
    let recorded_password_attempt = wrong_password_counts_by_account
        .record_password_attempt_or_refuse_with_429_when_wait_is_due_unless_client_network_has_same_account_live_session(
            &state.web_db,
            user.id,
            audit.info().ip.as_deref(),
        )
        .await?;
    if !password_matches_account_hash_or_dummy_hash(
        password_hashing_slot,
        provided,
        user.password.clone(),
    )
    .await?
    {
        return Err(PasswordRefusal::ConfirmationInvalid.into());
    }
    wrong_password_counts_by_account
        .remove_wrong_sign_in_attempts_through_recorded_attempt(user.id, recorded_password_attempt);
    Ok(())
}

pub(super) async fn send_credentials_changed_mail(
    email: &dyn EmailSender,
    to: &str,
    subject: &str,
    body: &str,
) {
    if !email.is_enabled() || to.is_empty() {
        return;
    }
    if let Err(e) = email
        .send_action_mail(&[to.to_owned()], subject, body, None)
        .await
    {
        tracing::warn!(error = %e, "Failed to send the email about changed credentials");
    }
}

async fn send_password_changed_mail(state: &ServerState, user: &MUser) {
    send_credentials_changed_mail(
        state.email.as_ref(),
        &user.email,
        "The password of your Gradient account changed",
        &format!(
            "The password of the Gradient account {} changed. All other sessions ended.\n\nContact an admin of the server if someone else made this change.",
            user.username
        ),
    )
    .await;
}

#[utoipa::path(
    put,
    path = "/user/password",
    operation_id = "putUserPassword",
    tag = "user",
    summary = "Change the password",
    description = "Change the password of the current user. The request needs the current password. All other sessions of the user end. API keys and SSH keys stay valid. An unconfirmed change of the email address is cancelled. Accounts declared in the state file and accounts without a password return 403.",
    request_body = ChangeUserPasswordRequest,
    responses((status = OK, description = "Password changed", body = String, content_type = "application/json"), WebError)
)]
pub(crate) async fn put_user_password(
    state: State<Arc<ServerState>>,
    Extension(wrong_password_counts_by_account): Extension<
        Arc<WrongPasswordAttemptCountsAndLastAttemptTimesByUserId>,
    >,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Extension(session): Extension<MSession>,
    JsonBody(body): JsonBody<ChangeUserPasswordRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    if is_managed_by_scim_or_state_file(&user, state.config.scim.is_some()) {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::User).into());
    }
    if user.password.is_none() {
        return Err(PasswordRefusal::NoPassword.into());
    }
    if let Err(e) = validate_password(&body.new_password) {
        return Err(WebError::invalid_password(e.to_string()));
    }
    verify_current_password(
        &state,
        &wrong_password_counts_by_account,
        &audit,
        &user,
        Some(body.current_password),
    )
    .await?;
    let password_hash =
        compute_argon2_hash_for_new_password_on_blocking_pool_with_limited_semaphore_permit(
            body.new_password,
        )
        .await?;

    let tx = state.web_db.inner().begin().await?;
    let password_unchanged_since_check = lock_user_row_for_update(&tx, user.id)
        .await?
        .is_some_and(|current| current.active && current.password == user.password);
    if !password_unchanged_since_check {
        return Err(PasswordRefusal::ConfirmationInvalid.into());
    }
    set_password_hash(&tx, user.id, password_hash, Some(session.id)).await?;
    tx.commit().await?;

    audit
        .write(Action::UserPasswordChange, EventOwner::default(), None)
        .await;
    send_password_changed_mail(&state, &user).await;
    Ok(ok_json("Password changed".to_string()))
}

#[utoipa::path(
    post,
    path = "/auth/password-reset/request",
    operation_id = "requestPasswordReset",
    tag = "auth",
    summary = "Request a password reset email",
    description = "Send an email with a link to set a new password. `loginname` is a username or an email address. The answer is the same whether or not an account exists. The link works once and for one hour. An account gets at most one such email every 5 minutes. The route needs a configured mail server and password sign-in.",
    request_body = PasswordResetRequest,
    responses((status = OK, description = "Request accepted", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_password_reset_request(
    state: State<Arc<ServerState>>,
    JsonBody(body): JsonBody<PasswordResetRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    if !state.login_methods().password_login() {
        return Err(WebError::oauth_required());
    }
    if !state.email.is_enabled() {
        return Err(PasswordRefusal::MailNotConfigured.into());
    }
    let server = Arc::clone(&state);
    state.shutdown.spawn(async move {
        if let Err(e) = mail_reset_link(&server, &body.loginname).await {
            tracing::warn!(error = %e, "Failed to send the password reset email");
        }
    });
    Ok(ok_json(
        "The server sends an email with a reset link if the account exists".to_string(),
    ))
}

async fn mail_reset_link(state: &ServerState, loginname: &str) -> anyhow::Result<()> {
    let requires_verified_email = state
        .config
        .email
        .as_ref()
        .is_some_and(|email| email.require_verification);
    let account = find_user_for_password_login(&state.web_db, loginname)
        .await?
        .filter(|user| {
            user.active
                && user.password.is_some()
                && !user.email.is_empty()
                && (user.email_verified || !requires_verified_email)
                && !is_managed_by_scim_or_state_file(user, state.config.scim.is_some())
        });
    let Some(user) = account else {
        return Ok(());
    };
    let token = generate_token();
    if !store_reset_token(
        &state.web_db,
        user.id,
        hash_reset_token(&token),
        gradient_types::now(),
    )
    .await?
    {
        return Ok(());
    }
    state
        .email
        .send_password_reset_email(
            &user.email,
            &user.name,
            &password_reset_page_url(&state.config.server.frontend_url, &token),
        )
        .await
}

#[utoipa::path(
    post,
    path = "/auth/password-reset",
    operation_id = "resetPassword",
    tag = "auth",
    summary = "Set a new password with a reset token",
    description = "Set a new password with the token out of the password reset email. All sessions of the user end. API keys and SSH keys stay valid. An unconfirmed change of the email address is cancelled.",
    request_body = ResetPasswordRequest,
    responses((status = OK, description = "Password changed", body = String, content_type = "application/json"), WebError)
)]
pub(crate) async fn post_password_reset(
    state: State<Arc<ServerState>>,
    audit: Audit,
    JsonBody(body): JsonBody<ResetPasswordRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    if !state.login_methods().password_login() {
        return Err(WebError::oauth_required());
    }
    if let Err(e) = validate_password(&body.new_password) {
        return Err(WebError::invalid_password(e.to_string()));
    }
    let token_hash = hash_reset_token(&body.token);
    find_active_user_by_reset_token_hash_for_update(
        &state.web_db,
        &token_hash,
        gradient_types::now(),
    )
    .await?
    .ok_or(PasswordRefusal::InvalidResetToken)?;
    let password_hash =
        compute_argon2_hash_for_new_password_on_blocking_pool_with_limited_semaphore_permit(
            body.new_password,
        )
        .await?;

    let tx = state.web_db.inner().begin().await?;
    let user =
        find_active_user_by_reset_token_hash_for_update(&tx, &token_hash, gradient_types::now())
            .await?
            .ok_or(PasswordRefusal::InvalidResetToken)?;
    set_password_hash(&tx, user.id, password_hash, None).await?;
    tx.commit().await?;

    audit
        .write_as(
            Some(user.id),
            Action::UserPasswordReset,
            EventOwner::default(),
            None,
        )
        .await;
    send_password_changed_mail(&state, &user).await;
    Ok(ok_json("Password changed".to_string()))
}
