/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::EvaluationId;
use gradient_fixtures::shape::shape;
use gradient_test_support::state::TestState;
use serde_json::{Value, json};

const APP: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1-app.drv";

#[tokio::test]
async fn a_finished_build_reports_the_compile_cache_to_every_evaluation_that_uses_its_result() {
    for (status, expected) in [
        (BuildStatus::Completed, true),
        (BuildStatus::Building, false),
        (BuildStatus::FailedPermanent, false),
    ] {
        let (with_switch, without_switch) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = shape()
            .evaluation(with_switch)
            .evaluation_status(EvaluationStatus::Building)
            .task_option(|task| task.enable_compile_cache = true)
            .derivation(APP)
            .job()
            .build_status(status)
            .evaluation(without_switch)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(APP)
            .job()
            .into_database()
            .await;
        db.execute("UPDATE project SET public = true").await;
        db.execute("UPDATE derivation_build SET used_compile_cache = true")
            .await;
        let server = TestState::new().web_db(db.connection()).server();

        for evaluation in [with_switch, without_switch] {
            let build = db.job(evaluation, APP).await.expect("the app has a build");
            let list = server
                .get(&format!("/api/v1/evals/{evaluation}/builds"))
                .await;
            list.assert_status_ok();
            let single = server.get(&format!("/api/v1/builds/{}", build.id)).await;
            single.assert_status_ok();

            assert_eq!(
                list.json::<Value>()["message"]["builds"][0]["used_compile_cache"],
                json!(expected),
                "{status:?} in the list"
            );
            assert_eq!(
                single.json::<Value>()["message"]["used_compile_cache"],
                json!(expected),
                "{status:?} alone"
            );
        }
        db.finish().await;
    }
}
