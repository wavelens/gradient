/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::store_path_content_variant_reader_choice::cached_path_by_store_hash_subquery_sql;
use gradient_entity::project_cache::{self, CacheSubscriptionMode};
use gradient_types::*;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, JoinType, QueryFilter,
    QuerySelect, RelationTrait, Select, Value,
};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq)]
pub struct ServedPath {
    pub id: CachedPathId,
    pub hash: String,
    pub package: String,
    pub nar_hash: String,
    pub nar_size: i64,
    pub nar_object_storage_key: String,
    pub deriver: Option<String>,
    pub ca: Option<String>,
    pub signatures: Vec<(String, Vec<u8>)>,
    pub referenced_store_paths: Vec<String>,
}

#[derive(FromQueryResult)]
struct ServedRow {
    id: CachedPathId,
    hash: String,
    package: String,
    nar_hash: String,
    nar_size: i64,
    nar_object_storage_key: String,
    deriver: Option<String>,
    ca: Option<String>,
    references: Option<String>,
    cache_name: String,
    signature: Option<Vec<u8>>,
    previous_signing_key_signature: Option<Vec<u8>>,
}

impl ServedRow {
    fn take_present_cache_signatures(&mut self) -> Vec<(String, Vec<u8>)> {
        [
            self.signature.take(),
            self.previous_signing_key_signature.take(),
        ]
        .into_iter()
        .flatten()
        .map(|signature| (self.cache_name.clone(), signature))
        .collect()
    }
}

#[derive(FromQueryResult)]
struct ServedHash {
    hash: String,
}

crate::sql_fn! {
    SERVED_PATHS = || format!(
        "SELECT chosen.id, chosen.hash, chosen.package, chosen.nar_hash, chosen.nar_size, chosen.nar_object_storage_key, \
                chosen.deriver, chosen.ca, chosen.\"references\", c.name AS cache_name, s.signature, \
                s.previous_signing_key_signature \
         FROM unnest($1::text[]) wanted(hash) \
         JOIN cache c ON c.id = ANY($2) \
         CROSS JOIN LATERAL ({choice}) chosen \
         JOIN cached_path_signature s ON s.cached_path = chosen.id AND s.cache = c.id \
         ORDER BY c.name",
        choice = cached_path_by_store_hash_subquery_sql("wanted.hash", "c.id"),
    ),
        params = [CachedPathHashes(64), CacheIds(4)];

    SERVED_HASHES = || format!(
        "SELECT DISTINCT chosen.hash FROM unnest($1::text[]) wanted(hash) \
         JOIN cache c ON c.id = ANY($2) \
         CROSS JOIN LATERAL ({choice}) chosen",
        choice = cached_path_by_store_hash_subquery_sql("wanted.hash", "c.id"),
    ),
        params = [CachedPathHashes(64), CacheIds(4)];
}

crate::sql! {
    INSERT_REMOVED_PATH =
        "INSERT INTO removed_store_paths (cache, store_path_hash) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        params = [CacheId, CachedPathHash],
        tier = Hot;

    DELETE_REMOVED_PATH_ROWS =
        "DELETE FROM removed_store_paths removed \
         USING unnest($1::uuid[], $2::text[]) AS allowed(cache, store_path_hash) \
         WHERE removed.cache = allowed.cache AND removed.store_path_hash = allowed.store_path_hash",
        params = [RepeatedCacheIds(64), CachedPathHashes(64)],
        tier = Bulk;
}

pub async fn insert_removed_path<C: ConnectionTrait>(
    db: &C,
    cache: CacheId,
    store_path_hash: &str,
) -> Result<(), DbErr> {
    db.execute_raw(INSERT_REMOVED_PATH.bind([cache.into(), store_path_hash.into()]))
        .await?;
    Ok(())
}

pub async fn delete_removed_path_rows<C: ConnectionTrait>(
    db: &C,
    allowed: &[(CacheId, String)],
) -> Result<(), DbErr> {
    if allowed.is_empty() {
        return Ok(());
    }
    let (caches, hashes): (Vec<uuid::Uuid>, Vec<String>) = allowed
        .iter()
        .map(|(cache, hash)| (cache.into_inner(), hash.clone()))
        .unzip();
    db.execute_raw(DELETE_REMOVED_PATH_ROWS.bind([caches.into(), hashes.into()]))
        .await?;
    Ok(())
}

fn cache_ids(caches: &[CacheId]) -> Value {
    caches
        .iter()
        .map(|c| c.into_inner())
        .collect::<Vec<uuid::Uuid>>()
        .into()
}

pub(crate) fn project_cache_read_subscription_rows_select() -> Select<EProjectCache> {
    EProjectCache::find()
        .join(JoinType::InnerJoin, project_cache::Relation::Cache.def())
        .filter(CProjectCache::Mode.ne(CacheSubscriptionMode::WriteOnly))
        .filter(CCache::Active.eq(true))
}

pub async fn project_read_caches<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<CacheId>, DbErr> {
    project_cache_read_subscription_rows_select()
        .select_only()
        .column(CProjectCache::Cache)
        .filter(CProjectCache::Project.eq(project))
        .into_tuple()
        .all(db)
        .await
}

pub async fn read_caches_for_projects<C: ConnectionTrait>(
    db: &C,
    projects: &[ProjectId],
) -> Result<HashMap<ProjectId, Vec<CacheId>>, DbErr> {
    let rows: Vec<(ProjectId, CacheId)> = project_cache_read_subscription_rows_select()
        .select_only()
        .column(CProjectCache::Project)
        .column(CProjectCache::Cache)
        .filter(CProjectCache::Project.is_in(projects.iter().copied()))
        .into_tuple()
        .all(db)
        .await?;
    let mut caches: HashMap<ProjectId, Vec<CacheId>> = HashMap::new();
    for (project, cache) in rows {
        caches.entry(project).or_default().push(cache);
    }
    Ok(caches)
}

pub async fn project_write_caches<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<CacheId>, DbErr> {
    let subscribed: Vec<CacheId> = EProjectCache::find()
        .filter(CProjectCache::Project.eq(project))
        .filter(CProjectCache::Mode.is_in([
            CacheSubscriptionMode::ReadWrite,
            CacheSubscriptionMode::WriteOnly,
        ]))
        .all(db)
        .await?
        .into_iter()
        .map(|link| link.cache)
        .collect();
    if subscribed.is_empty() {
        return Ok(Vec::new());
    }

    let mut active: Vec<CacheId> = ECache::find()
        .filter(CCache::Id.is_in(subscribed))
        .filter(CCache::Active.eq(true))
        .all(db)
        .await?
        .into_iter()
        .map(|cache| cache.id)
        .collect();
    active.sort();
    Ok(active)
}

pub async fn served_path<C: ConnectionTrait>(
    db: &C,
    caches: &[CacheId],
    hash: &str,
) -> Result<Option<ServedPath>, DbErr> {
    let mut paths = served_paths(db, caches, &[hash.to_owned()]).await?;
    Ok(paths.remove(hash))
}

pub async fn served_paths<C: ConnectionTrait>(
    db: &C,
    caches: &[CacheId],
    hashes: &[String],
) -> Result<HashMap<String, ServedPath>, DbErr> {
    if caches.is_empty() || hashes.is_empty() {
        return Ok(HashMap::new());
    }

    let rows = crate::fetch_in_chunks(hashes, |chunk| async move {
        ServedRow::find_by_statement(SERVED_PATHS.bind([chunk.into(), cache_ids(caches)]))
            .all(db)
            .await
    })
    .await?;

    let mut paths: HashMap<String, ServedPath> = HashMap::new();
    for mut row in rows {
        let signatures = row.take_present_cache_signatures();
        match paths.entry(row.hash.clone()) {
            Entry::Occupied(mut path) if path.get().id == row.id => {
                path.get_mut().signatures.extend(signatures);
            }
            Entry::Occupied(_) => {}
            Entry::Vacant(path) => {
                path.insert(ServedPath {
                    id: row.id,
                    hash: row.hash,
                    package: row.package,
                    nar_hash: row.nar_hash,
                    nar_size: row.nar_size,
                    nar_object_storage_key: row.nar_object_storage_key,
                    deriver: row.deriver,
                    ca: row.ca,
                    signatures,
                    referenced_store_paths: crate::graph::runtime_closure::tokens(row.references),
                });
            }
        }
    }

    Ok(paths)
}

pub async fn served_hashes<C: ConnectionTrait>(
    db: &C,
    caches: &[CacheId],
    hashes: &[String],
) -> Result<HashSet<String>, DbErr> {
    if caches.is_empty() || hashes.is_empty() {
        return Ok(HashSet::new());
    }

    let rows = crate::fetch_in_chunks(hashes, |chunk| async move {
        ServedHash::find_by_statement(SERVED_HASHES.bind([chunk.into(), cache_ids(caches)]))
            .all(db)
            .await
    })
    .await?;

    Ok(rows.into_iter().map(|r| r.hash).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::{empty_db, mock_db};
    use sea_orm::Value;
    use std::collections::BTreeMap;

    const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn read_subscription_rows_select_matches_reading_subscription_sql_fragment() {
        let normalize_where_conditions = |sql: &str| -> HashSet<String> {
            sql.split_once(" WHERE ")
                .map_or("", |(_, conditions)| conditions)
                .replace('"', "")
                .split(" AND ")
                .map(|condition| {
                    let condition = condition.trim().trim_end_matches(" = TRUE");
                    condition
                        .split_once('.')
                        .map_or(condition, |(_, column)| column)
                        .to_owned()
                })
                .filter(|condition| !condition.starts_with("project = "))
                .collect()
        };
        let rows_select = sea_orm::QueryTrait::build(
            &project_cache_read_subscription_rows_select(),
            sea_orm::DbBackend::Postgres,
        )
        .to_string();

        assert_eq!(
            normalize_where_conditions(&rows_select),
            normalize_where_conditions(
                &crate::store_path_content_variant_trust::reading_subscription("project")
            ),
            "{rows_select}"
        );
    }

    fn row(cache_name: &str) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("id".to_owned(), Value::from(uuid::Uuid::nil())),
            (
                "references".to_owned(),
                Value::from(Some(format!("{HASH}-hello"))),
            ),
            ("hash".to_owned(), Value::from(HASH)),
            ("package".to_owned(), Value::from("hello")),
            ("nar_hash".to_owned(), Value::from("sha256:abc")),
            ("nar_size".to_owned(), Value::from(42_i64)),
            (
                "nar_object_storage_key".to_owned(),
                Value::from(format!("{HASH}-hello")),
            ),
            ("deriver".to_owned(), Value::from(None::<String>)),
            ("ca".to_owned(), Value::from(None::<String>)),
            ("cache_name".to_owned(), Value::from(cache_name)),
            ("signature".to_owned(), Value::from(vec![1_u8, 2, 3])),
            (
                "previous_signing_key_signature".to_owned(),
                Value::from(None::<Vec<u8>>),
            ),
        ])
    }

    #[tokio::test]
    async fn one_path_carries_the_signature_of_every_cache() {
        let db = mock_db()
            .append_query_results([vec![row("main"), row("mirror")]])
            .into_connection();

        let path = served_path(&db, &[CacheId::now_v7(), CacheId::now_v7()], HASH)
            .await
            .expect("query")
            .expect("served");
        assert_eq!(path.package, "hello");
        assert_eq!(path.nar_size, 42);
        let names: Vec<&str> = path.signatures.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["main", "mirror"]);
    }

    #[tokio::test]
    async fn a_path_without_rows_is_not_served() {
        let db = mock_db()
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
            .into_connection();

        let path = served_path(&db, &[CacheId::now_v7()], HASH)
            .await
            .expect("query");
        assert!(path.is_none());
    }

    #[tokio::test]
    async fn no_caches_serve_nothing_without_a_query() {
        let db = empty_db();

        assert!(served_path(&db, &[], HASH).await.expect("query").is_none());
        let hashes = served_hashes(&db, &[], &[HASH.to_owned()])
            .await
            .expect("query");
        assert!(hashes.is_empty());
        assert!(db.into_transaction_log().is_empty());
    }

    #[tokio::test]
    async fn served_path_returns_signatures_of_one_variant_per_hash() {
        use gradient_fixtures::store_path_content_variants::{
            FIRST_KEY, SHARED, two_variants_of_one_hash_and_one_untrusted_hash,
        };
        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let (one, two) = (readers.cache_one, readers.cache_two);
        readers
            .db
            .execute("UPDATE cached_path SET \"references\" = nar_object_storage_key")
            .await;
        let conn = readers.db.connection();

        let alone = served_path(&conn, &[one], SHARED)
            .await
            .expect("query")
            .expect("served");
        assert_eq!(
            (
                alone.nar_hash.as_str(),
                alone.signatures.len(),
                alone.referenced_store_paths
            ),
            ("sha256:def", 1, vec![FIRST_KEY.to_owned()]),
            "Cache C1 can show only the variants that C1 can provide, with C1's own signature."
        );

        let together = served_path(&conn, &[one, two], SHARED)
            .await
            .expect("query")
            .expect("served");
        assert_eq!(
            together.signatures.len(),
            1,
            "A signature can belong only to the one variant with visible metadata when several caches load together."
        );

        let untrusted = served_hashes(
            &conn,
            &[one],
            &["33333333333333333333333333333333".to_owned()],
        )
        .await
        .expect("query");
        assert_eq!(
            untrusted.len(),
            1,
            "The cache can supply the hash of the only variant that it signed, even when zero subscribed projects trust a producer."
        );
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn served_paths_answers_each_hash_like_a_single_lookup() {
        use gradient_fixtures::store_path_content_variants::{
            SHARED, two_variants_of_one_hash_and_one_untrusted_hash,
        };
        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let caches = [readers.cache_one, readers.cache_two];
        let conn = readers.db.connection();
        let untrusted = "33333333333333333333333333333333";
        let absent = "44444444444444444444444444444444";

        let together = served_paths(
            &conn,
            &caches,
            &[SHARED, untrusted, absent].map(str::to_owned),
        )
        .await
        .expect("query");

        assert_eq!(together.len(), 2);
        for hash in [SHARED, untrusted] {
            let alone = served_path(&conn, &caches, hash)
                .await
                .expect("query")
                .expect("served");
            assert_eq!(together[hash].id, alone.id);
            assert_eq!(together[hash].signatures, alone.signatures);
        }
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn test_served_path_returns_previous_key_signature_after_rotation() {
        use gradient_fixtures::store_path_content_variants::{
            SHARED, two_variants_of_one_hash_and_one_untrusted_hash,
        };
        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let one = readers.cache_one;
        let conn = readers.db.connection();
        let before_rotation = served_path(&conn, &[one], SHARED)
            .await
            .expect("query")
            .expect("served");
        readers
            .db
            .execute(&format!(
                "UPDATE cached_path_signature \
                 SET previous_signing_key_signature = signature, signature = NULL \
                 WHERE cache = '{one}'"
            ))
            .await;

        let during_rotation = served_path(&conn, &[one], SHARED).await;

        assert_eq!(
            during_rotation.ok().flatten().map(|path| path.signatures),
            Some(before_rotation.signatures),
            "The cache can serve that path with the signature from the previous key during key rotation, before the sweep can sign it again with the new key."
        );
        readers.db.finish().await;
    }
}
