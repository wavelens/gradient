/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;
use crate::actions::encrypt_secret_with_file;
use crate::actions::tests::fixtures::make_ci_context_from_worker_and_web_databases;
use gradient_db::git_host_connection_repository_grants::{
    NewGitHostConnectionRepositoryGrant, insert,
};
use gradient_db::rows;
use gradient_entity::{commit, evaluation, git_host_connection, project, task, team, user};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::user_id;
use std::io::Write as _;

#[tokio::test]
async fn reporter_for_task_with_an_instance_connection_exists_only_after_a_repository_grant() {
    let database = TestDatabase::create().await;
    let db = database.connection();
    rows::insert::<user::Entity, _>(&db, gradient_fixtures::rows::user())
        .await
        .expect("user");
    rows::insert::<team::Entity, _>(&db, gradient_fixtures::rows::team())
        .await
        .expect("team");
    let project = rows::insert::<project::Entity, _>(&db, gradient_fixtures::rows::project())
        .await
        .expect("project");
    let mut crypt_file = tempfile::NamedTempFile::new().expect("crypt file");
    crypt_file
        .write_all(b"test-secret-key-32-bytes-padding!")
        .expect("write crypt file");
    let mut ctx = make_ci_context_from_worker_and_web_databases(db.clone(), db.clone());
    let mut config = (*ctx.db.config).clone();
    config.secrets.crypt_file = crypt_file.path().to_string_lossy().into_owned();
    ctx.db.config = Arc::new(config);
    let access_token = encrypt_secret_with_file(&ctx.db.config.secrets.crypt_file, "token")
        .expect("encrypt access token");
    let connection = rows::insert::<git_host_connection::Entity, _>(
        &db,
        git_host_connection::Model {
            id: GitHostConnectionId::now_v7(),
            name: "instance-github".into(),
            display_name: "GitHub".into(),
            git_host_type: GitHostType::GitHub,
            reports_status: true,
            access_token: Some(access_token),
            created_by: user_id(),
            created_at: gradient_fixtures::test_date(),
            ..Default::default()
        },
    )
    .await
    .expect("instance connection");
    let task = rows::insert::<task::Entity, _>(
        &db,
        task::Model {
            project: project.id,
            repository: "https://github.com/acme/infra".into(),
            git_host_connection: Some(connection.id),
            report_status: true,
            ..gradient_fixtures::rows::task()
        },
    )
    .await
    .expect("task");

    assert!(
        reporter_for_task(&ctx, task.id)
            .await
            .expect("lookup")
            .is_none()
    );

    insert(
        &db,
        NewGitHostConnectionRepositoryGrant {
            connection: connection.id,
            project: project.id,
            repository_owner: "acme",
            repository_name: Some("infra"),
            source: RepositoryGrantSource::Admin,
            created_by: Some(user_id()),
        },
    )
    .await
    .expect("grant");
    assert!(
        reporter_for_task(&ctx, task.id)
            .await
            .expect("lookup")
            .is_some()
    );
    database.finish().await;
}

#[derive(Debug, Default)]
struct GitlabPickingNewestPipeline {
    sent: std::sync::Mutex<Vec<Option<i64>>>,
}

#[async_trait::async_trait]
impl CiReporter for GitlabPickingNewestPipeline {
    async fn report(&self, report: &CiReport) -> Result<Option<CommitStatusId>> {
        let mut sent = self.sent.lock().unwrap();
        sent.push(report.gitlab_pipeline_id);
        let newest_pipeline = 41 + i64::try_from(sent.len()).unwrap();
        Ok(report
            .gitlab_pipeline_id
            .is_none()
            .then_some(CommitStatusId::AllStatusesPipelineId(newest_pipeline)))
    }
}

fn status(context: &str) -> CiReport {
    CiReport {
        owner: "group".into(),
        repo: "app".into(),
        sha: "abc".into(),
        context: context.into(),
        status: CiStatus::Pending,
        description: None,
        details_url: None,
        existing_check_id: None,
        gitlab_pipeline_id: None,
        requested_actions: Vec::new(),
    }
}

#[tokio::test]
async fn batch_posts_keep_first_pipeline_id() {
    let database = TestDatabase::create().await;
    let db = database.connection();
    rows::insert::<user::Entity, _>(&db, gradient_fixtures::rows::user())
        .await
        .expect("user");
    rows::insert::<team::Entity, _>(&db, gradient_fixtures::rows::team())
        .await
        .expect("team");
    let project = rows::insert::<project::Entity, _>(&db, gradient_fixtures::rows::project())
        .await
        .expect("project");
    let task = rows::insert::<task::Entity, _>(
        &db,
        task::Model {
            project: project.id,
            ..gradient_fixtures::rows::task()
        },
    )
    .await
    .expect("task");
    let commit =
        rows::insert::<commit::Entity, _>(&db, gradient_fixtures::rows::build_request_commit())
            .await
            .expect("commit");
    let evaluation = rows::insert::<evaluation::Entity, _>(
        &db,
        gradient_fixtures::rows::queued_evaluation(task.id, commit.id),
    )
    .await
    .expect("evaluation");
    let ctx = make_ci_context_from_worker_and_web_databases(db.clone(), db.clone());
    let check = CommitStatusCheckWithIds::Evaluation {
        evaluation: evaluation.id,
    };
    let gitlab = GitlabPickingNewestPipeline::default();

    post_reports(&ctx, &gitlab, &[status("a"), status("b")], Some(&check))
        .await
        .expect("first batch");
    post_reports(&ctx, &gitlab, &[status("c")], Some(&check))
        .await
        .expect("batch from a stale evaluation read");

    assert_eq!(*gitlab.sent.lock().unwrap(), [None, Some(42), None]);
    let stored = by_id::<evaluation::Entity, _>(&db, evaluation.id)
        .await
        .expect("load evaluation")
        .expect("evaluation");
    assert_eq!(stored.gitlab_pipeline_id, Some(42));
    database.finish().await;
}
