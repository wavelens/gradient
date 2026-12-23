/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::state::TEST_JWT_SECRET;
use axum::extract::State;
use axum::http::HeaderValue;
use axum::routing::{get, post};
use axum::{Json, Router};
use gradient_types::Cli;
use gradient_types::cli::OidcArgs;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use uuid::Uuid;

pub const FAKE_ID_TOKEN_SUBJECT: &str = "42";
pub const OIDC_CALLBACK_PATH_WITH_QUERY: &str =
    "/api/v1/auth/oidc/callback?code=abc&state=test-state";

const CLIENT_ID: &str = "test-client";
const NONCE: &str = "test-nonce";
const ED25519_PRIVATE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----
MC4CAQAwBQYDK2VwBCIEIPLZC3Vj7rLv/HiDPacoLLTGMvDER9WhbA5mY11Xz1yU
-----END PRIVATE KEY-----
";
const ED25519_PUBLIC_KEY_BASE64URL: &str = "b5NvI6C0jOd_5yHnQ1NFNG7nGhehEpZZ2-iJ33SWkOM";

async fn discovery(State(base): State<String>) -> Json<Value> {
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "jwks_uri": format!("{base}/jwks"),
        "id_token_signing_alg_values_supported": ["RS256", "RS384", "PS256", "ES256", "EdDSA"],
    }))
}

pub fn sign_jwt_with_header(header: &Header, claims: &Value) -> String {
    encode(
        header,
        claims,
        &EncodingKey::from_ed_pem(ED25519_PRIVATE_KEY_PEM.as_bytes()).unwrap(),
    )
    .unwrap()
}

pub fn sign_id_token(header: &Header, issuer: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    sign_jwt_with_header(
        header,
        &json!({
            "iss": issuer,
            "sub": FAKE_ID_TOKEN_SUBJECT,
            "aud": CLIENT_ID,
            "iat": now,
            "exp": now + 600,
            "nonce": NONCE,
            "preferred_username": "testuser",
        }),
    )
}

pub fn public_key_jwk() -> Value {
    json!({
        "kty": "OKP",
        "crv": "Ed25519",
        "x": ED25519_PUBLIC_KEY_BASE64URL,
        "kid": "test-key",
        "alg": "EdDSA",
        "use": "sig",
    })
}

async fn token(State(base): State<String>) -> Json<Value> {
    let mut header = Header::new(Algorithm::EdDSA);
    header.kid = Some("test-key".into());
    let id_token = sign_id_token(&header, &base);
    Json(json!({ "access_token": "access", "token_type": "Bearer", "id_token": id_token }))
}

async fn jwks() -> Json<Value> {
    Json(json!({ "keys": [public_key_jwk()] }))
}

#[expect(clippy::disallowed_methods, reason = "test harness server")]
pub async fn start_fake_openid_connect_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/token", post(token))
        .route("/jwks", get(jwks))
        .with_state(base.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

pub fn enable_fake_oidc(cli: &mut Cli, base: String) {
    let client_secret =
        std::env::temp_dir().join(format!("gradient-oidc-secret-{}", Uuid::now_v7()));
    std::fs::write(&client_secret, "test-client-secret").unwrap();
    cli.oidc = OidcArgs {
        enable: true,
        required: false,
        client_id: Some(CLIENT_ID.into()),
        client_secret_file: Some(client_secret.to_string_lossy().into_owned()),
        discovery_url: Some(base),
        ..Default::default()
    };
}

pub fn signed_oidc_csrf_cookie_header() -> HeaderValue {
    signed_oidc_csrf_cookie_header_for_nonce(NONCE)
}

pub fn signed_oidc_csrf_cookie_header_for_nonce(nonce: &str) -> HeaderValue {
    let now = chrono::Utc::now().timestamp();
    let jwt = encode(
        &Header::default(),
        &json!({
            "exp": now + 600,
            "iat": now,
            "state": "test-state",
            "nonce": nonce,
            "pkce_verifier": "verifier",
        }),
        &EncodingKey::from_secret(TEST_JWT_SECRET.as_bytes()).unwrap(),
    )
    .unwrap();
    HeaderValue::from_str(&format!("oidc_csrf={jwt}")).unwrap()
}
