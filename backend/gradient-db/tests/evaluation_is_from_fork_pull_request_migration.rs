/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::ids::EvaluationId;
use gradient_fixtures::shape::shape;
use gradient_migration::{Migrator, MigratorTrait};

const MIGRATION: &str =
    "m20270322_000000_git_hosts_add_and_fill_evaluation_is_from_fork_pull_request";

#[tokio::test]
async fn existing_pull_request_evaluations_of_another_repository_are_marked_as_forks() {
    let db = shape()
        .evaluation(EvaluationId::now_v7())
        .into_database()
        .await;
    let connection = db.connection();
    let task_repository = "https://git.example/acme/app";
    db.execute(&format!(
        "UPDATE task SET repository = '{task_repository}'; \
         UPDATE evaluation SET branch = 'main', repository = '{task_repository}'"
    ))
    .await;
    let migrations = Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == MIGRATION)
        .expect("the migration is registered");
    let steps = u32::try_from(migrations.len() - position).expect("few migrations");
    Migrator::down(&connection, Some(steps))
        .await
        .expect("the migrations roll back");
    for (branch, repository) in [
        ("pull/1", task_repository),
        ("pull/2", "https://git.example/fork/app"),
        ("release", "https://git.example/old/app"),
    ] {
        let id = EvaluationId::now_v7();
        db.execute(&format!(
            "INSERT INTO evaluation SELECT (jsonb_populate_record(e, jsonb_build_object( \
                 'id', '{id}', 'branch', '{branch}', 'repository', '{repository}'))).* \
             FROM evaluation e WHERE e.branch = 'main' LIMIT 1"
        ))
        .await;
    }

    Migrator::up(&connection, Some(1))
        .await
        .expect("the migration applies");

    assert_eq!(
        db.texts("SELECT branch FROM evaluation WHERE is_from_fork_pull_request ORDER BY branch")
            .await,
        ["pull/2"]
    );
    db.finish().await;
}
