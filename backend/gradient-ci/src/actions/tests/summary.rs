/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::fixtures::{make_ctx, make_ctx_with, make_ctx_with_database_connection, run};
use crate::actions::summary::EventSummary;
use gradient_fixtures::mock::mock_db;
use gradient_fixtures::shape::shape;
use gradient_types::events::release::CollectionFinished;
use gradient_types::{
    EProductRelease, EvaluationId, MCommit, MEvaluation, MProject, MTask, ProjectId, TaskId,
};
use serde_json::json;
use uuid::Uuid;

fn build_failed() -> EventSummary {
    EventSummary {
        event: "build.failed".into(),
        id: "b-1".into(),
        status: "failed".into(),
        time: "2026-10-02T12:00:00Z".into(),
        project: Some("web".into()),
        task: Some("app".into()),
        commit: Some("3f9c2ab".into()),
        derivation: Some("hello-2.12.1".into()),
        link: Some("https://ci.example/project/web/log/e-1".into()),
        sentence: None,
    }
}

#[test]
fn subject_fills_placeholders_from_names() {
    let s = build_failed();
    assert_eq!(s.subject(None), "[Gradient] build.failed: app");
    assert_eq!(
        s.subject(Some("{project}/{task} {status} {id}")),
        "web/app failed b-1"
    );
}

#[test]
fn mail_body_keeps_event_and_time() {
    let body = build_failed().mail_body();
    assert!(body.starts_with("web/app: hello-2.12.1 failed on 3f9c2ab\n"));
    assert!(body.contains("Event: build.failed\n"));
    assert!(body.contains("Time: 2026-10-02T12:00:00Z\n"));
    assert!(body.contains("Link: https://ci.example/project/web/log/e-1\n"));
}

#[test]
fn test_fire_payload_reads_names_from_content() {
    run(async {
        let envelope = json!({
            "event": "evaluation.completed",
            "at": "2026-10-02T12:00:00Z",
            "content": {
                "project": "web", "task": "app",
                "sha": "0000000000000000000000000000000000000000",
                "link": "https://gradient.example/tasks/web/app",
            },
        });
        let s = EventSummary::resolve(&make_ctx(), "evaluation.completed", &envelope)
            .await
            .unwrap();
        assert!(s.mail_body().starts_with("web/app completed on 0000000\n"));
        assert!(
            s.mail_body()
                .contains("Link: https://gradient.example/tasks/web/app\n")
        );
    });
}

#[test]
fn status_spells_out_the_event_suffix() {
    run(async {
        let envelope = json!({ "at": "t", "content": {} });
        let s = EventSummary::resolve(
            &make_ctx(),
            "fork_pull_request_approval.needs_maintainer_approval",
            &envelope,
        )
        .await
        .unwrap();
        assert_eq!(s.status, "needs maintainer approval");
        assert!(s.mail_body().starts_with(
            "fork_pull_request_approval.needs_maintainer_approval needs maintainer approval\n"
        ));
    });
}

#[test]
fn build_event_resolves_names_commit_and_link_from_the_evaluation() {
    run(async {
        let evaluation_id = EvaluationId::now_v7();
        let task = TaskId::now_v7();
        let project = ProjectId::now_v7();
        let db = mock_db()
            .append_query_results([vec![MEvaluation {
                id: evaluation_id,
                task: Some(task),
                ..Default::default()
            }]])
            .append_query_results([vec![MTask {
                id: task,
                project,
                name: "app".into(),
                ..Default::default()
            }]])
            .append_query_results([vec![MCommit {
                hash: vec![0x3f, 0x9c, 0x2a, 0xb1],
                ..Default::default()
            }]])
            .append_query_results([vec![MProject {
                id: project,
                name: "web".into(),
                ..Default::default()
            }]]);
        let ctx = make_ctx_with(db);
        let envelope = json!({
            "at": "t",
            "content": {
                "build_id": "b-1",
                "evaluation_id": evaluation_id.to_string(),
                "derivation_path": "/nix/store/0c3xq5ka1w7zwh4v4qg0j3jxj7y5l6z2-hello-2.12.1.drv",
            },
        });
        let s = EventSummary::resolve(&ctx, "build.failed", &envelope)
            .await
            .unwrap();
        assert_eq!(s.id, "b-1");
        assert!(
            s.mail_body()
                .starts_with("web/app: hello-2.12.1 failed on 3f9c2ab\n")
        );
        assert_eq!(
            s.link,
            Some(format!(
                "{}/project/web/log/{evaluation_id}",
                ctx.db.config.server.frontend_url
            ))
        );
    });
}

#[test]
fn collected_evaluation_still_yields_a_message() {
    run(async {
        let db = mock_db().append_query_results([Vec::<MEvaluation>::new()]);
        let envelope = json!({
            "at": "t",
            "content": { "evaluation_id": Uuid::now_v7().to_string() },
        });
        let s = EventSummary::resolve(&make_ctx_with(db), "evaluation.failed", &envelope)
            .await
            .unwrap();
        assert!(s.mail_body().starts_with("evaluation.failed failed\n"));
        assert_eq!(s.link, None);
    });
}

#[test]
fn plain_names_scope_derivation_status_and_commit() {
    assert_eq!(
        build_failed().plain(),
        "web/app: hello-2.12.1 failed on 3f9c2ab\nhttps://ci.example/project/web/log/e-1"
    );
}

#[test]
fn html_links_and_escapes() {
    let mut s = build_failed();
    s.task = Some("<b>&app".into());
    assert_eq!(
        s.html(),
        "web/&lt;b&gt;&amp;app: hello-2.12.1 failed on 3f9c2ab<br>\
         <a href=\"https://ci.example/project/web/log/e-1\">View evaluation</a>"
    );
}

#[test]
fn quotes_are_escaped_for_html_only() {
    let mut s = build_failed();
    s.task = Some("a\"b".into());
    assert!(s.html().contains("web/a&quot;b:"));
    assert!(s.slack().contains("web/a\"b:"));
}

#[test]
fn slack_escapes_and_links() {
    let mut s = build_failed();
    s.task = Some("a<b>&c".into());
    assert_eq!(
        s.slack(),
        "web/a&lt;b&gt;&amp;c: hello-2.12.1 failed on 3f9c2ab \
         <https://ci.example/project/web/log/e-1|View evaluation>"
    );
}

#[test]
fn plain_text_keeps_markup_characters() {
    let mut s = build_failed();
    s.task = Some("a<b>&c".into());
    s.link = None;
    assert_eq!(s.plain(), "web/a<b>&c: hello-2.12.1 failed on 3f9c2ab");
}

#[tokio::test]
async fn a_mail_and_a_slack_action_name_product_version_question_count_and_link() {
    let evaluation = EvaluationId::now_v7();
    let db = shape().evaluation(evaluation).into_database().await;
    let release = db
        .insert_release_for_evaluation(evaluation, Some("2.5.0"))
        .await;
    db.execute("UPDATE product SET name = 'gateway & co'").await;
    let release = db.find::<EProductRelease>(release).await.expect("release");
    let ctx = make_ctx_with_database_connection(db.connection());
    let ready = CollectionFinished {
        release: release.id,
        product: release.product,
        version: release.version.clone(),
        project: db.project_of(evaluation).await,
        task: db.task_of(evaluation).await,
        link: "https://ci.example/release".into(),
        open_questions: 4,
        ..Default::default()
    };
    let summary = async |content: &CollectionFinished| {
        let envelope = json!({ "at": "2026-10-02T12:00:00Z", "content": content });
        EventSummary::resolve(&ctx, "release.collection_finished", &envelope)
            .await
            .expect("the summary")
    };
    let of_ready = summary(&ready).await;
    assert_eq!(
        of_ready.slack(),
        "SBOM of gateway &amp; co 2.5.0 is ready: 4 open questions <https://ci.example/release|Open release>"
    );
    assert_eq!(
        of_ready.html(),
        "SBOM of gateway &amp; co 2.5.0 is ready: 4 open questions<br><a href=\"https://ci.example/release\">Open release</a>"
    );
    assert_eq!(
        of_ready.subject(None),
        "[Gradient] SBOM of gateway & co 2.5.0 is ready: 4 open questions"
    );
    let body = of_ready.mail_body();
    assert!(body.starts_with("SBOM of gateway & co 2.5.0 is ready: 4 open questions\n"));
    assert!(body.contains("Link: https://ci.example/release\n"));
    let template = Some("{project}/{task} {status} {id}");
    let subject = of_ready.subject(template);
    assert!(subject.starts_with("project-") && subject.contains("/task-"));
    assert!(subject.ends_with(&format!(" ready {}", release.id)));

    let one = summary(&CollectionFinished {
        open_questions: 1,
        ..ready.clone()
    })
    .await;
    assert!(
        one.plain()
            .starts_with("SBOM of gateway & co 2.5.0 is ready: 1 open question\n")
    );
    let can_change = summary(&CollectionFinished {
        open_questions_can_change: true,
        ..ready.clone()
    })
    .await;
    assert!(can_change.plain().starts_with(
        "SBOM of gateway & co 2.5.0 is ready: 4 open questions. The number can still change. \
         The server couldn't read a lock file yet, or the reader of a lock file took too long\n"
    ));
    let unknown_package = async |all_packages_known, open_questions_can_change| {
        summary(&CollectionFinished {
            open_questions: 0,
            open_questions_can_change,
            all_packages_known,
            ..ready.clone()
        })
        .await
        .subject(None)
    };
    assert_eq!(
        unknown_package(true, false).await,
        "[Gradient] SBOM of gateway & co 2.5.0 is ready: 0 open questions"
    );
    assert_eq!(
        unknown_package(false, false).await,
        "[Gradient] SBOM of gateway & co 2.5.0 is ready: 0 open questions. \
         The SBOM is incomplete because at least one store path of the release has no known package"
    );
    assert!(!unknown_package(false, true).await.contains("incomplete"));
    let failed = summary(&CollectionFinished {
        failed: true,
        error: Some("gateway was not built".into()),
        ..ready
    })
    .await;
    assert!(
        failed
            .plain()
            .starts_with("SBOM of gateway & co 2.5.0 failed: gateway was not built\n")
    );
    assert!(failed.subject(template).contains(" failed "));
    db.finish().await;
}
