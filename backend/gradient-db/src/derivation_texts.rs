/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::store_path_content_variant_trust::{
    project_isolation_disabled_sql, project_trusts_worker_credentials_sql, reading_subscription,
};
use gradient_types::StorePath;
use gradient_types::ids::{CacheId, DerivationId, ProjectId, TeamWorkerId, WorkerRegistrationId};
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct ReadableDerivation {
    hash: String,
    name: String,
    pub derivation: DerivationId,
}

impl ReadableDerivation {
    pub fn store_path(&self) -> StorePath {
        derivation_file_store_path(&self.hash, &self.name)
    }
}

#[derive(Debug, Clone, FromQueryResult)]
pub struct DerivationTextSender {
    hash: String,
    pub worker_registration: Option<WorkerRegistrationId>,
    pub team_worker: Option<TeamWorkerId>,
    writable_cache_uuids: Vec<uuid::Uuid>,
}

impl DerivationTextSender {
    pub fn caches(&self) -> impl Iterator<Item = CacheId> {
        self.writable_cache_uuids.iter().copied().map(CacheId::new)
    }
}

#[derive(Debug, FromQueryResult)]
pub struct RemovedCacheRow {
    hash: String,
    name: String,
    pub others_remain: bool,
}

impl RemovedCacheRow {
    pub fn store_path(&self) -> String {
        derivation_file_store_path(&self.hash, &self.name).full()
    }
}

fn derivation_file_store_path(hash: &str, name: &str) -> StorePath {
    StorePath::from_hash_and_name_without_validation(hash.to_owned(), format!("{name}.drv"))
}

crate::sql_fn! {
    READABLE_DERIVATIONS_QUERY = || format!(
        "SELECT d.hash, d.name, d.id AS derivation FROM derivation d \
         WHERE d.hash = ANY($1::text[]) \
           AND EXISTS (SELECT 1 FROM derivation_text_producer producer \
                       WHERE producer.derivation = d.id AND {readable})",
        readable = derivation_text_is_readable_by_project_sql("producer", "$2::uuid"),
    ),
        params = [DerivationHashes(64), ProjectId];
}

crate::sql! {
    SELECT_COMPRESSED_TEXT_BY_ID =
        "SELECT compressed_drv FROM derivation_text WHERE derivation = $1",
        params = [DerivationId];

    DELETE_TEXT_BY_ID =
        "DELETE FROM derivation_text WHERE derivation = $1 AND compressed_drv = ANY($2::bytea[])",
        params = [DerivationId, Blobs(1)];

    REMOVE_DERIVATION_TEXT_READ_CACHE_QUERY =
        "WITH withdrawn AS ( \
             UPDATE derivation_text_producer producer \
             SET writable_cache_uuids = array_remove(producer.writable_cache_uuids, $1) \
             FROM derivation d \
             WHERE d.id = producer.derivation AND d.hash = $2 \
               AND $1 = ANY(producer.writable_cache_uuids) \
             RETURNING producer.derivation) \
         SELECT d.hash, d.name, \
                EXISTS (SELECT 1 FROM derivation_text_producer producer \
                        WHERE producer.derivation = d.id \
                          AND array_remove(producer.writable_cache_uuids, $1) <> '{}') AS others_remain \
         FROM derivation d WHERE d.id IN (SELECT derivation FROM withdrawn)",
        params = [CacheId, DerivationHash];

    LOCK_DERIVATION_TEXT_SENDERS_QUERY =
        "SELECT d.hash, registration.id AS worker_registration, shared.id AS team_worker, \
                producer.writable_cache_uuids \
         FROM derivation d \
         JOIN derivation_text_producer producer ON producer.derivation = d.id \
         LEFT JOIN worker_registration registration ON registration.id = producer.worker_registration \
         LEFT JOIN team_worker shared ON shared.id = producer.team_worker \
         WHERE d.hash = ANY($1::text[]) \
         ORDER BY producer.derivation \
         FOR SHARE OF producer",
        params = [DerivationHashes(64)];
}

pub(crate) fn derivation_text_is_readable_by_project_sql(producer: &str, project: &str) -> String {
    format!(
        "({trusts_worker} \
          OR EXISTS ({reads} AND trust_read.cache = ANY({producer}.writable_cache_uuids)) \
          OR {not_isolated})",
        trusts_worker = project_trusts_worker_credentials_sql(
            &format!("{producer}.worker_registration"),
            &format!("{producer}.team_worker"),
            project,
        ),
        reads = reading_subscription(project),
        not_isolated = project_isolation_disabled_sql(),
    )
}

pub async fn readable_derivations<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    hashes: &[String],
) -> Result<HashMap<String, ReadableDerivation>, DbErr> {
    let rows = crate::fetch_in_chunks(hashes, |chunk| async move {
        ReadableDerivation::find_by_statement(
            READABLE_DERIVATIONS_QUERY.bind([chunk.into(), project.into()]),
        )
        .all(db)
        .await
    })
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.hash.clone(), row))
        .collect())
}

pub async fn read_compressed_derivation_text<C: ConnectionTrait>(
    db: &C,
    derivation: DerivationId,
) -> Result<Option<Vec<u8>>, DbErr> {
    db.query_one_raw(SELECT_COMPRESSED_TEXT_BY_ID.bind([derivation.into()]))
        .await?
        .map(|row| row.try_get("", "compressed_drv"))
        .transpose()
}

pub async fn remove_cache_read_access<C: ConnectionTrait>(
    db: &C,
    cache: CacheId,
    store_path_hash: &str,
) -> Result<Option<RemovedCacheRow>, DbErr> {
    RemovedCacheRow::find_by_statement(
        REMOVE_DERIVATION_TEXT_READ_CACHE_QUERY.bind([cache.into(), store_path_hash.into()]),
    )
    .one(db)
    .await
}

pub async fn load_and_lock_derivation_text_senders<C: ConnectionTrait>(
    db: &C,
    hashes: &[String],
) -> Result<HashMap<String, Vec<DerivationTextSender>>, DbErr> {
    let rows = crate::fetch_in_chunks(hashes, |chunk| async move {
        DerivationTextSender::find_by_statement(
            LOCK_DERIVATION_TEXT_SENDERS_QUERY.bind([chunk.into()]),
        )
        .all(db)
        .await
    })
    .await?;
    let mut senders: HashMap<String, Vec<DerivationTextSender>> = HashMap::new();
    for row in rows {
        senders.entry(row.hash.clone()).or_default().push(row);
    }
    Ok(senders)
}

pub async fn delete_derivation_text<C: ConnectionTrait>(
    db: &C,
    derivation: DerivationId,
    compressed_drv: Vec<u8>,
) -> Result<bool, DbErr> {
    let deleted = db
        .execute_raw(DELETE_TEXT_BY_ID.bind([derivation.into(), vec![compressed_drv].into()]))
        .await?;
    Ok(deleted.rows_affected() > 0)
}
