/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::postgres_state_apply_account_identity_tests::TemporaryCredentialsDirectoryAndCryptSecretWithStateApply;
use crate::{LocalServerState, state_hash_without_local_worker};
use gradient_db::server_instance::{ServerInstanceRow, register_server_instance};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_types::*;
use gradient_util::shutdown::Shutdown;
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use serde_json::{Value, json};

fn state_json_with_workers(workers: Value) -> String {
    json!({
        "users": {
            "admin": { "username": "admin", "name": "Admin", "email": "admin@x.io" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME", "private_key_file": "k",
                "public": false, "created_by": "admin"
            }
        },
        "teams": { "platform": { "name": "platform", "display_name": "Platform" } },
        "workers": workers
    })
    .to_string()
}

fn project_worker_and_team_worker() -> Value {
    json!({
        "builder": {
            "worker_id": "builder", "display_name": "Builder", "token_file": "t",
            "projects": ["acme"]
        },
        "shared": {
            "worker_id": "shared", "display_name": "Shared", "token_file": "t",
            "team": "platform"
        }
    })
}

async fn load_managed_and_active_flags(test_db: &TestDatabase) -> Vec<(bool, bool)> {
    let registrations = test_db.rows::<EWorkerRegistration>().await;
    let team_workers = test_db.rows::<ETeamWorker>().await;
    registrations
        .into_iter()
        .map(|worker| (worker.managed, worker.active))
        .chain(
            team_workers
                .into_iter()
                .map(|worker| (worker.managed, worker.active)),
        )
        .collect()
}

#[tokio::test]
async fn test_delete_state_off_removed_workers_become_inactive_and_unmanaged() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");
    for worker in ["builder", "shared"] {
        state.write("worker", worker, "token", "worker-token");
    }
    let declared = state_json_with_workers(project_worker_and_team_worker());
    let removed = state_json_with_workers(json!({}));

    state.apply(&db, &declared, false).await.unwrap();
    state.apply(&db, &removed, false).await.unwrap();
    assert_eq!(
        load_managed_and_active_flags(&test_db).await,
        [(false, false), (false, false)]
    );
    let exported = crate::export::export_state(&db)
        .await
        .unwrap()
        .configuration;
    assert_eq!(exported.workers.len(), 2);
    assert!(exported.workers.values().all(|worker| !worker.enabled));

    state.apply(&db, &declared, false).await.unwrap();
    assert_eq!(
        load_managed_and_active_flags(&test_db).await,
        [(true, true), (true, true)]
    );

    state.apply(&db, &removed, true).await.unwrap();
    assert!(load_managed_and_active_flags(&test_db).await.is_empty());
    test_db.finish().await;
}

#[tokio::test]
async fn a_state_worker_with_the_id_of_an_added_worker_is_refused() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");
    for worker in ["builder", "shared"] {
        state.write("worker", worker, "token", "worker-token");
    }

    for worker_id in ["builder", "shared"] {
        test_db.execute("DELETE FROM proxy_added_workers").await;
        let added = MProxyAddedWorkers {
            worker_id: worker_id.into(),
            proxy_worker_id: "proxy".into(),
            display_name: "VM".into(),
            sign_in_token_hash: None,
            proxy_proof: json!({}),
            added_at: now(),
        };
        added.into_active_model().insert(&db).await.unwrap();
        let declared = state_json_with_workers(json!({
            worker_id: project_worker_and_team_worker()[worker_id]
        }));

        let error = state.apply(&db, &declared, false).await.unwrap_err();
        assert!(
            error.to_string().contains(&format!("`{worker_id}`")),
            "{error}"
        );
    }

    assert!(load_managed_and_active_flags(&test_db).await.is_empty());
    test_db.finish().await;
}

fn state_json_with_local_worker(worker_id: &str, projects: Value) -> String {
    json!({
        "users": {
            "admin": { "username": "admin", "name": "Admin", "email": "admin@x.io" }
        },
        "projects": projects,
        "local_worker": {
            "worker_id": worker_id, "display_name": "Local Worker", "token_file": "t",
            "team": "server", "grant_to_new_projects": true
        }
    })
    .to_string()
}

fn local_server(host_name: &str, state_json: &str) -> LocalServerState {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), state_json).unwrap();
    LocalServerState {
        id: ServerInstanceId::now_v7(),
        host_name: host_name.into(),
        state_file_hash: Some(
            state_hash_without_local_worker(file.path().to_str().unwrap()).unwrap(),
        ),
    }
}

async fn project_names(test_db: &TestDatabase) -> Vec<String> {
    let mut names: Vec<String> = test_db
        .rows::<EProject>()
        .await
        .into_iter()
        .map(|project| project.name)
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn servers_on_one_database_keep_local_workers_of_other_hosts() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    for worker in ["local-a", "local-b"] {
        state.write("worker", worker, "token", "worker-token");
    }
    let state_a = state_json_with_local_worker("local-a", json!({}));
    let state_b = state_json_with_local_worker("local-b", json!({}));
    let (a, b) = (local_server("a", &state_a), local_server("b", &state_b));
    assert_eq!(a.state_file_hash, b.state_file_hash);

    state
        .apply_on_server(&db, &state_a, true, &a)
        .await
        .unwrap();
    state
        .apply_on_server(&db, &state_b, true, &b)
        .await
        .unwrap();
    state
        .apply_on_server(&db, &state_a, true, &a)
        .await
        .unwrap();
    let mut workers: Vec<_> = test_db
        .rows::<ETeamWorker>()
        .await
        .into_iter()
        .map(|worker| (worker.worker_id, worker.host_name, worker.managed))
        .collect();
    workers.sort();
    assert_eq!(
        workers,
        [
            ("local-a".into(), Some("a".into()), true),
            ("local-b".into(), Some("b".into()), true)
        ]
    );
    assert!(
        crate::export::export_state(&db)
            .await
            .unwrap()
            .configuration
            .workers
            .is_empty()
    );

    let without_local_worker = json!({}).to_string();
    let a = local_server("a", &without_local_worker);
    state
        .apply_on_server(&db, &without_local_worker, true, &a)
        .await
        .unwrap();
    let workers = test_db.rows::<ETeamWorker>().await;
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].worker_id, "local-b");
    assert_eq!(test_db.rows::<ETeam>().await[0].name, "server");
    test_db.finish().await;
}

#[tokio::test]
async fn local_worker_not_in_user_created_server_team_apply_fails() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write("worker", "local-a", "token", "worker-token");
    rows::user().into_active_model().insert(&db).await.unwrap();
    let user_team = MTeam {
        name: "server".into(),
        ..rows::team()
    };
    user_team.into_active_model().insert(&db).await.unwrap();

    let mut declared: Value =
        serde_json::from_str(&state_json_with_local_worker("local-a", json!({}))).unwrap();
    let error = state
        .apply(&db, &declared.to_string(), true)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("team `server`"), "{error}");
    assert!(test_db.rows::<ETeamWorker>().await.is_empty());

    declared["teams"] = json!({ "server": { "name": "server", "display_name": "Server" } });
    state.apply(&db, &declared.to_string(), true).await.unwrap();
    assert_eq!(test_db.rows::<ETeamWorker>().await.len(), 1);
    test_db.finish().await;
}

#[tokio::test]
async fn removals_wait_while_a_running_server_has_another_state_file() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    let project = |name: &str| {
        state.write_project_private_key(name);
        json!({
            "name": name, "display_name": name, "private_key_file": "k",
            "public": false, "created_by": "admin"
        })
    };
    state.write("worker", "local-a", "token", "worker-token");
    let old = state_json_with_local_worker(
        "local-a",
        json!({ "acme": project("acme"), "globex": project("globex") }),
    );
    let new = state_json_with_local_worker("local-a", json!({ "acme": project("acme") }));
    state
        .apply_on_server(&db, &old, true, &local_server("a", &old))
        .await
        .unwrap();

    let register = |host_name: &str, state_json: &str| {
        let server = local_server(host_name, state_json);
        ServerInstanceRow {
            host_name: server.host_name,
            version: "test".into(),
            storage_identity: "s3:bucket".into(),
            secrets_fingerprint: "fingerprint".into(),
            state_file_hash: server.state_file_hash,
            shared_database_settings: Default::default(),
        }
    };
    let shutdown = Shutdown::new();
    let with_old_state = register_server_instance(&db, register("b", &old), &shutdown)
        .await
        .unwrap();
    state
        .apply_on_server(&db, &new, true, &local_server("a", &new))
        .await
        .unwrap();
    assert_eq!(project_names(&test_db).await, ["acme", "globex"]);

    with_old_state
        .release_lock_and_close_connection()
        .await
        .unwrap();
    register_server_instance(&db, register("b", &new), &shutdown)
        .await
        .unwrap();
    state
        .apply_on_server(&db, &new, true, &local_server("a", &new))
        .await
        .unwrap();
    assert_eq!(project_names(&test_db).await, ["acme"]);
    test_db.finish().await;
}
