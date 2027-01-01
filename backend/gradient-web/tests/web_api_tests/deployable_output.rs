/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::EvaluationId;
use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};
use gradient_fixtures::shape::shape;
use gradient_test_support::state::TestState;
use gradient_test_support::web::make_token;
use gradient_types::SessionId;
use serde_json::{Value, json};
use std::sync::Arc;

const SYSTEM: &str = "nixosConfigurations.web.config.system.build.toplevel";

#[tokio::test]
async fn unmerged_pull_request_never_becomes_the_deployable_output() {
    let (merged, proposed) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let mut declared = shape();
    for (id, branch, output, minutes) in [
        (merged, "refs/heads/main", EXAMPLE_STORED_HASH.to_owned(), 0),
        (proposed, "pull/1", "b".repeat(32), 1),
    ] {
        declared = declared
            .evaluation(id)
            .same_task_as(merged)
            .repository("https://git.example/systems.git")
            .commit_hash(&[0x11; 20])
            .evaluation_status(EvaluationStatus::Completed)
            .evaluation_option(|e| {
                e.branch = branch.into();
                e.commit_was_branch_head = true;
                e.wildcard = SYSTEM.into();
                e.created_at += chrono::Duration::minutes(minutes);
            })
            .derivation(&format!("{output}-system.drv"))
            .output(&output)
            .build_status(BuildStatus::Completed)
            .job()
            .entry_point(SYSTEM);
    }
    let test_db = declared.into_database().await;
    let project = test_db.project_of(merged).await;
    test_db
        .execute(&format!(
            "UPDATE project SET public = true WHERE id = '{project}'"
        ))
        .await;
    let db = test_db.connection();
    let project = test_db
        .find::<gradient_entity::project::Entity>(project)
        .await
        .expect("project");
    let task = test_db
        .find::<gradient_entity::task::Entity>(test_db.task_of(merged).await)
        .await
        .expect("task");
    let session_id = SessionId::now_v7();
    gradient_db::rows::insert::<gradient_entity::session::Entity, _>(
        &db,
        gradient_fixtures::rows::live_session(session_id),
    )
    .await
    .expect("session");
    let server = TestState::new()
        .web_db(db)
        .store_path_mapping(Arc::new(RotatedHashMapping))
        .server();

    let res = server
        .get(&format!(
            "/api/v1/tasks/{}/{}/deployable-builds?branch=main&attribute={SYSTEM}",
            project.name, task.name
        ))
        .add_header(
            "Authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    let run = json!({
        "evaluation": merged,
        "evaluation_status": "Completed",
        "commit": "11".repeat(20),
        "build_status": "Completed",
        "store_path": format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-system"),
    });
    assert_eq!(
        body["message"],
        json!({ "newest": run, "deployable": run, "newer_run_in_progress": false })
    );
    drop(server);
    test_db.finish().await;
}
