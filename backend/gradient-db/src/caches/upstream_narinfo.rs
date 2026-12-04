/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::time::Duration;

use gradient_types::{CacheUpstreamId, now};
use sea_orm::{ConnectionTrait, DbErr};

pub const NARINFO_CACHE_LIFETIME: Duration = Duration::from_secs(3600);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredNarinfoAnswer {
    pub upstream: CacheUpstreamId,
    pub store_hash: String,
    pub narinfo: Option<String>,
}

crate::sql! {
    FRESH_UPSTREAM_NARINFO_ANSWERS = "SELECT upstream, store_hash, narinfo FROM upstream_narinfo \
        WHERE upstream = ANY($1::uuid[]) AND store_hash = ANY($2::text[]) AND checked_at > $3",
        params = [NewUuids(8), Texts("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 8), Now];

    STORE_UPSTREAM_NARINFO_ANSWERS = "INSERT INTO upstream_narinfo (upstream, store_hash, narinfo, checked_at) \
        SELECT a.upstream, a.store_hash, NULLIF(a.narinfo, ''), $4 \
        FROM unnest($1::uuid[], $2::text[], $3::text[]) AS a(upstream, store_hash, narinfo) \
        ON CONFLICT (upstream, store_hash) DO UPDATE SET \
            narinfo = EXCLUDED.narinfo, checked_at = EXCLUDED.checked_at",
        params = [NewUuids(8), Texts("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 8), Texts("StorePath: x", 8), Now];

    FORGET_UPSTREAM_NARINFO_ANSWERS = "DELETE FROM upstream_narinfo WHERE upstream = $1",
        params = [NewUuid];

    FORGET_UPSTREAM_NARINFO_ANSWERS_BY_STORE_HASHES = "DELETE FROM upstream_narinfo \
        WHERE store_hash = ANY($1::text[])",
        params = [CachedPathHashes(64)];

    FORGET_UPSTREAM_NARINFO_ANSWERS_BY_UPSTREAM_AND_STORE_HASHES = "DELETE FROM upstream_narinfo \
        WHERE upstream = $1 AND store_hash = ANY($2::text[])",
        params = [NewUuid, CachedPathHashes(64)];
}

pub async fn fresh_upstream_narinfo_answers<C: ConnectionTrait>(
    db: &C,
    upstreams: &[CacheUpstreamId],
    store_hashes: &[String],
    lifetime: Duration,
) -> Result<Vec<StoredNarinfoAnswer>, DbErr> {
    if upstreams.is_empty() || store_hashes.is_empty() {
        return Ok(Vec::new());
    }

    let oldest_fresh = now() - chrono::Duration::seconds(lifetime.as_secs() as i64);
    let upstreams: Vec<uuid::Uuid> = upstreams.iter().map(|id| id.into_inner()).collect();
    db.query_all_raw(FRESH_UPSTREAM_NARINFO_ANSWERS.bind([
        upstreams.into(),
        store_hashes.to_vec().into(),
        oldest_fresh.into(),
    ]))
    .await?
    .iter()
    .map(|row| {
        Ok(StoredNarinfoAnswer {
            upstream: row.try_get("", "upstream")?,
            store_hash: row.try_get("", "store_hash")?,
            narinfo: row.try_get("", "narinfo")?,
        })
    })
    .collect()
}

pub async fn store_upstream_narinfo_answers<C: ConnectionTrait>(
    db: &C,
    answers: &[StoredNarinfoAnswer],
) -> Result<(), DbErr> {
    let latest: HashMap<(CacheUpstreamId, &str), &Option<String>> = answers
        .iter()
        .map(|a| ((a.upstream, a.store_hash.as_str()), &a.narinfo))
        .collect();
    if latest.is_empty() {
        return Ok(());
    }

    let mut upstreams = Vec::with_capacity(latest.len());
    let mut hashes = Vec::with_capacity(latest.len());
    let mut bodies = Vec::with_capacity(latest.len());
    for ((upstream, hash), narinfo) in latest {
        upstreams.push(upstream.into_inner());
        hashes.push(hash.to_owned());
        bodies.push(narinfo.clone().unwrap_or_default());
    }

    db.execute_raw(STORE_UPSTREAM_NARINFO_ANSWERS.bind([
        upstreams.into(),
        hashes.into(),
        bodies.into(),
        now().into(),
    ]))
    .await?;
    Ok(())
}

pub async fn forget_upstream_narinfo_answers<C: ConnectionTrait>(
    db: &C,
    upstream: CacheUpstreamId,
) -> Result<(), DbErr> {
    db.execute_raw(FORGET_UPSTREAM_NARINFO_ANSWERS.bind([upstream.into_inner().into()]))
        .await?;
    Ok(())
}

/// The stored answers use the upstream store hash as the key. That hash is the graph hash after
/// outbound mapping through the project's mapping of store paths. This function and
/// `forget_narinfo_answers_for_upstream_and_store_hashes` take a graph hash as an argument,
/// because their callers have no project for mapping. They forget the correct rows only for the
/// identity mapping. Another mapping leaves the answers in place until they expire after
/// `NARINFO_CACHE_LIFETIME`.
pub async fn forget_upstream_narinfo_answers_for_store_hashes<C: ConnectionTrait>(
    db: &C,
    store_hashes: &[String],
) -> Result<(), DbErr> {
    if store_hashes.is_empty() {
        return Ok(());
    }

    db.execute_raw(
        FORGET_UPSTREAM_NARINFO_ANSWERS_BY_STORE_HASHES.bind([store_hashes.to_vec().into()]),
    )
    .await?;
    Ok(())
}

pub async fn forget_narinfo_answers_for_upstream_and_store_hashes<C: ConnectionTrait>(
    db: &C,
    upstream: CacheUpstreamId,
    store_hashes: &[String],
) -> Result<(), DbErr> {
    if store_hashes.is_empty() {
        return Ok(());
    }

    db.execute_raw(
        FORGET_UPSTREAM_NARINFO_ANSWERS_BY_UPSTREAM_AND_STORE_HASHES
            .bind([upstream.into_inner().into(), store_hashes.to_vec().into()]),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::cache_upstream::CacheUpstreamKind;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;
    use gradient_types::*;
    use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait};

    async fn database_with_upstream() -> (TestDatabase, CacheUpstreamId) {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        crate::rows::insert::<gradient_entity::user::Entity, _>(&conn, rows::user())
            .await
            .expect("insert user");
        crate::rows::insert::<gradient_entity::cache::Entity, _>(&conn, rows::cache())
            .await
            .expect("insert cache");
        let upstream = insert_upstream(&conn, |upstream| upstream)
            .await
            .expect("insert upstream");
        (db, upstream)
    }

    async fn insert_upstream(
        conn: &DatabaseConnection,
        change: impl FnOnce(MCacheUpstream) -> MCacheUpstream,
    ) -> Result<CacheUpstreamId, DbErr> {
        let id = CacheUpstreamId::now_v7();
        let row = change(rows::external_upstream(
            id,
            rows::cache().id,
            "https://cache.example",
            "cache.example-1:key",
        ));
        crate::rows::insert::<ECacheUpstream, _>(conn, row).await?;
        Ok(id)
    }

    fn answer(upstream: CacheUpstreamId, hash: &str, narinfo: Option<&str>) -> StoredNarinfoAnswer {
        StoredNarinfoAnswer {
            upstream,
            store_hash: hash.into(),
            narinfo: narinfo.map(Into::into),
        }
    }

    async fn age_every_answer(conn: &DatabaseConnection) {
        conn.execute_unprepared(
            "UPDATE upstream_narinfo SET checked_at = now() - interval '2 hours'",
        )
        .await
        .expect("age answers");
    }

    #[tokio::test]
    async fn stored_answers_younger_than_the_lifetime_are_returned() {
        let (db, upstream) = database_with_upstream().await;
        let conn = db.connection();
        let hit = answer(upstream, "aaaa", Some("StorePath: /nix/store/aaaa-x\n"));
        let miss = answer(upstream, "bbbb", None);
        store_upstream_narinfo_answers(&conn, &[hit.clone(), miss.clone()])
            .await
            .expect("store");

        let mut found = fresh_upstream_narinfo_answers(
            &conn,
            &[upstream],
            &["aaaa".into(), "bbbb".into()],
            NARINFO_CACHE_LIFETIME,
        )
        .await
        .expect("read");

        found.sort_by(|a, b| a.store_hash.cmp(&b.store_hash));
        assert_eq!(found, [hit, miss]);
        db.finish().await;
    }

    #[tokio::test]
    async fn answers_older_than_the_lifetime_are_not_returned() {
        let (db, upstream) = database_with_upstream().await;
        let conn = db.connection();
        store_upstream_narinfo_answers(&conn, &[answer(upstream, "aaaa", None)])
            .await
            .expect("store");
        age_every_answer(&conn).await;

        let found = fresh_upstream_narinfo_answers(
            &conn,
            &[upstream],
            &["aaaa".into()],
            NARINFO_CACHE_LIFETIME,
        )
        .await
        .expect("read");
        assert!(found.is_empty());

        let cutoff = gradient_types::now() - chrono::Duration::hours(1);
        let pruned =
            crate::maintenance::retention::prune_stale_upstream_narinfo_answers(&conn, cutoff)
                .await
                .expect("prune");
        assert_eq!(pruned, 1);
        assert!(
            gradient_entity::upstream_narinfo::Entity::find()
                .all(&conn)
                .await
                .expect("rows")
                .is_empty()
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn storing_an_answer_again_replaces_it() {
        let (db, upstream) = database_with_upstream().await;
        let conn = db.connection();
        store_upstream_narinfo_answers(&conn, &[answer(upstream, "aaaa", None)])
            .await
            .expect("store miss");
        let hit = answer(upstream, "aaaa", Some("StorePath: /nix/store/aaaa-x\n"));
        store_upstream_narinfo_answers(&conn, std::slice::from_ref(&hit))
            .await
            .expect("store hit");

        let rows = gradient_entity::upstream_narinfo::Entity::find()
            .all(&conn)
            .await
            .expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].narinfo, hit.narinfo);
        db.finish().await;
    }

    #[tokio::test]
    async fn deleting_the_upstream_deletes_its_answers() {
        let (db, upstream) = database_with_upstream().await;
        let conn = db.connection();
        store_upstream_narinfo_answers(&conn, &[answer(upstream, "aaaa", None)])
            .await
            .expect("store");

        ECacheUpstream::delete_by_id(upstream)
            .exec(&conn)
            .await
            .expect("delete upstream");

        assert!(
            gradient_entity::upstream_narinfo::Entity::find()
                .all(&conn)
                .await
                .expect("rows")
                .is_empty()
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn forgetting_an_upstream_keeps_the_answers_of_others() {
        let (db, upstream) = database_with_upstream().await;
        let conn = db.connection();
        let other = insert_upstream(&conn, |upstream| upstream)
            .await
            .expect("insert other upstream");
        store_upstream_narinfo_answers(
            &conn,
            &[answer(upstream, "aaaa", None), answer(other, "aaaa", None)],
        )
        .await
        .expect("store");

        forget_upstream_narinfo_answers(&conn, upstream)
            .await
            .expect("forget");

        let rows = gradient_entity::upstream_narinfo::Entity::find()
            .all(&conn)
            .await
            .expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].upstream, other);
        db.finish().await;
    }

    #[tokio::test]
    async fn a_credentialed_or_non_http_upstream_cannot_be_never_copy() {
        let (db, _) = database_with_upstream().await;
        let conn = db.connection();

        let non_http = insert_upstream(&conn, |upstream| MCacheUpstream {
            kind: CacheUpstreamKind::GradientProto,
            never_copy_to_cache: true,
            ..upstream
        })
        .await;
        let credentialed = insert_upstream(&conn, |upstream| MCacheUpstream {
            encrypted_credential: Some("c2VjcmV0".into()),
            never_copy_to_cache: true,
            ..upstream
        })
        .await;
        let plain = insert_upstream(&conn, |upstream| MCacheUpstream {
            never_copy_to_cache: true,
            ..upstream
        })
        .await;

        assert!(
            non_http
                .unwrap_err()
                .to_string()
                .contains("never_copy_to_cache_http_without_credential")
        );
        assert!(
            credentialed
                .unwrap_err()
                .to_string()
                .contains("never_copy_to_cache_http_without_credential")
        );
        assert!(plain.is_ok());
        db.finish().await;
    }
}
