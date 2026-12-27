/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::advisory_locks::PROXY_WORKER_LIST_LOCK_CLASS;
use crate::cross_instance_worker_commands::delete_drained_workers;
use crate::worker_connection::{is_connection_closed, newest_connection_subquery};
use chrono::{Duration, NaiveDateTime};
use gradient_types::*;
use gradient_wire::messages::{WorkerAnswer, WorkerListEntry};
use rand::RngExt as _;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, QueryFilter, QueryOrder,
    TransactionTrait,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use thiserror::Error;
use tracing::warn;
use uuid::Uuid;

const MAX_WORKER_DISPLAY_NAME_CHARS: usize = 100;
pub const DISCONNECTED_WORKER_TIMEOUT: Duration = Duration::minutes(2);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredHandshakeProof {
    pub proven_peer_token_hashes: Vec<(String, String)>,
    pub dialed: Option<StoredDialedProxy>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredDialedProxy {
    pub url: String,
    pub token_projects: Vec<String>,
    pub team_worker: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProxyWorkerReplaceResult {
    pub answers: Vec<(String, WorkerAnswer)>,
    pub removed: Vec<String>,
}

#[derive(Debug, Error)]
pub enum WorkerRegistrationError {
    #[error("this worker ID is already in use by a worker the proxy added")]
    WorkerIdAlreadyUsed,
    #[error(transparent)]
    Database(#[from] DbErr),
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
enum EntryRefusalReason {
    #[error("the worker ID is not a UUID")]
    WorkerIdNotUuid,
    #[error("this worker ID is in the list more than once")]
    DuplicateWorkerId,
    #[error("worker ID already in use by another worker on this server")]
    WorkerIdInUse,
    #[error("the display name is empty")]
    WorkerDisplayNameEmpty,
    #[error("the display name is longer than {maximum} characters")]
    WorkerDisplayNameTooLong { maximum: usize },
    #[error("the display name has control characters")]
    WorkerNameHasControlCharacters,
    #[error("this proxy can add at most {maximum} workers")]
    WorkerLimitReached { maximum: u32 },
}

/// Workers that request tokens always get a new token. A response with the old token can go
/// missing, because storage records hold only the hash of that token. Other workers keep unused
/// tokens.
/// Returns `None` without a change if `connection` is closed. The proxy has then signed in again,
/// and only the list of its new session counts.
pub async fn replace_proxy_workers<C: TransactionTrait<Transaction = DatabaseTransaction>>(
    db: &C,
    proxy_worker_id: &str,
    connection: WorkerConnectionId,
    proof: &StoredHandshakeProof,
    max_added_workers: u32,
    workers: &[WorkerListEntry],
) -> Result<Option<ProxyWorkerReplaceResult>, DbErr> {
    let transaction = db.begin().await?;
    acquire_proxy_lock(&transaction, proxy_worker_id).await?;
    if is_connection_closed(&transaction, connection).await? {
        return Ok(None);
    }
    let in_use = filter_existing_worker_ids(&transaction, proxy_worker_id, workers).await?;
    let decisions = accept_worker_entries(workers, &in_use, max_added_workers);
    let accepted: Vec<&WorkerListEntry> = workers
        .iter()
        .zip(&decisions)
        .filter_map(|(entry, decision)| decision.is_ok().then_some(entry))
        .collect();
    let mut tokens: HashMap<&str, SecretString> = accepted
        .iter()
        .filter(|entry| entry.wants_signin && proof.dialed.is_none())
        .map(|entry| (entry.worker_id.as_str(), create_sign_in_token()))
        .collect();

    let removed = delete_unlisted_workers(&transaction, proxy_worker_id, &accepted).await?;
    let written =
        write_accepted_workers(&transaction, proxy_worker_id, proof, &accepted, &tokens).await?;
    transaction.commit().await?;

    let answers = workers
        .iter()
        .zip(decisions)
        .map(|(entry, decision)| {
            let still_free = decision.and_then(|()| {
                written
                    .contains(&entry.worker_id)
                    .then_some(())
                    .ok_or(EntryRefusalReason::WorkerIdInUse)
            });
            let answer = match still_free {
                Ok(()) => WorkerAnswer::Accepted {
                    sign_in_token: tokens.remove(entry.worker_id.as_str()),
                },
                Err(reason) => WorkerAnswer::Refused {
                    reason: reason.to_string(),
                },
            };
            (entry.worker_id.clone(), answer)
        })
        .collect();

    Ok(Some(ProxyWorkerReplaceResult { answers, removed }))
}

fn accept_worker_entries(
    workers: &[WorkerListEntry],
    in_use: &HashSet<String>,
    maximum: u32,
) -> Vec<Result<(), EntryRefusalReason>> {
    let mut listed = HashSet::new();
    let mut accepted = 0;

    workers
        .iter()
        .map(|entry| {
            if !is_valid_worker_uuid(entry) {
                return Err(EntryRefusalReason::WorkerIdNotUuid);
            }
            if !listed.insert(entry.worker_id.as_str()) {
                return Err(EntryRefusalReason::DuplicateWorkerId);
            }
            if in_use.contains(&entry.worker_id) {
                return Err(EntryRefusalReason::WorkerIdInUse);
            }
            validate_display_name(&entry.display_name)?;
            if accepted == maximum {
                return Err(EntryRefusalReason::WorkerLimitReached { maximum });
            }
            accepted += 1;
            Ok(())
        })
        .collect()
}

fn is_valid_worker_uuid(entry: &WorkerListEntry) -> bool {
    Uuid::parse_str(&entry.worker_id).is_ok()
}

fn validate_display_name(name: &str) -> Result<(), EntryRefusalReason> {
    if name.trim().is_empty() {
        return Err(EntryRefusalReason::WorkerDisplayNameEmpty);
    }
    if name.chars().count() > MAX_WORKER_DISPLAY_NAME_CHARS {
        return Err(EntryRefusalReason::WorkerDisplayNameTooLong {
            maximum: MAX_WORKER_DISPLAY_NAME_CHARS,
        });
    }
    if name.chars().any(char::is_control) {
        return Err(EntryRefusalReason::WorkerNameHasControlCharacters);
    }
    Ok(())
}

fn create_sign_in_token() -> SecretString {
    let mut raw = [0u8; 32];
    rand::rng().fill(&mut raw);
    hex::encode(raw).into()
}

fn hash_sign_in_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

crate::sql_fn! {
    ACQUIRE_PROXY_LOCK = || format!(
        "SELECT pg_advisory_xact_lock({PROXY_WORKER_LIST_LOCK_CLASS}, hashtext($1::text))"
    ),
        params = [Text("proxy")];
}

async fn acquire_proxy_lock(
    transaction: &DatabaseTransaction,
    proxy_worker_id: &str,
) -> Result<(), DbErr> {
    transaction
        .execute_raw(ACQUIRE_PROXY_LOCK.bind([proxy_worker_id.into()]))
        .await?;
    Ok(())
}

crate::sql! {
    FILTER_EXISTING_WORKER_IDS = "SELECT worker_id FROM worker_registration WHERE worker_id = ANY($2::text[]) \
         UNION SELECT worker_id FROM team_worker WHERE worker_id = ANY($2::text[]) \
         UNION SELECT worker_id FROM proxy_added_workers \
               WHERE worker_id = ANY($2::text[]) AND proxy_worker_id <> $1::text",
        params = [Text("proxy"), Texts("worker", 50)];

    WRITE_ACCEPTED_WORKERS = "INSERT INTO proxy_added_workers AS stored \
             (worker_id, proxy_worker_id, display_name, sign_in_token_hash, proxy_proof, added_at) \
         SELECT listed.worker_id, $1::text, listed.display_name, NULLIF(listed.sign_in_token_hash, ''), \
                $2::jsonb, $3::timestamp \
         FROM unnest($4::text[], $5::text[], $6::text[]) \
              AS listed(worker_id, display_name, sign_in_token_hash) \
         ORDER BY listed.worker_id \
         ON CONFLICT (worker_id) DO UPDATE SET \
             display_name = excluded.display_name, \
             proxy_proof = excluded.proxy_proof, \
             sign_in_token_hash = COALESCE(excluded.sign_in_token_hash, stored.sign_in_token_hash) \
         WHERE stored.proxy_worker_id = excluded.proxy_worker_id \
         RETURNING stored.worker_id",
        params = [Text("proxy"), Text("{}"), Now, Texts("worker", 1), Texts("Worker", 1), Texts("", 1)];
}

crate::sql_fn! {
    PROXY_IDS_WITHOUT_RECENT_CONNECTION = || format!(
        "SELECT added.proxy_worker_id \
         FROM (SELECT DISTINCT proxy_worker_id FROM proxy_added_workers) added \
         WHERE {}",
        no_recent_proxy_connection_sql(),
    ),
        params = [Now],
        tier = Sweep;

    REMOVE_INACTIVE_PROXY_WORKERS = || format!(
        "DELETE FROM proxy_added_workers added \
         WHERE added.proxy_worker_id = $2::text AND {} \
         RETURNING added.worker_id",
        no_recent_proxy_connection_sql(),
    ),
        params = [Now, Text("proxy")],
        tier = Sweep;

    FIND_REMOVED_PROXY_WORKERS = || format!(
        "SELECT listed.worker_id FROM unnest($1::text[]) AS listed(worker_id) \
         WHERE EXISTS (SELECT 1 FROM {newest} worker_connection \
                       WHERE worker_connection.proxy_worker_id IS NOT NULL) \
           AND NOT EXISTS (SELECT 1 FROM proxy_added_workers added \
                           WHERE added.worker_id = listed.worker_id)",
        newest = newest_connection_subquery("listed.worker_id"),
    ),
        params = [Texts("worker", 50)],
        tier = Sweep;
}

fn no_recent_proxy_connection_sql() -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM {newest} proxy_connection \
                     WHERE proxy_connection.disconnected_at IS NULL \
                        OR proxy_connection.disconnected_at > $1::timestamp)",
        newest = newest_connection_subquery("added.proxy_worker_id"),
    )
}

async fn filter_existing_worker_ids(
    transaction: &DatabaseTransaction,
    proxy_worker_id: &str,
    workers: &[WorkerListEntry],
) -> Result<HashSet<String>, DbErr> {
    let listed: Vec<String> = workers
        .iter()
        .filter(|entry| is_valid_worker_uuid(entry))
        .map(|entry| entry.worker_id.clone())
        .collect();
    transaction
        .query_all_raw(FILTER_EXISTING_WORKER_IDS.bind([proxy_worker_id.into(), listed.into()]))
        .await?
        .iter()
        .map(|row| row.try_get("", "worker_id"))
        .collect()
}

async fn write_accepted_workers(
    transaction: &DatabaseTransaction,
    proxy_worker_id: &str,
    proof: &StoredHandshakeProof,
    accepted: &[&WorkerListEntry],
    tokens: &HashMap<&str, SecretString>,
) -> Result<HashSet<String>, DbErr> {
    let ids: Vec<String> = accepted.iter().map(|w| w.worker_id.clone()).collect();
    let names: Vec<String> = accepted.iter().map(|w| w.display_name.clone()).collect();
    let token_hashes: Vec<String> = accepted
        .iter()
        .map(|w| tokens.get(w.worker_id.as_str()))
        .map(|token| token.map_or_else(String::new, |t| hash_sign_in_token(t.expose())))
        .collect();
    transaction
        .query_all_raw(WRITE_ACCEPTED_WORKERS.bind([
            proxy_worker_id.into(),
            serialize_handshake_proof(proof)?.to_string().into(),
            now().into(),
            ids.into(),
            names.into(),
            token_hashes.into(),
        ]))
        .await?
        .iter()
        .map(|row| row.try_get("", "worker_id"))
        .collect()
}

async fn delete_unlisted_workers(
    transaction: &DatabaseTransaction,
    proxy_worker_id: &str,
    accepted: &[&WorkerListEntry],
) -> Result<Vec<String>, DbErr> {
    let mut removed: Vec<String> = EProxyAddedWorkers::delete_many()
        .filter(CProxyAddedWorkers::ProxyWorkerId.eq(proxy_worker_id))
        .filter(
            CProxyAddedWorkers::WorkerId.is_not_in(accepted.iter().map(|w| w.worker_id.as_str())),
        )
        .exec_with_returning(transaction)
        .await?
        .into_iter()
        .map(|worker| worker.worker_id)
        .collect();
    removed.sort_unstable();
    delete_drained_workers(transaction, &removed).await?;
    Ok(removed)
}

fn serialize_handshake_proof(proof: &StoredHandshakeProof) -> Result<serde_json::Value, DbErr> {
    serde_json::to_value(proof).map_err(|e| DbErr::Json(e.to_string()))
}

pub async fn update_stored_proof(
    db: &impl ConnectionTrait,
    proxy_worker_id: &str,
    proof: &StoredHandshakeProof,
) -> Result<(), DbErr> {
    EProxyAddedWorkers::update_many()
        .col_expr(
            CProxyAddedWorkers::ProxyProof,
            Expr::value(serialize_handshake_proof(proof)?),
        )
        .filter(CProxyAddedWorkers::ProxyWorkerId.eq(proxy_worker_id))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn consume_worker_sign_in_token(
    db: &impl ConnectionTrait,
    worker_id: &str,
    token: &str,
) -> Result<Option<MProxyAddedWorkers>, DbErr> {
    let signed_in = EProxyAddedWorkers::update_many()
        .col_expr(
            CProxyAddedWorkers::SignInTokenHash,
            Expr::value(None::<String>),
        )
        .filter(CProxyAddedWorkers::WorkerId.eq(worker_id))
        .filter(CProxyAddedWorkers::SignInTokenHash.eq(hash_sign_in_token(token)))
        .exec_with_returning(db)
        .await?;
    Ok(signed_in.into_iter().next())
}

pub async fn find_added_worker_by_id(
    db: &impl ConnectionTrait,
    worker_id: &str,
) -> Result<Option<MProxyAddedWorkers>, DbErr> {
    EProxyAddedWorkers::find_by_id(worker_id.to_owned())
        .one(db)
        .await
}

pub async fn load_proxy_added_workers(
    db: &impl ConnectionTrait,
    proxy_worker_id: &str,
) -> Result<Vec<MProxyAddedWorkers>, DbErr> {
    EProxyAddedWorkers::find()
        .filter(CProxyAddedWorkers::ProxyWorkerId.eq(proxy_worker_id))
        .order_by_asc(CProxyAddedWorkers::WorkerId)
        .all(db)
        .await
}

pub async fn load_added_workers_for_proxies(
    db: &impl ConnectionTrait,
    proxy_worker_ids: &[String],
) -> Result<Vec<MProxyAddedWorkers>, DbErr> {
    if proxy_worker_ids.is_empty() {
        return Ok(Vec::new());
    }
    EProxyAddedWorkers::find()
        .filter(CProxyAddedWorkers::ProxyWorkerId.is_in(proxy_worker_ids))
        .order_by_asc(CProxyAddedWorkers::WorkerId)
        .all(db)
        .await
}

pub async fn load_all_added_workers(
    db: &impl ConnectionTrait,
) -> Result<Vec<MProxyAddedWorkers>, DbErr> {
    EProxyAddedWorkers::find().all(db).await
}

/// Lock the proxy before the DELETE. The DELETE can then detect a connection from a proxy that
/// logged in again at the same moment. The worker list can stay.
pub async fn remove_inactive_proxy_workers<C>(
    db: &C,
    now: NaiveDateTime,
) -> Result<Vec<String>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction> + ConnectionTrait,
{
    let worker_keep_after = now - DISCONNECTED_WORKER_TIMEOUT;
    let mut removed = Vec::new();
    for proxy in proxy_ids_without_recent_connection(db, worker_keep_after).await? {
        match delete_inactive_workers(db, &proxy, worker_keep_after).await {
            Ok(deleted) => removed.extend(deleted),
            Err(e) => {
                warn!(error = %e, proxy_worker_id = %proxy, "Failed to delete the workers of a proxy that was offline for 2 minutes. Retry on the next check.");
            }
        }
    }
    Ok(removed)
}

async fn delete_inactive_workers<C>(
    db: &C,
    proxy_worker_id: &str,
    worker_keep_after: NaiveDateTime,
) -> Result<Vec<String>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let transaction = db.begin().await?;
    acquire_proxy_lock(&transaction, proxy_worker_id).await?;
    let deleted = transaction
        .query_all_raw(
            REMOVE_INACTIVE_PROXY_WORKERS.bind([worker_keep_after.into(), proxy_worker_id.into()]),
        )
        .await?
        .iter()
        .map(|row| row.try_get("", "worker_id"))
        .collect::<Result<Vec<String>, DbErr>>()?;
    delete_drained_workers(&transaction, &deleted).await?;
    transaction.commit().await?;
    Ok(deleted)
}

async fn proxy_ids_without_recent_connection(
    db: &impl ConnectionTrait,
    worker_keep_after: NaiveDateTime,
) -> Result<Vec<String>, DbErr> {
    db.query_all_raw(PROXY_IDS_WITHOUT_RECENT_CONNECTION.bind([worker_keep_after.into()]))
        .await?
        .iter()
        .map(|row| row.try_get("", "proxy_worker_id"))
        .collect()
}

pub async fn find_removed_proxy_workers(
    db: &impl ConnectionTrait,
    worker_ids: &[String],
) -> Result<Vec<String>, DbErr> {
    if worker_ids.is_empty() {
        return Ok(Vec::new());
    }

    db.query_all_raw(FIND_REMOVED_PROXY_WORKERS.bind([worker_ids.to_vec().into()]))
        .await?
        .iter()
        .map(|row| row.try_get("", "worker_id"))
        .collect()
}

pub(crate) async fn reject_proxy_added_worker(
    db: &impl ConnectionTrait,
    worker_id: &str,
) -> Result<(), WorkerRegistrationError> {
    match find_added_worker_by_id(db, worker_id).await? {
        Some(_) => Err(WorkerRegistrationError::WorkerIdAlreadyUsed),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::worker_samples::{latest_speeds, window_start_sql, workers_serving};
    use crate::projects::workers::worker_ids_for_project;
    use crate::store_path_content_variant_trust::{
        ProvenWorkerCredentialIds, find_worker_credentials_for_project_job,
    };
    use crate::worker_names::load_visible_worker_names;
    use gradient_entity::{worker_connection, worker_sample};
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::ids::{project_id, team_id};
    use gradient_fixtures::{rows, test_date};
    use sea_orm::DatabaseConnection;

    const PROXY: &str = "00000000-0000-4000-8000-000000000000";
    const WORKER_ONE: &str = "00000000-0000-4000-8000-000000000001";
    const WORKER_TWO: &str = "00000000-0000-4000-8000-000000000002";
    const WORKER_THREE: &str = "00000000-0000-4000-8000-000000000003";
    const WORKER_FOUR: &str = "00000000-0000-4000-8000-000000000004";

    struct ProxyTestSetup {
        db: TestDatabase,
        conn: DatabaseConnection,
        registration: MWorkerRegistration,
    }

    impl ProxyTestSetup {
        async fn create() -> Self {
            let db = TestDatabase::create().await;
            let conn = db.connection();
            crate::rows::insert::<EUser, _>(&conn, rows::user())
                .await
                .expect("the owner is written");
            crate::rows::insert::<EProject, _>(&conn, rows::project())
                .await
                .expect("the project is written");
            let registration =
                crate::worker_registrations::insert(&conn, make_worker_registration(PROXY))
                    .await
                    .expect("the registration of the proxy is written");
            Self {
                db,
                conn,
                registration,
            }
        }

        async fn replace_workers(&self, workers: &[WorkerListEntry]) -> ProxyWorkerReplaceResult {
            let proof = proxy_dialed_server_with_project_proof();
            self.replace_workers_with_proof(&proof, 50, workers).await
        }

        async fn replace_workers_with_proof(
            &self,
            proof: &StoredHandshakeProof,
            maximum: u32,
            workers: &[WorkerListEntry],
        ) -> ProxyWorkerReplaceResult {
            let open_connection = WorkerConnectionId::now_v7();
            replace_proxy_workers(&self.conn, PROXY, open_connection, proof, maximum, workers)
                .await
                .expect("the list is stored")
                .expect("the session of the proxy is open")
        }

        async fn proxy_worker_ids(&self) -> Vec<String> {
            load_proxy_added_workers(&self.conn, PROXY)
                .await
                .expect("the workers are read")
                .into_iter()
                .map(|worker| worker.worker_id)
                .collect()
        }

        async fn insert_drained_workers(&self, workers: &[&str]) {
            for worker in workers {
                self.db
                    .execute(&format!(
                        "INSERT INTO drained_worker (worker_id, requested_at) \
                         VALUES ('{worker}', now() AT TIME ZONE 'UTC')"
                    ))
                    .await;
            }
        }

        async fn sorted_drained_worker_ids(&self) -> Vec<String> {
            self.db
                .texts("SELECT worker_id FROM drained_worker ORDER BY worker_id")
                .await
        }

        async fn insert_worker_connection(
            &self,
            worker: &str,
            proxy: Option<&str>,
            connected_at: NaiveDateTime,
            disconnected_at: Option<NaiveDateTime>,
        ) -> WorkerConnectionId {
            let id = WorkerConnectionId::now_v7();
            crate::rows::insert::<worker_connection::Entity, _>(
                &self.conn,
                worker_connection::Model {
                    id,
                    worker_id: worker.into(),
                    connected_at,
                    disconnected_at,
                    capabilities: serde_json::json!({}),
                    proxy_worker_id: proxy.map(Into::into),
                    display_name: proxy.map(|_| format!("VM {worker}")),
                    ..Default::default()
                },
            )
            .await
            .expect("the connection is written");
            id
        }
    }

    fn make_worker_registration(worker_id: &str) -> MWorkerRegistration {
        MWorkerRegistration {
            peer_id: project_id(),
            worker_id: worker_id.into(),
            created_by: None,
            ..rows::worker_registration(true, true)
        }
    }

    fn make_worker_entry(worker_id: &str, wants_signin: bool) -> WorkerListEntry {
        WorkerListEntry {
            worker_id: worker_id.into(),
            display_name: format!("VM {worker_id}"),
            wants_signin,
        }
    }

    fn proxy_dialed_server_with_project_proof() -> StoredHandshakeProof {
        StoredHandshakeProof {
            proven_peer_token_hashes: vec![(project_id().to_string(), "hash".into())],
            dialed: None,
        }
    }

    fn replacement_worker_sign_in_token(
        result: &ProxyWorkerReplaceResult,
        worker_id: &str,
    ) -> Option<String> {
        let (_, answer) = result
            .answers
            .iter()
            .find(|(id, _)| id == worker_id)
            .expect("the worker has an answer");
        match answer {
            WorkerAnswer::Accepted { sign_in_token } => {
                sign_in_token.as_ref().map(|token| token.expose().into())
            }
            WorkerAnswer::Refused { reason } => panic!("{worker_id} is refused: {reason}"),
        }
    }

    fn worker_refusal_reasons(result: &ProxyWorkerReplaceResult) -> Vec<Option<&str>> {
        result
            .answers
            .iter()
            .map(|(_, answer)| match answer {
                WorkerAnswer::Accepted { .. } => None,
                WorkerAnswer::Refused { reason } => Some(reason.as_str()),
            })
            .collect()
    }

    #[tokio::test]
    async fn listed_workers_are_accepted_with_a_token_only_when_they_want_one() {
        let setup = ProxyTestSetup::create().await;
        let list = [
            make_worker_entry(WORKER_ONE, true),
            make_worker_entry(WORKER_TWO, false),
        ];

        let result = setup.replace_workers(&list).await;

        let token = replacement_worker_sign_in_token(&result, WORKER_ONE)
            .expect("the worker wants a token");
        assert_eq!(token.len(), 64);
        assert_eq!(replacement_worker_sign_in_token(&result, WORKER_TWO), None);
        assert!(result.removed.is_empty());
        let stored = load_proxy_added_workers(&setup.conn, PROXY).await.unwrap();
        assert_eq!(
            stored
                .iter()
                .map(|w| (w.worker_id.as_str(), w.display_name.as_str()))
                .collect::<Vec<_>>(),
            [
                (WORKER_ONE, format!("VM {WORKER_ONE}").as_str()),
                (WORKER_TWO, format!("VM {WORKER_TWO}").as_str()),
            ]
        );
        assert_eq!(
            stored[0].sign_in_token_hash,
            Some(hash_sign_in_token(&token))
        );
        assert_eq!(stored[1].sign_in_token_hash, None);
        assert_eq!(
            serde_json::from_value::<StoredHandshakeProof>(stored[0].proxy_proof.clone()).unwrap(),
            proxy_dialed_server_with_project_proof()
        );

        let dialed = StoredHandshakeProof {
            proven_peer_token_hashes: Vec::new(),
            dialed: Some(StoredDialedProxy {
                url: "wss://proxy.example/proto".into(),
                token_projects: vec![project_id().to_string()],
                team_worker: false,
            }),
        };
        let result = setup
            .replace_workers_with_proof(&dialed, 50, &[make_worker_entry(WORKER_THREE, true)])
            .await;
        assert_eq!(
            replacement_worker_sign_in_token(&result, WORKER_THREE),
            None
        );
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn a_repeated_list_keeps_the_token_of_a_waiting_worker() {
        let setup = ProxyTestSetup::create().await;
        let first = setup
            .replace_workers(&[make_worker_entry(WORKER_ONE, true)])
            .await;
        let token =
            replacement_worker_sign_in_token(&first, WORKER_ONE).expect("the worker wants a token");

        let second = setup
            .replace_workers(&[
                make_worker_entry(WORKER_ONE, false),
                make_worker_entry(WORKER_TWO, true),
            ])
            .await;

        assert_eq!(replacement_worker_sign_in_token(&second, WORKER_ONE), None);
        let signed_in = consume_worker_sign_in_token(&setup.conn, WORKER_ONE, &token)
            .await
            .unwrap()
            .expect("the first token still signs in");
        assert_eq!(signed_in.proxy_worker_id, PROXY);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn a_worker_that_asks_again_after_a_lost_answer_gets_a_token_that_works() {
        let setup = ProxyTestSetup::create().await;
        let list = [make_worker_entry(WORKER_ONE, true)];
        let lost =
            replacement_worker_sign_in_token(&setup.replace_workers(&list).await, WORKER_ONE)
                .unwrap();

        let token =
            replacement_worker_sign_in_token(&setup.replace_workers(&list).await, WORKER_ONE)
                .unwrap();

        for (token, signs_in) in [(&lost, false), (&token, true)] {
            assert_eq!(
                consume_worker_sign_in_token(&setup.conn, WORKER_ONE, token)
                    .await
                    .unwrap()
                    .is_some(),
                signs_in
            );
        }
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn a_sign_in_token_works_once() {
        let setup = ProxyTestSetup::create().await;
        let result = setup
            .replace_workers(&[make_worker_entry(WORKER_ONE, true)])
            .await;
        let token = replacement_worker_sign_in_token(&result, WORKER_ONE).unwrap();

        let first = consume_worker_sign_in_token(&setup.conn, WORKER_ONE, &token)
            .await
            .unwrap();
        let second = consume_worker_sign_in_token(&setup.conn, WORKER_ONE, &token)
            .await
            .unwrap();

        assert_eq!(first.map(|w| w.worker_id).as_deref(), Some(WORKER_ONE));
        assert_eq!(second, None);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn a_wrong_token_does_not_consume_the_right_one() {
        let setup = ProxyTestSetup::create().await;
        let list = [
            make_worker_entry(WORKER_ONE, true),
            make_worker_entry(WORKER_TWO, true),
        ];
        let result = setup.replace_workers(&list).await;
        let [token, token_of_b] = [WORKER_ONE, WORKER_TWO]
            .map(|id| replacement_worker_sign_in_token(&result, id).unwrap());

        for wrong in ["", "wrong", &hash_sign_in_token(&token), &token_of_b] {
            assert_eq!(
                consume_worker_sign_in_token(&setup.conn, WORKER_ONE, wrong)
                    .await
                    .unwrap(),
                None
            );
        }

        assert!(
            consume_worker_sign_in_token(&setup.conn, WORKER_ONE, &token)
                .await
                .unwrap()
                .is_some()
        );
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn ids_of_registrations_team_workers_and_other_proxies_are_refused() {
        let setup = ProxyTestSetup::create().await;
        crate::rows::insert::<ETeam, _>(&setup.conn, rows::team())
            .await
            .unwrap();
        crate::teams::workers::register(
            &setup.conn,
            MTeamWorker {
                id: TeamWorkerId::now_v7(),
                team: team_id(),
                worker_id: WORKER_TWO.into(),
                created_at: test_date(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let proof = proxy_dialed_server_with_project_proof();
        let of_other_proxy = [make_worker_entry(WORKER_THREE, true)];
        replace_proxy_workers(
            &setup.conn,
            "other-proxy",
            WorkerConnectionId::now_v7(),
            &proof,
            50,
            &of_other_proxy,
        )
        .await
        .unwrap();

        let result = setup
            .replace_workers(
                &[PROXY, WORKER_TWO, WORKER_THREE, WORKER_ONE]
                    .map(|id| make_worker_entry(id, true)),
            )
            .await;

        let in_use = EntryRefusalReason::WorkerIdInUse.to_string();
        let in_use = Some(in_use.as_str());
        assert_eq!(
            worker_refusal_reasons(&result),
            [in_use, in_use, in_use, None]
        );
        let kept = find_added_worker_by_id(&setup.conn, WORKER_THREE)
            .await
            .unwrap()
            .expect("the worker of the other proxy stays");
        assert_eq!(kept.proxy_worker_id, "other-proxy");
        assert_eq!(setup.proxy_worker_ids().await, [WORKER_ONE]);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn an_id_that_a_proxy_added_cannot_be_registered() {
        let setup = ProxyTestSetup::create().await;
        setup
            .replace_workers(&[make_worker_entry(WORKER_ONE, true)])
            .await;

        let registration =
            crate::worker_registrations::insert(&setup.conn, make_worker_registration(WORKER_ONE))
                .await;
        let team_worker = crate::teams::workers::register(
            &setup.conn,
            MTeamWorker {
                worker_id: WORKER_ONE.into(),
                ..Default::default()
            },
        )
        .await;

        assert!(matches!(
            registration,
            Err(WorkerRegistrationError::WorkerIdAlreadyUsed)
        ));
        assert!(matches!(
            team_worker,
            Err(WorkerRegistrationError::WorkerIdAlreadyUsed)
        ));
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn the_same_id_twice_is_accepted_once_and_refused_once() {
        let setup = ProxyTestSetup::create().await;

        let result = setup
            .replace_workers(&[
                make_worker_entry(WORKER_ONE, true),
                make_worker_entry(WORKER_ONE, true),
            ])
            .await;

        assert_eq!(
            worker_refusal_reasons(&result),
            [
                None,
                Some(EntryRefusalReason::DuplicateWorkerId.to_string().as_str())
            ]
        );
        let token = replacement_worker_sign_in_token(&result, WORKER_ONE).unwrap();
        assert!(
            consume_worker_sign_in_token(&setup.conn, WORKER_ONE, &token)
                .await
                .unwrap()
                .is_some()
        );
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn workers_beyond_the_maximum_are_refused_in_list_order() {
        let setup = ProxyTestSetup::create().await;
        let proof = proxy_dialed_server_with_project_proof();
        let list = [WORKER_THREE, WORKER_TWO, WORKER_ONE].map(|id| make_worker_entry(id, true));

        let result = setup.replace_workers_with_proof(&proof, 2, &list).await;

        let reasons = worker_refusal_reasons(&result);
        assert_eq!(reasons[..2], [None, None]);
        assert!(
            reasons[2]
                .expect("the third worker is refused")
                .contains('2')
        );
        assert_eq!(setup.proxy_worker_ids().await, [WORKER_TWO, WORKER_THREE]);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn names_over_100_characters_or_with_control_characters_are_refused() {
        let setup = ProxyTestSetup::create().await;
        let list = [
            (WORKER_ONE, "ü".repeat(100)),
            (WORKER_TWO, "ü".repeat(101)),
            (WORKER_THREE, "VM\n1".into()),
            (WORKER_FOUR, "VM\0".into()),
        ]
        .map(|(id, display_name)| WorkerListEntry {
            display_name,
            ..make_worker_entry(id, true)
        });

        let result = setup.replace_workers(&list).await;

        let refused: Vec<bool> = worker_refusal_reasons(&result)
            .iter()
            .map(Option::is_some)
            .collect();
        assert_eq!(refused, [false, true, true, true]);
        assert_eq!(setup.proxy_worker_ids().await, [WORKER_ONE]);
        setup.db.finish().await;
    }

    #[test]
    fn names_that_are_empty_or_only_spaces_are_refused() {
        let list = ["", "   ", "VM 1"].map(|display_name| WorkerListEntry {
            display_name: display_name.into(),
            ..make_worker_entry(&Uuid::now_v7().to_string(), true)
        });

        let decisions = accept_worker_entries(&list, &HashSet::new(), 3);

        let refused = Err(EntryRefusalReason::WorkerDisplayNameEmpty);
        assert_eq!(decisions, [refused, refused, Ok(())]);
    }

    #[tokio::test]
    async fn an_id_that_is_not_a_uuid_is_refused_without_the_other_entries() {
        let setup = ProxyTestSetup::create().await;
        let oversized = WORKER_ONE.repeat(1000);
        let list =
            ["VM\0", &oversized, "", "worker", WORKER_ONE].map(|id| make_worker_entry(id, true));

        let result = setup.replace_workers(&list).await;

        let not_uuid = Some("the worker ID is not a UUID");
        assert_eq!(
            worker_refusal_reasons(&result),
            [not_uuid, not_uuid, not_uuid, not_uuid, None]
        );
        assert_eq!(setup.proxy_worker_ids().await, [WORKER_ONE]);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn missing_workers_are_removed_and_returned() {
        let setup = ProxyTestSetup::create().await;
        setup
            .replace_workers(
                &[WORKER_ONE, WORKER_TWO, WORKER_THREE].map(|id| make_worker_entry(id, false)),
            )
            .await;

        let result = setup
            .replace_workers(&[make_worker_entry(WORKER_TWO, false)])
            .await;

        assert_eq!(result.removed, [WORKER_ONE, WORKER_THREE]);
        assert_eq!(setup.proxy_worker_ids().await, [WORKER_TWO]);
        assert_eq!(setup.replace_workers(&[]).await.removed, [WORKER_TWO]);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn an_added_worker_listed_again_with_an_empty_name_is_removed() {
        let setup = ProxyTestSetup::create().await;
        let list = [WORKER_ONE, WORKER_TWO].map(|id| make_worker_entry(id, false));
        setup.replace_workers(&list).await;
        let renamed = WorkerListEntry {
            display_name: String::new(),
            ..make_worker_entry(WORKER_ONE, false)
        };

        let result = setup
            .replace_workers(&[renamed, make_worker_entry(WORKER_TWO, false)])
            .await;

        let empty = EntryRefusalReason::WorkerDisplayNameEmpty.to_string();
        assert_eq!(
            worker_refusal_reasons(&result),
            [Some(empty.as_str()), None]
        );
        assert_eq!(result.removed, [WORKER_ONE]);
        assert_eq!(setup.proxy_worker_ids().await, [WORKER_TWO]);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn a_failed_registration_check_leaves_other_workers_listed() {
        let setup = ProxyTestSetup::create().await;
        let list = [WORKER_ONE, WORKER_TWO].map(|id| make_worker_entry(id, false));
        setup.replace_workers(&list).await;
        crate::rows::insert::<EWorkerRegistration, _>(
            &setup.conn,
            make_worker_registration(WORKER_ONE),
        )
        .await
        .unwrap();

        let result = setup.replace_workers(&list).await;

        assert!(matches!(
            worker_refusal_reasons(&result)[..],
            [Some(_), None]
        ));
        assert_eq!(result.removed, [WORKER_ONE]);
        assert_eq!(setup.proxy_worker_ids().await, [WORKER_TWO]);

        setup
            .db
            .execute("ALTER TABLE team_worker RENAME TO unreadable")
            .await;
        let proof = proxy_dialed_server_with_project_proof();
        let open_connection = WorkerConnectionId::now_v7();
        let failed =
            replace_proxy_workers(&setup.conn, PROXY, open_connection, &proof, 50, &[]).await;

        assert!(failed.is_err());
        assert_eq!(setup.proxy_worker_ids().await, [WORKER_TWO]);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn an_access_recheck_of_a_proxy_also_reaches_its_workers_on_other_instances() {
        use crate::cross_instance_worker_commands::{
            list_open_access_recheck_requests, request_access_recheck,
        };
        let setup = ProxyTestSetup::create().await;
        let other_instance = ServerInstanceId::now_v7();
        for (worker, proxy) in [
            (PROXY, None),
            (WORKER_ONE, Some(PROXY)),
            (WORKER_TWO, Some("other-proxy")),
        ] {
            crate::rows::insert::<worker_connection::Entity, _>(
                &setup.conn,
                worker_connection::Model {
                    id: WorkerConnectionId::now_v7(),
                    worker_id: worker.into(),
                    connected_at: test_date(),
                    capabilities: serde_json::json!({}),
                    proxy_worker_id: proxy.map(Into::into),
                    server_instance: Some(other_instance),
                    ..Default::default()
                },
            )
            .await
            .expect("the connection is written");
        }

        request_access_recheck(&setup.conn, PROXY, ServerInstanceId::now_v7())
            .await
            .unwrap();

        let requested: HashSet<String> =
            list_open_access_recheck_requests(&setup.conn, other_instance)
                .await
                .unwrap()
                .into_iter()
                .map(|(_, worker, _)| worker)
                .collect();
        assert_eq!(
            requested,
            HashSet::from([PROXY, WORKER_ONE].map(String::from))
        );
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn a_list_from_a_closed_session_of_the_proxy_changes_nothing() {
        let setup = ProxyTestSetup::create().await;
        setup
            .replace_workers(&[make_worker_entry(WORKER_ONE, false)])
            .await;
        let now = test_date();
        let closed = setup
            .insert_worker_connection(PROXY, None, now - Duration::hours(1), Some(now))
            .await;
        setup.insert_worker_connection(PROXY, None, now, None).await;
        let proof = proxy_dialed_server_with_project_proof();

        let late = [make_worker_entry(WORKER_TWO, true)];
        let result = replace_proxy_workers(&setup.conn, PROXY, closed, &proof, 50, &late)
            .await
            .unwrap();

        assert_eq!(result, None);
        assert_eq!(setup.proxy_worker_ids().await, [WORKER_ONE]);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn workers_of_a_proxy_without_connection_for_two_minutes_are_removed() {
        let setup = ProxyTestSetup::create().await;
        let now = test_date();
        let connected_at = now - Duration::hours(1);
        setup
            .replace_workers(&[make_worker_entry(WORKER_ONE, false)])
            .await;
        setup
            .insert_worker_connection(PROXY, None, connected_at, Some(now))
            .await;

        let kept = remove_inactive_proxy_workers(&setup.conn, now + Duration::seconds(119))
            .await
            .unwrap();
        let removed = remove_inactive_proxy_workers(&setup.conn, now + Duration::seconds(121))
            .await
            .unwrap();

        assert!(kept.is_empty());
        assert_eq!(removed, [WORKER_ONE]);
        setup
            .replace_workers(&[make_worker_entry(WORKER_ONE, false)])
            .await;
        setup.insert_worker_connection(PROXY, None, now, None).await;
        let connected = remove_inactive_proxy_workers(&setup.conn, now + Duration::days(1))
            .await
            .unwrap();
        assert!(connected.is_empty());
        assert_eq!(setup.proxy_worker_ids().await, [WORKER_ONE]);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn drains_of_removed_workers_are_deleted_with_the_list_entries() {
        let setup = ProxyTestSetup::create().await;
        let list = [WORKER_ONE, WORKER_TWO].map(|id| make_worker_entry(id, false));
        setup.replace_workers(&list).await;
        setup
            .insert_drained_workers(&[WORKER_ONE, WORKER_TWO, WORKER_THREE])
            .await;

        setup.replace_workers(&list[1..]).await;
        assert_eq!(
            setup.sorted_drained_worker_ids().await,
            [WORKER_TWO, WORKER_THREE]
        );

        let removed = remove_inactive_proxy_workers(&setup.conn, test_date())
            .await
            .unwrap();
        assert_eq!(removed, [WORKER_TWO]);
        assert_eq!(setup.sorted_drained_worker_ids().await, [WORKER_THREE]);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn a_proxy_whose_removal_fails_does_not_hide_the_removed_workers_of_other_proxies() {
        let setup = ProxyTestSetup::create().await;
        let proof = proxy_dialed_server_with_project_proof();
        for (proxy, worker) in [
            ("proxy-1", WORKER_ONE),
            ("proxy-2", WORKER_TWO),
            ("proxy-3", WORKER_THREE),
        ] {
            let list = [make_worker_entry(worker, false)];
            let open_connection = WorkerConnectionId::now_v7();
            replace_proxy_workers(&setup.conn, proxy, open_connection, &proof, 50, &list)
                .await
                .unwrap()
                .expect("the connection of the proxy is open");
        }
        setup.insert_drained_workers(&[WORKER_TWO]).await;
        setup
            .db
            .execute(
                "CREATE FUNCTION refuse_delete() RETURNS trigger LANGUAGE plpgsql \
                 AS $$ BEGIN RAISE EXCEPTION 'refused'; END $$",
            )
            .await;
        setup
            .db
            .execute(
                "CREATE TRIGGER refuse_delete BEFORE DELETE ON drained_worker \
                 FOR EACH ROW EXECUTE FUNCTION refuse_delete()",
            )
            .await;

        let mut removed = remove_inactive_proxy_workers(&setup.conn, test_date())
            .await
            .unwrap();

        removed.sort();
        assert_eq!(removed, [WORKER_ONE, WORKER_THREE]);
        let kept = find_added_worker_by_id(&setup.conn, WORKER_TWO)
            .await
            .unwrap();
        assert!(kept.is_some(), "the next check removes it again");
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn the_list_of_a_proxy_that_signs_in_during_the_removal_stays() {
        let setup = ProxyTestSetup::create().await;
        let now = test_date();
        let list = [make_worker_entry(WORKER_ONE, false)];
        setup.replace_workers(&list).await;
        setup
            .insert_worker_connection(PROXY, None, now - Duration::hours(1), Some(now))
            .await;
        let sign_in = setup.conn.begin().await.unwrap();
        acquire_proxy_lock(&sign_in, PROXY).await.unwrap();

        let (removed, ()) = tokio::join!(
            remove_inactive_proxy_workers(&setup.conn, now + Duration::hours(1)),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                setup
                    .insert_worker_connection(PROXY, None, now + Duration::minutes(59), None)
                    .await;
                sign_in.commit().await.unwrap();
            }
        );

        assert!(removed.unwrap().is_empty());
        assert_eq!(setup.proxy_worker_ids().await, [WORKER_ONE]);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn only_added_workers_that_left_the_list_are_found_as_removed() {
        let setup = ProxyTestSetup::create().await;
        setup
            .replace_workers(&[make_worker_entry(WORKER_ONE, false)])
            .await;
        for (worker, proxy) in [
            (WORKER_ONE, Some(PROXY)),
            (WORKER_TWO, Some(PROXY)),
            (WORKER_THREE, None),
        ] {
            setup
                .insert_worker_connection(worker, proxy, test_date(), None)
                .await;
        }
        let ids = [WORKER_ONE, WORKER_TWO, WORKER_THREE, WORKER_FOUR].map(str::to_owned);

        let removed = find_removed_proxy_workers(&setup.conn, &ids).await.unwrap();

        assert_eq!(removed, [WORKER_TWO]);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn an_output_of_an_added_worker_is_trusted_through_the_proxy_registration() {
        let setup = ProxyTestSetup::create().await;
        let of_proxy = ProvenWorkerCredentialIds {
            worker_registrations: vec![setup.registration.id],
            team_worker: None,
        };
        setup
            .replace_workers(&[make_worker_entry(WORKER_ONE, false)])
            .await;
        setup
            .insert_worker_connection(WORKER_ONE, Some(PROXY), test_date(), None)
            .await;

        for listed in [true, false] {
            if !listed {
                setup.replace_workers(&[]).await;
            }
            assert_eq!(
                find_worker_credentials_for_project_job(&setup.conn, WORKER_ONE, project_id())
                    .await
                    .unwrap(),
                of_proxy
            );
        }
        assert_eq!(
            find_worker_credentials_for_project_job(&setup.conn, WORKER_ONE, ProjectId::now_v7())
                .await
                .unwrap(),
            ProvenWorkerCredentialIds::default()
        );

        setup
            .db
            .execute("UPDATE worker_connection SET disconnected_at = connected_at")
            .await;
        setup
            .insert_worker_connection(WORKER_ONE, None, test_date() + Duration::hours(1), None)
            .await;
        assert_eq!(
            find_worker_credentials_for_project_job(&setup.conn, WORKER_ONE, project_id())
                .await
                .unwrap(),
            ProvenWorkerCredentialIds::default()
        );
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn an_added_worker_is_part_of_the_workers_of_its_projects() {
        let setup = ProxyTestSetup::create().await;
        let now = now();
        let within = Some(now - Duration::minutes(30));
        let before = Some(now - Duration::minutes(90));
        for (worker, proxy, connected_hours_ago, disconnected_at) in [
            (WORKER_ONE, Some(PROXY), 0, None),
            ("stranger", Some("other-proxy"), 0, None),
            ("ended-within", Some(PROXY), 2, within),
            ("ended-before", Some(PROXY), 2, before),
            ("moved", Some(PROXY), 2, within),
            ("moved", Some("other-proxy"), 0, None),
            ("now-direct", Some(PROXY), 2, within),
            ("now-direct", None, 0, None),
        ] {
            let connected_at = now - Duration::hours(connected_hours_ago);
            setup
                .insert_worker_connection(worker, proxy, connected_at, disconnected_at)
                .await;
        }
        for worker in [
            WORKER_ONE,
            "stranger",
            "ended-within",
            "ended-before",
            "moved",
            "now-direct",
        ] {
            crate::rows::insert::<worker_sample::Entity, _>(
                &setup.conn,
                worker_sample::Model {
                    id: WorkerSampleId::now_v7(),
                    worker_id: worker.into(),
                    at: now,
                    capabilities: serde_json::json!({}),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }

        assert_eq!(
            worker_ids_for_project(&setup.conn, project_id())
                .await
                .unwrap(),
            [PROXY, WORKER_ONE]
        );
        let list = format!("'{}'", project_id());
        let serving = workers_serving(&list, &window_start_sql(1));
        assert_eq!(
            setup
                .db
                .texts(&format!(
                    "SELECT worker_id FROM worker_sample WHERE true{serving} ORDER BY worker_id"
                ))
                .await,
            [WORKER_ONE, "ended-within"]
        );
        let speeds = latest_speeds(&setup.conn, Some(&list)).await.unwrap();
        let names: Vec<Option<&str>> = speeds.iter().map(|s| s.worker_name.as_deref()).collect();
        let connected = format!("VM {WORKER_ONE}");
        assert_eq!(names, [Some(connected.as_str()), Some("VM ended-within")]);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn an_added_worker_has_its_name_only_where_its_proxy_is_visible() {
        let setup = ProxyTestSetup::create().await;
        setup
            .insert_worker_connection(WORKER_ONE, Some(PROXY), test_date(), None)
            .await;
        let workers = [WORKER_ONE.to_owned()];
        let visible = [project_id().into_inner()];
        let other = [Uuid::now_v7()];

        let shown = format!("VM {WORKER_ONE}");

        for (projects, name) in [
            (None, Some(shown.as_str())),
            (Some(&visible[..]), Some(shown.as_str())),
            (Some(&other[..]), None),
        ] {
            let names = load_visible_worker_names(&setup.conn, &workers, projects)
                .await
                .unwrap();
            assert_eq!(names.get(WORKER_ONE).map(String::as_str), name);
        }
        setup.db.finish().await;
    }
}
