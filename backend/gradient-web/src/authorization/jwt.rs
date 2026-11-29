/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::api_key::{ApiKeyContext, DecodedRequest, JobTokenTaskAndExecJobIds};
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
}

fn unix_seconds(time: chrono::DateTime<Utc>) -> Result<usize, StatusCode> {
    usize::try_from(time.timestamp()).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix(name)?.strip_prefix('='))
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

pub(super) fn session_cookie_token(headers: &HeaderMap) -> Option<&str> {
    cookie_value(headers, "jwt_token")
}

pub fn extract_bearer_or_cookie(headers: &HeaderMap) -> Option<&str> {
    bearer_token(headers).or_else(|| session_cookie_token(headers))
}

fn domain_attribute(cookie_domain: Option<&str>) -> String {
    cookie_domain
        .filter(|domain| !domain.is_empty())
        .map(|domain| format!("; Domain={domain}"))
        .unwrap_or_default()
}

fn clear_jwt_token_cookie(use_tls: bool, cookie_domain: Option<&str>) -> String {
    let secure = if use_tls { "; Secure" } else { "" };
    let domain = domain_attribute(cookie_domain);
    format!("jwt_token=; HttpOnly{secure}{domain}; SameSite=Strict; Path=/; Max-Age=0")
}

fn jwt_token_set_cookie_values_with_host_only_cookie_clear_if_domain_configured(
    use_tls: bool,
    cookie_domain: Option<&str>,
    cookie: String,
) -> Vec<String> {
    if domain_attribute(cookie_domain).is_empty() {
        vec![cookie]
    } else {
        vec![clear_jwt_token_cookie(use_tls, None), cookie]
    }
}

pub fn set_cookie_headers_that_clear_jwt_token(
    use_tls: bool,
    cookie_domain: Option<&str>,
) -> Vec<String> {
    jwt_token_set_cookie_values_with_host_only_cookie_clear_if_domain_configured(
        use_tls,
        cookie_domain,
        clear_jwt_token_cookie(use_tls, cookie_domain),
    )
}

pub fn login_set_cookie_headers_clearing_old_host_only_cookie(
    token: &str,
    remember_me: bool,
    use_tls: bool,
    cookie_domain: Option<&str>,
) -> Vec<String> {
    jwt_token_set_cookie_values_with_host_only_cookie_clear_if_domain_configured(
        use_tls,
        cookie_domain,
        jwt_cookie(token, remember_me, use_tls, cookie_domain),
    )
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

pub fn jwt_cookie(
    token: &str,
    remember_me: bool,
    use_tls: bool,
    cookie_domain: Option<&str>,
) -> String {
    let secure = if use_tls { "; Secure" } else { "" };
    let domain = domain_attribute(cookie_domain);
    let base = format!("jwt_token={token}; HttpOnly{secure}{domain}; SameSite=Strict; Path=/");
    if remember_me {
        let max_age = MSession::sign_in_session_valid_duration(true).num_seconds();
        format!("{base}; Max-Age={max_age}")
    } else {
        base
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
    remember_me: bool,
    is_cli_device_sign_in_session: bool,
    user_agent: Option<String>,
    ip: Option<String>,
) -> Result<(SessionId, String), StatusCode> {
    let now = gradient_types::now();
    let session = MSession {
        id: SessionId::now_v7(),
        user_id,
        created_at: now,
        expires_at: now
            + MSession::sign_in_session_valid_duration(remember_me).min(
                MSession::maximum_total_session_age(is_cli_device_sign_in_session),
            ),
        last_used_at: now,
        user_agent,
        ip,
        remember_me,
        is_cli_device_sign_in_session,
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
    remember_me: bool,
    is_cli_device_sign_in_session: bool,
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
                create_session_and_token(
                    tx,
                    &jwt_secret,
                    user_id,
                    remember_me,
                    is_cli_device_sign_in_session,
                    user_agent,
                    ip,
                )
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
    cookie_domain: Option<&str>,
) -> Vec<HeaderValue> {
    let DecodedRequest::Session {
        session,
        request_jwt_expiry_time,
    } = decoded
    else {
        return Vec::new();
    };
    let due = session.presented_jwt_is_past_half_validity_and_fresh_cookie_would_expire_later(
        *request_jwt_expiry_time,
        gradient_types::now(),
    );
    if bearer_token(headers).is_some() || !due {
        return Vec::new();
    }

    let Ok((session, token)) = renew_session_expiry_and_sign_token(db, jwt_secret, session.clone())
        .await
        .inspect_err(|_| warn!(session = %session.id, "failed to extend session expiry"))
    else {
        return Vec::new();
    };

    login_set_cookie_headers_clearing_old_host_only_cookie(
        &token,
        session.remember_me,
        use_tls,
        cookie_domain,
    )
    .iter()
    .filter_map(|cookie| HeaderValue::from_str(cookie).ok())
    .collect()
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

    let request_jwt_expiry_time = i64::try_from(claims.exp)
        .ok()
        .and_then(|exp| chrono::DateTime::from_timestamp(exp, 0))
        .ok_or(StatusCode::UNAUTHORIZED)?
        .naive_utc();

    Ok(DecodedRequest::Session {
        session,
        request_jwt_expiry_time,
    })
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

    let context = ApiKeyContext {
        mask: api_key.permission,
        cache_permission_mask: api_key.cache_permission,
        project: api_key.project,
        cache_pin: api_key.cache,
        allowed_ips: api_key.allowed_ips.clone().unwrap_or_default(),
        job_binding: None,
    };

    let user_id = api_key.owned_by;
    let key = api_key.id;

    if last_used_stamps.due(api_key.id.into_inner(), Instant::now())
        && let Err(e) = gradient_db::api_keys::stamp_last_used(db, api_key, now).await
    {
        warn!(error = %e, "api key last_used_at stamp failed");
    }

    Ok(DecodedRequest::ApiKey {
        user_id,
        key,
        context,
    })
}

async fn decode_job_token(db: &WebDb, raw: &str) -> Result<DecodedRequest, StatusCode> {
    let job =
        gradient_db::exec_jobs::tokens::resolve(db, &hash_job_token(raw), gradient_types::now())
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::UNAUTHORIZED)?;

    let context = ApiKeyContext {
        mask: job_mask(),
        cache_permission_mask: 0,
        project: Some(job.project),
        cache_pin: None,
        allowed_ips: Vec::new(),
        job_binding: Some(JobTokenTaskAndExecJobIds {
            task: job.task,
            exec_job: job.job,
        }),
    };

    Ok(DecodedRequest::Job {
        user_id: job.acting_user,
        context,
        job,
    })
}

pub fn encode_download_token(
    jwt_secret: &SecretString,
    derivation: DerivationId,
    evaluation: EvaluationId,
) -> Result<String, StatusCode> {
    let now = Utc::now();
    let exp = unix_seconds(now + Duration::hours(1))?;
    let iat = unix_seconds(now)?;
    let claim = DownloadClaims {
        iat,
        exp,
        derivation,
        evaluation,
    };

    sign_claims(jwt_secret, &claim).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub async fn decode_download_token(
    jwt_secret: &SecretString,
    token: String,
) -> Result<DownloadClaims, StatusCode> {
    verify_claims(jwt_secret, &token).map_err(|_| StatusCode::UNAUTHORIZED)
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
        let cases: [Case<'_>; 9] = [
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

    #[test]
    fn cookies_carry_the_configured_domain() {
        let set = jwt_cookie("t", false, true, Some("gradient.ci"));
        assert!(set.contains("; Domain=gradient.ci"));
        assert!(set.contains("SameSite=Strict"));
        let cleared = clear_jwt_token_cookie(true, Some("gradient.ci"));
        assert!(cleared.contains("Domain=gradient.ci"));
        assert!(cleared.contains("Max-Age=0"));
    }

    #[test]
    fn login_set_cookie_headers_clear_host_only_cookie_then_set_domain_cookie() {
        let with_domain = login_set_cookie_headers_clearing_old_host_only_cookie(
            "t",
            false,
            true,
            Some("gradient.ci"),
        );
        assert_eq!(
            with_domain,
            [
                clear_jwt_token_cookie(true, None),
                jwt_cookie("t", false, true, Some("gradient.ci")),
            ]
        );
        assert_eq!(
            login_set_cookie_headers_clearing_old_host_only_cookie("t", false, true, None),
            [jwt_cookie("t", false, true, None)]
        );
    }

    #[test]
    fn clearing_login_cookie_emits_host_only_clear_and_domain_clear_only_when_cookie_domain_is_set()
    {
        assert_eq!(
            set_cookie_headers_that_clear_jwt_token(true, Some("gradient.ci")),
            [
                clear_jwt_token_cookie(true, None),
                clear_jwt_token_cookie(true, Some("gradient.ci")),
            ]
        );
        for domain in [None, Some("")] {
            assert_eq!(
                set_cookie_headers_that_clear_jwt_token(true, domain),
                [clear_jwt_token_cookie(true, None)]
            );
        }
    }

    #[test]
    fn cookies_omit_the_domain_when_unset_or_empty() {
        for domain in [None, Some("")] {
            assert!(!jwt_cookie("t", false, true, domain).contains("Domain="));
            assert!(!clear_jwt_token_cookie(true, domain).contains("Domain="));
        }
    }
}
