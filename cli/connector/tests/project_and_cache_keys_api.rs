// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use connector::Client;
use connector::api::{
    CreateApiKeyRequest, CreateProjectSshKeyRequest, PatchApiKeyRequest, ProjectPermissions,
};
use connector::api_keys::ProjectOrCacheOwner;
use serde_json::{Value, json};
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "a0000000-0000-0000-0000-000000000001";

fn api_key() -> Value {
    json!({
        "id": KEY,
        "name": "deploy",
        "managed": false,
        "permissions": [],
        "cache_permissions": [],
        "projects": [{"project": "web", "permissions": ["viewProject"]}],
        "caches": [],
        "created_at": "2026-11-01T00:00:00",
        "last_used_at": null,
        "expires_at": null,
        "revoked_at": null,
        "allowed_ips": []
    })
}

async fn serve(verb: &str, endpoint: &str, message: Value) -> (MockServer, Client) {
    let server = MockServer::start().await;
    Mock::given(method(verb))
        .and(path(format!("/api/v1/{endpoint}")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"error": false, "message": message})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    (server, client)
}

fn project() -> ProjectOrCacheOwner {
    ProjectOrCacheOwner::Project("web".into())
}

fn cache() -> ProjectOrCacheOwner {
    ProjectOrCacheOwner::Cache("main".into())
}

#[tokio::test]
async fn project_api_keys_are_listed_from_the_project() {
    let (_s, client) = serve("GET", "projects/web/api-keys", json!([api_key()])).await;
    let keys = client.owned_api_keys().list(&project()).await.unwrap();
    assert_eq!(keys[0].name, "deploy");
}

#[tokio::test]
async fn cache_api_key_creation_returns_the_token() {
    let server = MockServer::start().await;
    let body = CreateApiKeyRequest {
        name: "push".into(),
        permissions: vec![],
        cache_permissions: vec![],
        expires_in_days: None,
        projects: vec![],
        caches: vec![],
        allowed_ips: None,
    };
    Mock::given(method("POST"))
        .and(path("/api/v1/caches/main/api-keys"))
        .and(body_json(serde_json::to_value(&body).unwrap()))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"error": false, "message": "GRADabc"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();

    let token = client
        .owned_api_keys()
        .create(&cache(), body)
        .await
        .unwrap();
    assert_eq!(token, "GRADabc");
}

#[tokio::test]
async fn project_api_key_edit_patches_the_key() {
    let (_s, client) = serve("PATCH", &format!("projects/web/api-keys/{KEY}"), api_key()).await;
    let edited = client
        .owned_api_keys()
        .edit(
            &project(),
            KEY,
            PatchApiKeyRequest {
                name: None,
                permissions: None,
                cache_permissions: None,
                projects: Some(vec![ProjectPermissions {
                    project: "web".into(),
                    permissions: vec!["viewProject".into()],
                }]),
                caches: None,
                allowed_ips: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(edited.id, KEY);
}

#[tokio::test]
async fn cache_api_key_revoke_regenerate_and_delete_reach_the_key() {
    let (_s, client) = serve(
        "POST",
        &format!("caches/main/api-keys/{KEY}/revoke"),
        json!("revoked"),
    )
    .await;
    assert_eq!(
        client.owned_api_keys().revoke(&cache(), KEY).await.unwrap(),
        "revoked"
    );

    let (_s, client) = serve(
        "POST",
        &format!("caches/main/api-keys/{KEY}/regenerate"),
        json!("GRADnew"),
    )
    .await;
    assert_eq!(
        client
            .owned_api_keys()
            .regenerate(&cache(), KEY)
            .await
            .unwrap(),
        "GRADnew"
    );

    let (_s, client) = serve(
        "DELETE",
        &format!("caches/main/api-keys/{KEY}"),
        json!("deleted"),
    )
    .await;
    assert_eq!(
        client.owned_api_keys().delete(&cache(), KEY).await.unwrap(),
        "deleted"
    );
}

#[tokio::test]
async fn project_ssh_keys_are_listed_added_and_deleted() {
    let ssh_key = json!({
        "id": KEY,
        "name": "builder",
        "fingerprint": "SHA256:abc",
        "permissions": ["requestRemoteBuild"],
        "created_at": "2026-11-01T00:00:00",
        "last_used_at": null
    });
    let (_s, client) = serve("GET", "projects/web/ssh-keys", json!([ssh_key.clone()])).await;
    let keys = client.projects().login_ssh_keys("web").await.unwrap();
    assert_eq!(keys[0].fingerprint, "SHA256:abc");

    let (_s, client) = serve("POST", "projects/web/ssh-keys", ssh_key).await;
    let added = client
        .projects()
        .add_login_ssh_key(
            "web",
            CreateProjectSshKeyRequest {
                name: "builder".into(),
                public_key: "ssh-ed25519 AAAA".into(),
                permissions: vec!["requestRemoteBuild".into()],
            },
        )
        .await
        .unwrap();
    assert_eq!(added.name, "builder");

    let (_s, client) = serve(
        "DELETE",
        &format!("projects/web/ssh-keys/{KEY}"),
        json!("deleted"),
    )
    .await;
    assert_eq!(
        client
            .projects()
            .delete_login_ssh_key("web", KEY)
            .await
            .unwrap(),
        "deleted"
    );
}
