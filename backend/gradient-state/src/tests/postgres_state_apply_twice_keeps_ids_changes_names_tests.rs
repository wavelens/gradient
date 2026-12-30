/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::postgres_state_apply_account_identity_tests::TemporaryCredentialsDirectoryAndCryptSecretWithStateApply;
use base64::{Engine, engine::general_purpose};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_types::*;
use sea_orm::{ActiveModelTrait, DatabaseConnection, IntoActiveModel};
use serde_json::{Value, json};

struct StateFileDeclaredProjectTaskCacheUuids {
    project: ProjectId,
    task: TaskId,
    cache: CacheId,
}

impl StateFileDeclaredProjectTaskCacheUuids {
    fn new() -> Self {
        Self {
            project: ProjectId::now_v7(),
            task: TaskId::now_v7(),
            cache: CacheId::now_v7(),
        }
    }
}

fn build_state_file_json_with_one_admin_user_one_project_one_task_and_one_cache(
    project: &str,
    task: &str,
    cache: &str,
    ids: &StateFileDeclaredProjectTaskCacheUuids,
) -> Value {
    json!({
        "users": {
            "admin": { "username": "admin", "name": "Admin", "email": "admin@x.io" }
        },
        "projects": {
            project: {
                "name": project, "display_name": "ACME", "id": ids.project.to_string(),
                "private_key_file": "k", "public": false, "created_by": "admin"
            }
        },
        "tasks": {
            task: {
                "name": task, "project": project, "display_name": "Web",
                "id": ids.task.to_string(),
                "repository": "https://example.com/acme/web.git", "created_by": "admin"
            }
        },
        "caches": {
            cache: {
                "name": cache, "display_name": "Main", "id": ids.cache.to_string(),
                "signing_key_file": "k", "public": false, "created_by": "admin"
            }
        }
    })
}

async fn create_empty_test_postgres_database_with_built_in_admin_role_row() -> TestDatabase {
    let test_db = TestDatabase::create().await;
    rows::admin_role()
        .into_active_model()
        .insert(&test_db.connection())
        .await
        .unwrap();
    test_db
}

fn create_temp_credentials_dir_with_project_ssh_keys_and_cache_signing_keys(
    projects: &[&str],
    caches: &[&str],
) -> TemporaryCredentialsDirectoryAndCryptSecretWithStateApply {
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    for project in projects {
        state.write_project_private_key(project);
    }
    for cache in caches {
        state.write(
            "cache",
            cache,
            "signing_key",
            &general_purpose::STANDARD.encode([9u8; 64]),
        );
    }
    state
}

async fn apply(
    state: &TemporaryCredentialsDirectoryAndCryptSecretWithStateApply,
    db: &DatabaseConnection,
    config: &Value,
) -> Result<(), String> {
    state
        .apply(db, &config.to_string(), true)
        .await
        .map_err(|e| e.to_string())
}

#[tokio::test]
async fn renaming_project_cache_and_task_with_declared_id_keeps_their_rows_and_ids_when_delete_state_is_enabled()
 {
    let test_db = create_empty_test_postgres_database_with_built_in_admin_role_row().await;
    let db = test_db.connection();
    let ids = StateFileDeclaredProjectTaskCacheUuids::new();
    let state = create_temp_credentials_dir_with_project_ssh_keys_and_cache_signing_keys(
        &["acme", "acme-corp"],
        &["somecache", "some-cache"],
    );

    let before = build_state_file_json_with_one_admin_user_one_project_one_task_and_one_cache(
        "acme",
        "web",
        "somecache",
        &ids,
    );
    apply(&state, &db, &before).await.unwrap();
    let after = build_state_file_json_with_one_admin_user_one_project_one_task_and_one_cache(
        "acme-corp",
        "website",
        "some-cache",
        &ids,
    );
    apply(&state, &db, &after).await.unwrap();

    let projects = test_db.rows::<EProject>().await;
    assert_eq!(projects.len(), 1, "{projects:?}");
    assert_eq!(
        (projects[0].id, projects[0].name.as_str()),
        (ids.project, "acme-corp")
    );
    let tasks = test_db.rows::<ETask>().await;
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!((tasks[0].id, tasks[0].name.as_str()), (ids.task, "website"));
    let caches = test_db.rows::<ECache>().await;
    assert_eq!(caches.len(), 1, "{caches:?}");
    assert_eq!(
        (caches[0].id, caches[0].name.as_str(), caches[0].managed),
        (ids.cache, "some-cache", true)
    );
    test_db.finish().await;
}

#[tokio::test]
async fn cache_rename_with_declared_id_frees_old_name_and_new_entry_gets_new_row() {
    let test_db = create_empty_test_postgres_database_with_built_in_admin_role_row().await;
    let db = test_db.connection();
    let ids = StateFileDeclaredProjectTaskCacheUuids::new();
    let state = create_temp_credentials_dir_with_project_ssh_keys_and_cache_signing_keys(
        &["acme"],
        &["somecache", "some-cache"],
    );

    let before = build_state_file_json_with_one_admin_user_one_project_one_task_and_one_cache(
        "acme",
        "web",
        "somecache",
        &ids,
    );
    apply(&state, &db, &before).await.unwrap();
    let mut after = build_state_file_json_with_one_admin_user_one_project_one_task_and_one_cache(
        "acme",
        "web",
        "some-cache",
        &ids,
    );
    after["caches"]["somecache"] = json!({
        "name": "somecache", "display_name": "Fresh",
        "signing_key_file": "k", "public": false, "created_by": "admin"
    });
    apply(&state, &db, &after).await.unwrap();

    let caches = test_db.rows::<ECache>().await;
    assert_eq!(caches.len(), 2, "{caches:?}");
    let renamed = caches.iter().find(|cache| cache.id == ids.cache).unwrap();
    assert_eq!(renamed.name, "some-cache");
    let fresh = caches.iter().find(|cache| cache.id != ids.cache).unwrap();
    assert_eq!(
        (fresh.name.as_str(), fresh.display_name.as_str()),
        ("somecache", "Fresh")
    );
    test_db.finish().await;
}

#[tokio::test]
async fn apply_stores_the_compile_cache_switch_of_new_and_existing_tasks() {
    let test_db = create_empty_test_postgres_database_with_built_in_admin_role_row().await;
    let db = test_db.connection();
    let ids = StateFileDeclaredProjectTaskCacheUuids::new();
    let state = create_temp_credentials_dir_with_project_ssh_keys_and_cache_signing_keys(
        &["acme"],
        &["main"],
    );
    let mut config = build_state_file_json_with_one_admin_user_one_project_one_task_and_one_cache(
        "acme", "web", "main", &ids,
    );
    for enabled in [true, false, true] {
        config["tasks"]["web"]["enable_compile_cache"] = json!(enabled);
        apply(&state, &db, &config).await.unwrap();
        assert_eq!(
            test_db.rows::<ETask>().await[0].enable_compile_cache,
            enabled
        );
    }
    test_db.finish().await;
}

#[tokio::test]
async fn apply_fails_for_task_declaring_id_of_task_in_another_project() {
    let test_db = create_empty_test_postgres_database_with_built_in_admin_role_row().await;
    let db = test_db.connection();
    let ids = StateFileDeclaredProjectTaskCacheUuids::new();
    let state = create_temp_credentials_dir_with_project_ssh_keys_and_cache_signing_keys(
        &["acme", "other"],
        &["main"],
    );

    let mut config = build_state_file_json_with_one_admin_user_one_project_one_task_and_one_cache(
        "acme", "web", "main", &ids,
    );
    apply(&state, &db, &config).await.unwrap();
    config["projects"]["other"] = json!({
        "name": "other", "display_name": "Other",
        "private_key_file": "k", "public": false, "created_by": "admin"
    });
    config["tasks"]["web"]["project"] = json!("other");

    let err = apply(&state, &db, &config).await.unwrap_err();

    assert!(err.contains(&ids.task.to_string()), "{err}");
    let tasks = test_db.rows::<ETask>().await;
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0].project, ids.project);
    test_db.finish().await;
}

#[tokio::test]
async fn apply_points_internal_upstream_cache_to_cache_renamed_in_same_apply() {
    let test_db = create_empty_test_postgres_database_with_built_in_admin_role_row().await;
    let db = test_db.connection();
    let ids = StateFileDeclaredProjectTaskCacheUuids::new();
    let renamed_id = CacheId::now_v7();
    let state = create_temp_credentials_dir_with_project_ssh_keys_and_cache_signing_keys(
        &["acme"],
        &["a", "b", "b2"],
    );
    let cache_b = |name: &str| {
        json!({
            "name": name, "display_name": "B", "id": renamed_id.to_string(),
            "signing_key_file": "k", "public": false, "created_by": "admin"
        })
    };

    let mut before = build_state_file_json_with_one_admin_user_one_project_one_task_and_one_cache(
        "acme", "web", "a", &ids,
    );
    before["caches"]["b"] = cache_b("b");
    apply(&state, &db, &before).await.unwrap();
    let mut after = build_state_file_json_with_one_admin_user_one_project_one_task_and_one_cache(
        "acme", "web", "a", &ids,
    );
    after["caches"]["b2"] = cache_b("b2");
    after["caches"]["a"]["upstream_caches"] = json!([{ "type": "internal", "cache_name": "b2" }]);
    apply(&state, &db, &after).await.unwrap();

    let upstreams_of_a: Vec<_> = test_db
        .rows::<ECacheUpstream>()
        .await
        .into_iter()
        .filter(|upstream| upstream.cache == ids.cache)
        .map(|upstream| upstream.upstream_cache)
        .collect();
    assert_eq!(upstreams_of_a, vec![Some(renamed_id)]);
    test_db.finish().await;
}

fn add_project_worker_and_team_worker(config: &mut Value) {
    config["projects"]["other"] = json!({
        "name": "other", "display_name": "Other",
        "private_key_file": "k", "public": false, "created_by": "admin"
    });
    config["teams"] = json!({ "platform": { "name": "platform", "display_name": "Platform" } });
    config["workers"] = json!({
        "builder": {
            "worker_id": "builder", "display_name": "Builder", "token_file": "t",
            "projects": ["acme", "other", "acme"]
        },
        "shared": {
            "worker_id": "shared", "display_name": "Shared", "token_file": "t",
            "team": "platform"
        }
    });
}

async fn load_project_worker_and_team_worker_token_hashes(test_db: &TestDatabase) -> [String; 3] {
    let mut registrations = test_db.rows::<EWorkerRegistration>().await;
    registrations.sort_by_key(|registration| registration.id);
    let team_workers = test_db.rows::<ETeamWorker>().await;
    registrations
        .into_iter()
        .map(|registration| registration.token_hash)
        .chain(team_workers.into_iter().map(|worker| worker.token_hash))
        .collect::<Vec<_>>()
        .try_into()
        .unwrap()
}

#[expect(
    clippy::disallowed_methods,
    reason = "Tests in gradient-state can't call the password module in gradient-web. The two crates have a dependency from gradient-web to gradient-state."
)]
fn assert_password_hash_matches_token(token: &str, hashes: &[String]) {
    for hash in hashes {
        password_auth::verify_password(token, hash).unwrap();
    }
}

#[tokio::test]
async fn apply_twice_keeps_project_and_team_worker_token_hashes() {
    let test_db = create_empty_test_postgres_database_with_built_in_admin_role_row().await;
    let db = test_db.connection();
    let state = create_temp_credentials_dir_with_project_ssh_keys_and_cache_signing_keys(
        &["acme", "other"],
        &["main"],
    );
    state.write("worker", "builder", "token", "builder-token\n");
    state.write("worker", "shared", "token", "shared-token\n");
    let mut config = build_state_file_json_with_one_admin_user_one_project_one_task_and_one_cache(
        "acme",
        "web",
        "main",
        &StateFileDeclaredProjectTaskCacheUuids::new(),
    );
    add_project_worker_and_team_worker(&mut config);

    apply(&state, &db, &config).await.unwrap();
    let first = load_project_worker_and_team_worker_token_hashes(&test_db).await;
    apply(&state, &db, &config).await.unwrap();

    assert_eq!(
        load_project_worker_and_team_worker_token_hashes(&test_db).await,
        first
    );
    test_db.finish().await;
}

#[tokio::test]
async fn state_file_stores_new_hash_after_token_change() {
    let test_db = create_empty_test_postgres_database_with_built_in_admin_role_row().await;
    let db = test_db.connection();
    let state = create_temp_credentials_dir_with_project_ssh_keys_and_cache_signing_keys(
        &["acme", "other"],
        &["main"],
    );
    state.write("worker", "builder", "token", "old-token");
    state.write("worker", "shared", "token", "old-token");
    let mut config = build_state_file_json_with_one_admin_user_one_project_one_task_and_one_cache(
        "acme",
        "web",
        "main",
        &StateFileDeclaredProjectTaskCacheUuids::new(),
    );
    add_project_worker_and_team_worker(&mut config);
    apply(&state, &db, &config).await.unwrap();
    let first = load_project_worker_and_team_worker_token_hashes(&test_db).await;

    state.write("worker", "builder", "token", "new-token");
    state.write("worker", "shared", "token", "new-token");
    apply(&state, &db, &config).await.unwrap();

    let second = load_project_worker_and_team_worker_token_hashes(&test_db).await;
    assert_password_hash_matches_token("old-token", &first);
    assert_password_hash_matches_token("new-token", &second);
    test_db.finish().await;
}

#[tokio::test]
async fn teams_and_roles_with_a_declared_id_are_renamed_and_keep_their_members() {
    let test_db = create_empty_test_postgres_database_with_built_in_admin_role_row().await;
    let conn = test_db.connection();
    let credentials = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    credentials.write_project_private_key("acme");
    let ids = StateFileDeclaredProjectTaskCacheUuids::new();
    let state = |team: Value, role: Value| {
        let mut state =
            build_state_file_json_with_one_admin_user_one_project_one_task_and_one_cache(
                "acme", "web", "main", &ids,
            );
        state.as_object_mut().unwrap().remove("caches");
        state.as_object_mut().unwrap().remove("tasks");
        state["teams"] = json!({ "team": team });
        state["roles"] = json!({ "role": role });
        state.to_string()
    };
    let permissions = ["viewProject"];
    credentials
        .apply(
            &conn,
            &state(
                json!({ "name": "infra", "display_name": "Infra", "members": [{ "user": "admin", "role": "Admin" }] }),
                json!({ "name": "deployer", "project": "acme", "permissions": permissions }),
            ),
            true,
        )
        .await
        .unwrap();
    let team = test_db.rows::<ETeam>().await.remove(0);
    let role = find_role(&test_db, "deployer")
        .await
        .expect("the role is written");

    credentials
        .apply(
            &conn,
            &state(
                json!({ "name": "platform", "id": team.id.to_string(), "display_name": "Platform", "members": [{ "user": "admin", "role": "Admin" }] }),
                json!({ "name": "operator", "id": role.id.to_string(), "project": "acme", "permissions": permissions }),
            ),
            true,
        )
        .await
        .unwrap();

    let teams = test_db.rows::<ETeam>().await;
    assert_eq!(teams.len(), 1);
    assert_eq!((teams[0].id, teams[0].name.as_str()), (team.id, "platform"));
    assert_eq!(test_db.rows::<ETeamUser>().await.len(), 1);
    assert_eq!(find_role(&test_db, "operator").await.unwrap().id, role.id);
    assert!(find_role(&test_db, "deployer").await.is_none());

    let refused = credentials
        .apply(
            &conn,
            &state(
                json!({ "name": "platform", "id": TeamId::now_v7().to_string(), "display_name": "Platform" }),
                json!({ "name": "operator", "project": "acme", "permissions": permissions }),
            ),
            true,
        )
        .await;
    assert!(refused.is_err(), "another id can't take the name");
    test_db.finish().await;
}

async fn find_role(test_db: &TestDatabase, name: &str) -> Option<MRole> {
    test_db
        .rows::<ERole>()
        .await
        .into_iter()
        .find(|role| role.name == name)
}
