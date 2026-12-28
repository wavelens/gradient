/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use axum_test::{TestResponse, TestServer};
use gradient_entity::ids::UserId;
use gradient_entity::{project_user, session, user};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows::{
    self, admin_role, live_session, project, project_member, user as alice,
};
use gradient_test_support::fakes::email::{InMemoryEmailSender, SentEmail};
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::{EmailConfig, SessionId};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const PASSWORD: &str = "A-long-enough-passw0rd!";
const NEW_PASSWORD: &str = "An0ther-long-passw0rd!";

struct Setup {
    db: TestDatabase,
    server: TestServer,
    mails: Arc<InMemoryEmailSender>,
    session: SessionId,
    other_session: SessionId,
}

fn email_config(require_verification: bool) -> EmailConfig {
    EmailConfig {
        smtp_host: "localhost".into(),
        smtp_port: 25,
        smtp_username: String::new(),
        smtp_password_file: String::new(),
        from_address: "gradient@example.com".into(),
        from_name: "Gradient".into(),
        enable_tls: false,
        require_verification,
        unregistered_recipient_domains: Vec::new(),
    }
}

async fn setup(require_verification: bool, account: user::Model) -> Setup {
    let db = TestDatabase::create().await;
    let conn = db.connection();
    let (session, other_session) = (SessionId::now_v7(), SessionId::now_v7());
    gradient_db::rows::insert::<user::Entity, _>(&conn, account)
        .await
        .expect("insert account");
    for id in [session, other_session] {
        gradient_db::rows::insert::<session::Entity, _>(&conn, live_session(id))
            .await
            .expect("insert session");
    }
    let mails = Arc::new(InMemoryEmailSender::new());
    let server = TestState::new()
        .web_db(conn)
        .email(mails.clone())
        .config(move |config| {
            config.email = Some(email_config(require_verification));
            config.server.frontend_url = "https://web.example".into();
        })
        .server();
    Setup {
        db,
        server,
        mails,
        session,
        other_session,
    }
}

fn account_with_password() -> user::Model {
    user::Model {
        password: Some(password_hash()),
        ..alice()
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "one direct check of the stored hash in a test"
)]
fn password_hash() -> String {
    password_auth::generate_hash(PASSWORD)
}

impl Setup {
    async fn patch_settings(&self, body: Value) -> TestResponse {
        self.server
            .patch("/api/v1/user/settings")
            .add_header("authorization", bearer(self.session))
            .json(&body)
            .await
    }

    async fn change_password(&self, current: &str) -> TestResponse {
        self.server
            .put("/api/v1/user/password")
            .add_header("authorization", bearer(self.session))
            .json(&json!({ "current_password": current, "new_password": NEW_PASSWORD }))
            .await
    }

    async fn sign_in(&self, password: &str) -> StatusCode {
        self.server
            .post("/api/v1/auth/basic/login")
            .json(&json!({ "loginname": alice().username, "password": password }))
            .await
            .status_code()
    }

    async fn request_reset(&self, loginname: &str, new_emails: usize) -> Value {
        let expected_emails = self.mails.sent().len() + new_emails;
        let res = self
            .server
            .post("/api/v1/auth/password-reset/request")
            .json(&json!({ "loginname": loginname }))
            .await;
        res.assert_status_ok();
        self.wait_for_emails(expected_emails).await;
        res.json()
    }

    async fn wait_for_emails(&self, expected: usize) {
        tokio::time::sleep(Duration::from_millis(300)).await;
        tokio::time::timeout(Duration::from_secs(60), async {
            while self.mails.sent().len() < expected {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("The expected emails did not arrive within 60 seconds.");
    }

    async fn reset(&self, token: &str) -> StatusCode {
        self.server
            .post("/api/v1/auth/password-reset")
            .json(&json!({ "token": token, "new_password": NEW_PASSWORD }))
            .await
            .status_code()
    }

    async fn request_email_change(&self) {
        let change = json!({ "email": "new@example.com", "current_password": PASSWORD });
        self.patch_settings(change).await.assert_status_ok();
        assert!(self.account().await.pending_email.is_some());
    }

    async fn account(&self) -> user::Model {
        self.db
            .find::<user::Entity>(alice().id)
            .await
            .expect("the account exists")
    }

    async fn sessions(&self) -> Vec<SessionId> {
        self.db
            .rows::<session::Entity>()
            .await
            .into_iter()
            .map(|session| session.id)
            .collect()
    }

    fn reset_tokens(&self) -> Vec<String> {
        self.mails
            .sent()
            .into_iter()
            .filter_map(|mail| match mail {
                SentEmail::PasswordReset { reset_url, .. } => Some(
                    reset_url
                        .strip_prefix("https://web.example/account/reset-password?token=")
                        .expect("the link opens the web interface")
                        .to_owned(),
                ),
                _ => None,
            })
            .collect()
    }

    fn notices_to(&self, address: &str) -> usize {
        self.mails
            .sent()
            .iter()
            .filter(|mail| matches!(mail, SentEmail::ActionMail { to, .. } if to == &[address.to_owned()]))
            .count()
    }

    async fn finish(self) {
        drop(self.server);
        self.db.finish().await;
    }
}

#[tokio::test]
async fn a_password_change_needs_the_current_password_and_ends_other_sessions() {
    let setup = setup(false, account_with_password()).await;

    assert_eq!(
        setup.change_password("wrong-passw0rd").await.status_code(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(setup.sessions().await.len(), 2);

    setup.change_password(PASSWORD).await.assert_status_ok();
    assert_eq!(setup.sessions().await, [setup.session]);
    assert_eq!(setup.notices_to(&alice().email), 1);
    assert_eq!(setup.sign_in(PASSWORD).await, StatusCode::UNAUTHORIZED);
    assert_eq!(setup.sign_in(NEW_PASSWORD).await, StatusCode::OK);
    setup.finish().await;
}

#[tokio::test]
async fn a_password_change_is_refused_for_declared_accounts_and_accounts_without_password() {
    for account in [
        user::Model {
            managed: true,
            ..account_with_password()
        },
        user::Model {
            password: None,
            ..alice()
        },
    ] {
        let setup = setup(false, account).await;
        assert_eq!(
            setup.change_password(PASSWORD).await.status_code(),
            StatusCode::FORBIDDEN
        );
        setup.finish().await;
    }
}

#[tokio::test]
async fn a_mailed_reset_token_sets_a_new_password_once_and_ends_all_sessions() {
    let setup = setup(true, account_with_password()).await;

    setup.request_reset(&alice().email, 1).await;
    setup.request_reset(&alice().username, 0).await;
    let tokens = setup.reset_tokens();
    let [token] = tokens.as_slice() else {
        panic!("one email per five minutes: {tokens:?}");
    };
    let stored = setup.account().await.password_reset_token_hash;
    assert!(stored.is_some_and(|hash| hash != *token));

    assert_eq!(setup.reset(token).await, StatusCode::OK);
    assert!(setup.sessions().await.is_empty());
    assert_eq!(setup.sign_in(NEW_PASSWORD).await, StatusCode::OK);
    assert_eq!(setup.reset(token).await, StatusCode::BAD_REQUEST);
    setup.finish().await;
}

#[tokio::test]
async fn password_change_and_reset_cancel_an_unconfirmed_email_change() {
    for reset in [false, true] {
        let setup = setup(true, account_with_password()).await;
        setup.request_email_change().await;
        if reset {
            setup.request_reset(&alice().username, 1).await;
            assert_eq!(setup.reset(&setup.reset_tokens()[0]).await, StatusCode::OK);
        } else {
            setup.change_password(PASSWORD).await.assert_status_ok();
        }

        let account = setup.account().await;
        assert_eq!(account.pending_email, None);
        assert_eq!(account.email_verification_token, None);
        assert_eq!(account.email, alice().email);
        assert!(account.email_verified);
        setup.finish().await;
    }
}

#[tokio::test]
async fn password_reset_cookie_marks_browser_as_prior_sign_in() {
    let setup = setup(false, account_with_password()).await;
    setup.request_reset(&alice().username, 1).await;
    let answer = setup
        .server
        .post("/api/v1/auth/password-reset")
        .json(&json!({ "token": setup.reset_tokens()[0], "new_password": NEW_PASSWORD }))
        .await;
    answer.assert_status_ok();
    let cookie = answer.cookie("password_sign_in_browser");

    gradient_db::rows::insert::<session::Entity, _>(
        &setup.db.connection(),
        live_session(setup.session),
    )
    .await
    .expect("insert session");
    for _ in 0..5 {
        let refused = setup.change_password(PASSWORD).await;
        refused.assert_status_forbidden();
    }
    assert_eq!(
        setup.sign_in(NEW_PASSWORD).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    setup
        .server
        .post("/api/v1/auth/basic/login")
        .add_cookie(cookie)
        .json(&json!({ "loginname": alice().username, "password": NEW_PASSWORD }))
        .await
        .assert_status_ok();
    setup.finish().await;
}

#[tokio::test]
async fn an_expired_reset_token_is_refused() {
    let setup = setup(false, account_with_password()).await;
    let answer = setup.request_reset(&alice().username, 1).await;
    assert_eq!(setup.request_reset("nobody", 0).await, answer);
    setup
        .db
        .execute(
            "UPDATE \"user\" SET password_reset_token_expires_at = now() - interval '1 minute'",
        )
        .await;

    assert_eq!(
        setup.reset(&setup.reset_tokens()[0]).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(setup.reset("wrong").await, StatusCode::BAD_REQUEST);
    assert_eq!(setup.sign_in(PASSWORD).await, StatusCode::OK);
    setup.finish().await;
}

#[tokio::test]
async fn accounts_that_cannot_use_a_reset_get_no_mail() {
    for account in [
        user::Model {
            managed: true,
            ..account_with_password()
        },
        user::Model {
            active: false,
            ..account_with_password()
        },
        user::Model {
            email_verified: false,
            ..account_with_password()
        },
        user::Model {
            password: None,
            ..alice()
        },
    ] {
        let setup = setup(true, account).await;
        setup.request_reset(&alice().username, 0).await;
        assert!(setup.mails.sent().is_empty());
        setup.finish().await;
    }
}

#[tokio::test]
async fn a_new_email_needs_the_password_and_replaces_the_old_one_after_verification() {
    let setup = setup(true, account_with_password()).await;

    let without_password = setup.patch_settings(json!({ "email": "new@example.com" }));
    assert_eq!(without_password.await.status_code(), StatusCode::FORBIDDEN);

    let change = json!({ "email": "new@example.com", "current_password": PASSWORD });
    setup.patch_settings(change).await.assert_status_ok();
    let account = setup.account().await;
    assert_eq!(account.email, alice().email);
    assert!(account.email_verified);
    assert_eq!(account.pending_email.as_deref(), Some("new@example.com"));
    assert_eq!(setup.notices_to(&alice().email), 1);

    let token = account.email_verification_token.unwrap();
    let verified = setup
        .server
        .get("/api/v1/auth/verify-email")
        .add_query_param("token", &token)
        .await;
    verified.assert_status_ok();
    let account = setup.account().await;
    assert_eq!(account.email, "new@example.com");
    assert_eq!(account.pending_email, None);
    assert!(account.email_verified);
    setup.finish().await;
}

#[tokio::test]
async fn sending_the_current_address_cancels_an_unconfirmed_change() {
    let setup = setup(true, account_with_password()).await;
    let change = json!({ "email": "new@example.com", "current_password": PASSWORD });
    setup.patch_settings(change).await.assert_status_ok();

    let cancel = json!({ "email": alice().email });
    setup.patch_settings(cancel).await.assert_status_ok();

    let account = setup.account().await;
    assert_eq!(account.pending_email, None);
    assert_eq!(account.email_verification_token, None);
    assert_eq!(account.email, alice().email);
    setup.finish().await;
}

#[tokio::test]
async fn a_new_verification_email_is_answered_alike_for_every_username() {
    let account = alice();
    for (verified, name, expected_mails) in [
        (false, account.username.as_str(), 1),
        (false, account.email.as_str(), 1),
        (true, account.username.as_str(), 0),
        (false, "nobody", 0),
    ] {
        let s = setup(
            true,
            user::Model {
                email_verified: verified,
                ..alice()
            },
        )
        .await;
        let res = s
            .server
            .post("/api/v1/auth/resend-verification")
            .json(&json!({ "username": name }))
            .await;
        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["message"],
            "If the account is still pending verification, a new verification email can arrive shortly."
        );
        s.wait_for_emails(expected_mails).await;
        assert_eq!(s.mails.sent().len(), expected_mails, "{name} {verified}");
        s.finish().await;
    }
}

#[tokio::test]
async fn a_member_can_leave_but_the_last_admin_cannot() {
    let setup = setup(false, account_with_password()).await;
    let conn = setup.db.connection();
    let second_admin = user::Model {
        id: UserId::now_v7(),
        username: "second-admin".into(),
        email: "second-admin@example.com".into(),
        ..alice()
    };
    gradient_db::rows::insert::<user::Entity, _>(&conn, second_admin.clone())
        .await
        .unwrap();
    gradient_db::rows::insert::<gradient_entity::role::Entity, _>(&conn, admin_role())
        .await
        .unwrap();
    gradient_db::rows::insert::<gradient_entity::project::Entity, _>(&conn, project())
        .await
        .unwrap();
    gradient_db::rows::insert::<project_user::Entity, _>(&conn, project_member(admin_role().id))
        .await
        .unwrap();
    let leave = || async {
        setup
            .server
            .delete(&format!("/api/v1/projects/{}/users/me", project().name))
            .add_header("authorization", bearer(setup.other_session))
            .await
            .status_code()
    };

    assert_eq!(leave().await, StatusCode::CONFLICT);

    gradient_db::rows::insert::<project_user::Entity, _>(
        &conn,
        project_user::Model {
            id: gradient_types::ProjectUserId::now_v7(),
            user: second_admin.id,
            ..rows::project_member(admin_role().id)
        },
    )
    .await
    .unwrap();
    assert_eq!(leave().await, StatusCode::OK);
    let members = setup.db.rows::<project_user::Entity>().await;
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].user, second_admin.id);
    setup.finish().await;
}
