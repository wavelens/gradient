/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DbBackend, DbErr, EntityTrait, FromQueryResult, IdenStatic,
    QueryTrait,
};

#[derive(Debug, Clone, PartialEq)]
pub struct StoredRowWithInsertStatus<M> {
    pub stored_row: M,
    pub was_inserted: bool,
}

/// sea-query does not provide the `ON CONFLICT DO SELECT` clause (new in PostgreSQL 19). The code can append this clause as text to the generated `INSERT` statement.
pub async fn insert_row_or_return_stored_row_on_conflict<A, C>(
    db: &C,
    row: A,
    unique_columns: impl IntoIterator<Item = <A::Entity as EntityTrait>::Column>,
) -> Result<StoredRowWithInsertStatus<<A::Entity as EntityTrait>::Model>, DbErr>
where
    A: ActiveModelTrait,
    C: ConnectionTrait,
{
    let conflict_target = unique_columns
        .into_iter()
        .map(|column| format!("\"{}\"", column.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let mut statement = <A::Entity as EntityTrait>::insert(row).build(DbBackend::Postgres);
    statement.sql.push_str(&format!(
        " ON CONFLICT ({conflict_target}) DO SELECT RETURNING *, (old IS NULL) AS was_inserted"
    ));
    let result = db
        .query_one_raw(statement)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound(conflict_target.clone()))?;
    Ok(StoredRowWithInsertStatus {
        stored_row: <A::Entity as EntityTrait>::Model::from_query_result(&result, "")?,
        was_inserted: result.try_get("", "was_inserted")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::shape::shape;
    use gradient_types::*;
    use sea_orm::ActiveValue::Set;

    fn unsaved_ssh_host_key(project: ProjectId, public_key: &str) -> AProjectSshHostKey {
        AProjectSshHostKey {
            id: Set(ProjectSshHostKeyId::now_v7()),
            project: Set(project),
            host: Set("git.example.org".into()),
            port: Set(22),
            public_key: Set(public_key.into()),
            learned_at: Set(gradient_types::now()),
            changed_at: Set(None),
            different_key_fingerprint: Set(None),
        }
    }

    fn ssh_host_key_conflict_target() -> [CProjectSshHostKey; 3] {
        [
            CProjectSshHostKey::Project,
            CProjectSshHostKey::Host,
            CProjectSshHostKey::Port,
        ]
    }

    async fn create_test_database_with_project()
    -> (gradient_fixtures::database::TestDatabase, ProjectId) {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        let project = db.project_of(evaluation).await;
        (db, project)
    }

    #[tokio::test]
    async fn insert_or_return_stored_row_reports_new_row_as_inserted() {
        let (db, project) = create_test_database_with_project().await;
        let row = unsaved_ssh_host_key(project, "ssh-ed25519 FIRST");
        let id = row.id.clone().unwrap();

        let stored = insert_row_or_return_stored_row_on_conflict(
            &db.connection(),
            row,
            ssh_host_key_conflict_target(),
        )
        .await
        .expect("the row is stored");

        assert!(stored.was_inserted);
        assert_eq!(stored.stored_row.id, id);
        assert_eq!(stored.stored_row.public_key, "ssh-ed25519 FIRST");
        assert_eq!(
            db.rows::<EProjectSshHostKey>().await,
            vec![stored.stored_row]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn insert_or_return_stored_row_second_call_with_same_unique_key_and_different_id_returns_first_row_unchanged_and_reports_not_newly_inserted()
     {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        let first = insert_row_or_return_stored_row_on_conflict(
            &conn,
            unsaved_ssh_host_key(project, "ssh-ed25519 FIRST"),
            ssh_host_key_conflict_target(),
        )
        .await
        .expect("the first row is stored");

        let second = insert_row_or_return_stored_row_on_conflict(
            &conn,
            unsaved_ssh_host_key(project, "ssh-ed25519 SECOND"),
            ssh_host_key_conflict_target(),
        )
        .await
        .expect("the conflicting row returns the stored row");

        assert!(!second.was_inserted);
        assert_eq!(second.stored_row, first.stored_row);
        assert_eq!(
            db.rows::<EProjectSshHostKey>().await,
            vec![first.stored_row]
        );
        db.finish().await;
    }
}
