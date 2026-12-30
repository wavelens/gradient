/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::ids::EvaluationId;
use gradient_fixtures::shape::shape;
use gradient_migration::{Migrator, MigratorTrait};

const MIGRATION: &str = "m20270415_000000_replace_skip_rules_with_path_wildcards";

async fn settings_after_migration(may_skip: &str, auto_learn: bool, rules: &str) -> Vec<String> {
    let db = shape()
        .evaluation(EvaluationId::now_v7())
        .into_database()
        .await;
    let connection = db.connection();
    let migrations = Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == MIGRATION)
        .expect("the migration is registered");
    let steps = u32::try_from(migrations.len() - position).expect("few migrations");
    Migrator::down(&connection, Some(steps))
        .await
        .expect("the migrations roll back");
    db.execute(&format!(
        "UPDATE task SET may_skip_attributes = '{may_skip}', \
         auto_learn_skip_rules = {auto_learn}, skip_path_rules = '{rules}'"
    ))
    .await;

    Migrator::up(&connection, Some(1))
        .await
        .expect("the migration applies");

    let settings = db
        .texts(
            "SELECT concat_ws(' ', auto_learn_wildcards::text, (SELECT string_agg( \
             (rule ->> 'path') || (rule ->> 'attributes'), ' ' ORDER BY position) FROM \
             jsonb_array_elements(skip_path_rules) WITH ORDINALITY AS rules (rule, position))) \
             FROM task",
        )
        .await;
    db.finish().await;
    settings
}

#[tokio::test]
async fn rules_get_the_wildcards_of_their_task_and_never_allow_new_skips_without_any() {
    let rules = r#"[{"attributes": [], "path": "docs", "rule": "ignore_path_changes"},
        {"path": "web", "rule": "ignore_path_changes"},
        {"attributes": ["checks.vm"], "path": "src", "rule": "ignore_path_changes"},
        {"attributes": ["checks.vm"], "path": "nix",
         "rule": "always_build_attribute_on_path_change"}]"#;

    assert_eq!(
        settings_after_migration("{checks.*,!checks.lint}", true, rules).await,
        [
            r#"{checks.*,!checks.lint} docs["checks.*", "!checks.lint"] web["checks.*", "!checks.lint"] src["checks.vm"] nix["checks.vm"]"#
        ]
    );
    assert_eq!(
        settings_after_migration("{checks.*}", false, rules).await,
        [r#"{} docs["checks.*"] web["checks.*"] src["checks.vm"] nix["checks.vm"]"#]
    );
    assert_eq!(
        settings_after_migration("{}", true, rules).await,
        [r#"{} nix["checks.vm"]"#]
    );
    assert_eq!(
        settings_after_migration("{checks.*}", true, "[]").await,
        ["{checks.*}"]
    );
}
