/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::api_key::{ApiKeyContext, ApiKeyTargetMasks, DecodedRequest, JobTokenTaskAndExecJobIds};
use super::job_scope::job_mask;
use super::middleware::credential_insert_error_to_http_error;
use crate::error::WebError;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use chrono::{Duration, Utc};
use gradient_db::WebDb;
use gradient_db::lookup::by_id;
use gradient_db::users::{
    InsertWithAuthorisingSessionError, VerifiedFactForSessionOrCredentialCreation,
    insert_credential_after_locking_user_row_and_rechecking_authorisation,
};
use gradient_types::exec::{JOB_TOKEN_PREFIX, hash_job_token};
use gradient_types::*;
use gradient_util::debounce::Debounce;
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use rand::distr::{Alphanumeric, SampleString};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Instant;
use tracing::warn;
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
pub struct Cliams {
    pub exp: usize,
    pub iat: usize,
    pub id: UserId,
    pub jti: SessionId,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct DownloadClaims {
    pub exp: usize,
    pub iat: usize,
    pub derivation: DerivationId,
    pub evaluation: EvaluationId,
    pub user_id: UserId,
    #[serde(default)]
    pub can_use_superuser: bool,
    pub api_key_id: Option<ApiId>,
}

fn unix_seconds(time: chrono::DateTime<Utc>) -> Result<usize, StatusCode> {
    usize::try_from(time.timestamp()).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

fn cookie_values<'a>(headers: &'a HeaderMap, name: &str) -> impl Iterator<Item = &'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|cookies| cookies.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .map(str::trim)
        .filter_map(move |part| part.strip_prefix(name)?.strip_prefix('='))
}

pub fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    cookie_values(headers, name).next()
}

pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let mut parts = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_whitespace();

    parts.next().filter(|scheme| *scheme == "Bearer")?;
    parts.next()
}

pub(super) fn has_conflicting_session_cookies(headers: &HeaderMap) -> bool {
    let mut tokens = cookie_values(headers, "jwt_token");
    let first = tokens.next();
    tokens.any(|token| Some(token) != first)
}

pub(super) fn session_cookie_token(headers: &HeaderMap) -> Option<&str> {
    cookie_value(headers, "jwt_token").filter(|_| !has_conflicting_session_cookies(headers))
}

pub fn extract_bearer_or_cookie(headers: &HeaderMap) -> Option<&str> {
    bearer_token(headers).or_else(|| session_cookie_token(headers))
}

pub fn clear_jwt_token_cookie(use_tls: bool) -> String {
    let secure = if use_tls { "; Secure" } else { "" };
    format!("jwt_token=; HttpOnly{secure}; SameSite=Strict; Path=/; Max-Age=0")
}

pub(crate) fn sign_claims<T: Serialize>(
    jwt_secret: &SecretString,
    claims: &T,
) -> jsonwebtoken::errors::Result<String> {
    encode(
        &Header::default(),
        claims,
        &EncodingKey::from_secret(jwt_secret.expose().as_bytes())?,
    )
}

pub(crate) fn verify_claims<T: DeserializeOwned>(
    jwt_secret: &SecretString,
    token: &str,
) -> jsonwebtoken::errors::Result<T> {
    decode::<T>(
        token,
        &DecodingKey::from_secret(jwt_secret.expose().as_bytes())?,
        &Validation::default(),
    )
    .map(|data| data.claims)
}

pub fn session_claims(jwt_secret: &SecretString, headers: &HeaderMap) -> Option<Cliams> {
    verify_claims(jwt_secret, extract_bearer_or_cookie(headers)?).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLifetime {
    OneDayIdleTimeout,
    RememberMeThirtyDays,
    FixedOneDay,
}

impl SessionLifetime {
    pub fn from_remember_me(remember_me: bool) -> Self {
        if remember_me {
            Self::RememberMeThirtyDays
        } else {
            Self::OneDayIdleTimeout
        }
    }

    fn valid_duration(self) -> Duration {
        MSession::sign_in_session_valid_duration(self == Self::RememberMeThirtyDays)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionClient {
    Browser,
    CommandLine { can_use_superuser: bool },
}

/// SCIM alone reports the people that the identity provider removed. Without SCIM, their sessions need to expire on their own.
pub fn external_sign_in_session_duration(scim: Option<&ScimConfig>) -> SessionLifetime {
    match scim {
        Some(_) => SessionLifetime::RememberMeThirtyDays,
        None => SessionLifetime::FixedOneDay,
    }
}

pub fn jwt_cookie(token: &str, lifetime: SessionLifetime, use_tls: bool) -> String {
    let secure = if use_tls { "; Secure" } else { "" };
    let base = format!("jwt_token={token}; HttpOnly{secure}; SameSite=Strict; Path=/");
    match lifetime {
        SessionLifetime::OneDayIdleTimeout => base,
        SessionLifetime::RememberMeThirtyDays | SessionLifetime::FixedOneDay => {
            let max_age = lifetime.valid_duration().num_seconds();
            format!("{base}; Max-Age={max_age}")
        }
    }
}

fn sign_session_jwt(jwt_secret: &SecretString, session: &MSession) -> Result<String, StatusCode> {
    let claim = Cliams {
        iat: unix_seconds(Utc::now())?,
        exp: unix_seconds(session.expires_at.and_utc())?,
        id: session.user_id,
        jti: session.id,
    };

    sign_claims(jwt_secret, &claim).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub(crate) async fn create_session_and_token<C: sea_orm::ConnectionTrait>(
    db: &C,
    jwt_secret: &SecretString,
    user_id: UserId,
    lifetime: SessionLifetime,
    client: SessionClient,
    user_agent: Option<String>,
    ip: Option<String>,
) -> Result<(SessionId, String), StatusCode> {
    let now = gradient_types::now();
    let is_cli_device_sign_in_session = client != SessionClient::Browser;
    let session = MSession {
        id: SessionId::now_v7(),
        user_id,
        created_at: now,
        expires_at: now
            + lifetime
                .valid_duration()
                .min(MSession::maximum_total_session_age(
                    is_cli_device_sign_in_session,
                )),
        last_used_at: now,
        user_agent,
        ip,
        remember_me: lifetime == SessionLifetime::RememberMeThirtyDays,
        is_cli_device_sign_in_session,
        is_expiry_fixed: lifetime == SessionLifetime::FixedOneDay,
        can_use_superuser: client
            == SessionClient::CommandLine {
                can_use_superuser: true,
            },
        ..Default::default()
    };

    let token = sign_session_jwt(jwt_secret, &session)?;
    let session_id = session.id;
    gradient_db::rows::insert::<ESession, _>(db, session)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok((session_id, token))
}

pub async fn create_session_and_token_with_locked_authorization_recheck(
    db: &WebDb,
    jwt_secret: &SecretString,
    user_id: UserId,
    fact: VerifiedFactForSessionOrCredentialCreation,
    lifetime: SessionLifetime,
    client: SessionClient,
    request: &crate::audit::RequestInfo,
) -> Result<(SessionId, String), WebError> {
    let jwt_secret = jwt_secret.clone();
    let user_agent = request.user_agent.clone();
    let ip = request.ip.clone();
    insert_credential_after_locking_user_row_and_rechecking_authorisation(
        db.inner(),
        user_id,
        fact,
        |tx| {
            Box::pin(async move {
                create_session_and_token(tx, &jwt_secret, user_id, lifetime, client, user_agent, ip)
                    .await
            })
        },
    )
    .await
    .map_err(|e| match e {
        InsertWithAuthorisingSessionError::AuthorisationNoLongerHoldsUnderUserRowLock => {
            WebError::invalid_credentials()
        }
        e => credential_insert_error_to_http_error(e, |_| WebError::failed_to_generate_token()),
    })
}

pub(super) async fn extend_session_and_return_set_cookie_if_due(
    db: &WebDb,
    jwt_secret: &SecretString,
    decoded: &DecodedRequest,
    headers: &HeaderMap,
    use_tls: bool,
) -> Option<HeaderValue> {
    let DecodedRequest::Session { session } = decoded else {
        return None;
    };
    let now = gradient_types::now();
    if bearer_token(headers).is_some() || !session.has_passed_half_validity_at(now) {
        return None;
    }

    let (session, token) = renew_session_expiry_and_sign_token(db, jwt_secret, session.clone())
        .await
        .inspect_err(|_| warn!(session = %session.id, "failed to extend session expiry"))
        .ok()?;

    let lifetime = SessionLifetime::from_remember_me(session.remember_me);
    HeaderValue::from_str(&jwt_cookie(&token, lifetime, use_tls)).ok()
}

pub async fn renew_session_expiry_and_sign_token(
    db: &WebDb,
    jwt_secret: &SecretString,
    session: MSession,
) -> Result<(MSession, String), StatusCode> {
    let session = gradient_db::sessions::extend_expiry(db, session, gradient_types::now())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let token = sign_session_jwt(jwt_secret, &session)?;

    Ok((session, token))
}

pub async fn decode_jwt(
    db: &WebDb,
    jwt_secret: &SecretString,
    last_used_stamps: &Debounce<Uuid>,
    jwt: String,
) -> Result<DecodedRequest, StatusCode> {
    if jwt.starts_with(JOB_TOKEN_PREFIX) {
        return decode_job_token(db, &jwt).await;
    }

    if let Some(raw) = jwt.strip_prefix("GRAD") {
        return decode_api_key(db, last_used_stamps, raw).await;
    }

    let claims: Cliams = verify_claims(jwt_secret, &jwt).map_err(|_| StatusCode::UNAUTHORIZED)?;
    let session = by_id::<ESession, _>(db, claims.jti)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::UNAUTHORIZED)?;

    let now = gradient_types::now();
    if !session.is_usable_at(now) || session.user_id != claims.id {
        return Err(StatusCode::UNAUTHORIZED);
    }

    if last_used_stamps.due(session.id.into_inner(), Instant::now())
        && let Err(e) = gradient_db::sessions::stamp_last_used(db, session.clone(), now).await
    {
        warn!(error = %e, "session last_used_at stamp failed");
    }

    Ok(DecodedRequest::Session { session })
}

pub(super) async fn deactivated_user_id_from_token(
    db: &WebDb,
    jwt_secret: &SecretString,
    jwt: &str,
) -> Result<Option<UserId>, StatusCode> {
    let Ok(claims) = verify_claims::<Cliams>(jwt_secret, jwt) else {
        return Ok(None);
    };
    let user = by_id::<EUser, _>(db, claims.id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(user.filter(|user| !user.active).map(|user| user.id))
}

async fn decode_api_key(
    db: &WebDb,
    last_used_stamps: &Debounce<Uuid>,
    raw: &str,
) -> Result<DecodedRequest, StatusCode> {
    let key_hash = hash_api_key(raw);
    let api_key = gradient_db::api_keys::by_key_hash(db, &key_hash)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::UNAUTHORIZED)?;

    let now = gradient_types::now();
    if !api_key.is_usable_at(now) {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let owner = api_key.owner().ok_or(StatusCode::UNAUTHORIZED)?;
    let context = load_api_key_access(db, &api_key, owner)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let key = api_key.id;

    if last_used_stamps.due(api_key.id.into_inner(), Instant::now())
        && let Err(e) = gradient_db::api_keys::stamp_last_used(db, api_key, now).await
    {
        warn!(error = %e, "api key last_used_at stamp failed");
    }

    Ok(DecodedRequest::ApiKey {
        owner,
        key,
        context,
    })
}

pub(crate) async fn load_api_key_access(
    db: &WebDb,
    api_key: &MApi,
    owner: ApiKeyOwner,
) -> Result<ApiKeyContext, sea_orm::DbErr> {
    let targets = gradient_db::api_keys::target_masks(db, api_key.id).await?;
    let mut context = ApiKeyContext::from_stored_key(api_key, targets);
    if let Some(allowed) = gradient_db::api_keys::get_owner_projects_and_caches(db, owner).await? {
        context.all_projects_mask = 0;
        context.all_caches_mask = 0;
        context.targets.retain_project_and_cache_ids(&allowed);
    }
    Ok(context)
}

async fn decode_job_token(db: &WebDb, raw: &str) -> Result<DecodedRequest, StatusCode> {
    let job =
        gradient_db::exec_jobs::tokens::resolve(db, &hash_job_token(raw), gradient_types::now())
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::UNAUTHORIZED)?;

    let context = ApiKeyContext {
        all_projects_mask: 0,
        all_caches_mask: 0,
        targets: ApiKeyTargetMasks {
            projects: [(job.project, job_mask())].into(),
            caches: Default::default(),
        },
        allowed_ips: Vec::new(),
        api_key_id: None,
        job_binding: Some(JobTokenTaskAndExecJobIds {
            task: job.task,
            exec_job: job.job,
        }),
        project_or_cache_key_id: None,
    };

    Ok(DecodedRequest::Job { context, job })
}

pub fn encode_download_token(
    jwt_secret: &SecretString,
    derivation: DerivationId,
    evaluation: EvaluationId,
    user: &MUser,
    api_key_id: Option<ApiId>,
) -> Result<String, StatusCode> {
    let now = Utc::now();
    let exp = unix_seconds(now + Duration::hours(1))?;
    let iat = unix_seconds(now)?;
    let claim = DownloadClaims {
        iat,
        exp,
        derivation,
        evaluation,
        user_id: user.id,
        can_use_superuser: user.superuser,
        api_key_id,
    };

    sign_claims(jwt_secret, &claim).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub fn decode_download_token(jwt_secret: &SecretString, token: &str) -> Option<DownloadClaims> {
    verify_claims(jwt_secret, token).ok()
}

pub fn generate_api_key() -> String {
    Alphanumeric.sample_string(&mut rand::rng(), 64)
}

pub fn hash_api_key(raw: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw.as_bytes());
    hex::encode(h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use axum::http::header::{AUTHORIZATION, COOKIE, HeaderName};

    type Case<'a> = (&'a str, &'a [(HeaderName, &'a str)], Option<&'a str>);

    #[test]
    fn extract_bearer_or_cookie_reads_the_presented_token() {
        let cases: [Case<'_>; 13] = [
            (
                "bearer token",
                &[(AUTHORIZATION, "Bearer abc.def.ghi")],
                Some("abc.def.ghi"),
            ),
            (
                "scheme is case sensitive",
                &[(AUTHORIZATION, "bearer abc")],
                None,
            ),
            (
                "basic scheme is ignored",
                &[(AUTHORIZATION, "Basic dXNlcjpwYXNz")],
                None,
            ),
            ("bearer without a token", &[(AUTHORIZATION, "Bearer")], None),
            (
                "session cookie among others",
                &[(COOKIE, "other=1; jwt_token=xyz; last=2")],
                Some("xyz"),
            ),
            (
                "cookie whose name only starts alike",
                &[(COOKIE, "jwt_token_old=1")],
                None,
            ),
            (
                "cookies without the session cookie",
                &[(COOKIE, "other=1; session=2")],
                None,
            ),
            (
                "bearer wins over the session cookie",
                &[(AUTHORIZATION, "Bearer abc"), (COOKIE, "jwt_token=xyz")],
                Some("abc"),
            ),
            (
                "two different session cookies",
                &[(COOKIE, "jwt_token=planted; jwt_token=own")],
                None,
            ),
            (
                "two different session cookies in two headers",
                &[(COOKIE, "jwt_token=planted"), (COOKIE, "jwt_token=own")],
                None,
            ),
            (
                "the same session cookie twice",
                &[(COOKIE, "jwt_token=own; jwt_token=own")],
                Some("own"),
            ),
            (
                "session cookie in the second header",
                &[(COOKIE, "other=1"), (COOKIE, "jwt_token=own")],
                Some("own"),
            ),
            ("no headers", &[], None),
        ];

        for (case, entries, expected) in cases {
            let headers: HeaderMap = entries
                .iter()
                .map(|(name, value)| (name.clone(), HeaderValue::from_str(value).unwrap()))
                .collect();

            assert_eq!(extract_bearer_or_cookie(&headers), expected, "{case}");
        }
    }
}
