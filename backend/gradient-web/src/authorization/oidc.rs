/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::external_login::{PasswordLogin, sign_in_external};
use super::jwt::{sign_claims, verify_claims};
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{Duration, Utc};
use gradient_core::ExternalIdentity;
use gradient_core::ServerState;
use gradient_db::users::VerifiedFactForSessionOrCredentialCreation;
use gradient_types::input::load_secret;
use gradient_types::*;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use rand::RngExt as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::Url;

pub struct OidcAuthRequest {
    pub auth_url: Url,
    pub cookie_value: String,
}

#[derive(Serialize, Deserialize)]
struct CsrfClaims {
    exp: i64,
    iat: i64,
    state: String,
    nonce: String,
    pkce_verifier: String,
}

#[derive(Deserialize)]
struct IdTokenClaims {
    iss: String,
    sub: String,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: Option<serde_json::Value>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
    #[serde(default)]
    groups: Vec<String>,
}

impl IdTokenClaims {
    fn is_email_verified(&self) -> bool {
        match &self.email_verified {
            Some(serde_json::Value::Bool(verified)) => *verified,
            Some(serde_json::Value::String(verified)) => verified == "true",
            _ => false,
        }
    }
}

fn allowed_id_token_signing_algorithms_from_discovery(
    metadata: &serde_json::Value,
) -> Vec<Algorithm> {
    let listed: Vec<Algorithm> = metadata["id_token_signing_alg_values_supported"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|alg| alg.as_str()?.parse().ok())
        .filter(|alg| !matches!(alg, Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512))
        .collect();
    if listed.is_empty() {
        vec![Algorithm::RS256]
    } else {
        listed
    }
}

pub(crate) fn random_url_safe(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill(buf.as_mut_slice());
    URL_SAFE_NO_PAD.encode(buf)
}

async fn get_oidc_metadata(
    http_client: &reqwest::Client,
    discovery_url: &str,
) -> Result<serde_json::Value> {
    let url = if discovery_url.ends_with("/.well-known/openid-configuration") {
        discovery_url.to_string()
    } else {
        format!(
            "{}/.well-known/openid-configuration",
            discovery_url.trim_end_matches('/')
        )
    };

    let metadata = http_client
        .get(url)
        .send()
        .await
        .context("fetch OIDC metadata")?
        .json::<serde_json::Value>()
        .await
        .context("parse OIDC metadata")?;

    Ok(metadata)
}

async fn fetch_jwks(http_client: &reqwest::Client, jwks_uri: &str) -> Result<JwkSet> {
    let jwks: JwkSet = http_client
        .get(jwks_uri)
        .send()
        .await
        .context("fetch JWKS")?
        .json()
        .await
        .context("parse JWKS")?;

    Ok(jwks)
}

pub async fn oidc_login_create(
    config: &RuntimeConfig,
    http: &reqwest::Client,
    jwt_secret: &SecretString,
) -> Result<OidcAuthRequest> {
    let oidc = config
        .oidc
        .clone()
        .context("OIDC is not enabled or not fully configured")?;

    let metadata = get_oidc_metadata(http, &oidc.discovery_url).await?;

    let auth_endpoint = metadata["authorization_endpoint"]
        .as_str()
        .context("no authorization_endpoint in OIDC metadata")?;

    let redirect_uri = format!("{}/api/v1/auth/oidc/callback", config.server.serve_url);
    let scope = oidc.scopes.join(" ");

    let csrf_state = random_url_safe(32);
    let nonce = random_url_safe(32);
    let pkce_verifier = random_url_safe(32);
    let pkce_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(pkce_verifier.as_bytes()));

    let now = Utc::now();
    let claims = CsrfClaims {
        iat: now.timestamp(),
        exp: (now + Duration::minutes(10)).timestamp(),
        state: csrf_state.clone(),
        nonce: nonce.clone(),
        pkce_verifier,
    };
    let cookie_value = sign_claims(jwt_secret, &claims).context("sign OIDC CSRF cookie")?;

    let params = vec![
        ("response_type", "code"),
        ("client_id", oidc.client_id.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("scope", scope.as_str()),
        ("state", csrf_state.as_str()),
        ("nonce", nonce.as_str()),
        ("code_challenge", pkce_challenge.as_str()),
        ("code_challenge_method", "S256"),
    ];

    let auth_url =
        Url::parse_with_params(auth_endpoint, &params).context("build authorization URL")?;

    Ok(OidcAuthRequest {
        auth_url,
        cookie_value,
    })
}

pub async fn oidc_login_verify(
    state: &ServerState,
    authorization_code: String,
    state_query: String,
    csrf_cookie: String,
) -> Result<(MUser, VerifiedFactForSessionOrCredentialCreation)> {
    let oidc = state
        .config
        .oidc
        .clone()
        .context("OIDC is not enabled or not fully configured")?;

    let csrf: CsrfClaims = verify_claims(&state.jwt_secret, &csrf_cookie)
        .context("invalid or expired OIDC CSRF cookie")?;

    if csrf
        .state
        .as_bytes()
        .ct_eq(state_query.as_bytes())
        .unwrap_u8()
        == 0
    {
        bail!("OIDC state mismatch");
    }

    let expected_nonce = csrf.nonce;
    let pkce_verifier = csrf.pkce_verifier;

    let metadata = get_oidc_metadata(
        &state.admin_configured_endpoint_http_client,
        &oidc.discovery_url,
    )
    .await?;

    let issuer = metadata["issuer"]
        .as_str()
        .context("no issuer in OIDC metadata")?
        .to_string();
    let token_endpoint = metadata["token_endpoint"]
        .as_str()
        .context("no token_endpoint in OIDC metadata")?;
    let jwks_uri = metadata["jwks_uri"]
        .as_str()
        .context("no jwks_uri in OIDC metadata")?;

    let http_client = &state.admin_configured_endpoint_http_client;

    let redirect_uri = format!(
        "{}/api/v1/auth/oidc/callback",
        state.config.server.serve_url
    );
    let client_secret = load_secret(&oidc.client_secret_file).context("read OIDC client secret")?;

    let token_response = http_client
        .post(token_endpoint)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", authorization_code.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("client_id", oidc.client_id.as_str()),
            ("client_secret", client_secret.expose()),
            ("code_verifier", pkce_verifier.as_str()),
        ])
        .send()
        .await
        .context("send token exchange request")?;

    if !token_response.status().is_success() {
        bail!(
            "Token exchange failed with status {}",
            token_response.status()
        );
    }

    let token_data: serde_json::Value = token_response
        .json::<serde_json::Value>()
        .await
        .context("parse token response")?;

    let id_token = token_data["id_token"]
        .as_str()
        .context("no id_token in token response")?;

    let algorithms = allowed_id_token_signing_algorithms_from_discovery(&metadata);
    let claims = verify_id_token(
        &state.admin_configured_endpoint_http_client,
        id_token,
        jwks_uri,
        &algorithms,
        &issuer,
        &oidc.client_id,
    )
    .await?;

    match claims.nonce.as_deref() {
        Some(n) if n.as_bytes().ct_eq(expected_nonce.as_bytes()).unwrap_u8() == 1 => {}
        _ => bail!("OIDC nonce mismatch"),
    }

    let identity = external_identity(claims);
    let identity_link = VerifiedFactForSessionOrCredentialCreation::ExternalLoginLink {
        issuer: identity.issuer.clone(),
        subject: identity.subject.clone(),
    };
    let user = sign_in_external(
        &state.web_db,
        identity,
        PasswordLogin::of(&state.login_methods()),
    )
    .await?;
    Ok((user, identity_link))
}

async fn verify_id_token(
    http: &reqwest::Client,
    id_token: &str,
    jwks_uri: &str,
    algorithms: &[Algorithm],
    expected_iss: &str,
    expected_aud: &str,
) -> Result<IdTokenClaims> {
    let header = decode_header(id_token).context("decode id_token header")?;
    if !algorithms.contains(&header.alg) {
        bail!("id_token algorithm {:?} not allowed", header.alg);
    }
    let kid = header.kid.clone().context("id_token header has no kid")?;

    let jwks = fetch_jwks(http, jwks_uri).await?;
    let jwk = jwks.find(&kid).context("no JWK matches id_token kid")?;

    let decoding_key = DecodingKey::from_jwk(jwk).context("construct decoding key from JWK")?;

    let mut validation = Validation::new(header.alg);
    validation.algorithms = algorithms.to_vec();
    validation.set_issuer(&[expected_iss]);
    validation.set_audience(&[expected_aud]);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);

    let data = decode::<IdTokenClaims>(id_token, &decoding_key, &validation)
        .context("id_token signature or claims invalid")?;

    Ok(data.claims)
}

fn external_identity(claims: IdTokenClaims) -> ExternalIdentity {
    let email = claims.email.clone().filter(|_| claims.is_email_verified());
    let username = claims
        .preferred_username
        .unwrap_or_else(|| claims.sub.clone());
    ExternalIdentity {
        issuer: claims.iss,
        subject: claims.sub,
        username,
        email,
        name: claims.name,
        groups: Some(claims.groups),
        refresh_profile: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn claims(email_verified: serde_json::Value) -> IdTokenClaims {
        serde_json::from_value(json!({
            "iss": "https://provider.example.com",
            "sub": "42",
            "email": "alice@example.com",
            "email_verified": email_verified,
        }))
        .expect("claims parse")
    }

    #[test]
    fn only_a_verified_email_reaches_the_login_match() {
        for (verified, expected) in [
            (json!(true), Some("alice@example.com")),
            (json!("true"), Some("alice@example.com")),
            (json!(false), None),
            (serde_json::Value::Null, None),
        ] {
            let identity = external_identity(claims(verified.clone()));
            assert_eq!(identity.email.as_deref(), expected, "{verified}");
        }
    }

    #[test]
    fn id_tokens_accept_only_advertised_asymmetric_algorithms() {
        let advertised =
            json!({"id_token_signing_alg_values_supported": ["ES256", "HS256", "none"]});

        assert_eq!(
            allowed_id_token_signing_algorithms_from_discovery(&advertised),
            vec![Algorithm::ES256]
        );
        assert_eq!(
            allowed_id_token_signing_algorithms_from_discovery(&json!({})),
            vec![Algorithm::RS256]
        );
    }
}
