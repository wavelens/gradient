/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result};
use axum::Extension;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_DISPOSITION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use gradient_db::WebDb;
use gradient_db::lookup::by_id;
use gradient_db::projects::can_start_project_work;
use gradient_db::users::InsertWithAuthorisingSessionError;
use gradient_util::debounce::Debounce;
use uuid::Uuid;

use gradient_core::ServerState;
use gradient_types::*;
use std::net::IpAddr;
use std::sync::Arc;

use super::api_key::{ApiKeyContext, DecodedRequest, MaybeApiKey};
use super::cache_or_project_restricted_api_key_route_access::refuse_request_outside_api_key_scope;
use super::job_scope::{JobScopeRefusal, job_scope_of_request};
use super::jwt::{
    bearer_token, clear_jwt_token_cookie, deactivated_user_id_from_token, decode_jwt,
    extend_session_and_return_set_cookie_if_due, extract_bearer_or_cookie,
    has_conflicting_session_cookies, session_cookie_token,
};
use super::websocket_credential_recheck::{
    ServeUrlOrigin, is_session_cookie_request_without_bearer_token_from_other_site_origin,
};
use crate::audit::{Audit, RequestInfo};
use crate::client_ip::{ClientIp, read_tcp_peer_ip_from_extensions, resolve_client_ip};
use crate::error::{ErrorCode, WebError, WebResult};
use crate::ip_allowlist::is_allowed as ip_allowed;
use crate::refusal::{Refusal, RefusalStatus, SharedRefusal};
use axum::http::request::Parts;
use axum::response::IntoResponse;
use gradient_entity::api::ApiKeyOwner;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::exec::JOB_TOKEN_PREFIX;

#[derive(Clone)]
pub struct MaybeUser(pub Option<MUser>);

#[derive(Clone, Copy, Debug, thiserror::Error)]
enum Denial {
    #[error("Invalid Authorization header")]
    MalformedAuthorizationHeader,
    #[error("Authorization header not found")]
    NoCredentials,
    #[error(
        "The browser sent two different session cookies. Delete the cookies of this site and sign in again."
    )]
    ConflictingSessionCookies,
    #[error("Your session has ended or the API key is no longer valid. Sign in again.")]
    UndecodableToken,
    #[error("User not found")]
    UnknownUser,
    #[error("Access this endpoint with a signed-in session. API keys don't work.")]
    ApiKeyOnSessionOnlyRoute,
    #[error(
        "Send credentials in the Authorization header or the token query parameter. Don't send both."
    )]
    CredentialInHeaderAndQueryParameter,
    #[error("A sign-in from the CLI can't do this. Sign in through the browser.")]
    CliSessionOnBrowserOnlyRoute,
    #[error(
        "Requests with the session cookie can change data only from pages of this server. Open the web interface at the address of this server and try again."
    )]
    CrossOriginSessionWrite,
    #[error(
        "The token query parameter doesn't accept session tokens. Send the session token in the Authorization header or use an API key."
    )]
    SessionTokenInQueryParameter,
}

impl Refusal for Denial {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::CredentialInHeaderAndQueryParameter | Self::SessionTokenInQueryParameter => {
                RefusalStatus::BadRequest
            }
            Self::UndecodableToken | Self::UnknownUser => RefusalStatus::Unauthorized,
            Self::MalformedAuthorizationHeader
            | Self::NoCredentials
            | Self::ConflictingSessionCookies
            | Self::ApiKeyOnSessionOnlyRoute
            | Self::CliSessionOnBrowserOnlyRoute
            | Self::CrossOriginSessionWrite => RefusalStatus::Forbidden,
        }
    }

    fn code(&self) -> ErrorCode {
        match self {
            Self::CliSessionOnBrowserOnlyRoute => ErrorCode::CLI_AUTH_NEEDS_BROWSER_SESSION,
            _ => self.status().default_code(),
        }
    }
}

pub async fn reject_cross_origin_session_writes(
    Extension(own_origin): Extension<ServeUrlOrigin>,
    req: Request,
    next: Next,
) -> WebResult<Response<Body>> {
    if !req.method().is_safe()
        && is_session_cookie_request_without_bearer_token_from_other_site_origin(
            req.headers(),
            &own_origin,
        )
    {
        return Err(Denial::CrossOriginSessionWrite.into());
    }
    Ok(next.run(req).await)
}

pub async fn require_session_authentication(req: Request, next: Next) -> WebResult<Response<Body>> {
    let via_api_key = req
        .extensions()
        .get::<MaybeApiKey>()
        .is_none_or(|api_key| api_key.as_ref().is_some());
    if via_api_key {
        return Err(Denial::ApiKeyOnSessionOnlyRoute.into());
    }
    Ok(next.run(req).await)
}

pub async fn require_browser_session_authentication(
    req: Request,
    next: Next,
) -> WebResult<Response<Body>> {
    let is_browser_session = req
        .extensions()
        .get::<MSession>()
        .is_some_and(|session| !session.is_cli_device_sign_in_session);
    if !is_browser_session {
        return Err(Denial::CliSessionOnBrowserOnlyRoute.into());
    }
    Ok(next.run(req).await)
}

pub fn refuse_cli_session_revoking_other_session(
    caller_session: &MSession,
    session_to_revoke_id: SessionId,
) -> WebResult<()> {
    if caller_session.is_cli_device_sign_in_session && caller_session.id != session_to_revoke_id {
        return Err(Denial::CliSessionOnBrowserOnlyRoute.into());
    }
    Ok(())
}

pub fn credential_insert_error_to_http_error<E>(
    error: InsertWithAuthorisingSessionError<E>,
    insert_error: impl FnOnce(E) -> WebError,
) -> WebError {
    match error {
        InsertWithAuthorisingSessionError::AuthorisationNoLongerHoldsUnderUserRowLock => {
            Denial::UndecodableToken.into()
        }
        InsertWithAuthorisingSessionError::Database(error) => error.into(),
        InsertWithAuthorisingSessionError::InsertClosureError(error) => insert_error(error),
    }
}

pub fn reject_api_key_authentication(api_key: Option<&ApiKeyContext>) -> WebResult<()> {
    match api_key {
        Some(_) => Err(Denial::ApiKeyOnSessionOnlyRoute.into()),
        None => Ok(()),
    }
}

#[derive(serde::Deserialize)]
struct TokenQueryParameter {
    token: Option<String>,
}

pub async fn move_token_query_parameter_into_authorization_header(
    mut req: Request,
    next: Next,
) -> WebResult<Response<Body>> {
    let token = axum::extract::Query::<TokenQueryParameter>::try_from_uri(req.uri())
        .ok()
        .and_then(|query| query.0.token);
    let has_token_in_url = token.is_some();
    if let Some(token) = token {
        if req.headers().contains_key(AUTHORIZATION) {
            return Err(Denial::CredentialInHeaderAndQueryParameter.into());
        }
        if !token.starts_with("GRAD") && !token.starts_with(JOB_TOKEN_PREFIX) {
            return Err(Denial::SessionTokenInQueryParameter.into());
        }
        let value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| Denial::MalformedAuthorizationHeader)?;
        req.headers_mut().insert(AUTHORIZATION, value);
    }
    let mut response = next.run(req).await;
    if has_token_in_url
        && let Some(disposition) = response.headers_mut().get_mut(CONTENT_DISPOSITION)
        && let Some(filename) = disposition
            .to_str()
            .ok()
            .and_then(|value| value.strip_prefix("inline"))
        && let Ok(attachment) = HeaderValue::from_str(&format!("attachment{filename}"))
    {
        *disposition = attachment;
    }
    Ok(response)
}

fn token_decode_status_to_web_error(status: StatusCode) -> WebError {
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        anyhow::anyhow!("Failed to look up session or API key in the database").into()
    } else {
        Denial::UndecodableToken.into()
    }
}

fn presented_token(headers: &HeaderMap) -> Result<&str, Denial> {
    if headers.contains_key(AUTHORIZATION) {
        bearer_token(headers).ok_or(Denial::MalformedAuthorizationHeader)
    } else if has_conflicting_session_cookies(headers) {
        Err(Denial::ConflictingSessionCookies)
    } else {
        session_cookie_token(headers).ok_or(Denial::NoCredentials)
    }
}

async fn deny(
    audit: &Audit,
    user_id: Option<UserId>,
    method: String,
    path: String,
    denial: impl Refusal,
) -> WebError {
    let reason = denial.to_string();
    if audit.has_known_caller(user_id) {
        audit
            .write_as(
                user_id,
                Action::AuthDeny,
                EventOwner::default(),
                serde_json::json!({
                    "reason": reason,
                    "method": method,
                    "path": path,
                }),
            )
            .await;
    } else {
        tracing::debug!(
            reason,
            method,
            path,
            "Rejected request with no known caller"
        );
    }

    denial.into()
}

pub async fn authorize(
    state: State<Arc<ServerState>>,
    req: Request,
    next: Next,
) -> WebResult<Response<Body>> {
    let peer = read_tcp_peer_ip_from_extensions(req.extensions());

    let info =
        RequestInfo::from_request(req.headers(), peer, &state.config.network.trusted_proxies);
    let audit = Audit::new(state.db(), info);

    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();

    let presented = presented_token(req.headers()).map(str::to_owned);
    let token_str = match presented {
        Ok(token) => token,
        Err(denial) => return Err(deny(&audit, None, method, path, denial).await),
    };

    let decoded = match decode_jwt(
        &state.web_db,
        &state.jwt_secret,
        &state.memory.last_used_stamps,
        token_str.clone(),
    )
    .await
    {
        Ok(decoded) => decoded,
        Err(StatusCode::UNAUTHORIZED) => {
            if let Some(user_id) =
                deactivated_user_id_from_token(&state.web_db, &state.jwt_secret, &token_str)
                    .await
                    .map_err(token_decode_status_to_web_error)?
            {
                let denial = SharedRefusal::AccountDeactivated;
                return Err(deny(&audit, Some(user_id), method, path, denial).await);
            }
            return Err(deny(&audit, None, method, path, Denial::UndecodableToken).await);
        }
        Err(status) => return Err(token_decode_status_to_web_error(status)),
    };

    let user_id = decoded.user_id();
    let client_ip = resolve_client_ip(req.headers(), peer, &state.config.network.trusted_proxies);
    let api_key_context = decoded.api_key_context();
    let audit = audit.with_project_or_cache_key_id(
        api_key_context.and_then(|context| context.project_or_cache_key_id),
    );
    if api_key_context.is_some_and(|context| !ip_allowed(client_ip, &context.allowed_ips)) {
        let denial = SharedRefusal::SourceIpNotAllowed;
        return Err(deny(&audit, user_id, method, path, denial).await);
    }
    if let Some(denial) =
        refuse_key_without_active_account(&state.web_db, &state.config.trust, &decoded).await?
    {
        return Err(deny(&audit, user_id, method, path, denial).await);
    }

    let (mut parts, body) = req.into_parts();
    if let Err(denial) = job_scope_of_caller(&mut parts, &decoded, &state.web_db).await {
        return Err(deny(&audit, user_id, method, path, denial).await);
    }
    if let Err(denial) = refuse_request_outside_api_key_scope(&parts, api_key_context) {
        return Err(deny(&audit, user_id, method, path, denial).await);
    }

    let Some(user_id) = user_id else {
        parts.extensions.insert(MaybeUser(None));
        parts.extensions.insert(MaybeApiKey::from(&decoded));
        if let Some(principal) = decoded.principal() {
            parts.extensions.insert(principal);
        }
        parts.extensions.insert(decoded.rate_limit_bucket());
        parts.extensions.insert(ClientIp(client_ip));
        return Ok(next.run(Request::from_parts(parts, body)).await);
    };

    let Some(current_user) = by_id::<EUser, _>(&state.web_db, user_id).await? else {
        let denial = Denial::UnknownUser;
        return Err(deny(&audit, Some(user_id), method, path, denial).await);
    };

    if !current_user.active {
        let denial = SharedRefusal::AccountDeactivated;
        return Err(deny(&audit, Some(user_id), method, path, denial).await);
    }

    let renewed_session_cookie = extend_session_and_return_set_cookie_if_due(
        &state.web_db,
        &state.jwt_secret,
        &decoded,
        &parts.headers,
        state.config.server.use_tls,
    )
    .await;

    if let DecodedRequest::Session { session } = &decoded {
        parts.extensions.insert(session.clone());
    }
    let current_user =
        decoded.user_with_superuser_allowed_for_credential(current_user, &parts.method);
    parts
        .extensions
        .insert(MaybeUser(Some(current_user.clone())));
    parts.extensions.insert(current_user);
    parts.extensions.insert(MaybeApiKey::from(&decoded));
    if let Some(principal) = decoded.principal() {
        parts.extensions.insert(principal);
    }
    parts.extensions.insert(decoded.rate_limit_bucket());
    parts.extensions.insert(ClientIp(client_ip));
    let mut response = next.run(Request::from_parts(parts, body)).await;
    if let Some(cookie) = renewed_session_cookie {
        response.headers_mut().append(SET_COOKIE, cookie);
    }
    Ok(response)
}

async fn job_scope_of_caller(
    parts: &mut Parts,
    decoded: &DecodedRequest,
    db: &WebDb,
) -> Result<(), JobScopeRefusal> {
    match decoded.job() {
        Some(job) => job_scope_of_request(parts, job, db).await,
        None => Ok(()),
    }
}

pub(super) async fn refuse_key_without_active_account(
    db: &WebDb,
    trust: &TrustArgs,
    decoded: &DecodedRequest,
) -> Result<Option<SharedRefusal>, sea_orm::DbErr> {
    let DecodedRequest::ApiKey {
        owner: ApiKeyOwner::Project(project),
        ..
    } = decoded
    else {
        return Ok(None);
    };
    let can_start = can_start_project_work(db, trust, *project).await?;
    Ok((!can_start).then_some(SharedRefusal::NoActiveAccountCanStart))
}

async fn optional_caller(
    db: &WebDb,
    trust: &TrustArgs,
    jwt_secret: &SecretString,
    last_used_stamps: &Debounce<Uuid>,
    headers: &HeaderMap,
    method: &Method,
    client_ip: IpAddr,
) -> WebResult<Option<(Option<MUser>, DecodedRequest)>> {
    let Some(token) = extract_bearer_or_cookie(headers) else {
        return Ok(None);
    };
    verify_credential_and_return_user_and_decoded_credential(
        db,
        trust,
        jwt_secret,
        last_used_stamps,
        token.to_owned(),
        method,
        client_ip,
    )
    .await
    .map(Some)
}

async fn verify_credential_and_return_user_and_decoded_credential(
    db: &WebDb,
    trust: &TrustArgs,
    jwt_secret: &SecretString,
    last_used_stamps: &Debounce<Uuid>,
    token: String,
    method: &Method,
    client_ip: IpAddr,
) -> WebResult<(Option<MUser>, DecodedRequest)> {
    let decoded = match decode_jwt(db, jwt_secret, last_used_stamps, token.clone()).await {
        Ok(decoded) => decoded,
        Err(status) => {
            let deactivated = match status {
                StatusCode::UNAUTHORIZED => deactivated_user_id_from_token(db, jwt_secret, &token)
                    .await
                    .map_err(token_decode_status_to_web_error)?,
                _ => None,
            };
            return Err(match deactivated {
                Some(_) => SharedRefusal::AccountDeactivated.into(),
                None => token_decode_status_to_web_error(status),
            });
        }
    };
    let allowed_from_here = decoded
        .api_key_context()
        .is_none_or(|context| ip_allowed(client_ip, &context.allowed_ips));

    if !allowed_from_here {
        return Err(SharedRefusal::SourceIpNotAllowed.into());
    }
    if let Some(refusal) = refuse_key_without_active_account(db, trust, &decoded).await? {
        return Err(refusal.into());
    }

    let Some(user_id) = decoded.user_id() else {
        return Ok((None, decoded));
    };
    let user = by_id::<EUser, _>(db, user_id)
        .await?
        .ok_or(Denial::UnknownUser)?;
    if !user.active {
        return Err(SharedRefusal::AccountDeactivated.into());
    }

    let user = decoded.user_with_superuser_allowed_for_credential(user, method);
    Ok((Some(user), decoded))
}

fn optional_auth_error_to_response_and_delete_session_cookie(
    error: WebError,
    headers: &HeaderMap,
    use_tls: bool,
) -> Response<Body> {
    let from_cookie = bearer_token(headers).is_none();
    let mut response = error.into_response();
    if from_cookie
        && response.status() == axum::http::StatusCode::UNAUTHORIZED
        && let Ok(cookie) = HeaderValue::from_str(&clear_jwt_token_cookie(use_tls))
    {
        response.headers_mut().insert(SET_COOKIE, cookie);
    }
    response
}

pub async fn authorize_optional(
    state: State<Arc<ServerState>>,
    req: Request,
    next: Next,
) -> Response<Body> {
    let peer = read_tcp_peer_ip_from_extensions(req.extensions());

    let client_ip = resolve_client_ip(req.headers(), peer, &state.config.network.trusted_proxies);
    let caller = optional_caller(
        &state.web_db,
        &state.config.trust,
        &state.jwt_secret,
        &state.memory.last_used_stamps,
        req.headers(),
        req.method(),
        client_ip,
    )
    .await;
    let caller = match caller {
        Ok(caller) => caller,
        Err(error) => {
            return optional_auth_error_to_response_and_delete_session_cookie(
                error,
                req.headers(),
                state.config.server.use_tls,
            );
        }
    };

    let (mut parts, body) = req.into_parts();
    let mut renewed_session_cookie = None;
    match caller {
        Some((user, decoded)) => {
            let info = RequestInfo::from_request(
                &parts.headers,
                peer,
                &state.config.network.trusted_proxies,
            );
            let audit = Audit::new(state.db(), info).with_project_or_cache_key_id(
                decoded
                    .api_key_context()
                    .and_then(|context| context.project_or_cache_key_id),
            );
            let method = parts.method.as_str().to_string();
            let path = parts.uri.path().to_string();
            let user_id = decoded.user_id();
            if let Err(refusal) = job_scope_of_caller(&mut parts, &decoded, &state.web_db).await {
                return deny(&audit, user_id, method, path, refusal)
                    .await
                    .into_response();
            }
            if let Err(refusal) =
                refuse_request_outside_api_key_scope(&parts, decoded.api_key_context())
            {
                return deny(&audit, user_id, method, path, refusal)
                    .await
                    .into_response();
            }
            renewed_session_cookie = extend_session_and_return_set_cookie_if_due(
                &state.web_db,
                &state.jwt_secret,
                &decoded,
                &parts.headers,
                state.config.server.use_tls,
            )
            .await;
            parts.extensions.insert(MaybeUser(user));
            parts.extensions.insert(MaybeApiKey::from(&decoded));
            if let Some(principal) = decoded.principal() {
                parts.extensions.insert(principal);
            }
            parts.extensions.insert(decoded.rate_limit_bucket());
        }
        None => {
            parts.extensions.insert(MaybeUser(None));
            parts.extensions.insert(MaybeApiKey::none());
        }
    }

    parts.extensions.insert(ClientIp(client_ip));
    let mut response = next.run(Request::from_parts(parts, body)).await;
    if let Some(cookie) = renewed_session_cookie {
        response.headers_mut().append(SET_COOKIE, cookie);
    }
    response
}

pub async fn update_last_login(db: &WebDb, user: MUser) -> Result<MUser> {
    gradient_db::users::stamp_last_login(db, user, gradient_types::now())
        .await
        .context("update user last login")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt as _;

    async fn disposition_of(uri: &str) -> String {
        let app = axum::Router::new()
            .route(
                "/file",
                axum::routing::get(|| async {
                    crate::endpoints::build_product_headers("report.html", "html")
                }),
            )
            .layer(axum::middleware::from_fn(
                move_token_query_parameter_into_authorization_header,
            ));
        let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let response = app.oneshot(request).await.unwrap();
        response.headers()[CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn html_requested_with_a_token_in_the_url_is_downloaded() {
        assert_eq!(
            disposition_of("/file").await,
            "inline; filename=\"report.html\""
        );
        assert_eq!(
            disposition_of("/file?token=GRADabc").await,
            "attachment; filename=\"report.html\""
        );
    }
}
