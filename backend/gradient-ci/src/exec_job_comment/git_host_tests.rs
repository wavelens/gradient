/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;
use crate::actions::encrypt_secret_with_file;
use crate::actions::tests::fixtures::make_ci_context_from_worker_and_web_databases;
use gradient_db::rows;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::git_host_connection;
use gradient_fixtures::database::TestDatabase;
use gradient_types::{EExecAppComment, EExecJob, EvaluationId, ExecJobId, GitHostConnectionId};
use std::io::Write as _;
use std::sync::Arc;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct PullRequestWithTwoJobs {
    db: TestDatabase,
    git_host: MockServer,
    ctx: CiContext,
    key: ExecAppCommentKey,
    older_job: ExecJobId,
    newer_job: ExecJobId,
    _crypt_file: tempfile::NamedTempFile,
}

async fn job_of(db: &TestDatabase, evaluation: EvaluationId) -> ExecJobId {
    db.execute(&format!(
        "INSERT INTO exec_job (id, evaluation, entry_point, program_derivation, requirement, \
         spec, retries_left, status, created_at) \
         SELECT gen_random_uuid(), e.evaluation, e.id, e.derivation, '{{}}'::jsonb, '{{}}'::jsonb, \
         3, 0, now() AT TIME ZONE 'UTC' FROM entry_point e WHERE e.evaluation = '{evaluation}'"
    ))
    .await;
    db.rows::<EExecJob>()
        .await
        .into_iter()
        .find(|job| job.evaluation == evaluation)
        .expect("the job")
        .id
}

async fn pull_request_with_two_jobs() -> PullRequestWithTwoJobs {
    let [older, newer] = [EvaluationId::now_v7(), EvaluationId::now_v7()];
    let git_host = MockServer::start().await;
    let program = format!("{}-program.drv", "a".repeat(32));
    let db = gradient_fixtures::shape::shape()
        .evaluation(older)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(&program)
        .entry_point("program")
        .evaluation(newer)
        .same_task_as(older)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(&program)
        .entry_point("program")
        .into_database()
        .await;
    let conn = db.connection();
    db.execute(&format!(
        "UPDATE evaluation SET branch = 'pull/7', \
         created_at = created_at - CASE WHEN id = '{older}' THEN interval '1 hour' ELSE interval '0' END"
    ))
    .await;

    let mut crypt_file = tempfile::NamedTempFile::new().expect("crypt file");
    crypt_file
        .write_all(b"test-secret-key-32-bytes-padding!")
        .expect("write crypt file");
    let mut ctx = make_ci_context_from_worker_and_web_databases(conn.clone(), conn.clone());
    let mut config = (*ctx.db.config).clone();
    config.secrets.crypt_file = crypt_file.path().to_string_lossy().into_owned();
    ctx.db.config = Arc::new(config);
    let token = encrypt_secret_with_file(&ctx.db.config.secrets.crypt_file, "token")
        .expect("encrypt the access token");
    let task = db.task_of(older).await;
    let task_row = by_id::<ETask, _>(&conn, task)
        .await
        .expect("load the task")
        .expect("the task");
    let connection = rows::insert::<git_host_connection::Entity, _>(
        &conn,
        git_host_connection::Model {
            id: GitHostConnectionId::now_v7(),
            project: Some(task_row.project),
            name: "gitea".into(),
            display_name: "Gitea".into(),
            git_host_type: gradient_types::GitHostType::Gitea,
            base_url: Some(git_host.uri()),
            access_token: Some(token),
            reports_status: true,
            created_by: task_row.created_by,
            created_at: gradient_fixtures::test_date(),
            ..Default::default()
        },
    )
    .await
    .expect("the connection to the Git host");
    db.execute(&format!(
        "UPDATE task SET git_host_connection = '{}', repository = '{}/acme/infra', \
         report_status = false WHERE id = '{task}'",
        connection.id,
        git_host.uri()
    ))
    .await;

    PullRequestWithTwoJobs {
        older_job: job_of(&db, older).await,
        newer_job: job_of(&db, newer).await,
        key: ExecAppCommentKey {
            task,
            pr_number: 7,
            entry_point_name: "program".into(),
        },
        db,
        git_host,
        ctx,
        _crypt_file: crypt_file,
    }
}

impl PullRequestWithTwoJobs {
    async fn answer_new_comments_with(&self, response: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path("/api/v1/repos/acme/infra/issues/7/comments"))
            .respond_with(response)
            .expect(1)
            .mount(&self.git_host)
            .await;
    }

    async fn write(&self, job: ExecJobId, text: &str) {
        comments::save_latest(&self.db.connection(), job, text)
            .await
            .expect("the saved text");
    }

    async fn post_or_edit(&self) -> Result<()> {
        post_or_edit_exec_job_comment(&self.ctx, &self.key).await
    }

    async fn last_sent_body(&self) -> String {
        let requests = self.git_host.received_requests().await.expect("requests");
        String::from_utf8(requests.last().expect("a request").body.clone()).expect("UTF-8")
    }
}

#[tokio::test]
async fn a_newer_text_edits_the_same_comment_after_the_delay_and_an_older_job_never_wins() {
    let pr = pull_request_with_two_jobs().await;
    pr.answer_new_comments_with(
        ResponseTemplate::new(201).set_body_json(serde_json::json!({ "id": 55 })),
    )
    .await;
    Mock::given(method("PATCH"))
        .and(path("/api/v1/repos/acme/infra/issues/comments/55"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": 55 })))
        .expect(1)
        .mount(&pr.git_host)
        .await;

    pr.write(pr.older_job, "first text").await;
    pr.post_or_edit().await.expect("the new comment");
    assert!(pr.last_sent_body().await.contains("first text"));

    pr.write(pr.newer_job, "second text").await;
    pr.write(pr.older_job, "late text").await;
    let too_soon = pr.post_or_edit().await.expect_err("a wait");
    assert!(too_soon.is::<CommentEditedTooSoon>(), "{too_soon:#}");

    pr.db
        .execute("UPDATE exec_app_comment SET last_request_at = last_request_at - interval '10 s'")
        .await;
    pr.post_or_edit().await.expect("the edited comment");
    assert!(pr.last_sent_body().await.contains("second text"));

    let comments = pr.db.rows::<EExecAppComment>().await;
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].comment_id, Some(55));
    pr.git_host.verify().await;
    pr.db.finish().await;
}

#[tokio::test]
async fn a_rejected_comment_also_starts_the_delay() {
    let pr = pull_request_with_two_jobs().await;
    pr.answer_new_comments_with(ResponseTemplate::new(403))
        .await;
    pr.write(pr.newer_job, "text").await;

    let rejected = pr.post_or_edit().await.expect_err("a rejection");
    assert!(!rejected.is::<CommentEditedTooSoon>(), "{rejected:#}");
    let too_soon = pr.post_or_edit().await.expect_err("a wait");
    assert!(too_soon.is::<CommentEditedTooSoon>(), "{too_soon:#}");

    pr.git_host.verify().await;
    pr.db.finish().await;
}
