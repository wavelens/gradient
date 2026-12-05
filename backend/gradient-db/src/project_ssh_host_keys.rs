/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::get_or_insert::{
    StoredRowWithInsertStatus, insert_row_or_return_stored_row_on_conflict,
};
use gradient_types::*;
use gradient_util::ssh::public_key_fingerprint;
use gradient_wire::types::{GitServerSshHostKey, GitSshHostKeyObservation};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
};

pub async fn list<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<MProjectSshHostKey>, DbErr> {
    EProjectSshHostKey::find()
        .filter(CProjectSshHostKey::Project.eq(project))
        .order_by_asc(CProjectSshHostKey::Host)
        .order_by_asc(CProjectSshHostKey::Port)
        .all(db)
        .await
}

pub async fn one<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    id: ProjectSshHostKeyId,
) -> Result<Option<MProjectSshHostKey>, DbErr> {
    EProjectSshHostKey::find_by_id(id)
        .filter(CProjectSshHostKey::Project.eq(project))
        .one(db)
        .await
}

pub async fn list_project_ssh_host_keys_for_git_connections<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<GitServerSshHostKey>, DbErr> {
    Ok(list(db, project)
        .await?
        .into_iter()
        .map(|row| GitServerSshHostKey {
            host: row.host,
            port: u16::try_from(row.port).unwrap_or_default(),
            public_key: row.public_key,
        })
        .collect())
}

pub async fn upsert<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    host: &str,
    port: u16,
    public_key: &str,
) -> Result<MProjectSshHostKey, DbErr> {
    EProjectSshHostKey::insert(new_row(project, host, port, public_key))
        .on_conflict(
            OnConflict::columns(host_columns())
                .update_columns([
                    CProjectSshHostKey::PublicKey,
                    CProjectSshHostKey::ChangedAt,
                    CProjectSshHostKey::DifferentKeyFingerprint,
                ])
                .value(
                    CProjectSshHostKey::LearnedAt,
                    Expr::cust(
                        "CASE WHEN project_ssh_host_key.public_key = excluded.public_key \
                         THEN project_ssh_host_key.learned_at ELSE excluded.learned_at END",
                    ),
                )
                .to_owned(),
        )
        .exec_with_returning(db)
        .await
}

pub async fn delete<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    id: ProjectSshHostKeyId,
) -> Result<bool, DbErr> {
    let result = EProjectSshHostKey::delete_many()
        .filter(CProjectSshHostKey::Project.eq(project))
        .filter(CProjectSshHostKey::Id.eq(id))
        .exec(db)
        .await?;
    Ok(result.rows_affected > 0)
}

pub async fn apply_project_ssh_host_key_observations<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    observations: &[GitSshHostKeyObservation],
) -> Result<(), DbErr> {
    for observation in observations {
        match observation {
            GitSshHostKeyObservation::UnknownHostKeyAcceptedForSaving { key } => {
                save_learned_key(db, project, key).await?
            }
            GitSshHostKeyObservation::HostKeyMismatchConnectionRefused {
                host,
                port,
                server_key_fingerprint,
            } => {
                let saved = EProjectSshHostKey::find()
                    .filter(CProjectSshHostKey::Project.eq(project))
                    .filter(CProjectSshHostKey::Host.eq(host.to_lowercase()))
                    .filter(CProjectSshHostKey::Port.eq(i32::from(*port)))
                    .one(db)
                    .await?;
                if let Some(saved) = saved {
                    let fingerprint =
                        Some(server_key_fingerprint.clone()).filter(|f| !f.is_empty());
                    record_host_key_change(db, saved, fingerprint).await?
                }
            }
        }
    }
    Ok(())
}

async fn save_learned_key<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    key: &GitServerSshHostKey,
) -> Result<(), DbErr> {
    let StoredRowWithInsertStatus {
        stored_row,
        was_inserted,
    } = insert_row_or_return_stored_row_on_conflict(
        db,
        new_row(project, &key.host, key.port, &key.public_key),
        host_columns(),
    )
    .await?;
    if !was_inserted && stored_row.public_key != key.public_key {
        record_host_key_change(db, stored_row, public_key_fingerprint(&key.public_key)).await?;
    }
    Ok(())
}

async fn record_host_key_change<C: ConnectionTrait>(
    db: &C,
    saved: MProjectSshHostKey,
    different_key_fingerprint: Option<String>,
) -> Result<(), DbErr> {
    if different_key_fingerprint.is_some()
        && different_key_fingerprint == public_key_fingerprint(&saved.public_key)
    {
        return Ok(());
    }
    EProjectSshHostKey::update_many()
        .col_expr(
            CProjectSshHostKey::ChangedAt,
            Expr::value(gradient_types::now()),
        )
        .col_expr(
            CProjectSshHostKey::DifferentKeyFingerprint,
            Expr::value(different_key_fingerprint),
        )
        .filter(CProjectSshHostKey::Id.eq(saved.id))
        .filter(CProjectSshHostKey::PublicKey.eq(saved.public_key))
        .exec(db)
        .await?;
    Ok(())
}

fn new_row(project: ProjectId, host: &str, port: u16, public_key: &str) -> AProjectSshHostKey {
    AProjectSshHostKey {
        id: Set(ProjectSshHostKeyId::now_v7()),
        project: Set(project),
        host: Set(host.to_lowercase()),
        port: Set(i32::from(port)),
        public_key: Set(public_key.to_owned()),
        learned_at: Set(gradient_types::now()),
        changed_at: Set(None),
        different_key_fingerprint: Set(None),
    }
}

fn host_columns() -> [CProjectSshHostKey; 3] {
    [
        CProjectSshHostKey::Project,
        CProjectSshHostKey::Host,
        CProjectSshHostKey::Port,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::shape;
    use gradient_wire::types::{GitServerSshHostKey, GitSshHostKeyObservation};

    const SAVED_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDUo90h0LDavbS+RikI+cshulBrY78bsuZ5oQ9XFW0GN";
    const SAVED_KEY_FINGERPRINT: &str = "SHA256:A2R1Xj1A6jvvx+dLeaa6zW/cUamzkNWKfHbccJrAyy8";
    const NEW_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJo+2BUDopdWeyfscYKwp1t9mDlaIDODN+WTlRufPClk";
    const NEW_KEY_FINGERPRINT: &str = "SHA256:Z5MJfL3KJf6TyQDG0T0GhgFGK7jNmUyOIm9T76lyvZA";

    fn learned(host: &str, public_key: &str) -> GitSshHostKeyObservation {
        GitSshHostKeyObservation::UnknownHostKeyAcceptedForSaving {
            key: GitServerSshHostKey {
                host: host.into(),
                port: 22,
                public_key: public_key.into(),
            },
        }
    }

    fn refused(host: &str, server_key_fingerprint: &str) -> GitSshHostKeyObservation {
        GitSshHostKeyObservation::HostKeyMismatchConnectionRefused {
            host: host.into(),
            port: 22,
            server_key_fingerprint: server_key_fingerprint.into(),
        }
    }

    async fn create_test_database_with_project() -> (TestDatabase, ProjectId) {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        let project = db.project_of(evaluation).await;
        (db, project)
    }

    async fn apply(
        conn: &sea_orm::DatabaseConnection,
        project: ProjectId,
        observation: GitSshHostKeyObservation,
    ) {
        apply_project_ssh_host_key_observations(conn, project, &[observation])
            .await
            .expect("apply");
    }

    #[tokio::test]
    async fn a_learned_key_is_inserted_without_overwriting_a_saved_one() {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        apply(&conn, project, learned("git.elektrat.de", SAVED_KEY)).await;
        apply(&conn, project, learned("git.elektrat.de", NEW_KEY)).await;

        let rows = list(&conn, project).await.expect("list");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].public_key, SAVED_KEY);
        db.finish().await;
    }

    #[tokio::test]
    async fn a_learned_key_conflicting_with_a_saved_one_records_its_fingerprint() {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        upsert(&conn, project, "git.elektrat.de", 22, SAVED_KEY)
            .await
            .expect("upsert");

        apply(&conn, project, learned("git.elektrat.de", NEW_KEY)).await;

        let rows = list(&conn, project).await.expect("list");
        assert_eq!(rows[0].public_key, SAVED_KEY);
        assert!(rows[0].changed_at.is_some(), "{rows:?}");
        assert_eq!(
            rows[0].different_key_fingerprint.as_deref(),
            Some(NEW_KEY_FINGERPRINT)
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_learned_key_equal_to_the_saved_one_changes_nothing() {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        let saved = upsert(&conn, project, "git.elektrat.de", 22, SAVED_KEY)
            .await
            .expect("upsert");

        apply(&conn, project, learned("git.elektrat.de", SAVED_KEY)).await;

        assert_eq!(list(&conn, project).await.expect("list"), vec![saved]);
        db.finish().await;
    }

    #[tokio::test]
    async fn hosts_are_saved_lowercase() {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        apply(&conn, project, learned("Git.Elektrat.DE", NEW_KEY)).await;

        let rows = list(&conn, project).await.expect("list");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].host, "git.elektrat.de");
        db.finish().await;
    }

    #[tokio::test]
    async fn a_refused_connection_flags_the_host_with_the_server_key_fingerprint() {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        upsert(&conn, project, "git.elektrat.de", 22, SAVED_KEY)
            .await
            .expect("upsert");

        apply(
            &conn,
            project,
            refused("GIT.elektrat.de", NEW_KEY_FINGERPRINT),
        )
        .await;

        let rows = list(&conn, project).await.expect("list");
        assert!(rows[0].changed_at.is_some(), "{rows:?}");
        assert_eq!(
            rows[0].different_key_fingerprint.as_deref(),
            Some(NEW_KEY_FINGERPRINT)
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_refused_connection_from_an_older_worker_flags_the_host_without_a_fingerprint() {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        upsert(&conn, project, "git.elektrat.de", 22, SAVED_KEY)
            .await
            .expect("upsert");

        apply(&conn, project, refused("git.elektrat.de", "")).await;

        let rows = list(&conn, project).await.expect("list");
        assert!(rows[0].changed_at.is_some(), "{rows:?}");
        assert_eq!(rows[0].different_key_fingerprint, None);
        db.finish().await;
    }

    #[tokio::test]
    async fn a_refusal_of_the_key_that_is_saved_now_is_ignored() {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        let saved = upsert(&conn, project, "git.elektrat.de", 22, SAVED_KEY)
            .await
            .expect("upsert");

        apply(
            &conn,
            project,
            refused("git.elektrat.de", SAVED_KEY_FINGERPRINT),
        )
        .await;

        assert_eq!(list(&conn, project).await.expect("list"), vec![saved]);
        db.finish().await;
    }

    #[tokio::test]
    async fn saving_the_same_key_clears_the_flag_and_keeps_the_learned_date() {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        let saved = upsert(&conn, project, "git.elektrat.de", 22, SAVED_KEY)
            .await
            .expect("upsert");
        apply(
            &conn,
            project,
            refused("git.elektrat.de", NEW_KEY_FINGERPRINT),
        )
        .await;

        let dismissed = upsert(&conn, project, "Git.Elektrat.de", 22, SAVED_KEY)
            .await
            .expect("upsert");

        assert_eq!(dismissed, saved);
        db.finish().await;
    }

    #[tokio::test]
    async fn saving_a_new_key_clears_the_flag_and_renews_the_learned_date() {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        let saved = upsert(&conn, project, "git.elektrat.de", 22, SAVED_KEY)
            .await
            .expect("upsert");
        apply(
            &conn,
            project,
            refused("git.elektrat.de", NEW_KEY_FINGERPRINT),
        )
        .await;

        let trusted = upsert(&conn, project, "git.elektrat.de", 22, NEW_KEY)
            .await
            .expect("upsert");

        assert_eq!(trusted.id, saved.id);
        assert_eq!(trusted.public_key, NEW_KEY);
        assert!(trusted.learned_at > saved.learned_at, "{trusted:?}");
        assert_eq!(trusted.changed_at, None);
        assert_eq!(trusted.different_key_fingerprint, None);
        db.finish().await;
    }
}
