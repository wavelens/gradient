/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::ids::{ProjectId, TaskId};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows::{project, task, user};
use gradient_migration::{Migrator, MigratorTrait};
use sea_orm::{ActiveModelTrait, IntoActiveModel};

const ADD_COLUMN_MIGRATION: &str = "m20270319_000000_git_hosts_add_git_credential_hosts_to_project";
const NULLABLE_COLUMN_MIGRATION: &str = "m20270425_000000_make_git_credential_hosts_nullable";

async fn roll_back_to_before_migration(db: &TestDatabase, name: &str) {
    let migrations = Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == name)
        .expect("the migration is registered");
    let steps = u32::try_from(migrations.len() - position).expect("few migrations");
    Migrator::down(&db.connection(), Some(steps))
        .await
        .expect("the migrations roll back");
}

#[tokio::test]
async fn existing_projects_list_the_hosts_whose_credentials_are_in_use() {
    let db = TestDatabase::create().await;
    let connection = db.connection();
    user()
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
    let with_hosts = project().id;
    let mut without_hosts = project();
    without_hosts.id = ProjectId::now_v7();
    without_hosts.name = "public-only".into();
    for row in [project(), without_hosts.clone()] {
        row.into_active_model().insert(&connection).await.unwrap();
    }
    for (index, (owner, repository)) in [
        (with_hosts, "https://github.com/acme/app"),
        (with_hosts, "git@Git.Example:acme/app.git"),
        (with_hosts, "ssh://git@ssh.example:2222/acme/app"),
        (with_hosts, "git+ssh://git@default-port.example:22/acme/app"),
        (without_hosts.id, "https://github.com/acme/app"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut row = task();
        row.id = TaskId::now_v7();
        row.name = format!("task-{index}");
        row.project = owner;
        row.repository = repository.into();
        let id = row.id;
        row.into_active_model().insert(&connection).await.unwrap();
        db.execute(&format!(
            "INSERT INTO task_flake_input_source (task, input_name, repository_url, updated_at) \
             VALUES ('{id}', 'lib', 'git+https://public.example/lib', now())"
        ))
        .await;
    }
    roll_back_to_before_migration(&db, ADD_COLUMN_MIGRATION).await;
    db.execute(&format!(
        "INSERT INTO project_git_https_credential (id, project, host, username, password, updated_at) \
         VALUES (uuidv7(), '{with_hosts}', 'gitlab.example:8443', 'ci', 'encrypted', now())"
    ))
    .await;

    Migrator::up(&connection, Some(1))
        .await
        .expect("the migration applies");

    let hosts = |project: ProjectId| {
        format!(
            "SELECT array_to_string(git_credential_hosts, ' ') FROM project WHERE id = '{project}'"
        )
    };
    assert_eq!(
        db.texts(&hosts(with_hosts)).await,
        ["default-port.example git.example gitlab.example:8443 ssh.example:2222"]
    );
    assert_eq!(db.texts(&hosts(without_hosts.id)).await, [""]);
    db.finish().await;
}

#[tokio::test]
async fn empty_host_lists_become_null_and_other_lists_stay() {
    let db = TestDatabase::create().await;
    let connection = db.connection();
    user()
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
    for (name, hosts) in [
        ("automatic", None),
        ("listed", Some(vec!["git.example".to_owned()])),
    ] {
        let mut row = project();
        row.id = ProjectId::now_v7();
        row.name = name.into();
        row.git_credential_hosts = hosts;
        row.into_active_model().insert(&connection).await.unwrap();
    }
    let hosts = "SELECT coalesce(git_credential_hosts::text, 'null') FROM project ORDER BY name";

    roll_back_to_before_migration(&db, NULLABLE_COLUMN_MIGRATION).await;
    let before = db.texts(hosts).await;
    Migrator::up(&connection, Some(1))
        .await
        .expect("the migration applies");

    assert_eq!(before, ["{}", "{git.example}"]);
    assert_eq!(db.texts(hosts).await, ["null", "{git.example}"]);
    db.finish().await;
}
