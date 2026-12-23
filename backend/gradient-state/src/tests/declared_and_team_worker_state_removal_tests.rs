/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::postgres_state_apply_account_identity_tests::TemporaryCredentialsDirectoryAndCryptSecretWithStateApply;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_types::*;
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
    let exported = crate::export::export_state(&db).await.unwrap();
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
