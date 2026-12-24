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
use gradient_core::ServerState;
use gradient_core::{ExternalIdentity, OverwrittenAccountFields, VerifiedEmail};
use gradient_db::users::VerifiedFactForSessionOrCredentialCreation;
use gradient_types::input::load_secret;
use gradient_types::*;
use jsonwebtoken::jwk::{JwkSet, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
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
    #[serde(default, deserialize_with = "deserialize_groups")]
    groups: Option<Vec<String>>,
}

fn deserialize_groups<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(
        Option::<OneOrMany>::deserialize(deserializer)?.map(|groups| match groups {
            OneOrMany::One(group) => vec![group],
            OneOrMany::Many(groups) => groups,
        }),
    )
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

fn oidc_redirect_uri(config: &RuntimeConfig) -> String {
    format!(
        "{}/api/v1/auth/oidc/callback",
        config.server.serve_url.trim_end_matches('/')
    )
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

    let redirect_uri = oidc_redirect_uri(config);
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

    let redirect_uri = oidc_redirect_uri(&state.config);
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
    let jwks = fetch_jwks(&state.admin_configured_endpoint_http_client, jwks_uri).await?;
    let claims = verify_id_token_with_jwks(id_token, &jwks, &algorithms, &issuer, &oidc.client_id)?;

    match claims.nonce.as_deref() {
        Some(n) if n.as_bytes().ct_eq(expected_nonce.as_bytes()).unwrap_u8() == 1 => {}
        _ => bail!("OIDC nonce mismatch"),
    }

    let identity = external_identity(claims);
    let identity_link = VerifiedFactForSessionOrCredentialCreation::ExternalLoginLink {
        issuer: identity.issuer.clone(),
        subject: identity.subject.clone(),
    };
    let has_groups_claim = identity.groups.is_some();
    let user = sign_in_external(
        &state.web_db,
        identity,
        PasswordLogin::of(&state.login_methods()),
    )
    .await?;
    if !has_groups_claim
        && gradient_db::teams::any_team_has_oidc_group(&state.web_db)
            .await
            .unwrap_or(false)
    {
        tracing::warn!(
            username = %user.username,
            "The ID token has no `groups` claim. This sign-in left the user's team memberships unchanged. Check `oidc.scopes` and the group settings of the identity provider."
        );
    }
    Ok((user, identity_link))
}

fn verify_id_token_with_jwks(
    id_token: &str,
    jwks: &JwkSet,
    algorithms: &[Algorithm],
    expected_iss: &str,
    expected_aud: &str,
) -> Result<IdTokenClaims> {
    let header = decode_header(id_token).context("decode id_token header")?;
    let alg = header.alg;
    if !algorithms.contains(&alg) {
        bail!("id_token algorithm {alg:?} not allowed");
    }
    let kid = header.kid.context("id_token header has no kid")?;
    let jwk = jwks
        .keys
        .iter()
        .find(|jwk| {
            jwk.common.key_id.as_deref() == Some(kid.as_str())
                && jwk.common.public_key_use != Some(PublicKeyUse::Encryption)
                && jwk.common.key_algorithm.is_none_or(|key_algorithm| {
                    Algorithm::try_from(key_algorithm).ok() == Some(alg)
                })
        })
        .context("No signing JWK for the id_token kid and algorithm.")?;

    let decoding_key = DecodingKey::from_jwk(jwk).context("construct decoding key from JWK")?;

    let mut validation = Validation::new(alg);
    validation.set_issuer(&[expected_iss]);
    validation.set_audience(&[expected_aud]);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);

    let data = decode::<IdTokenClaims>(id_token, &decoding_key, &validation)
        .context("id_token signature or claims invalid")?;

    Ok(data.claims)
}

fn external_identity(claims: IdTokenClaims) -> ExternalIdentity {
    let email_verified = claims.is_email_verified();
    let email = claims
        .email
        .and_then(|email| VerifiedEmail::from_verified(email, email_verified));
    let username = claims
        .preferred_username
        .unwrap_or_else(|| claims.sub.clone());
    ExternalIdentity {
        issuer: claims.iss,
        subject: claims.sub,
        username,
        email,
        name: claims.name,
        groups: claims.groups,
        overwritten_fields: OverwrittenAccountFields {
            email: true,
            display_name: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_test_support::fakes::oidc_provider::{
        FAKE_ID_TOKEN_SUBJECT, public_key_jwk, sign_id_token, sign_jwt_with_header,
    };
    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde_json::json;

    #[test]
    fn missing_groups_claim_differs_from_an_empty_list_and_one_string_is_accepted() {
        for (groups, expected) in [
            (None, None),
            (Some(json!(null)), None),
            (Some(json!([])), Some(vec![])),
            (Some(json!("eng")), Some(vec!["eng".to_owned()])),
            (
                Some(json!(["eng", "ops"])),
                Some(vec!["eng".to_owned(), "ops".to_owned()]),
            ),
        ] {
            let mut token = json!({ "iss": "https://provider.example.com", "sub": "42" });
            if let Some(groups) = groups {
                token["groups"] = groups;
            }
            let claims: IdTokenClaims = serde_json::from_value(token).unwrap();
            assert_eq!(external_identity(claims).groups, expected);
        }
    }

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
            assert_eq!(
                identity.email.as_ref().map(VerifiedEmail::as_str),
                expected,
                "{verified}"
            );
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

    const ISSUER: &str = "https://provider.example.com";

    fn advertised_by_keycloak() -> Vec<Algorithm> {
        allowed_id_token_signing_algorithms_from_discovery(&json!({
            "id_token_signing_alg_values_supported": [
                "PS384", "RS384", "EdDSA", "ES384", "HS256", "HS512", "ES256",
                "RS256", "HS384", "ES512", "PS256", "PS512", "RS512"
            ]
        }))
    }

    fn keycloak_encryption_jwk() -> serde_json::Value {
        json!({
            "kty": "RSA",
            "kid": "keycloak-encryption-key",
            "use": "enc",
            "alg": "RSA-OAEP",
            "n": "sXchDaQebHnPiGvyDOAT4saGEUetSyo9MKLOoWFsueri23bOdgWp4Dy1WlUzewbgBHod5pcM9H95GQRV3JDXboIRROSBigeC5yjU1hGzHHyXss8UDprecbAYxknTcQkhslANGRUZmdTOQ5qTRsLAt6BTYuyvVRdhS8exSZEy_c4gs_7svlJJQ4H9_NxsiIoLwAEk7-Q3UXERGYw_75IDrGA84-lA_-Ct4eTlXHBIY2EaV7t7LjJaynVJCpkv4LKjTTAumiGUIuQhrNhZLuF_RJLqHpM2kgWFLU7-VTdL1VbC2tejvcI2BlMkEpk1BzBZI0KQB0GaDWFLN-aEAw3vRw",
            "e": "AQAB",
        })
    }

    fn eddsa_header() -> Header {
        Header {
            kid: Some("test-key".into()),
            ..Header::new(Algorithm::EdDSA)
        }
    }

    fn verify(
        id_token: &str,
        keys: Vec<serde_json::Value>,
        algorithms: &[Algorithm],
    ) -> Result<String> {
        let jwks: JwkSet = serde_json::from_value(json!({ "keys": keys })).expect("jwks parse");
        verify_id_token_with_jwks(id_token, &jwks, algorithms, ISSUER, "test-client")
            .map(|claims| claims.sub)
    }

    fn assert_rejected(verified: Result<String>, reason: &str) {
        let error = format!("{:#}", verified.expect_err("rejected"));
        assert!(error.contains(reason), "{error}");
    }

    #[test]
    fn an_eddsa_id_token_verifies_next_to_keycloak_algorithms_and_encryption_key() {
        let id_token = sign_id_token(&eddsa_header(), ISSUER);
        let keys = vec![keycloak_encryption_jwk(), public_key_jwk()];

        assert_eq!(
            verify(&id_token, keys, &advertised_by_keycloak()).expect("verifies"),
            FAKE_ID_TOKEN_SUBJECT
        );
    }

    #[test]
    fn an_id_token_with_an_algorithm_the_provider_does_not_advertise_is_rejected() {
        let id_token = sign_id_token(&eddsa_header(), ISSUER);

        assert_rejected(
            verify(&id_token, vec![public_key_jwk()], &[Algorithm::RS256]),
            "not allowed",
        );
    }

    #[test]
    fn an_hmac_id_token_keyed_with_the_public_key_bytes_is_rejected() {
        let header = Header {
            kid: Some("test-key".into()),
            ..Header::new(Algorithm::HS256)
        };
        let public_key_bytes = URL_SAFE_NO_PAD
            .decode(public_key_jwk()["x"].as_str().expect("x"))
            .expect("base64url");
        let id_token = encode(
            &header,
            &json!({"iss": ISSUER, "sub": "42", "aud": "test-client", "exp": Utc::now().timestamp() + 600}),
            &EncodingKey::from_secret(&public_key_bytes).expect("hmac key"),
        )
        .expect("encode");
        let mut jwk_without_alg = public_key_jwk();
        jwk_without_alg
            .as_object_mut()
            .expect("object")
            .remove("alg");

        assert_rejected(
            verify(
                &id_token,
                vec![jwk_without_alg],
                &[Algorithm::HS256, Algorithm::EdDSA],
            ),
            "InvalidKeyFormat",
        );
    }

    #[test]
    fn an_id_token_without_an_audience_or_issuer_is_rejected() {
        for missing_claim in ["aud", "iss"] {
            let mut claims = json!({
                "iss": ISSUER,
                "sub": "42",
                "aud": "test-client",
                "exp": Utc::now().timestamp() + 600,
            });
            claims
                .as_object_mut()
                .expect("object")
                .remove(missing_claim);
            let id_token = sign_jwt_with_header(&eddsa_header(), &claims);

            assert_rejected(
                verify(&id_token, vec![public_key_jwk()], &[Algorithm::EdDSA]),
                "id_token signature or claims invalid",
            );
        }
    }

    #[test]
    fn id_token_with_wrong_audience_issuer_expiry_or_payload_is_rejected() {
        let claims = json!({
            "iss": ISSUER,
            "sub": "42",
            "aud": "test-client",
            "exp": Utc::now().timestamp() + 600,
        });
        let sign_with = |claim: &str, value: serde_json::Value| {
            let mut changed = claims.clone();
            changed[claim] = value;
            sign_jwt_with_header(&eddsa_header(), &changed)
        };
        let good_token = sign_jwt_with_header(&eddsa_header(), &claims);
        let other_payload_token = sign_with("sub", json!("43"));
        let (_, old_signature) = good_token.rsplit_once('.').expect("signature");
        let (header_and_payload, _) = other_payload_token.rsplit_once('.').expect("signature");

        let keys = || vec![public_key_jwk()];
        assert_eq!(
            verify(&good_token, keys(), &[Algorithm::EdDSA]).expect("verifies"),
            "42"
        );
        for (id_token, reason) in [
            (sign_with("aud", json!("other-client")), "InvalidAudience"),
            (
                sign_with("iss", json!("https://other.example.com")),
                "InvalidIssuer",
            ),
            (
                sign_with("exp", json!(Utc::now().timestamp() - 600)),
                "ExpiredSignature",
            ),
            (
                format!("{header_and_payload}.{old_signature}"),
                "InvalidSignature",
            ),
        ] {
            assert_rejected(verify(&id_token, keys(), &[Algorithm::EdDSA]), reason);
        }
    }

    #[test]
    fn a_jwk_for_encryption_or_another_algorithm_is_not_used() {
        let id_token = sign_id_token(&eddsa_header(), ISSUER);
        let mut encryption_key = public_key_jwk();
        encryption_key["use"] = json!("enc");
        let mut es256_key = public_key_jwk();
        es256_key["alg"] = json!("ES256");

        for key in [encryption_key, es256_key] {
            assert_rejected(
                verify(&id_token, vec![key], &advertised_by_keycloak()),
                "No signing JWK",
            );
        }
    }
}
