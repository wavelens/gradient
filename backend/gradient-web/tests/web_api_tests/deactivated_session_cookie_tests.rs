/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use axum_test::TestServer;
use gradient_db::rows::insert;
use gradient_entity::{session, user};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows::{self, live_session};
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer_for_user;
use gradient_types::{SessionId, UserId};
use sea_orm::ActiveValue::Set;
use sea_orm::{ActiveModelTrait, IntoActiveModel};

const REQUIRED_SIGN_IN: &str = "/api/v1/user/settings";
const OPTIONAL_SIGN_IN: &str = "/api/v1/user";

async fn signed_in_person(database: &TestDatabase) -> (user::Model, String, TestServer) {
    let db = database.connection();
    let person = user::Model {
        id: UserId::now_v7(),
        ..rows::user()
    };
    insert::<user::Entity, _>(&db, person.clone())
        .await
        .expect("user");
    let session = session::Model {
        user_id: person.id,
        ..live_session(SessionId::now_v7())
    };
    insert::<session::Entity, _>(&db, session.clone())
        .await
        .expect("session");
    let bearer = bearer_for_user(person.id, session.id);
    let cookie = format!("jwt_token={}", bearer.trim_start_matches("Bearer "));
    let server = TestState::new()
        .web_db(db.clone())
        .worker_db(db.clone())
        .server();
    (person, cookie, server)
}

async fn status(server: &TestServer, url: &str, cookie: &str) -> StatusCode {
    server
        .get(url)
        .add_header("cookie", cookie)
        .await
        .status_code()
}

#[tokio::test(flavor = "multi_thread")]
async fn deactivated_account_session_gets_403_with_existing_and_deleted_session_row_on_required_and_optional_sign_in_routes()
 {
    let database = TestDatabase::create().await;
    let (person, cookie, server) = signed_in_person(&database).await;
    for url in [REQUIRED_SIGN_IN, OPTIONAL_SIGN_IN] {
        assert_eq!(status(&server, url, &cookie).await, StatusCode::OK, "{url}");
    }

    let mut deactivated = person.into_active_model();
    deactivated.active = Set(false);
    deactivated
        .update(&database.connection())
        .await
        .expect("deactivate");
    for url in [REQUIRED_SIGN_IN, OPTIONAL_SIGN_IN] {
        let answer = status(&server, url, &cookie).await;
        assert_eq!(answer, StatusCode::FORBIDDEN, "stored session, {url}");
    }

    database.execute("DELETE FROM session").await;
    for url in [REQUIRED_SIGN_IN, OPTIONAL_SIGN_IN] {
        let answer = status(&server, url, &cookie).await;
        assert_eq!(answer, StatusCode::FORBIDDEN, "deleted session, {url}");
    }

    database.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn request_with_two_session_cookies_is_refused_on_signed_in_route() {
    let database = TestDatabase::create().await;
    let (_, cookie, server) = signed_in_person(&database).await;

    let two_cookies = format!("jwt_token=planted; {cookie}");
    let answer = status(&server, REQUIRED_SIGN_IN, &two_cookies).await;
    assert_eq!(answer, StatusCode::FORBIDDEN);

    let same_cookie_twice = format!("{cookie}; {cookie}");
    let answer = status(&server, REQUIRED_SIGN_IN, &same_cookie_twice).await;
    assert_eq!(answer, StatusCode::OK);

    database.finish().await;
}
