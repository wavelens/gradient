/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;

use chrono::{Duration, NaiveDateTime, Utc};
use gradient_entity::build_attempt::AttemptOutcome;
use gradient_entity::cluster_job::ClusterJobStatus;
use gradient_entity::ids::*;
use gradient_entity::phase_event::PhaseSubjectKind;
use gradient_entity::{
    api, cached_path, cli_device_authorization, cluster_member, dispatched_job, exec_job,
    exec_job_attempt, exec_job_phase, exec_job_token, git_host_connection, phase_event, project,
    project_user, role, session, task, team, team_project, team_user, user, worker_connection,
    worker_sample,
};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::user_id;
use gradient_fixtures::shape::shape;
use gradient_fixtures::test_date;
use gradient_report::{
    ExportAccess, ReportContext, ReportOptions, Row, TableSpec, eval_scope_tables, exec_tables,
    fetch_rows, generate_report, instance_tables,
};
use sea_orm::prelude::Uuid;
use sea_orm::sqlx::{AssertSqlSafe, Column, Executor, SqlSafeStr, Statement};
use sea_orm::{ActiveModelTrait, IntoActiveModel};

fn drv(letter: char, name: &str) -> String {
    format!("{}-{name}.drv", letter.to_string().repeat(32))
}

fn hash(letter: char) -> String {
    letter.to_string().repeat(32)
}

fn spec_named(name: &str) -> &'static TableSpec {
    all_specs()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no spec {name}"))
}

fn all_specs() -> impl Iterator<Item = &'static TableSpec> {
    eval_scope_tables()
        .iter()
        .chain(exec_tables())
        .chain(instance_tables())
}

async fn access_to(db: &TestDatabase, evaluation: EvaluationId) -> ExportAccess {
    ExportAccess {
        evaluation: evaluation.into(),
        project: db.rows::<project::Entity>().await[0].id.into(),
        superuser: false,
        readable_caches: Vec::new(),
    }
}

async fn exported(db: &TestDatabase, table: &str, access: &ExportAccess) -> Vec<Row> {
    fetch_rows(&db.connection(), spec_named(table), access)
        .await
        .unwrap_or_else(|e| panic!("{table}: {e:#}"))
}

async fn exported_column(
    db: &TestDatabase,
    table: &str,
    column: &str,
    evaluation: EvaluationId,
) -> BTreeSet<String> {
    let access = access_to(db, evaluation).await;
    exported_column_with(db, table, column, &access).await
}

async fn exported_column_with(
    db: &TestDatabase,
    table: &str,
    column: &str,
    access: &ExportAccess,
) -> BTreeSet<String> {
    let at = spec_named(table)
        .column_names()
        .position(|c| c == column)
        .unwrap_or_else(|| panic!("no column {table}.{column}"));
    exported(db, table, access)
        .await
        .into_iter()
        .filter_map(|row| row[at].clone())
        .collect()
}

fn ids<I: ToString>(ids: impl IntoIterator<Item = I>) -> BTreeSet<String> {
    ids.into_iter().map(|id| id.to_string()).collect()
}

fn hours_ago(hours: i64) -> NaiveDateTime {
    Utc::now().naive_utc() - Duration::hours(hours)
}

struct Seeded {
    db: TestDatabase,
    evaluation: EvaluationId,
    other_evaluation: EvaluationId,
    clusters: [ClusterJobId; 4],
}

async fn seed_evaluation_with_dependencies_clusters_and_secrets() -> Seeded {
    let (evaluation, other_evaluation) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let clusters = [(); 4].map(|()| ClusterJobId::now_v7());
    let cache = CacheId::now_v7();
    let (a, b, c, d) = (drv('a', "a"), drv('b', "b"), drv('c', "c"), drv('d', "d"));
    let db = shape()
        .evaluation(evaluation)
        .derivation(&a)
        .output(&hash('1'))
        .job()
        .entry_point("a")
        .depends_on(&b)
        .cached_path(&hash('1'), "a")
        .into_cache(cache)
        .with_legacy_cached_path_before_producer_tracking()
        .derivation(&b)
        .output(&hash('2'))
        .depends_on(&c)
        .derivation(&c)
        .output(&hash('3'))
        .eval_assignment()
        .cluster(
            clusters[0],
            false,
            1,
            ClusterJobStatus::Queued,
            0,
            test_date(),
        )
        .cluster(
            clusters[1],
            false,
            1,
            ClusterJobStatus::Queued,
            0,
            test_date(),
        )
        .cluster(
            clusters[2],
            false,
            1,
            ClusterJobStatus::Queued,
            0,
            test_date(),
        )
        .cluster(
            clusters[3],
            false,
            1,
            ClusterJobStatus::Queued,
            0,
            test_date(),
        )
        .evaluation_member_of(clusters[0], "eval", true, None)
        .derivation(&a)
        .build_member_of(clusters[1], "build", true, None)
        .evaluation(other_evaluation)
        .derivation(&a)
        .job()
        .attempt(AttemptOutcome::Built, None)
        .derivation(&d)
        .output(&hash('4'))
        .job()
        .cached_path(&hash('4'), "d")
        .into_cache(cache)
        .with_legacy_cached_path_before_producer_tracking()
        .evaluation_member_of(clusters[3], "eval", true, None)
        .into_database()
        .await;

    let exec = ExecJobId::now_v7();
    let entry_point = db.entry_points(evaluation).await[0].id;
    let assignment = db.rows::<dispatched_job::Entity>().await[0].id;
    let attempt = ExecJobAttemptId::now_v7();
    let rows = (
        exec_job::Model {
            id: exec,
            evaluation,
            entry_point,
            program_derivation: db.id_of(&a).await,
            requirement: serde_json::json!({
                "server_secrets": ["exec-server-secret-name"],
            }),
            spec: serde_json::json!({
                "env": {"TOKEN": "exec-env-secret"},
                "args": ["--key=exec-arg-secret"],
                "image": "kept",
                "program": "/nix/store/exec-program-secret",
                "sops": [{"path": "secrets/ci.yaml", "ciphertext": "exec-sops-ciphertext"}],
                "added_later": "exec-unlisted-secret",
            }),
            created_at: test_date(),
            ..Default::default()
        },
        exec_job_attempt::Model {
            id: attempt,
            exec_job: exec,
            assignment_id: assignment,
            worker: "w".into(),
            started_at: test_date(),
            ..Default::default()
        },
        exec_job_phase::Model {
            id: ExecJobPhaseId::now_v7(),
            exec_job: exec,
            attempt,
            name: "run".into(),
            payload: b"phase-payload-secret".to_vec(),
            finish_on_abort: false,
            created_at: test_date(),
        },
        cluster_member::Model {
            id: ClusterMemberId::now_v7(),
            cluster_job: clusters[2],
            role: "exec".into(),
            primary: true,
            exec_job: Some(exec),
            ..Default::default()
        },
    );
    let conn = db.connection();
    rows.0
        .into_active_model()
        .insert(&conn)
        .await
        .expect("exec job");
    rows.1
        .into_active_model()
        .insert(&conn)
        .await
        .expect("attempt");
    rows.2
        .into_active_model()
        .insert(&conn)
        .await
        .expect("phase");
    rows.3
        .into_active_model()
        .insert(&conn)
        .await
        .expect("member");

    let own_build = db.shared_build(&a).await.id;
    let other_job = db.job(other_evaluation, &a).await.expect("job").id;
    for (kind, subject) in [
        (PhaseSubjectKind::Build, Uuid::from(own_build)),
        (PhaseSubjectKind::Build, Uuid::from(other_job)),
        (PhaseSubjectKind::Evaluation, Uuid::from(evaluation)),
    ] {
        phase_event::Model {
            id: PhaseEventId::now_v7(),
            subject_kind: kind,
            subject_id: subject,
            at: test_date(),
            ..Default::default()
        }
        .into_active_model()
        .insert(&conn)
        .await
        .expect("phase event");
    }

    Seeded {
        db,
        evaluation,
        other_evaluation,
        clusters,
    }
}

#[tokio::test]
async fn export_rows_include_dependency_build_job_phase_path_and_cluster_member_rows_and_exclude_unrelated_evaluations()
 {
    let Seeded {
        db,
        evaluation,
        other_evaluation,
        clusters,
    } = seed_evaluation_with_dependencies_clusters_and_secrets().await;
    let (a, b, c, d) = (drv('a', "a"), drv('b', "b"), drv('c', "c"), drv('d', "d"));
    let own = ids([db.id_of(&a).await, db.id_of(&b).await]);

    assert_eq!(
        exported_column(&db, "derivation", "id", evaluation).await,
        own
    );
    assert_eq!(
        exported_column(&db, "derivation_build", "derivation", evaluation).await,
        own
    );
    assert_eq!(
        exported_column(&db, "derivation_output", "derivation", evaluation).await,
        own
    );
    assert!(!own.contains(&db.id_of(&c).await.to_string()));
    assert!(!own.contains(&db.id_of(&d).await.to_string()));

    let (a_id, b_id) = (db.id_of(&a).await, db.id_of(&b).await);
    db.execute(&format!(
        "UPDATE derivation_build SET last_unblocked_parent_id = '{a_id}' WHERE derivation = '{b_id}'"
    ))
    .await;
    assert_eq!(
        exported_column(
            &db,
            "derivation_build",
            "last_unblocked_parent_id",
            evaluation
        )
        .await,
        ids([a_id])
    );

    let jobs = ids([
        db.job(evaluation, &a).await.expect("own job").id,
        db.job(other_evaluation, &a).await.expect("other job").id,
    ]);
    assert_eq!(
        exported_column(&db, "build_job", "id", evaluation).await,
        jobs
    );

    let subjects = exported_column(&db, "phase_event", "subject_id", evaluation).await;
    assert_eq!(
        subjects,
        ids([
            Uuid::from(db.shared_build(&a).await.id),
            Uuid::from(evaluation)
        ])
    );

    assert_eq!(
        exported_column(&db, "cached_path", "hash", evaluation).await,
        ids([hash('1')])
    );
    db.execute(
        "INSERT INTO derivation_text (derivation, compressed_drv) \
         SELECT id, ''::bytea FROM derivation WHERE left(hash, 1) IN ('b', 'd')",
    )
    .await;
    assert_eq!(
        exported_column(&db, "derivation_text", "hash", evaluation).await,
        ids([hash('b')])
    );
    let own_cached_path = db
        .rows::<cached_path::Entity>()
        .await
        .into_iter()
        .filter(|path| path.hash == hash('1'))
        .map(|path| path.id)
        .collect::<Vec<_>>();
    assert_eq!(own_cached_path.len(), 1);
    assert_eq!(
        exported_column(&db, "cached_path_signature", "cached_path", evaluation).await,
        ids(own_cached_path)
    );

    let exported_clusters = ids(clusters[..3].iter().copied());
    assert_eq!(
        exported_column(&db, "cluster_job", "id", evaluation).await,
        exported_clusters
    );
    assert_eq!(
        exported_column(&db, "cluster_member", "cluster_job", evaluation).await,
        exported_clusters
    );
    db.finish().await;
}

#[tokio::test]
async fn exported_attempt_whose_job_was_deleted_names_no_job() {
    let (collected, kept) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let a = drv('a', "a");
    let db = shape()
        .evaluation(collected)
        .derivation(&a)
        .job()
        .attempt(AttemptOutcome::Built, None)
        .evaluation(kept)
        .derivation(&a)
        .job()
        .into_database()
        .await;
    let deleted_job = db.job(collected, &a).await.expect("collected job").id;
    db.execute(&format!("DELETE FROM build_job WHERE id = '{deleted_job}'"))
        .await;

    assert_eq!(
        exported_column(&db, "build_attempt", "id", kept).await,
        ids(db.attempts(&a).await.into_iter().map(|attempt| attempt.id))
    );
    assert_eq!(
        exported_column(&db, "build_attempt", "build_job", kept).await,
        BTreeSet::new()
    );
    assert_eq!(
        exported_column(&db, "build_job", "id", kept).await,
        ids([db.job(kept, &a).await.expect("kept job").id])
    );
    db.finish().await;
}

#[tokio::test]
async fn export_includes_drv_files_input_sources_and_edges_below_a_dependency_without_shared_build()
{
    let evaluation = EvaluationId::now_v7();
    let (a, b, c) = (drv('a', "a"), drv('b', "b"), drv('c', "c"));
    let source = format!("{}-fix.patch", hash('f'));
    let db = shape()
        .evaluation(evaluation)
        .derivation(&a)
        .job()
        .depends_on(&b)
        .derivation(&b)
        .drv_cached()
        .add_input_source_and_cache_path(&source)
        .depends_on(&c)
        .into_database()
        .await;
    let (a_id, b_id, c_id) = (db.id_of(&a).await, db.id_of(&b).await, db.id_of(&c).await);
    db.execute(&format!(
        "DELETE FROM derivation_build WHERE derivation = '{b_id}'"
    ))
    .await;

    assert_eq!(
        exported_column(&db, "derivation", "id", evaluation).await,
        ids([a_id, b_id, c_id])
    );
    assert_eq!(
        exported_column(&db, "derivation_dependency", "derivation", evaluation).await,
        ids([a_id, b_id])
    );
    assert_eq!(
        exported_column(&db, "derivation_input_source", "store_path", evaluation).await,
        BTreeSet::from([format!("/nix/store/{source}")])
    );
    assert_eq!(
        exported_column(&db, "cached_path", "hash", evaluation).await,
        BTreeSet::from([hash('b'), hash('f')])
    );
    db.finish().await;
}

async fn seed_credential_rows(db: &TestDatabase) -> Vec<String> {
    let conn = db.connection();
    let owner = user_id();
    let now = Utc::now().naive_utc();
    let attempt = db.rows::<exec_job_attempt::Entity>().await[0].id;
    let project = db.rows::<project::Entity>().await[0].id;
    let task = db.rows::<task::Entity>().await[0].id;
    let session = SessionId::now_v7();

    api::Model {
        id: ApiId::now_v7(),
        owned_by: Some(owner),
        name: "credential-api".into(),
        key: "credential-api-key".into(),
        last_used_at: now,
        created_at: now,
        ..Default::default()
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("api key");
    session::Model {
        id: session,
        user_id: owner,
        created_at: now,
        expires_at: now,
        last_used_at: now,
        user_agent: Some("credential-user-agent".into()),
        ip: Some("credential-session-ip".into()),
        ..Default::default()
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("session");
    cli_device_authorization::Model {
        id: CliDeviceAuthorizationId::now_v7(),
        device_code_hash: "credential-device-code-hash".into(),
        user_code: "credential-user-code".into(),
        user_id: Some(owner),
        approving_session_id: Some(session),
        created_at: now,
        expires_at: now,
        ..Default::default()
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("device authorization");
    git_host_connection::Model {
        id: GitHostConnectionId::now_v7(),
        project: Some(project),
        name: "credential-connection".into(),
        display_name: "credential-connection".into(),
        secret: Some("credential-webhook-secret".into()),
        access_token: Some("credential-access-token".into()),
        encrypted_refresh_token: Some("credential-refresh-token".into()),
        created_by: Some(owner),
        created_at: now,
        ..Default::default()
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("git host connection");
    exec_job_token::Model {
        id: ExecJobTokenId::now_v7(),
        attempt,
        token_hash: "credential-exec-token-hash".into(),
        project,
        task,
        expires_at: now,
        created_at: now,
        ..Default::default()
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("exec job token");

    [
        "credential-api-key",
        "credential-user-agent",
        "credential-session-ip",
        "credential-device-code-hash",
        "credential-user-code",
        "credential-webhook-secret",
        "credential-access-token",
        "credential-refresh-token",
        "credential-exec-token-hash",
        "legacy-signature",
        "exec-env-secret",
        "exec-arg-secret",
        "exec-program-secret",
        "exec-sops-ciphertext",
        "exec-unlisted-secret",
        "exec-server-secret-name",
        "phase-payload-secret",
    ]
    .iter()
    .flat_map(|s| {
        let hex: String = s.bytes().map(|b| format!("{b:02x}")).collect();
        [(*s).to_owned(), hex]
    })
    .collect()
}

async fn selected_column_names(
    db: &TestDatabase,
    spec: &TableSpec,
    superuser: bool,
) -> Vec<String> {
    let (sql, _) = spec.select_and_scope(superuser);
    let conn = db.connection();
    let pool = conn.get_postgres_connection_pool();
    let described = pool
        .prepare(AssertSqlSafe(sql.replace("$1", "$1::uuid")).into_sql_str())
        .await
        .unwrap_or_else(|e| panic!("{}: {e:#}", spec.name));
    described
        .columns()
        .iter()
        .map(|c| c.name().to_owned())
        .collect()
}

#[tokio::test]
async fn exec_export_keeps_job_but_omits_secret_columns_and_values() {
    const SECRET_COLUMNS: [&str; 15] = [
        "token_hash",
        "api_key",
        "key",
        "password",
        "signature",
        "payload",
        "private_key",
        "device_code_hash",
        "user_code",
        "secret",
        "access_token",
        "encrypted_refresh_token",
        "user_agent",
        "ip",
        "allowed_ips",
    ];
    let Seeded { db, evaluation, .. } =
        seed_evaluation_with_dependencies_clusters_and_secrets().await;
    let access = access_to(&db, evaluation).await;
    let forbidden = seed_credential_rows(&db).await;

    for spec in all_specs() {
        assert!(
            spec.column_names().all(|c| !SECRET_COLUMNS.contains(&c)),
            "{}",
            spec.name
        );
        for superuser in [false, true] {
            for column in selected_column_names(&db, spec, superuser).await {
                assert!(
                    !SECRET_COLUMNS.contains(&column.as_str()),
                    "{} selects {column}",
                    spec.name
                );
            }
            let access = ExportAccess {
                superuser,
                ..access.clone()
            };
            for cell in exported(&db, spec.name, &access)
                .await
                .into_iter()
                .flatten()
                .flatten()
            {
                assert!(
                    !forbidden.iter().any(|secret| cell.contains(secret)),
                    "{} exports a secret: {cell}",
                    spec.name
                );
            }
        }
    }

    let spec = exported_column(&db, "exec_job", "spec", evaluation).await;
    let spec: Vec<serde_json::Value> = spec
        .iter()
        .map(|spec| serde_json::from_str(spec).expect("json"))
        .collect();
    assert_eq!(
        spec,
        [serde_json::json!({ "image": "kept", "sops_files": ["secrets/ci.yaml"] })]
    );
    assert_eq!(
        exported_column(&db, "exec_job_phase", "payload_bytes", evaluation).await,
        ids(["phase-payload-secret".len()])
    );
    db.finish().await;
}

#[tokio::test]
async fn worker_samples_connections_and_derivation_metrics_are_exported_only_for_evaluation_workers_in_open_time_window()
 {
    let evaluation = EvaluationId::now_v7();
    let a = drv('a', "a");
    let db = shape()
        .evaluation(evaluation)
        .derivation(&a)
        .job()
        .derivation_metric(|m| m.created_at = hours_ago(72))
        .derivation_metric(|m| m.created_at = hours_ago(36))
        .derivation_metric(|m| m.created_at = hours_ago(12))
        .eval_assignment()
        .by_worker("w1")
        .into_database()
        .await;
    let conn = db.connection();
    let metrics = db
        .rows::<gradient_entity::derivation_metric::Entity>()
        .await;
    let metric_at = |hours: i64| {
        let at = hours_ago(hours);
        metrics
            .iter()
            .find(|m| (m.created_at - at).num_minutes().abs() < 5)
            .expect("metric")
            .id
    };

    let mut sample_ids = Vec::new();
    for (worker, hours) in [("w1", 72), ("w1", 36), ("w1", 12), ("w2", 36)] {
        let id = WorkerSampleId::now_v7();
        sample_ids.push((worker, hours, id));
        worker_sample::Model {
            id,
            worker_id: worker.into(),
            at: hours_ago(hours),
            ..Default::default()
        }
        .into_active_model()
        .insert(&conn)
        .await
        .expect("sample");
    }
    let mut connection_ids = Vec::new();
    for (worker, from, to) in [
        ("w1", 72, Some(60)),
        ("w1", 60, None),
        ("w1", 20, Some(10)),
        ("w2", 40, None),
    ] {
        let id = WorkerConnectionId::now_v7();
        connection_ids.push((worker, from, to, id));
        worker_connection::Model {
            id,
            worker_id: worker.into(),
            connected_at: hours_ago(from),
            disconnected_at: to.map(hours_ago),
            ..Default::default()
        }
        .into_active_model()
        .insert(&conn)
        .await
        .expect("connection");
    }
    let sample = |hours: i64| {
        sample_ids
            .iter()
            .find(|(w, h, _)| *w == "w1" && *h == hours)
            .expect("sample")
            .2
    };
    let connection = |from: i64| {
        connection_ids
            .iter()
            .find(|(w, f, _, _)| *w == "w1" && *f == from)
            .expect("connection")
            .3
    };

    db.execute(&format!(
        "UPDATE evaluation SET created_at = '{}', updated_at = '{}', finished_at = NULL WHERE id = '{evaluation}'",
        hours_ago(48),
        hours_ago(24)
    ))
    .await;
    assert_eq!(
        exported_column(&db, "derivation_metric", "id", evaluation).await,
        ids([metric_at(36), metric_at(12)])
    );
    assert_eq!(
        exported_column(&db, "worker_sample", "id", evaluation).await,
        ids([sample(36), sample(12)])
    );
    assert_eq!(
        exported_column(&db, "worker_connection", "id", evaluation).await,
        ids([connection(60), connection(20)])
    );

    db.execute(&format!(
        "UPDATE evaluation SET finished_at = '{}' WHERE id = '{evaluation}'",
        hours_ago(24)
    ))
    .await;
    assert_eq!(
        exported_column(&db, "derivation_metric", "id", evaluation).await,
        ids([metric_at(36)])
    );
    assert_eq!(
        exported_column(&db, "worker_sample", "id", evaluation).await,
        ids([sample(36)])
    );
    assert_eq!(
        exported_column(&db, "worker_connection", "id", evaluation).await,
        ids([connection(60)])
    );
    db.finish().await;
}

#[test]
fn test_every_table_spec_ddl_accepts_row_with_all_declared_columns() {
    let dir = tempfile::tempdir().expect("tempdir");
    let conn = gradient_report::open_report(&dir.path().join("r.db")).expect("open");
    for spec in all_specs() {
        gradient_report::create_table(&conn, spec).expect(spec.name);
        let row: Row = spec.columns.iter().map(|_| Some("1".to_owned())).collect();
        gradient_report::write_rows(&conn, spec, &[row]).expect(spec.name);
    }
}

struct SeededInstance {
    db: TestDatabase,
    evaluation: EvaluationId,
    other_cache: CacheId,
}

/// Worker `own` handled the build for the first project. Worker `foreign`, cache `foreign-cache`
/// and upstream `foreign.example` belong to the second project.
async fn seed_two_projects() -> SeededInstance {
    let (evaluation, cache, other_cache) =
        (EvaluationId::now_v7(), CacheId::now_v7(), CacheId::now_v7());
    let a = drv('a', "a");
    let db = shape()
        .evaluation(evaluation)
        .derivation(&a)
        .output(&hash('1'))
        .job()
        .attempt(AttemptOutcome::Failed, None)
        .eval_assignment()
        .by_worker("own")
        .cached_path(&hash('1'), "a")
        .into_cache(cache)
        .into_cache(other_cache)
        .into_database()
        .await;
    let conn = db.connection();
    let project = db.rows::<project::Entity>().await.remove(0);
    let other_project = ProjectId::now_v7();
    project::Model {
        id: other_project,
        name: "foreign-project".into(),
        ..project.clone()
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("second project");
    for cache in db.rows::<gradient_entity::cache::Entity>().await {
        let name = if cache.id == other_cache {
            "foreign-cache"
        } else {
            "own-cache"
        };
        db.execute(&format!(
            "UPDATE cache SET name = '{name}' WHERE id = '{}'",
            cache.id
        ))
        .await;
    }
    let cached_path = db.cached_path(&hash('1')).await.expect("cached path").id;
    db.execute("DELETE FROM project_cache").await;
    db.execute("DELETE FROM worker_registration").await;
    for (project, cache, name) in [
        (project.id, cache, "own"),
        (other_project, other_cache, "foreign"),
    ] {
        gradient_entity::project_cache::Model {
            id: ProjectCacheId::now_v7(),
            project,
            cache,
            ..Default::default()
        }
        .into_active_model()
        .insert(&conn)
        .await
        .expect("project cache");
        gradient_entity::cached_path_signature::Model {
            id: CachedPathSignatureId::now_v7(),
            cached_path,
            cache,
            ..Default::default()
        }
        .into_active_model()
        .insert(&conn)
        .await
        .expect("signature");
        gradient_entity::cache_upstream::Model {
            id: CacheUpstreamId::now_v7(),
            cache,
            display_name: name.into(),
            url: Some(format!("https://{name}.example")),
            ..Default::default()
        }
        .into_active_model()
        .insert(&conn)
        .await
        .expect("upstream");
        gradient_entity::upstream_metric::Model {
            id: UpstreamMetricId::now_v7(),
            bucket_time: hours_ago(1),
            upstream_url: format!("https://{name}.example"),
            ..Default::default()
        }
        .into_active_model()
        .insert(&conn)
        .await
        .expect("upstream metric");
        gradient_entity::worker_registration::Model {
            id: WorkerRegistrationId::now_v7(),
            peer_id: project,
            worker_id: name.into(),
            display_name: format!("{name}-worker"),
            created_at: hours_ago(1),
            ..Default::default()
        }
        .into_active_model()
        .insert(&conn)
        .await
        .expect("registration");
        worker_sample::Model {
            id: WorkerSampleId::now_v7(),
            worker_id: name.into(),
            at: Utc::now().naive_utc(),
            ..Default::default()
        }
        .into_active_model()
        .insert(&conn)
        .await
        .expect("sample");
    }
    db.execute(&format!(
        "UPDATE evaluation SET created_at = '{}', finished_at = NULL WHERE id = '{evaluation}'",
        hours_ago(2)
    ))
    .await;
    db.execute(
        "UPDATE dispatched_job SET candidates = '[]', instance_context = '{\"contention_per_worker\": {\"foreign\": 1}}'",
    )
    .await;
    db.execute(
        "INSERT INTO metric_rollup (id, metric, scope, scope_hash, granularity, bucket_start, count, sum, min, max) \
         VALUES (gen_random_uuid(), 'graph.transaction_ms', '{\"label\": \"message\"}', 1, 0, now() AT TIME ZONE 'UTC', 1, 1, 1, 1)",
    )
    .await;
    SeededInstance {
        db,
        evaluation,
        other_cache,
    }
}

#[tokio::test]
async fn only_a_superuser_exports_data_of_other_projects() {
    let SeededInstance {
        db,
        evaluation,
        other_cache,
    } = seed_two_projects().await;
    let member = access_to(&db, evaluation).await;
    let superuser = ExportAccess {
        superuser: true,
        ..member.clone()
    };
    let names = |names: &[&str]| {
        names
            .iter()
            .map(|n| (*n).to_owned())
            .collect::<BTreeSet<_>>()
    };
    for (table, column, own, all) in [
        (
            "worker_registration",
            "worker_id",
            vec!["own"],
            vec!["own", "foreign"],
        ),
        (
            "upstream_metric",
            "upstream_url",
            vec!["https://own.example"],
            vec!["https://own.example", "https://foreign.example"],
        ),
        ("message_timing", "message_kind", vec![], vec!["message"]),
        (
            "cached_path_signature",
            "cache_name",
            vec!["own-cache"],
            vec!["own-cache", "foreign-cache"],
        ),
        (
            "cached_path",
            "signatures_in_other_caches",
            vec!["1"],
            vec!["0"],
        ),
        ("cache_upstream", "display_name", vec!["own"], vec!["own"]),
        ("worker_sample", "worker_id", vec!["own"], vec!["own"]),
    ] {
        assert_eq!(
            exported_column_with(&db, table, column, &member).await,
            names(&own),
            "{table}"
        );
        assert_eq!(
            exported_column_with(&db, table, column, &superuser).await,
            names(&all),
            "{table} for a superuser"
        );
    }
    let reader = ExportAccess {
        readable_caches: vec![other_cache.into()],
        ..member
    };
    assert_eq!(
        exported_column_with(&db, "cached_path_signature", "cache_name", &reader).await,
        names(&["own-cache", "foreign-cache"])
    );
    db.finish().await;
}

async fn add_project_member_and_team_member(db: &TestDatabase) {
    let conn = db.connection();
    let project = db.rows::<project::Entity>().await[0].id;
    let [member, team_member] = [UserId::now_v7(), UserId::now_v7()];
    for (id, username) in [
        (member, "project-colleague"),
        (team_member, "team-colleague"),
    ] {
        user::Model {
            id,
            username: username.into(),
            name: username.into(),
            email: format!("{username}@example.com"),
            ..Default::default()
        }
        .into_active_model()
        .insert(&conn)
        .await
        .expect("user");
    }
    let role = role::Model {
        id: RoleId::now_v7(),
        name: "Reader".into(),
        ..Default::default()
    };
    role.clone()
        .into_active_model()
        .insert(&conn)
        .await
        .expect("role");
    project_user::Model {
        id: ProjectUserId::now_v7(),
        project,
        user: member,
        role: role.id,
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("project member");
    let team = TeamId::now_v7();
    team::Model {
        id: team,
        name: "platform".into(),
        display_name: "Platform".into(),
        ..Default::default()
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("team");
    team_user::Model {
        id: TeamUserId::now_v7(),
        team,
        user: team_member,
        ..Default::default()
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("team member");
    team_project::Model {
        id: TeamProjectId::now_v7(),
        team,
        project,
        role: Some(role.id),
        includes_users: true,
        ..Default::default()
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("team access");
}

async fn report_of(
    db: &TestDatabase,
    evaluation: EvaluationId,
    superuser: bool,
    include_instance: bool,
) -> (tempfile::TempDir, rusqlite::Connection) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("r.db");
    let logs = gradient_storage::FileLogStorage::new(dir.path())
        .await
        .expect("logs");
    let attempt = db.attempts(&drv('a', "a")).await[0].id;
    gradient_storage::LogStorage::append(
        &logs,
        attempt,
        "error on own-worker of ops@acme.example\n\
         \x1b[1;34mown-worker\x1b[0m built /home/project-colleague and /home/team-colleague\n\
         GET https://bucket.example/a?X-Amz-Signature=signed",
    )
    .await
    .expect("log");
    let config =
        gradient_types::RuntimeConfig::from_cli(&gradient_types::Cli::default()).expect("config");
    let mapper = gradient_types::StorePathMapper::for_cache(
        std::sync::Arc::new(gradient_entity::IdentityMapping),
        CacheId::nil(),
    );
    generate_report(
        &db.connection(),
        &ReportContext {
            logs: &logs,
            config: &config,
            mapper: &mapper,
        },
        ExportAccess {
            superuser,
            ..access_to(db, evaluation).await
        },
        ReportOptions {
            anonymize_identities: true,
            anonymize_packages: false,
            include_logs: true,
            include_instance,
            include_exec: true,
        },
        &path,
    )
    .await
    .expect("report");
    let conn = rusqlite::Connection::open(&path).expect("open report");
    (dir, conn)
}

fn text_of(conn: &rusqlite::Connection, sql: &str) -> Option<String> {
    conn.query_row(sql, [], |row| row.get(0)).expect(sql)
}

#[tokio::test]
async fn a_generated_report_holds_worker_rows_logs_and_a_matching_manifest() {
    let SeededInstance { db, evaluation, .. } = seed_two_projects().await;
    add_project_member_and_team_member(&db).await;
    let (_dir, report) = report_of(&db, evaluation, false, true).await;

    let rows = |table: &str| {
        text_of(
            &report,
            &format!("SELECT CAST(count(*) AS TEXT) FROM \"{table}\""),
        )
    };
    assert_eq!(rows("worker_sample"), Some("1".into()));
    assert_eq!(rows("worker_registration"), Some("1".into()));
    assert_eq!(rows("message_timing"), Some("0".into()));
    let log = text_of(&report, "SELECT log FROM build_log").expect("log");
    assert!(
        log.starts_with("error on worker-") && log.contains("https://bucket.example/a"),
        "{log}"
    );
    for hidden in ["acme", "own-worker", "colleague", "signed", "\x1b"] {
        assert!(!log.contains(hidden), "{hidden}: {log}");
    }
    let filter = text_of(
        &report,
        "SELECT filter FROM report_manifest WHERE \"table\" = 'dispatched_job'",
    );
    assert_eq!(filter, Some("without candidates, instance_context".into()));
    db.finish().await;
}

#[tokio::test]
async fn scheduler_reasons_need_instance_context_and_a_superuser() {
    let SeededInstance { db, evaluation, .. } = seed_two_projects().await;
    for (superuser, include_instance, exported) in [
        (true, true, true),
        (false, true, false),
        (true, false, false),
    ] {
        let (_dir, report) = report_of(&db, evaluation, superuser, include_instance).await;
        let context = text_of(
            &report,
            "SELECT instance_context FROM dispatched_job LIMIT 1",
        );
        assert_eq!(
            context.is_some(),
            exported,
            "{superuser} {include_instance}"
        );
        assert!(!context.unwrap_or_default().contains("foreign"));
    }
    db.finish().await;
}
