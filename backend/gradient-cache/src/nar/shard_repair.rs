/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::expiry::MAX_CACHED_PATH_HASHES_PER_GC_REQUEST;
use anyhow::{Context, Result};
use gradient_db::{DbContext, WorkerDb};
use gradient_entity::cached_path::Model as MCachedPath;
use gradient_entity::nar_awaiting_store_path::{
    Column as CNarAwaiting, Entity as ENarAwaiting, Relation as RNarAwaiting,
};
use gradient_graph::{GcRequest, Graph};
use gradient_storage::NarStore;
use gradient_storage::nix_store::{HostNixStore, NarObjectLocation};
use gradient_types::events::gc::{Pass, Swept};
use gradient_types::*;
use harmonia_store_path::StorePath;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, JoinType, QueryFilter, QuerySelect, RelationTrait};
use serde::Serialize;
use std::collections::HashSet;
use tracing::{debug, info, warn};

#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct CleanupReport {
    pub orphan_nars_scanned: u64,
    pub orphan_nars_removed: u64,
    pub zombie_cached_paths_purged: u64,
}

pub async fn repair_nar_shard(db: &DbContext, graph: &Graph, shard: &str) -> Result<CleanupReport> {
    let on_disk = db
        .storage
        .nar_storage
        .list_shard(shard)
        .await
        .context("list NAR store")?;
    let on_disk_set: HashSet<String> = on_disk.iter().map(|(h, _)| h.clone()).collect();

    let mut report = CleanupReport {
        orphan_nars_scanned: on_disk.len() as u64,
        ..Default::default()
    };
    if let Some(host) = db.storage.nar_storage.host_store() {
        let deleted = host
            .cleanup_temp_gc_roots_in_prefix(shard, orphan_delete_cutoff_timestamp(&db.config))
            .await?;
        debug!(shard, deleted, "deleted leftover temporary gc roots");
    }
    let candidates = past_upload_grace(&db.config, &on_disk);
    for chunk in candidates.chunks(ORPHAN_CANDIDATE_BATCH) {
        report.orphan_nars_removed += delete_orphan_objects(graph, chunk).await?;
    }

    if report.orphan_nars_removed > 0 {
        info!(
            count = report.orphan_nars_removed,
            "Removed orphaned NAR files"
        );
        db.record(Swept {
            pass: Pass::OrphanNars,
            removed: report.orphan_nars_removed,
        })
        .await;
    }

    report.zombie_cached_paths_purged =
        purge_zombie_cached_paths(db, graph, shard, &on_disk_set).await?;
    Ok(report)
}

fn zombie_candidates(shard: &str) -> sea_orm::Select<ECachedPath> {
    let last = format!("{shard}{}", "z".repeat(32usize.saturating_sub(shard.len())));
    ECachedPath::find().filter(CCachedPath::Hash.between(shard.to_owned(), last))
}

/// The listing was taken before these rows were read. A NAR committed in between is absent from the
/// listing yet present in storage. Dropping its row would leave the producer `Completed` with no
/// backing output. Storage is the judge and a probe error is preserving the row.
async fn missing_nar_object_row_ids(
    nar_storage: &NarStore,
    rows: &[MCachedPath],
    on_disk: &HashSet<String>,
) -> Vec<CachedPathId> {
    let mut zombies = Vec::new();
    for row in rows {
        let key = &row.nar_object_storage_key;
        if on_disk.contains(key) {
            continue;
        }

        match nar_storage.exists(key).await {
            Ok(false) => zombies.push(row.id),
            Ok(true) => {
                debug!(%key, "zombie purge: the object landed after the listing")
            }
            Err(e) => {
                warn!(%key, error = %e, "zombie purge: could not probe the object")
            }
        }
    }

    zombies
}

async fn load_zombie_cached_path_row_ids(
    db: &DbContext,
    shard: &str,
    on_disk: &HashSet<String>,
) -> Result<Vec<CachedPathId>> {
    let rows = zombie_candidates(shard)
        .all(&db.worker_db)
        .await
        .context("load cached_path rows for zombie purge")?;
    let nar_storage = &db.storage.nar_storage;
    let Some(host) = nar_storage.host_store() else {
        return Ok(missing_nar_object_row_ids(nar_storage, &rows, on_disk).await);
    };

    let mut imported = Vec::new();
    let mut staged = Vec::new();
    for row in rows {
        if let NarObjectLocation::StorePath(path) =
            NarObjectLocation::parse(&row.nar_object_storage_key)
        {
            imported.push((row.id, path));
        } else {
            staged.push(row);
        }
    }
    let mut zombies = missing_nar_object_row_ids(nar_storage, &staged, on_disk).await;
    let staged_zombies: HashSet<CachedPathId> = zombies.iter().copied().collect();
    zombies.extend(
        repair_imported_paths(&db.worker_db, host, shard, imported, &staged_zombies).await?,
    );
    Ok(zombies)
}

async fn repair_imported_paths(
    db: &WorkerDb,
    host: &HostNixStore,
    shard: &str,
    imported: Vec<(CachedPathId, StorePath)>,
    staged_zombies: &HashSet<CachedPathId>,
) -> Result<Vec<CachedPathId>> {
    let blocked: Vec<(CachedPathId, StorePath)> = load_blocked_import_ids(db, shard)
        .await?
        .into_iter()
        .filter(|(id, _)| !staged_zombies.contains(id))
        .collect();
    if imported.is_empty() && blocked.is_empty() {
        return Ok(Vec::new());
    }

    let paths: Vec<StorePath> = imported
        .iter()
        .chain(&blocked)
        .map(|(_, path)| path.clone())
        .collect();
    let valid = match host.daemon.valid_paths(&paths).await {
        Ok(valid) => valid,
        Err(e) => {
            warn!(shard, error = %e, "The nix daemon failed to determine which store paths in this shard are valid. Rows and gc roots remain unchanged until the next run.");
            return Ok(Vec::new());
        }
    };

    let (still_valid, vanished): (Vec<_>, Vec<_>) = imported
        .into_iter()
        .partition(|(_, path)| valid.contains(path));
    match host
        .ensure_gc_roots(still_valid.into_iter().map(|(_, path)| path).collect())
        .await
    {
        Ok(0) => {}
        Ok(count) => info!(
            count,
            "Recreated missing gc roots for store paths that cached paths still use"
        ),
        Err(e) => {
            warn!(shard, error = %e, "Failed to recreate the GC roots for valid store paths in this shard.")
        }
    }

    let unblocked: Vec<CachedPathId> = blocked
        .into_iter()
        .filter(|(_, path)| !valid.contains(path))
        .map(|(id, _)| id)
        .collect();
    unblock_import_queue(db, &unblocked).await?;
    Ok(vanished.into_iter().map(|(id, _)| id).collect())
}

async fn load_blocked_import_ids(
    db: &WorkerDb,
    shard: &str,
) -> Result<Vec<(CachedPathId, StorePath)>> {
    let blocked = zombie_candidates(shard)
        .join(JoinType::InnerJoin, RNarAwaiting::CachedPath.def().rev())
        .filter(CNarAwaiting::NextAttemptAt.is_null())
        .all(db)
        .await
        .context("Load the blocked NAR imports of the shard")?;
    Ok(blocked
        .into_iter()
        .filter_map(|row| {
            StorePath::from_base_path(&format!("{}-{}", row.hash, row.package))
                .ok()
                .map(|path| (row.id, path))
        })
        .collect())
}

async fn unblock_import_queue(db: &WorkerDb, ids: &[CachedPathId]) -> Result<()> {
    let mut unblocked = 0;
    for chunk in ids.chunks(MAX_CACHED_PATH_HASHES_PER_GC_REQUEST) {
        unblocked += ENarAwaiting::update_many()
            .col_expr(CNarAwaiting::NextAttemptAt, Expr::value(now()))
            .col_expr(CNarAwaiting::Attempts, Expr::value(0))
            .col_expr(CNarAwaiting::LastError, Expr::value(Option::<String>::None))
            .filter(CNarAwaiting::CachedPathId.is_in(chunk.iter().copied()))
            .filter(CNarAwaiting::NextAttemptAt.is_null())
            .exec(db)
            .await
            .context("Queue the blocked NAR imports again")?
            .rows_affected;
    }
    if unblocked > 0 {
        info!(
            count = unblocked,
            "Queued blocked NAR imports again because their store path left the Nix store"
        );
    }
    Ok(())
}

async fn purge_zombie_cached_paths(
    db: &DbContext,
    graph: &Graph,
    shard: &str,
    on_disk: &HashSet<String>,
) -> Result<u64> {
    let zombies = load_zombie_cached_path_row_ids(db, shard, on_disk).await?;
    if zombies.is_empty() {
        return Ok(0);
    }

    let mut purged = 0u64;
    for chunk in zombies.chunks(MAX_CACHED_PATH_HASHES_PER_GC_REQUEST) {
        match graph
            .gc(GcRequest::RetireCachedPathsWithMissingNarFiles {
                ids: chunk.to_vec(),
            })
            .await
        {
            Ok(report) => {
                purged += report.unreferenced_cached_path_object_storage_keys.len() as u64
            }
            Err(e) => {
                warn!(error = %e, batch = chunk.len(), "failed to purge zombie cached_path batch")
            }
        }
    }

    if purged > 0 {
        info!(
            count = purged,
            "Purged cached_path rows whose NAR is missing from storage"
        );
    }

    Ok(purged)
}

const ORPHAN_CANDIDATE_BATCH: usize = 5000;

/// A fresh NAR is on disk before the evaluation committed its `derivation` and `cached_path` rows.
/// Reclaiming it would strand a zombie `cached_path` that the dispatch gate is trusting. A grace of
/// `<= 0` is for tests only.
fn past_upload_grace(config: &RuntimeConfig, on_disk: &[(String, i64)]) -> Vec<String> {
    let cutoff = orphan_delete_cutoff_timestamp(config);
    on_disk
        .iter()
        .filter(|(_, modified)| *modified < cutoff)
        .map(|(hash, _)| hash.clone())
        .collect()
}

pub(crate) fn orphan_delete_cutoff_timestamp(config: &RuntimeConfig) -> i64 {
    let grace_secs = i64::from(config.gc.nar_upload_grace_hours) * 3600;
    if grace_secs > 0 {
        now().and_utc().timestamp() - grace_secs
    } else {
        i64::MAX
    }
}

async fn delete_orphan_objects(graph: &Graph, candidates: &[String]) -> Result<u64> {
    let report = graph
        .gc(GcRequest::OrphanObjects {
            object_storage_keys: candidates.to_vec(),
        })
        .await
        .context("delete orphaned NAR objects")?;
    Ok(report.unreferenced_orphan_object_storage_keys.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_server_state;
    use gradient_core::ServerState;
    use gradient_fixtures::mock::mock_db;
    use gradient_storage::NarStore;
    use harmonia_store_path::StorePath;
    use std::path::Path;
    use std::sync::Arc;

    fn write_nar_file(base: &Path, hash: &str) {
        let dir = base.join("nars").join(&hash[..2]);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{}.nar.zst", &hash[2..])), b"x").unwrap();
    }

    fn nar_file_exists(base: &Path, hash: &str) -> bool {
        base.join("nars")
            .join(&hash[..2])
            .join(format!("{}.nar.zst", &hash[2..]))
            .exists()
    }

    fn make_state(base: &Path) -> Arc<ServerState> {
        let nar_storage = NarStore::local(base).unwrap();
        let db = mock_db()
            .append_query_results([Vec::<gradient_entity::cached_path::Model>::new()])
            .into_connection();
        test_server_state(nar_storage, db, |config| {
            config.gc.nar_upload_grace_hours = 0;
        })
    }

    #[tokio::test]
    async fn every_unreferenced_candidate_is_removed_and_a_referenced_one_survives() {
        let tmp = tempfile::tempdir().unwrap();
        let active_hash = "aabbccdd111111111111111111111111";
        let active = &format!("{active_hash}-abc");
        let h1 = "aaff0011222222222222222222222222";
        let h2 = "aa22bbbb555555555555555555555555";
        for key in [active, h1, h2] {
            write_nar_file(tmp.path(), key);
        }
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(active_hash, "pkg")
            .into_database()
            .await;
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(tmp.path()).unwrap(),
            db.connection(),
            |config| config.gc.nar_upload_grace_hours = 0,
        )
        .await;

        let report = repair_nar_shard(&state.db(), &state.graph, "aa")
            .await
            .unwrap();

        assert!(nar_file_exists(tmp.path(), active));
        assert!(!nar_file_exists(tmp.path(), h1));
        assert!(!nar_file_exists(tmp.path(), h2));
        assert_eq!(report.orphan_nars_scanned, 3);
        assert_eq!(report.orphan_nars_removed, 2);
        db.finish().await;
    }

    #[test]
    fn only_nars_past_the_upload_grace_are_candidates() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = make_state(tmp.path());
        Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config)
            .gc
            .nar_upload_grace_hours = 24;
        let fresh = now().and_utc().timestamp();
        let listed = vec![
            ("old".to_owned(), fresh - 25 * 3600),
            ("fresh".to_owned(), fresh),
        ];

        assert_eq!(
            past_upload_grace(&state.config, &listed),
            vec!["old".to_owned()]
        );
    }

    #[tokio::test]
    async fn fresh_orphan_nar_spared_within_grace() {
        let tmp = tempfile::tempdir().unwrap();
        let orphan = "ddccbbaa99999999999999999999999999";
        write_nar_file(tmp.path(), orphan);

        let nar_storage = NarStore::local(tmp.path()).unwrap();
        let only_the_zombie_load = mock_db()
            .append_query_results([Vec::<gradient_entity::cached_path::Model>::new()])
            .into_connection();
        let state = test_server_state(nar_storage, only_the_zombie_load, |config| {
            config.gc.nar_upload_grace_hours = 24;
        });

        repair_nar_shard(&state.db(), &state.graph, "dd")
            .await
            .expect("a pass with no candidate issues no probe");
        assert!(
            nar_file_exists(tmp.path(), orphan),
            "freshly written orphan NAR must be spared within the grace window"
        );
    }

    #[tokio::test]
    async fn a_path_committed_after_the_listing_survives() {
        let tmp = tempfile::tempdir().unwrap();
        let fresh = "cccc33333333333333333333333333cccc";
        write_nar_file(tmp.path(), fresh);

        let row = gradient_entity::cached_path::Model {
            id: CachedPathId::now_v7(),
            hash: fresh.into(),
            nar_object_storage_key: fresh.into(),
            package: "fresh".into(),
            file_hash: Some("sha256:beef".into()),
            ..Default::default()
        };
        let db = mock_db()
            .append_query_results([vec![row]])
            .into_connection();

        let nar_storage = NarStore::local(tmp.path()).unwrap();
        let state = test_server_state(nar_storage, db, |_| {});

        let zombies = load_zombie_cached_path_row_ids(&state.db(), "cc", &HashSet::new())
            .await
            .unwrap();

        assert!(zombies.is_empty(), "storage decides, not the stale listing");
        assert!(nar_file_exists(tmp.path(), fresh));
    }

    #[tokio::test]
    async fn names_cached_paths_whose_nar_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let live = "aaaa11111111111111111111111111aaaa";
        let zombie_hash = "bbbb22222222222222222222222222bbbb";

        write_nar_file(tmp.path(), live);

        let nar_storage = NarStore::local(tmp.path()).unwrap();
        let zombie_id = CachedPathId::now_v7();
        let rows = vec![
            gradient_entity::cached_path::Model {
                id: CachedPathId::now_v7(),
                hash: live.into(),
                nar_object_storage_key: live.into(),
                package: "live".into(),
                file_hash: Some("sha256:live".into()),
                ..Default::default()
            },
            gradient_entity::cached_path::Model {
                id: zombie_id,
                hash: zombie_hash.into(),
                nar_object_storage_key: zombie_hash.into(),
                package: "zombie".into(),
                file_hash: Some("sha256:zombie".into()),
                ..Default::default()
            },
        ];
        let db = mock_db().append_query_results([rows]).into_connection();

        let state = test_server_state(nar_storage, db, |_| {});

        let zombies = load_zombie_cached_path_row_ids(&state.db(), "", &HashSet::new())
            .await
            .unwrap();

        assert_eq!(zombies, vec![zombie_id]);
        assert!(nar_file_exists(tmp.path(), live), "live NAR must survive");
    }

    async fn object_keys_of_cached_paths(
        db: &gradient_fixtures::database::TestDatabase,
    ) -> Vec<String> {
        use sea_orm::QueryOrder;
        ECachedPath::find()
            .order_by_asc(CCachedPath::NarObjectStorageKey)
            .all(&db.connection())
            .await
            .expect("the cached paths are read")
            .into_iter()
            .map(|row| row.nar_object_storage_key)
            .collect()
    }

    #[tokio::test]
    async fn an_object_under_a_per_content_key_survives_the_orphan_pass_while_its_row_refers_to_it()
    {
        let hash = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
        let key = format!("{hash}-c0ntentfi1ehash");
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(hash, "pkg")
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE cached_path SET nar_object_storage_key = '{key}' WHERE hash = '{hash}'"
        ))
        .await;
        let tmp = tempfile::tempdir().unwrap();
        write_nar_file(tmp.path(), &key);
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(tmp.path()).unwrap(),
            db.connection(),
            |config| config.gc.nar_upload_grace_hours = 0,
        )
        .await;

        repair_nar_shard(&state.db(), &state.graph, "cd")
            .await
            .unwrap();

        assert!(
            nar_file_exists(tmp.path(), &key),
            "Objects stored under a per-content key remain for as long as cached path rows reference them."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn an_orphan_that_an_upload_commits_on_after_the_listing_keeps_its_object() {
        let hash = "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1";
        let tmp = tempfile::tempdir().unwrap();
        write_nar_file(tmp.path(), hash);
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .into_database()
            .await;
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(tmp.path()).unwrap(),
            db.connection(),
            |config| config.gc.nar_upload_grace_hours = 0,
        )
        .await;
        let listed = past_upload_grace(&state.config, &[(hash.to_owned(), 0)]);
        assert_eq!(listed, vec![hash.to_owned()]);

        db.execute(&format!(
            "INSERT INTO cached_path (id, hash, nar_object_storage_key, package, file_hash, \
                 file_size, nar_size, nar_hash, debug_info_indexed, \
                 server_computed_hashes_and_sizes, created_at) \
             VALUES (uuidv7(), '{hash}', '{hash}', 'pkg', 'sha256:file', 1, 1, \
                 'sha256:nar', false, false, now())"
        ))
        .await;
        delete_orphan_objects(&state.graph, &listed).await.unwrap();

        assert_eq!(
            object_keys_of_cached_paths(&db).await,
            vec![hash.to_owned()]
        );
        assert!(
            nar_file_exists(tmp.path(), hash),
            "An upload that commits on a listed orphan keeps the object its row serves."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn an_upload_that_skipped_its_write_is_refused_when_it_commits_after_the_orphan_delete() {
        use gradient_entity::store_path_content_producer::CacheUploadChannel;
        use gradient_graph::{NarCommit, NarCommitContent, StoredContentProducer};

        let hash = "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2";
        let cache = CacheId::now_v7();
        let facts = gradient_storage::compress_nar_bytes_and_verify_stream(b"nar");
        let key = facts.object_storage_key_for_store_path_hash_and_compressed_file_sha256(hash);
        let tmp = tempfile::tempdir().unwrap();
        write_nar_file(tmp.path(), &key);
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .into_cache(cache)
            .into_database()
            .await;
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(tmp.path()).unwrap(),
            db.connection(),
            |config| config.gc.nar_upload_grace_hours = 0,
        )
        .await;
        let listed = past_upload_grace(&state.config, &[(key.clone(), 0)]);

        delete_orphan_objects(&state.graph, &listed).await.unwrap();
        let skipped_write = state
            .graph
            .commit_nar(NarCommit {
                store_path: format!("/nix/store/{hash}-pkg"),
                content: NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(facts),
                references: Vec::new(),
                deriver: None,
                ca: None,
                producer: StoredContentProducer::Upload {
                    caches: vec![cache],
                    user: None,
                    api_key: None,
                    channel: CacheUploadChannel::RestHttpApiUpload,
                },
            })
            .await;

        assert!(
            !nar_file_exists(tmp.path(), &key),
            "The orphan delete removes the listed object."
        );
        assert!(
            skipped_write.is_err() && object_keys_of_cached_paths(&db).await.is_empty(),
            "An upload queued behind the orphan delete is refused, so no row names the deleted object: {skipped_write:?}"
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn the_zombie_purge_retires_only_the_content_whose_object_is_missing() {
        let hash = "cececececececececececececececece";
        let present = format!("{hash}-presentc0ntent");
        let missing = format!("{hash}-missingc0ntent");
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(hash, "pkg")
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE cached_path SET nar_object_storage_key = '{present}' WHERE hash = '{hash}'; \
             INSERT INTO cached_path (id, hash, nar_object_storage_key, package, file_hash, \
                 file_size, nar_size, nar_hash, debug_info_indexed, \
                 server_computed_hashes_and_sizes, created_at) \
             SELECT uuidv7(), hash, '{missing}', package, 'sha256:other', file_size, nar_size, \
                 'sha256:othernar', false, false, created_at \
             FROM cached_path WHERE hash = '{hash}';"
        ))
        .await;
        let tmp = tempfile::tempdir().unwrap();
        write_nar_file(tmp.path(), &present);
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(tmp.path()).unwrap(),
            db.connection(),
            |config| config.gc.nar_upload_grace_hours = 24,
        )
        .await;

        repair_nar_shard(&state.db(), &state.graph, "ce")
            .await
            .unwrap();

        assert_eq!(
            object_keys_of_cached_paths(&db).await,
            vec![present.clone()],
            "Only the content whose object is missing can lose its row."
        );
        assert!(nar_file_exists(tmp.path(), &present));
        db.finish().await;
    }

    struct HostStoreShardTestSetup {
        db: gradient_fixtures::database::TestDatabase,
        backend: Arc<gradient_daemon::mock::MockBackend>,
        nar: NarStore,
        ctx: DbContext,
        graph: Arc<Graph>,
        _server: tokio::task::JoinSet<anyhow::Result<()>>,
        tmp: tempfile::TempDir,
    }

    impl HostStoreShardTestSetup {
        async fn start(
            db: gradient_fixtures::database::TestDatabase,
            upload_grace_hours: u32,
        ) -> Self {
            let tmp = tempfile::tempdir().expect("tempdir");
            let (backend, nar, server) =
                gradient_storage::nix_store::start_mock_nix_daemon_store_with_backend(&tmp).await;
            let state = crate::test_support::build_test_server_state_with_running_graph_writer(
                nar.clone(),
                db.connection(),
                move |config| config.gc.nar_upload_grace_hours = upload_grace_hours,
            )
            .await;
            Self {
                db,
                backend,
                nar,
                ctx: state.db(),
                graph: Arc::clone(&state.graph),
                _server: server,
                tmp,
            }
        }

        fn host(&self) -> &gradient_storage::nix_store::HostNixStore {
            self.nar.host_store().expect("host store")
        }

        fn gc_root_link(&self, path: &StorePath) -> std::path::PathBuf {
            self.tmp
                .path()
                .join("gcroots")
                .join(&path.hash().to_string()[..2])
                .join(path.to_string())
        }

        async fn add_rooted_path(&self, path: &StorePath) {
            let (metadata, nar) = gradient_storage::nix_store::make_single_file_nar_with_metadata(
                path.clone(),
                vec![],
            );
            self.host()
                .daemon
                .connection()
                .await
                .expect("connection")
                .add_nar_and_root(&metadata, &nar[..], &self.host().roots)
                .await
                .expect("added with root");
        }

        async fn mark_imported(&self, path: &StorePath) {
            self.db
                .execute(&format!(
                    "UPDATE cached_path SET nar_object_storage_key = '/nix/store/{path}', \
                     file_hash = NULL, file_size = NULL WHERE hash = '{}'",
                    path.hash()
                ))
                .await;
        }

        async fn is_valid_on_host(&self, path: &StorePath) -> bool {
            self.host()
                .daemon
                .valid_paths(std::slice::from_ref(path))
                .await
                .expect("valid paths")
                .contains(path)
        }

        async fn repair(&self, shard: &str) -> CleanupReport {
            repair_nar_shard(&self.ctx, &self.graph, shard)
                .await
                .expect("shard repaired")
        }
    }

    fn shard_path(shard: &str, fill: char, name: &str) -> StorePath {
        StorePath::from_base_path(&format!("{shard}{}-{name}", fill.to_string().repeat(30)))
            .expect("store path")
    }

    #[tokio::test]
    async fn demotion_removes_root_symlink() {
        use gradient_graph::Demotion;

        let path = shard_path("aa", 'a', "a");
        let hash = path.hash().to_string();
        let cache = CacheId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&format!("{}-a.drv", "d".repeat(32)))
            .output(&hash)
            .cached_path(&hash, "a")
            .into_cache(cache)
            .into_database()
            .await;
        db.execute(&format!(
            "INSERT INTO cached_path_signature (id, cached_path, cache, fetch_count, created_at) \
             SELECT uuidv7(), id, '{cache}', 0, now() FROM cached_path WHERE hash = '{hash}'"
        ))
        .await;
        let setup = HostStoreShardTestSetup::start(db, 24).await;
        setup.add_rooted_path(&path).await;
        setup.mark_imported(&path).await;

        setup
            .graph
            .demote(Demotion::CacheClaim {
                cache,
                hash: hash.clone(),
            })
            .await
            .expect("demoted");

        assert!(object_keys_of_cached_paths(&setup.db).await.is_empty());
        assert!(
            setup.gc_root_link(&path).symlink_metadata().is_err(),
            "Dropping the last claim removes the gc root."
        );
        assert!(
            setup.is_valid_on_host(&path).await
                && setup.host().store_dir.join(path.to_string()).exists(),
            "The Nix garbage collector frees the store path, not the server."
        );
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn shard_repair_removes_orphan_symlink() {
        use nix::sys::stat::{UtimensatFlags, utimensat};
        use nix::sys::time::TimeSpec;

        let old = shard_path("bb", 'b', "old");
        let fresh = shard_path("bb", 'c', "fresh");
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .into_database()
            .await;
        let setup = HostStoreShardTestSetup::start(db, 24).await;
        setup.add_rooted_path(&old).await;
        setup.add_rooted_path(&fresh).await;
        let shard_dir = setup.tmp.path().join("gcroots").join("bb");
        let old_temp_link = shard_dir.join(format!(".{old}.interrupted"));
        let fresh_temp_link = shard_dir.join(format!(".{fresh}.in-progress"));
        for temp_link in [&old_temp_link, &fresh_temp_link] {
            std::os::unix::fs::symlink(setup.tmp.path().join("leftover"), temp_link)
                .expect("temp link");
        }
        let two_days_ago = TimeSpec::new(now().and_utc().timestamp() - 48 * 3600, 0);
        for link in [setup.gc_root_link(&old), old_temp_link.clone()] {
            utimensat(
                nix::fcntl::AT_FDCWD,
                &link,
                &two_days_ago,
                &two_days_ago,
                UtimensatFlags::NoFollowSymlink,
            )
            .expect("symlink aged");
        }

        let report = setup.repair("bb").await;

        assert!(old_temp_link.symlink_metadata().is_err());
        assert!(fresh_temp_link.symlink_metadata().is_ok());
        assert_eq!(report.orphan_nars_removed, 1);
        assert!(!setup.host().roots.contains(&old));
        assert!(
            setup.host().roots.contains(&fresh),
            "A gc root within the upload grace period stays."
        );
        assert!(setup.is_valid_on_host(&old).await);
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn shard_repair_recreates_missing_symlink_for_valid_path() {
        let unrooted = shard_path("cc", 'c', "unrooted");
        let misrooted = shard_path("cc", 'd', "misrooted");
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(&unrooted.hash().to_string(), unrooted.name().as_ref())
            .cached_path(&misrooted.hash().to_string(), misrooted.name().as_ref())
            .into_database()
            .await;
        let setup = HostStoreShardTestSetup::start(db, 24).await;
        for path in [&unrooted, &misrooted] {
            setup.add_rooted_path(path).await;
            setup.mark_imported(path).await;
        }
        setup.host().roots.remove(&unrooted).expect("root removed");
        let misrooted_link = setup.gc_root_link(&misrooted);
        std::fs::remove_file(&misrooted_link).expect("root removed");
        std::os::unix::fs::symlink(setup.tmp.path().join("elsewhere"), &misrooted_link)
            .expect("wrong root");

        let report = setup.repair("cc").await;

        assert_eq!(report.zombie_cached_paths_purged, 0);
        assert!(setup.host().roots.contains(&unrooted));
        assert!(setup.host().roots.contains(&misrooted));
        assert_eq!(
            object_keys_of_cached_paths(&setup.db).await,
            vec![
                format!("/nix/store/{unrooted}"),
                format!("/nix/store/{misrooted}")
            ]
        );
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn shard_repair_retires_row_whose_store_path_vanished() {
        let vanished = shard_path("ff", 'f', "vanished");
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(&vanished.hash().to_string(), vanished.name().as_ref())
            .into_database()
            .await;
        let setup = HostStoreShardTestSetup::start(db, 24).await;
        setup.add_rooted_path(&vanished).await;
        setup.mark_imported(&vanished).await;
        setup
            .backend
            .0
            .store
            .forget(&vanished)
            .await
            .expect("store path collected");

        let report = setup.repair("ff").await;

        assert_eq!(report.zombie_cached_paths_purged, 1);
        assert!(object_keys_of_cached_paths(&setup.db).await.is_empty());
        assert!(
            setup.gc_root_link(&vanished).symlink_metadata().is_err(),
            "The gc root of a retired row goes too."
        );
        setup.db.finish().await;
    }

    #[tokio::test]
    async fn shard_repair_rearms_blocked_row_after_host_path_is_gone() {
        let gone = shard_path("gg", 'g', "gone");
        let present = shard_path("gg", 'h', "present");
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(&gone.hash().to_string(), gone.name().as_ref())
            .cached_path(&present.hash().to_string(), present.name().as_ref())
            .into_database()
            .await;
        db.execute(
            "INSERT INTO nar_awaiting_store_path (cached_path_id, attempts, last_error, next_attempt_at) \
             SELECT id, 3, 'Another variant of this store path already exists in the Nix store.', NULL \
             FROM cached_path",
        )
        .await;
        let setup = HostStoreShardTestSetup::start(db, 24).await;
        for path in [&gone, &present] {
            setup
                .nar
                .put(&format!("{}-abc", path.hash()), b"staged".to_vec())
                .await
                .expect("staged NAR stored");
        }
        setup.add_rooted_path(&present).await;
        let before = now();

        setup.repair("gg").await;

        let queued = queued_imports_by_store_hash(&setup.db).await;
        let (next_attempt_at, attempts, last_error) = &queued[&gone.hash().to_string()];
        assert!(next_attempt_at.is_some_and(|at| at >= before && at <= now()));
        assert_eq!((*attempts, last_error.as_deref()), (0, None));
        let (next_attempt_at, attempts, _) = &queued[&present.hash().to_string()];
        assert_eq!(
            (*next_attempt_at, *attempts),
            (None, 3),
            "A blocked row whose store path is still valid stays blocked."
        );
        setup.db.finish().await;
    }

    async fn queued_imports_by_store_hash(
        db: &gradient_fixtures::database::TestDatabase,
    ) -> std::collections::HashMap<String, (Option<chrono::NaiveDateTime>, i32, Option<String>)>
    {
        let hashes: std::collections::HashMap<CachedPathId, String> = ECachedPath::find()
            .all(&db.connection())
            .await
            .expect("the cached paths are read")
            .into_iter()
            .map(|row| (row.id, row.hash))
            .collect();
        db.rows::<gradient_entity::nar_awaiting_store_path::Entity>()
            .await
            .into_iter()
            .map(|queued| {
                (
                    hashes[&queued.cached_path_id].clone(),
                    (queued.next_attempt_at, queued.attempts, queued.last_error),
                )
            })
            .collect()
    }
}
