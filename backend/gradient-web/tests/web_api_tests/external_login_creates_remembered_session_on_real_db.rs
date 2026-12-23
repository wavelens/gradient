/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]
#![allow(clippy::disallowed_methods, reason = "test harness server")]

use std::sync::Arc;

use axum::http::{HeaderValue, StatusCode, header};
use axum_test::TestResponse;
use gradient_core::{AuthorizeRequest, CodeExchange, ExternalIdentity, LoginProvider};
use gradient_entity::{session, user};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_test_support::fakes::oidc_provider::{
    FAKE_ID_TOKEN_SUBJECT, OIDC_CALLBACK_PATH_WITH_QUERY, enable_fake_oidc,
    signed_oidc_csrf_cookie_header, signed_oidc_csrf_cookie_header_for_nonce,
    start_fake_openid_connect_server,
};
use gradient_test_support::state::{TEST_JWT_SECRET, TestState};
use jsonwebtoken::{EncodingKey, Header, encode};
use serde_json::json;
use url::Url;

const PROVIDER_ISSUER: &str = "https://provider.example.com";

#[derive(Debug)]
struct FixedExternalIdentityLoginProvider;

#[async_trait::async_trait]
impl LoginProvider for FixedExternalIdentityLoginProvider {
    fn id(&self) -> &str {
        "example"
    }
    fn label(&self) -> &str {
        "Example"
    }
    fn issuer(&self) -> &str {
        PROVIDER_ISSUER
    }
    fn replaces_password_login(&self) -> bool {
        false
    }
    fn authorize_url(&self, _: AuthorizeRequest<'_>) -> anyhow::Result<Url> {
        unimplemented!()
    }
    async fn identity(
        &self,
        _: &reqwest::Client,
        _: CodeExchange<'_>,
    ) -> anyhow::Result<ExternalIdentity> {
        Ok(ExternalIdentity {
            issuer: PROVIDER_ISSUER.into(),
            subject: FAKE_ID_TOKEN_SUBJECT.into(),
            username: "testuser".into(),
            email: gradient_core::VerifiedEmail::from_verified("test@example.com".into(), true),
            name: None,
            groups: None,
            overwritten_fields: Default::default(),
        })
    }
}

fn login_csrf_cookie() -> HeaderValue {
    let now = chrono::Utc::now().timestamp();
    let jwt = encode(
        &Header::default(),
        &json!({
            "exp": now + 600,
            "iat": now,
            "provider": "example",
            "state": "s",
            "pkce_verifier": "v",
            "purpose": { "kind": "login" },
        }),
        &EncodingKey::from_secret(TEST_JWT_SECRET.as_bytes()).unwrap(),
    )
    .unwrap();
    HeaderValue::from_str(&format!("login_csrf={jwt}")).unwrap()
}

async fn insert_account_linked_to(test_db: &TestDatabase, issuer: &str) {
    let db = test_db.connection();
    let account = gradient_db::rows::insert::<user::Entity, _>(&db, rows::user())
        .await
        .unwrap();
    gradient_db::user_identities::insert(&db, account.id, issuer, FAKE_ID_TOKEN_SUBJECT)
        .await
        .unwrap();
}

async fn assert_one_session_with_persistent_cookie(
    test_db: &TestDatabase,
    response: &TestResponse,
    max_age_in_seconds: u32,
) -> session::Model {
    response.assert_status(StatusCode::FOUND);
    let session_cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|cookie| cookie.to_str().unwrap().to_owned())
        .find(|cookie| cookie.starts_with("jwt_token="))
        .expect("sign-in set no session cookie");
    assert!(session_cookie.ends_with(&format!("; Max-Age={max_age_in_seconds}")));
    let mut sessions = test_db.rows::<session::Entity>().await;
    assert_eq!(sessions.len(), 1);
    sessions.remove(0)
}

fn assert_ends_one_day_after_sign_in(session: &session::Model) {
    assert!(!session.remember_me);
    assert!(session.is_expiry_fixed);
    assert_eq!(
        session.expires_at - session.created_at,
        chrono::TimeDelta::days(1)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn oidc_sign_in_lasts_one_day_without_scim() {
    let base = start_fake_openid_connect_server().await;
    let test_db = TestDatabase::create().await;
    insert_account_linked_to(&test_db, &base).await;
    let server = TestState::new()
        .web_db(test_db.connection())
        .cli(|cli| enable_fake_oidc(cli, base))
        .server();

    let response = server
        .get(OIDC_CALLBACK_PATH_WITH_QUERY)
        .add_header(header::COOKIE, signed_oidc_csrf_cookie_header())
        .await;

    let session = assert_one_session_with_persistent_cookie(&test_db, &response, 86_400).await;
    assert_ends_one_day_after_sign_in(&session);
    test_db.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mismatched_state_or_nonce_creates_no_session() {
    let base = start_fake_openid_connect_server().await;
    let test_db = TestDatabase::create().await;
    insert_account_linked_to(&test_db, &base).await;
    let server = TestState::new()
        .web_db(test_db.connection())
        .cli(|cli| enable_fake_oidc(cli, base))
        .server();

    for (path, cookie) in [
        (
            "/api/v1/auth/oidc/callback?code=abc&state=other-state",
            signed_oidc_csrf_cookie_header(),
        ),
        (
            OIDC_CALLBACK_PATH_WITH_QUERY,
            signed_oidc_csrf_cookie_header_for_nonce("other-nonce"),
        ),
    ] {
        let response = server.get(path).add_header(header::COOKIE, cookie).await;
        let sets_session_cookie = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .any(|cookie| cookie.to_str().unwrap().starts_with("jwt_token="));
        assert!(!sets_session_cookie, "{path}");
        assert!(test_db.rows::<session::Entity>().await.is_empty(), "{path}");
    }
    test_db.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn oidc_sign_in_is_remembered_with_scim() {
    let base = start_fake_openid_connect_server().await;
    let test_db = TestDatabase::create().await;
    insert_account_linked_to(&test_db, &base).await;
    let scim_token = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(scim_token.path(), "scim-test-token").unwrap();
    let server = TestState::new()
        .web_db(test_db.connection())
        .cli(|cli| {
            enable_fake_oidc(cli, base);
            cli.scim.enable = true;
            cli.scim.token_file = Some(scim_token.path().to_string_lossy().into_owned());
        })
        .server();

    let response = server
        .get(OIDC_CALLBACK_PATH_WITH_QUERY)
        .add_header(header::COOKIE, signed_oidc_csrf_cookie_header())
        .await;

    let session = assert_one_session_with_persistent_cookie(&test_db, &response, 2_592_000).await;
    assert!(session.remember_me);
    assert!(!session.is_expiry_fixed);
    test_db.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn provider_sign_in_lasts_one_day_without_scim() {
    let test_db = TestDatabase::create().await;
    insert_account_linked_to(&test_db, PROVIDER_ISSUER).await;
    let server = TestState::new()
        .web_db(test_db.connection())
        .login_provider(Arc::new(FixedExternalIdentityLoginProvider))
        .server();

    let response = server
        .get("/api/v1/auth/providers/example/callback?code=abc&state=s")
        .add_header(header::COOKIE, login_csrf_cookie())
        .await;

    let session = assert_one_session_with_persistent_cookie(&test_db, &response, 86_400).await;
    assert_ends_one_day_after_sign_in(&session);
    test_db.finish().await;
}
