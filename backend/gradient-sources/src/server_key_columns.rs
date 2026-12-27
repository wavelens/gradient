/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use base64::{Engine, engine::general_purpose};
use futures::{StreamExt, TryStreamExt, stream};
use gradient_types::SecretBytes;
use gradient_types::input::load_secret_bytes;
use sea_orm::prelude::Uuid;
use sea_orm::sea_query::{Alias, Expr, ExprTrait, Order, Query, SimpleExpr};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr};
use std::sync::Arc;

use crate::SourceError;

#[derive(Debug, Clone, Copy)]
struct EncryptedValueLocation {
    table: &'static str,
    column: &'static str,
    json_field: Option<&'static str>,
}

const fn column(table: &'static str, column: &'static str) -> EncryptedValueLocation {
    EncryptedValueLocation {
        table,
        column,
        json_field: None,
    }
}

const fn action_config_field(field: &'static str) -> EncryptedValueLocation {
    EncryptedValueLocation {
        table: "task_action",
        column: "config",
        json_field: Some(field),
    }
}

const SERVER_KEY_ENCRYPTED_COLUMNS: [EncryptedValueLocation; 15] = [
    column("project", "private_key"),
    column("project_git_https_credential", "password"),
    column("project_secret", "value"),
    column("cache", "private_key"),
    column("cache_upstream", "encrypted_credential"),
    column("git_host_connection", "secret"),
    column("git_host_connection", "access_token"),
    column("git_host_connection", "encrypted_refresh_token"),
    column("task_trigger", "encrypted_secret"),
    action_config_field("token"),
    action_config_field("access_token"),
    action_config_field("webhook_url"),
    column("webhook", "secret"),
    column("worker_registration", "token_encrypted"),
    column("team_worker", "token_encrypted"),
];

impl EncryptedValueLocation {
    fn label(&self) -> String {
        let field = self.json_field.map(|field| format!(".{field}"));
        format!(
            "{}.{}{}",
            self.table,
            self.column,
            field.unwrap_or_default()
        )
    }

    fn stored_value(&self) -> SimpleExpr {
        let column = Expr::col(Alias::new(self.column));
        match self.json_field {
            Some(field) => column.binary(sea_orm::sea_query::BinOper::Custom("->>"), field),
            None => column,
        }
    }

    fn replacement(&self, ciphertext: String) -> SimpleExpr {
        match self.json_field {
            Some(field) => Expr::cust_with_values(
                format!(
                    "jsonb_set(\"{}\"::jsonb, '{{{field}}}', to_jsonb($1::text))",
                    self.column
                ),
                [ciphertext],
            ),
            None => Expr::val(ciphertext),
        }
    }

    async fn replace(
        &self,
        db: &DatabaseConnection,
        id: Uuid,
        stored: String,
        ciphertext: String,
    ) -> Result<(), DbErr> {
        let update = Query::update()
            .table(Alias::new(self.table))
            .value(Alias::new(self.column), self.replacement(ciphertext))
            .and_where(Expr::col(Alias::new("id")).eq(id))
            .and_where(self.stored_value().eq(stored))
            .to_owned();
        db.execute(&update).await.map(|_| ())
    }
}

async fn read_encrypted_rows(
    db: &DatabaseConnection,
    location: &EncryptedValueLocation,
    limit: Option<u64>,
) -> Result<Vec<(Uuid, String)>, DbErr> {
    let mut select = Query::select()
        .column(Alias::new("id"))
        .expr_as(location.stored_value(), Alias::new("ciphertext"))
        .from(Alias::new(location.table))
        .and_where(location.stored_value().is_not_null())
        .and_where(location.stored_value().ne(""))
        .order_by(Alias::new("id"), Order::Desc)
        .to_owned();
    if let Some(limit) = limit {
        select.limit(limit);
    }
    db.query_all(&select)
        .await?
        .iter()
        .map(|row| Ok((row.try_get("", "id")?, row.try_get("", "ciphertext")?)))
        .collect()
}

fn read_key(path: &str) -> Result<Arc<SecretBytes>, SourceError> {
    load_secret_bytes(path)
        .map(Arc::new)
        .map_err(|e| SourceError::FileRead {
            reason: e.to_string(),
        })
}

fn decrypt(ciphertext: &str, key: &SecretBytes) -> Option<Vec<u8>> {
    let raw = general_purpose::STANDARD.decode(ciphertext.trim()).ok()?;
    crypter::decrypt_with_password(key.expose(), raw)
}

fn reencrypt_ciphertext(
    ciphertext: &str,
    old_key: &SecretBytes,
    current_key: &SecretBytes,
) -> Result<Option<String>, SourceError> {
    if decrypt(ciphertext, current_key).is_some() {
        return Ok(None);
    }
    let plain = decrypt(ciphertext, old_key).ok_or(SourceError::CryptographicOperation)?;
    crypter::encrypt_with_password(current_key.expose(), plain)
        .map(|encrypted| Some(general_purpose::STANDARD.encode(encrypted)))
        .ok_or(SourceError::CryptographicOperation)
}

/// Re-encrypts all stored secrets with the current key. A second run is safe, because values of
/// the current key stay unchanged. A value that neither key can decrypt stays unchanged.
pub async fn reencrypt_secrets_with_current_key(
    db: &DatabaseConnection,
    old_key_file: &str,
    current_key_file: &str,
) -> anyhow::Result<()> {
    let (old_key, current_key) = (read_key(old_key_file)?, read_key(current_key_file)?);
    let parallel = std::thread::available_parallelism().map_or(1, usize::from);
    let (mut changed, mut unreadable) = (0_usize, 0_usize);
    for location in &SERVER_KEY_ENCRYPTED_COLUMNS {
        let rows = read_encrypted_rows(db, location, None).await?;
        let mut results = stream::iter(rows)
            .map(|(id, stored)| {
                let (old_key, current_key) = (Arc::clone(&old_key), Arc::clone(&current_key));
                async move {
                    let ciphertext = stored.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        reencrypt_ciphertext(&ciphertext, &old_key, &current_key)
                    })
                    .await?;
                    let replaced = match result {
                        Ok(Some(ciphertext)) => {
                            location.replace(db, id, stored, ciphertext).await?;
                            Ok(true)
                        }
                        Ok(None) => Ok(false),
                        Err(_) => Err(id),
                    };
                    anyhow::Ok(replaced)
                }
            })
            .buffer_unordered(parallel);
        while let Some(replaced) = results.try_next().await? {
            match replaced {
                Ok(replaced) => changed += usize::from(replaced),
                Err(id) => {
                    unreadable += 1;
                    tracing::warn!(location = location.label(), %id, "Neither the old encryption key nor the current encryption key can decrypt this stored secret. The value does not change. Re-enter the secret.");
                }
            }
        }
    }
    tracing::info!(
        changed,
        unreadable,
        "The change of the encryption key is complete. Remove the option `secrets.oldCryptFile` from the configuration."
    );
    Ok(())
}

pub async fn check_encrypted_columns(
    db: &DatabaseConnection,
    current_key_file: &str,
) -> anyhow::Result<Vec<String>> {
    let current_key = read_key(current_key_file)?;
    let mut unreadable = Vec::new();
    for location in &SERVER_KEY_ENCRYPTED_COLUMNS {
        for (_, ciphertext) in read_encrypted_rows(db, location, Some(1)).await? {
            let key = Arc::clone(&current_key);
            let readable =
                tokio::task::spawn_blocking(move || decrypt(&ciphertext, &key).is_some()).await?;
            if !readable {
                unreadable.push(location.label());
            }
        }
    }
    if !unreadable.is_empty() {
        tracing::error!(
            columns = unreadable.join(", "),
            "The key in `secrets.cryptFile` can't decrypt the secrets stored in these columns. Restore the previous key file. To change the key, set `secrets.oldCryptFile` to the previous key file."
        );
    }
    Ok(unreadable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decrypt_secret, encrypt_secret};
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;
    use gradient_types::*;
    use std::collections::BTreeSet;
    use std::io::Write;

    fn key_file(content: &[u8]) -> (tempfile::NamedTempFile, String) {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(content).unwrap();
        let path = file.path().to_string_lossy().into_owned();
        (file, path)
    }

    async fn insert_secrets(database: &TestDatabase, key: &str) {
        let encrypt = |plain: &str| encrypt_secret(key, plain).unwrap();
        let conn = database.connection();
        let owner = rows::user();
        gradient_db::rows::insert::<EUser, _>(&conn, owner.clone())
            .await
            .unwrap();
        gradient_db::rows::insert::<EProject, _>(
            &conn,
            MProject {
                private_key: encrypt("project-key"),
                ..rows::project()
            },
        )
        .await
        .unwrap();
        gradient_db::rows::insert::<ETask, _>(&conn, rows::task())
            .await
            .unwrap();
        gradient_db::rows::insert::<ETaskAction, _>(
            &conn,
            MTaskAction {
                id: TaskActionId::now_v7(),
                task: rows::task().id,
                name: "chat".into(),
                action_type: gradient_types::actions::ActionType::SendWebRequest,
                config: serde_json::json!({
                    "type": "send_web_request",
                    "url": "https://chat.example/",
                    "token": encrypt("action-token"),
                }),
                events: serde_json::json!([]),
                active: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    async fn stored(database: &TestDatabase) -> (String, serde_json::Value) {
        let project = database.rows::<EProject>().await.remove(0);
        let action = database.rows::<ETaskAction>().await.remove(0);
        (project.private_key, action.config)
    }

    #[tokio::test]
    async fn a_key_change_moves_every_value_to_the_current_key() {
        let database = TestDatabase::create().await;
        let (_old, old_key) = key_file(b"the-old-encryption-key");
        let (_new, new_key) = key_file(b"the-new-encryption-key");
        insert_secrets(&database, &old_key).await;
        let conn = database.connection();

        let before = check_encrypted_columns(&conn, &new_key).await.unwrap();
        assert_eq!(before, ["project.private_key", "task_action.config.token"]);
        reencrypt_secrets_with_current_key(&conn, &old_key, &new_key)
            .await
            .unwrap();

        let (private_key, config) = stored(&database).await;
        let plain = |ciphertext: &str| {
            let secret = decrypt_secret(&new_key, ciphertext).expect("the new key reads the value");
            secret.expose().to_owned()
        };
        assert_eq!(plain(&private_key), "project-key");
        assert_eq!(plain(config["token"].as_str().unwrap()), "action-token");
        assert_eq!(config["url"], "https://chat.example/");
        assert!(
            check_encrypted_columns(&conn, &new_key)
                .await
                .unwrap()
                .is_empty()
        );
        database.finish().await;
    }

    #[tokio::test]
    async fn a_second_key_change_run_and_foreign_values_change_nothing() {
        let database = TestDatabase::create().await;
        let (_old, old_key) = key_file(b"the-old-encryption-key");
        let (_new, new_key) = key_file(b"the-new-encryption-key");
        let (_other, other_key) = key_file(b"some-other-encryption-key");
        insert_secrets(&database, &new_key).await;
        let conn = database.connection();
        let before = stored(&database).await;

        reencrypt_secrets_with_current_key(&conn, &old_key, &new_key)
            .await
            .unwrap();
        reencrypt_secrets_with_current_key(&conn, &old_key, &other_key)
            .await
            .unwrap();

        assert_eq!(stored(&database).await, before);
        database.finish().await;
    }

    #[tokio::test]
    async fn every_column_with_a_secret_name_is_listed_or_not_encrypted() {
        const NOT_ENCRYPTED: [&str; 12] = [
            "cache_invitation.token",
            "cli_device_authorization.token",
            "exec_job_token.token_hash",
            "project_invitation.token",
            "proxy_added_workers.sign_in_token_hash",
            "server_instance.secrets_fingerprint",
            "team_invitation.token",
            "team_worker.token_hash",
            "user.email_verification_token",
            "user.password",
            "user.password_reset_token_hash",
            "worker_registration.token_hash",
        ];
        let database = TestDatabase::create().await;
        let columns = database
            .texts(
                "SELECT table_name || '.' || column_name FROM information_schema.columns \
                 WHERE table_schema = 'public' \
                 AND data_type IN ('text', 'character varying', 'bytea') \
                 AND column_name ~ '(secret|private_key|password|token|encrypted|credential)'",
            )
            .await;
        let listed: BTreeSet<String> = SERVER_KEY_ENCRYPTED_COLUMNS
            .iter()
            .map(EncryptedValueLocation::label)
            .chain(NOT_ENCRYPTED.map(str::to_owned))
            .collect();

        let missing: Vec<_> = columns.iter().filter(|c| !listed.contains(*c)).collect();
        assert!(missing.is_empty(), "{missing:?}");
        database.finish().await;
    }
}
