/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows::{cache, project, task, user};
use gradient_migration::{Migrator, MigratorTrait};
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use uuid::Uuid;

const MIGRATION: &str = "m20270313_000000_git_hosts_add_taken_address_remove_url_logins";
const LOGIN: &str = "bot:s3cr3t-value@";

async fn roll_back_to_before_migration(db: &TestDatabase) {
    let migrations = Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == MIGRATION)
        .expect("the migration is registered");
    let steps = u32::try_from(migrations.len() - position).expect("few migrations");
    Migrator::down(&db.connection(), Some(steps))
        .await
        .expect("the migrations roll back");
}

async fn insert_evaluation(db: &TestDatabase, task: Uuid, status: i32, url: &str) -> Uuid {
    let (commit, evaluation) = (Uuid::now_v7(), Uuid::now_v7());
    db.execute(&format!(
        "INSERT INTO commit (id, message, hash, author_name) \
         VALUES ('{commit}', 'Build request {url}', '\\x00', 'x')"
    ))
    .await;
    db.execute(&format!(
        "INSERT INTO evaluation (id, task, repository, base_repository, commit, wildcard, status, branch, created_at, updated_at) \
         VALUES ('{evaluation}', '{task}', '{url}', '{url}', '{commit}', '*', {status}, '{evaluation}', now(), now())"
    ))
    .await;
    db.execute(&format!(
        "INSERT INTO evaluation_flake_input_override (id, evaluation, input_name, url) \
         VALUES (uuidv7(), '{evaluation}', 'lib', 'git+{url}')"
    ))
    .await;
    evaluation
}

#[tokio::test]
async fn migration_removes_url_logins_from_stored_history_and_keeps_what_still_needs_them() {
    let db = TestDatabase::create().await;
    let connection = db.connection();
    user()
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
    project()
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
    cache()
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
    let clean = task()
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap()
        .id
        .into_inner();
    let with_login = Uuid::now_v7();
    let url = format!("https://{LOGIN}git.example/acme/app");
    let mut row = task();
    row.id = with_login.into();
    row.name = "with-login".into();
    row.repository = url.clone();
    row.into_active_model().insert(&connection).await.unwrap();
    roll_back_to_before_migration(&db).await;

    let finished = insert_evaluation(&db, clean, 5, &url).await;
    let running = insert_evaluation(&db, clean, 3, &url).await;
    let of_task_with_login = insert_evaluation(&db, with_login, 5, &url).await;
    let owner = user().id;
    let (trigger, action, webhook) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let body = format!(r#"{{"repository":"{url}","author":"dev@mail.example"}}"#);
    for statement in [
        format!(
            "INSERT INTO task_flake_input_source (task, input_name, repository_url, updated_at) \
             VALUES ('{clean}', 'lib', 'ssh://git:s3cr3t-value@git.example/acme/lib', now())"
        ),
        format!(
            "INSERT INTO task_trigger (id, task, trigger_type, config, created_at, updated_at) \
             VALUES ('{trigger}', '{clean}', 0, '{{}}', now(), now())"
        ),
        format!(
            "INSERT INTO fork_pull_request_approval (id, task, trigger, pr_number, pr_author, commit_hash, head_repo_clone_url, created_at) \
             VALUES (uuidv7(), '{clean}', '{trigger}', 1, 'dev', '\\x00', '{url}', now())"
        ),
        format!(
            "INSERT INTO task_action (id, task, name, action_type, config, events, created_by) \
             VALUES ('{action}', '{clean}', 'a', 0, '{{}}', '[]', '{owner}')"
        ),
        format!(
            "INSERT INTO task_action_delivery (id, action_id, event, request_body, success, duration_ms) \
             VALUES (uuidv7(), '{action}', 'e', '{body}', true, 1)"
        ),
        format!(
            "INSERT INTO webhook (id, scope, project, name, url, secret, created_by, created_at, updated_at) \
             VALUES ('{webhook}', 0, '{project}', 'w', 'https://hook.example', 's', '{owner}', now(), now())",
            project = project().id
        ),
        format!(
            "INSERT INTO webhook_delivery (id, webhook_id, event, request_body, success, duration_ms, delivered_at) \
             VALUES (uuidv7(), '{webhook}', 'e', '{body}', true, 1, now())"
        ),
        format!(
            "INSERT INTO pending_delivery (id, kind, key, payload, created_at, next_attempt_at, delivered_at) \
             VALUES (uuidv7(), 3, 'done', '{body}', now(), now(), now()), \
                    (uuidv7(), 3, 'open', '{body}', now(), now(), NULL)"
        ),
        format!(
            "INSERT INTO audit_log (id, event, metadata, created_at) VALUES (uuidv7(), 'e', '{body}', now())"
        ),
        format!(
            "INSERT INTO cache_upstream (id, cache, display_name, url, active) \
             VALUES (uuidv7(), '{cache}', 'off', '{url}', false)",
            cache = cache().id
        ),
    ] {
        db.execute(&statement).await;
    }

    Migrator::up(&connection, Some(1))
        .await
        .expect("the migration applies");

    let without_login = "https://git.example/acme/app";
    let evaluation_urls = |id: Uuid| {
        format!(
            "SELECT concat_ws(' ', e.repository, e.base_repository, o.url) FROM evaluation e \
             JOIN evaluation_flake_input_override o ON o.evaluation = e.id WHERE e.id = '{id}'"
        )
    };
    assert_eq!(
        db.texts(&evaluation_urls(finished)).await,
        [format!(
            "{without_login} {without_login} git+{without_login}"
        )]
    );
    assert_eq!(
        db.texts(&evaluation_urls(running)).await,
        [format!("{url} {url} git+{url}")]
    );
    assert_eq!(
        db.texts(&evaluation_urls(of_task_with_login)).await,
        [format!("{url} {url} git+{without_login}")]
    );
    let clean_body = body.replace(LOGIN, "");
    for query in [
        "SELECT request_body FROM task_action_delivery",
        "SELECT request_body FROM webhook_delivery",
        "SELECT metadata::text FROM audit_log",
    ] {
        assert_eq!(
            db.texts(query).await,
            std::slice::from_ref(&clean_body),
            "{query}"
        );
    }
    assert_eq!(
        db.texts("SELECT repository_url FROM task_flake_input_source")
            .await,
        ["ssh://git@git.example/acme/lib"]
    );
    assert_eq!(
        db.texts("SELECT DISTINCT message FROM commit").await,
        [format!("Build request {without_login}")]
    );
    assert_eq!(
        db.texts("SELECT head_repo_clone_url FROM fork_pull_request_approval UNION SELECT url FROM cache_upstream")
            .await,
        [without_login]
    );
    assert_eq!(
        db.texts(
            "SELECT key || ' ' || (payload->>'repository') FROM pending_delivery ORDER BY key"
        )
        .await,
        [format!("done {without_login}"), format!("open {url}")]
    );
    db.finish().await;
}
