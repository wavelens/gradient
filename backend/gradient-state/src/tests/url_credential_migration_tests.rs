/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::postgres_state_apply_account_identity_tests::TemporaryCredentialsDirectoryAndCryptSecretWithStateApply;
use crate::url_credential_migration::move_credentials_from_urls;
use gradient_db::project_git_https_credentials as credentials;
use gradient_db::rows::insert;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_types::*;
use sea_orm::{DatabaseConnection, TransactionTrait};
use std::io::Write as _;
use std::sync::{Arc, Mutex};

const TOKEN: &str = "glpat-Zk3vQ81xYt";

#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLogs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

struct Fixture {
    db: TestDatabase,
    connection: DatabaseConnection,
    crypt: tempfile::NamedTempFile,
}

impl Fixture {
    async fn new() -> Self {
        let db = TestDatabase::create().await;
        let connection = db.connection();
        insert::<EUser, _>(&connection, rows::user()).await.unwrap();
        insert::<EProject, _>(&connection, rows::project())
            .await
            .unwrap();
        let mut crypt = tempfile::NamedTempFile::new().unwrap();
        crypt
            .write_all(b"0123456789abcdef0123456789abcdef")
            .unwrap();
        Self {
            db,
            connection,
            crypt,
        }
    }

    fn crypt_file(&self) -> &str {
        self.crypt.path().to_str().unwrap()
    }

    async fn task(&self, name: &str, repository: &str) -> TaskId {
        let task = MTask {
            id: TaskId::now_v7(),
            name: name.into(),
            repository: repository.into(),
            ..rows::task()
        };
        insert::<ETask, _>(&self.connection, task).await.unwrap().id
    }

    async fn input_override(&self, task: TaskId, url: &str) -> FlakeInputOverrideId {
        let row = MTaskFlakeInputOverride {
            id: FlakeInputOverrideId::now_v7(),
            task,
            input_name: "nixpkgs".into(),
            url: Some(url.into()),
            created_at: now(),
            updated_at: now(),
        };
        insert::<ETaskFlakeInputOverride, _>(&self.connection, row)
            .await
            .unwrap()
            .id
    }

    async fn evaluation(
        &self,
        task: TaskId,
        repository: &str,
        base_repository: Option<&str>,
    ) -> EvaluationId {
        let commit = insert::<ECommit, _>(&self.connection, rows::build_request_commit())
            .await
            .unwrap();
        let evaluation = MEvaluation {
            repository: repository.into(),
            base_repository: base_repository.map(Into::into),
            branch: format!("branch-{}", base_repository.is_some()),
            ..rows::queued_evaluation(task, commit.id)
        };
        insert::<EEvaluation, _>(&self.connection, evaluation)
            .await
            .unwrap()
            .id
    }

    async fn stored_by_user(&self, host: &str, username: &str, password: &str) {
        let encrypted = gradient_sources::encrypt_secret(self.crypt_file(), password).unwrap();
        credentials::upsert(
            &self.connection,
            rows::project().id,
            host,
            username,
            encrypted,
            None,
            false,
        )
        .await
        .unwrap();
    }

    async fn run(&self) -> String {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let transaction = self.connection.begin().await.unwrap();
        move_credentials_from_urls(&transaction, self.crypt_file())
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        String::from_utf8(logs.0.lock().unwrap().clone()).unwrap()
    }

    async fn repository(&self, task: TaskId) -> String {
        self.db.find::<ETask>(task).await.unwrap().repository
    }

    async fn logins(&self) -> Vec<(String, String, String, bool)> {
        credentials::list(&self.connection, rows::project().id)
            .await
            .unwrap()
            .into_iter()
            .map(|row| {
                let password = gradient_sources::decrypt_secret(self.crypt_file(), &row.password)
                    .unwrap()
                    .expose()
                    .to_owned();
                (
                    row.host,
                    row.username,
                    password,
                    row.taken_from_repository_address,
                )
            })
            .collect()
    }
}

fn moved(host: &str, username: &str, password: &str) -> (String, String, String, bool) {
    (host.into(), username.into(), password.into(), true)
}

#[tokio::test]
async fn login_moves_out_of_task_override_and_evaluations_and_never_reaches_the_log() {
    let fixture = Fixture::new().await;
    let with_login = format!("https://bot:{TOKEN}@gitlab.example/acme/app?dir=nix");
    let task = fixture.task("app", &with_login).await;
    let override_url = format!("git+https://bot:{TOKEN}@gitlab.example/acme/lib?ref=main");
    let input = fixture.input_override(task, &override_url).await;
    let push = fixture.evaluation(task, &with_login, None).await;
    let fork = "https://gitlab.example/fork/app";
    let pull_request = fixture.evaluation(task, fork, Some(&with_login)).await;
    let clean = fixture
        .task("clean", "https://gitlab.example/acme/clean")
        .await;

    let log = fixture.run().await;

    let without_login = "https://gitlab.example/acme/app?dir=nix";
    assert_eq!(fixture.repository(task).await, without_login);
    assert_eq!(
        fixture.repository(clean).await,
        "https://gitlab.example/acme/clean"
    );
    let input = fixture
        .db
        .find::<ETaskFlakeInputOverride>(input)
        .await
        .unwrap();
    assert_eq!(
        input.url.as_deref(),
        Some("git+https://gitlab.example/acme/lib?ref=main")
    );
    let push = fixture.db.find::<EEvaluation>(push).await.unwrap();
    assert_eq!(push.repository, without_login);
    let pull_request = fixture.db.find::<EEvaluation>(pull_request).await.unwrap();
    assert_eq!(pull_request.repository, fork);
    assert_eq!(pull_request.base_repository.as_deref(), Some(without_login));
    assert_eq!(
        fixture.logins().await,
        [moved("gitlab.example", "bot", TOKEN)]
    );
    assert!(log.contains("Moved the login"), "{log}");
    assert!(!log.contains(TOKEN), "{log}");
    assert!(
        fixture
            .db
            .columns_containing(&TOKEN["glpat-".len()..])
            .await
            .is_empty(),
        "a login stayed readable in the database"
    );
    fixture.db.finish().await;
}

#[tokio::test]
async fn login_set_by_a_user_wins_over_the_login_in_the_url() {
    let fixture = Fixture::new().await;
    fixture
        .stored_by_user("gitlab.example", "deploy", "kept")
        .await;
    let task = fixture
        .task(
            "app",
            &format!("https://bot:{TOKEN}@gitlab.example/acme/app"),
        )
        .await;

    fixture.run().await;

    assert_eq!(
        fixture.repository(task).await,
        "https://gitlab.example/acme/app"
    );
    assert_eq!(
        fixture.logins().await,
        [(
            "gitlab.example".into(),
            "deploy".into(),
            "kept".into(),
            false
        )]
    );
    fixture.db.finish().await;
}

#[tokio::test]
async fn urls_whose_login_has_no_single_place_stay_and_are_named_without_the_login() {
    let fixture = Fixture::new().await;
    let kept = [
        format!("https://one:{TOKEN}@gitlab.example/acme/a"),
        format!("https://two:{TOKEN}@gitlab.example/acme/b"),
        format!("http://bot:{TOKEN}@plain.example/acme/c"),
        format!("https://bot:{TOKEN}@[2001:db8::1]/acme/d"),
    ];
    let mut tasks = Vec::new();
    for (index, url) in kept.iter().enumerate() {
        tasks.push(fixture.task(&format!("task-{index}"), url).await);
    }

    let log = fixture.run().await;

    for (task, url) in tasks.iter().zip(&kept) {
        assert_eq!(&fixture.repository(*task).await, url);
        assert!(log.contains(&task.to_string()), "{log}");
    }
    assert!(fixture.logins().await.is_empty());
    assert!(!log.contains(TOKEN), "{log}");
    fixture.db.finish().await;
}

#[tokio::test]
async fn tarball_override_keeps_its_login() {
    let fixture = Fixture::new().await;
    let task = fixture.task("app", "https://gitlab.example/acme/app").await;
    let url = format!("https://bot:{TOKEN}@files.example/input.tar.gz");
    let input = fixture.input_override(task, &url).await;

    let log = fixture.run().await;

    let row = fixture
        .db
        .find::<ETaskFlakeInputOverride>(input)
        .await
        .unwrap();
    assert_eq!(row.url, Some(url));
    assert!(log.contains("files.example"), "{log}");
    assert!(!log.contains(TOKEN), "{log}");
    fixture.db.finish().await;
}

#[tokio::test]
async fn token_without_password_and_encoded_characters_are_understood() {
    let fixture = Fixture::new().await;
    fixture
        .task("token", &format!("https://{TOKEN}@gitlab.example/acme/a"))
        .await;
    fixture
        .task("encoded", "https://u%40x:p%3Aw@git.example:8443/acme/b")
        .await;
    let name_only = fixture
        .task("name", "https://dennis@other.example/acme/c")
        .await;
    let ssh = fixture
        .task("ssh", "ssh://git:unused@ssh.example/acme/d")
        .await;

    fixture.run().await;

    let mut logins = fixture.logins().await;
    logins.sort();
    assert_eq!(logins.len(), 2);
    assert_eq!(logins[0].1, "u@x");
    assert_eq!(logins[0].2, "p:w");
    assert_eq!(logins[1], moved("gitlab.example", "x-access-token", TOKEN));
    assert_eq!(
        fixture.repository(name_only).await,
        "https://other.example/acme/c"
    );
    assert_eq!(
        fixture.repository(ssh).await,
        "ssh://git@ssh.example/acme/d"
    );
    fixture.db.finish().await;
}

#[tokio::test]
async fn state_file_that_still_holds_the_login_rotates_the_moved_credential() {
    let db = TestDatabase::create().await;
    let connection = db.connection();
    insert::<ERole, _>(&connection, rows::admin_role())
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");
    let file = |token: &str| {
        serde_json::json!({
            "users": { "admin": { "username": "admin", "name": "Admin", "email": "admin@x.io" } },
            "projects": { "acme": {
                "name": "acme", "display_name": "ACME", "private_key_file": "k",
                "public": false, "created_by": "admin"
            } },
            "tasks": { "app": {
                "name": "app", "project": "acme", "display_name": "App", "wildcard": ["*"],
                "repository": format!("https://bot:{token}@gitlab.example/acme/app"),
                "created_by": "admin"
            } }
        })
        .to_string()
    };
    state
        .apply(&connection, &file("first-value"), false)
        .await
        .unwrap();
    let first = db.rows::<EProjectGitHttpsCredential>().await;

    state
        .apply(&connection, &file("first-value"), false)
        .await
        .unwrap();
    let unchanged = db.rows::<EProjectGitHttpsCredential>().await;
    state
        .apply(&connection, &file("second-value"), false)
        .await
        .unwrap();
    let rotated = db.rows::<EProjectGitHttpsCredential>().await;

    assert_eq!(first.len(), 1);
    assert_eq!(first, unchanged);
    assert_eq!(rotated.len(), 1);
    assert_ne!(rotated[0].password, first[0].password);
    assert_eq!(
        db.rows::<ETask>().await[0].repository,
        "https://gitlab.example/acme/app"
    );
    db.finish().await;
}
