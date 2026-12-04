/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::DeepGcReport;
use anyhow::{Context, Result};
use gradient_db::chunked_upload_queries::{delete_stale_uploads, get_chunked_upload_try_ids};
use gradient_db::open_multipart_upload_queries::{
    delete_multipart_upload_record, list_abandoned_multipart_uploads,
};
use gradient_db::{DbContext, WorkerDb};
use gradient_graph::Graph;
use gradient_storage::{LogStorage, NarStore, log_shards};
use gradient_types::*;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QuerySelect,
};
use std::collections::HashSet;
use tracing::warn;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pass {
    Blobs,
    ChannelTarballs,
    ExecOutputs,
    Logs,
    Nars,
    Partials,
}

impl Pass {
    const ALL: [Pass; 6] = [
        Pass::Blobs,
        Pass::ChannelTarballs,
        Pass::ExecOutputs,
        Pass::Logs,
        Pass::Nars,
        Pass::Partials,
    ];

    fn name(self) -> &'static str {
        match self {
            Pass::Blobs => "blobs",
            Pass::ChannelTarballs => "channel-tarballs",
            Pass::ExecOutputs => "exec-outputs",
            Pass::Logs => "logs",
            Pass::Nars => "nars",
            Pass::Partials => "partials",
        }
    }

    fn shards(self) -> Vec<String> {
        match self {
            Pass::Logs => log_shards(),
            Pass::Nars => NarStore::shards(),
            Pass::Blobs | Pass::ChannelTarballs | Pass::ExecOutputs | Pass::Partials => Vec::new(),
        }
    }
}

pub(super) fn units() -> Vec<String> {
    Pass::ALL
        .into_iter()
        .flat_map(|pass| {
            let shards = pass.shards();
            if shards.is_empty() {
                vec![pass.name().to_owned()]
            } else {
                shards
                    .into_iter()
                    .map(|shard| format!("{}/{shard}", pass.name()))
                    .collect()
            }
        })
        .collect()
}

pub(super) async fn run(
    db: &DbContext,
    graph: &Graph,
    unit: &str,
    report: &mut DeepGcReport,
) -> Result<()> {
    let (name, shard) = unit.split_once('/').unwrap_or((unit, ""));
    let Some(pass) = Pass::ALL.into_iter().find(|p| p.name() == name) else {
        anyhow::bail!("unknown deep GC unit {unit}");
    };
    match pass {
        Pass::Blobs => pass_blobs(&db.worker_db, &db.config, &db.storage.nar_storage, report).await,
        Pass::ChannelTarballs => {
            delete_unreferenced_channel_tarballs(
                &db.worker_db,
                &db.config,
                &db.storage.nar_storage,
                report,
            )
            .await
        }
        Pass::ExecOutputs => {
            pass_exec_outputs(&db.worker_db, &db.storage.nar_storage, report).await
        }
        Pass::Logs => {
            pass_logs(
                &db.worker_db,
                db.storage.log_storage.as_ref(),
                shard,
                report,
            )
            .await
        }
        Pass::Nars => pass_nars(db, graph, shard, report).await,
        Pass::Partials => pass_partials(db, report).await,
    }
    .with_context(|| format!("deep GC unit {unit}"))
}

async fn pass_nars(
    db: &DbContext,
    graph: &Graph,
    shard: &str,
    report: &mut DeepGcReport,
) -> Result<()> {
    let r = crate::nar::shard_repair::repair_nar_shard(db, graph, shard).await?;
    report.nars_scanned += r.orphan_nars_scanned;
    report.orphan_nars_removed += r.orphan_nars_removed;
    report.zombie_cached_paths_purged += r.zombie_cached_paths_purged;
    Ok(())
}

async fn pass_blobs(
    db: &WorkerDb,
    config: &RuntimeConfig,
    nar_storage: &NarStore,
    report: &mut DeepGcReport,
) -> Result<()> {
    let on_disk = nar_storage.list_blobs().await.context("list_blobs")?;
    report.blobs_scanned += on_disk.len() as u64;
    let cutoff = crate::nar::shard_repair::orphan_delete_cutoff_timestamp(config);
    let on_disk_set: HashSet<(uuid::Uuid, [u8; 32])> = on_disk
        .iter()
        .map(|&(project, hash, _)| (project, hash))
        .collect();
    let old_enough: HashSet<(uuid::Uuid, [u8; 32])> = on_disk
        .iter()
        .filter(|&&(_, _, modified)| modified < cutoff)
        .map(|&(project, hash, _)| (project, hash))
        .collect();

    let rows = EBuildRequestBlob::find()
        .all(db)
        .await
        .context("list build_request_blob rows")?;
    let mut row_keys: HashSet<(uuid::Uuid, [u8; 32])> = HashSet::with_capacity(rows.len());
    for row in &rows {
        if row.hash.len() != 32 {
            warn!(blob_id = %row.id, "deep_gc: skipping malformed blob row hash");
            continue;
        }
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&row.hash);
        let key = (row.project.into_inner(), hash);
        row_keys.insert(key);
        if !on_disk_set.contains(&key) {
            match nar_storage.get_blob(key.0, &key.1).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    let blob_id = row.id;
                    if let Err(e) = row.clone().into_active_model().delete(db).await {
                        warn!(error = %e, %blob_id, "deep_gc: failed to delete zombie blob row");
                    } else {
                        report.zombie_blob_rows_purged += 1;
                    }
                }
                Err(e) => {
                    warn!(error = %e, "deep_gc: blob probe failed");
                    report.blob_check_errors += 1;
                }
            }
        }
    }

    for key in &old_enough {
        if !row_keys.contains(key) {
            if let Err(e) = nar_storage.delete_blob(key.0, &key.1).await {
                warn!(error = %e, "deep_gc: failed to delete orphan blob");
            } else {
                report.orphan_blobs_removed += 1;
            }
        }
    }
    Ok(())
}

async fn pass_logs(
    db: &WorkerDb,
    log_storage: &dyn LogStorage,
    shard: &str,
    report: &mut DeepGcReport,
) -> Result<()> {
    let on_disk = log_storage
        .list_shard(shard)
        .await
        .context("list log shard")?;
    report.logs_scanned += on_disk.len() as u64;
    if on_disk.is_empty() {
        return Ok(());
    }

    let builds = referenced_build_attempts(db, &on_disk).await?;
    let unreferenced: Vec<BuildAttemptId> = on_disk
        .into_iter()
        .filter(|id| !builds.contains(id))
        .collect();
    let exec_attempts = referenced_exec_attempts(db, &unreferenced).await?;

    for attempt_id in unreferenced {
        if !exec_attempts.contains(&attempt_id) {
            if let Err(e) = log_storage.delete(attempt_id).await {
                warn!(error = %e, %attempt_id, "deep_gc: failed to delete orphan log");
            } else {
                report.orphan_logs_removed += 1;
            }
        }
    }
    Ok(())
}

async fn pass_exec_outputs(
    db: &WorkerDb,
    nar_storage: &NarStore,
    report: &mut DeepGcReport,
) -> Result<()> {
    let jobs: Vec<ExecJobId> = nar_storage
        .list_exec_output_jobs()
        .await
        .context("list exec output jobs")?
        .into_iter()
        .map(ExecJobId::new)
        .collect();
    report.exec_output_jobs_scanned += jobs.len() as u64;
    if jobs.is_empty() {
        return Ok(());
    }

    let existing = existing_exec_jobs(db, &jobs).await?;
    for job in jobs.into_iter().filter(|job| !existing.contains(job)) {
        if let Err(e) = nar_storage.delete_exec_outputs(job.into_inner()).await {
            warn!(error = %e, %job, "deep_gc: failed to delete orphan exec outputs");
        } else {
            report.orphan_exec_outputs_removed += 1;
        }
    }
    Ok(())
}

async fn delete_unreferenced_channel_tarballs(
    db: &WorkerDb,
    config: &RuntimeConfig,
    nar_storage: &NarStore,
    report: &mut DeepGcReport,
) -> Result<()> {
    let listed = nar_storage
        .list_channel_tarballs()
        .await
        .context("list channel tarballs")?;
    report.channel_tarballs_listed += listed.len() as u64;
    let cutoff = crate::nar::shard_repair::orphan_delete_cutoff_timestamp(config);
    let old_enough: Vec<String> = listed
        .into_iter()
        .filter(|&(_, modified)| modified < cutoff)
        .map(|(key, _)| key)
        .collect();
    if old_enough.is_empty() {
        return Ok(());
    }

    let referenced = referenced_tarballs(db, &old_enough).await?;
    for key in old_enough.iter().filter(|key| !referenced.contains(*key)) {
        if let Err(e) = nar_storage.delete_channel_tarball(key).await {
            warn!(error = %e, %key, "deep_gc: failed to delete orphan channel tarball");
        } else {
            report.orphan_channel_tarballs_removed += 1;
        }
    }
    Ok(())
}

async fn referenced_tarballs(db: &WorkerDb, keys: &[String]) -> Result<HashSet<String>> {
    Ok(gradient_db::fetch_in_chunks(keys, |chunk| {
        EChannelUpdate::find()
            .select_only()
            .column(CChannelUpdate::Tarball)
            .filter(CChannelUpdate::Tarball.is_in(chunk))
            .into_tuple::<String>()
            .all(db)
    })
    .await
    .context("query channel_update rows by tarball")?
    .into_iter()
    .collect())
}

async fn existing_exec_jobs(db: &WorkerDb, ids: &[ExecJobId]) -> Result<HashSet<ExecJobId>> {
    Ok(gradient_db::fetch_in_chunks(ids, |chunk| {
        EExecJob::find()
            .select_only()
            .column(CExecJob::Id)
            .filter(CExecJob::Id.is_in(chunk))
            .into_tuple::<ExecJobId>()
            .all(db)
    })
    .await
    .context("query exec_jobs by id")?
    .into_iter()
    .collect())
}

async fn referenced_build_attempts(
    db: &WorkerDb,
    ids: &[BuildAttemptId],
) -> Result<HashSet<BuildAttemptId>> {
    Ok(gradient_db::fetch_in_chunks(ids, |chunk| {
        EBuildAttempt::find()
            .select_only()
            .column(CBuildAttempt::Id)
            .filter(CBuildAttempt::Id.is_in(chunk))
            .into_tuple::<BuildAttemptId>()
            .all(db)
    })
    .await
    .context("query build_attempts by id")?
    .into_iter()
    .collect())
}

async fn referenced_exec_attempts(
    db: &WorkerDb,
    ids: &[BuildAttemptId],
) -> Result<HashSet<BuildAttemptId>> {
    let ids: Vec<ExecJobAttemptId> = ids
        .iter()
        .map(|id| ExecJobAttemptId::new(id.into_inner()))
        .collect();
    Ok(gradient_db::fetch_in_chunks(&ids, |chunk| {
        EExecJobAttempt::find()
            .select_only()
            .column(CExecJobAttempt::Id)
            .filter(CExecJobAttempt::Id.is_in(chunk))
            .into_tuple::<ExecJobAttemptId>()
            .all(db)
    })
    .await
    .context("query exec_job_attempts by id")?
    .into_iter()
    .map(gradient_db::exec_jobs::log_key)
    .collect())
}

async fn pass_partials(db: &DbContext, report: &mut DeepGcReport) -> Result<()> {
    let nar_storage = &db.storage.nar_storage;
    report.stale_partials_removed += nar_storage
        .delete_expired_temporary_nar_uploads()
        .await
        .context("clean up temporary NAR uploads")?;
    report.stale_partials_removed += abort_abandoned_multipart_uploads(db).await?;
    let ttl = std::time::Duration::from_secs(db.config.nar.partial_ttl_secs);
    if ttl.is_zero() {
        return Ok(());
    }
    for upload_try_id in delete_stale_uploads(&db.worker_db, ttl)
        .await
        .context("delete expired chunked uploads")?
    {
        nar_storage
            .delete_all_upload_chunks(upload_try_id)
            .await
            .context("delete chunks of an expired upload")?;
        report.stale_partials_removed += 1;
    }
    let live = get_chunked_upload_try_ids(&db.worker_db)
        .await
        .context("list chunked uploads")?;
    report.stale_partials_removed += nar_storage
        .delete_old_chunks_without_live_try(ttl, &live)
        .await
        .context("delete chunks without an upload")?;
    Ok(())
}

async fn abort_abandoned_multipart_uploads(db: &DbContext) -> Result<u64> {
    let nar_storage = &db.storage.nar_storage;
    let mut removed = 0;
    for upload in list_abandoned_multipart_uploads(&db.worker_db, 100)
        .await
        .context("list abandoned multipart uploads")?
    {
        let key = &upload.temporary_nar_storage_key;
        if let Err(error) = nar_storage.abort_multipart(key, &upload.upload_id).await {
            warn!(
                key,
                error = format!("{error:#}"),
                "abandoned multipart upload abort failed"
            );
            continue;
        }
        nar_storage
            .delete_temporary_nar_upload(key)
            .await
            .context("delete the object of an abandoned multipart upload")?;
        delete_multipart_upload_record(&db.worker_db, key)
            .await
            .context("delete the record of an abandoned multipart upload")?;
        removed += 1;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_server_state_with_log;
    use gradient_core::ServerState;
    use gradient_entity::ids::{BuildRequestBlobId, ProjectId};
    use gradient_fixtures::mock::mock_db;
    use gradient_storage::{FileLogStorage, LogStorage, NarStore, log_shard};
    use gradient_test_support::log_storage::NoopLogStorage;
    use std::sync::Arc;

    fn make_state(
        nar: NarStore,
        log: Arc<dyn LogStorage>,
        db: sea_orm::DatabaseConnection,
    ) -> Arc<ServerState> {
        test_server_state_with_log(nar, log, db, |config| {
            config.gc.nar_upload_grace_hours = 0;
        })
    }

    #[tokio::test]
    async fn pass_blobs_removes_orphan_blob() {
        let tmp = tempfile::tempdir().unwrap();
        let nar = NarStore::local(tmp.path()).unwrap();
        let project = ProjectId::now_v7();
        let hash = [0x11u8; 32];
        nar.put_blob(project.into_inner(), &hash, b"x".to_vec())
            .await
            .unwrap();

        let db = mock_db()
            .append_query_results::<gradient_entity::build_request_blob::Model, _, _>([Vec::<
                gradient_entity::build_request_blob::Model,
            >::new(
            )])
            .into_connection();
        let state = make_state(nar, Arc::new(NoopLogStorage), db);

        let mut report = DeepGcReport::default();
        pass_blobs(
            &state.worker_db,
            &state.config,
            &state.nar_storage,
            &mut report,
        )
        .await
        .unwrap();
        assert_eq!(report.orphan_blobs_removed, 1);
        assert!(
            state
                .nar_storage
                .get_blob(project.into_inner(), &hash)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn pass_blobs_keeps_a_fresh_orphan_blob() {
        let tmp = tempfile::tempdir().unwrap();
        let nar = NarStore::local(tmp.path()).unwrap();
        let project = ProjectId::now_v7();
        let hash = [0x22u8; 32];
        nar.put_blob(project.into_inner(), &hash, b"x".to_vec())
            .await
            .unwrap();
        let db = mock_db()
            .append_query_results([Vec::<gradient_entity::build_request_blob::Model>::new()])
            .into_connection();
        let state = test_server_state_with_log(nar, Arc::new(NoopLogStorage), db, |config| {
            config.gc.nar_upload_grace_hours = 24;
        });

        let mut report = DeepGcReport::default();
        pass_blobs(
            &state.worker_db,
            &state.config,
            &state.nar_storage,
            &mut report,
        )
        .await
        .unwrap();
        assert_eq!(report.orphan_blobs_removed, 0);
        assert!(
            state
                .nar_storage
                .get_blob(project.into_inner(), &hash)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn pass_blobs_purges_zombie_row() {
        let tmp = tempfile::tempdir().unwrap();
        let nar = NarStore::local(tmp.path()).unwrap();
        let project = ProjectId::now_v7();
        let hash = [0x22u8; 32];

        let zombie = gradient_entity::build_request_blob::Model {
            id: BuildRequestBlobId::now_v7(),
            project,
            hash: hash.to_vec(),
            size: 1,
            created_at: now(),
            last_used_at: now(),
        };
        let db = mock_db()
            .append_query_results([vec![zombie.clone()]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let state = make_state(nar, Arc::new(NoopLogStorage), db);

        let mut report = DeepGcReport::default();
        pass_blobs(
            &state.worker_db,
            &state.config,
            &state.nar_storage,
            &mut report,
        )
        .await
        .unwrap();
        assert_eq!(report.zombie_blob_rows_purged, 1);
    }

    #[tokio::test]
    async fn pass_logs_removes_orphan_log() {
        let tmp = tempfile::tempdir().unwrap();
        let nar_dir = tmp.path().join("nars");
        std::fs::create_dir_all(&nar_dir).unwrap();
        let log: Arc<dyn LogStorage> = Arc::new(FileLogStorage::new(tmp.path()).await.unwrap());
        let attempt_id = BuildAttemptId::now_v7();
        log.append(attempt_id, "orphan").await.unwrap();

        let db = mock_db()
            .append_query_results::<gradient_entity::build_attempt::Model, _, _>([Vec::<
                gradient_entity::build_attempt::Model,
            >::new(
            )])
            .append_query_results([no_ids()])
            .into_connection();
        let nar = NarStore::local(tmp.path()).unwrap();
        let state = make_state(nar, log, db);

        let mut report = DeepGcReport::default();
        pass_logs(
            &state.worker_db,
            state.log_storage.as_ref(),
            &log_shard(attempt_id),
            &mut report,
        )
        .await
        .unwrap();
        assert_eq!(report.orphan_logs_removed, 1);
    }

    fn no_ids() -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
        Vec::new()
    }

    fn id_row(id: uuid::Uuid) -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
        vec![std::collections::BTreeMap::from([(
            "id",
            sea_orm::Value::from(id),
        )])]
    }

    #[tokio::test]
    async fn deep_gc_keeps_exec_attempt_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let log: Arc<dyn LogStorage> = Arc::new(FileLogStorage::new(tmp.path()).await.unwrap());
        let attempt = ExecJobAttemptId::new(uuid::Uuid::from_u128(0x0300));
        let key = gradient_db::exec_jobs::log_key(attempt);
        log.append(key, "exec output").await.unwrap();

        let db = mock_db()
            .append_query_results([no_ids(), id_row(attempt.into_inner())])
            .into_connection();
        let nar = NarStore::local(tmp.path()).unwrap();
        let state = make_state(nar, Arc::clone(&log), db);

        let mut report = DeepGcReport::default();
        pass_logs(
            &state.worker_db,
            state.log_storage.as_ref(),
            &log_shard(key),
            &mut report,
        )
        .await
        .unwrap();
        assert_eq!(report.orphan_logs_removed, 0);
        assert_eq!(log.list_shard(&log_shard(key)).await.unwrap(), vec![key]);
    }

    #[test]
    fn units_ascend_so_a_checkpoint_resumes_in_order() {
        let units = units();
        assert!(units.windows(2).all(|w| w[0] < w[1]), "{units:?}");
    }

    #[tokio::test]
    async fn pass_logs_removes_a_chunk_only_orphan_and_keeps_a_referenced_log() {
        let tmp = tempfile::tempdir().unwrap();
        let log: Arc<dyn LogStorage> = Arc::new(FileLogStorage::new(tmp.path()).await.unwrap());
        let orphan = BuildAttemptId::new(uuid::Uuid::from_u128(0x0100));
        let kept = BuildAttemptId::new(uuid::Uuid::from_u128(0x0200));
        log.write_chunk(orphan, 0, b"z").await.unwrap();
        log.write_chunk(kept, 0, b"z").await.unwrap();

        let db = mock_db()
            .append_query_results([id_row(kept.into_inner()), no_ids()])
            .into_connection();
        let nar = NarStore::local(tmp.path()).unwrap();
        let state = make_state(nar, Arc::clone(&log), db);

        let mut report = DeepGcReport::default();
        pass_logs(
            &state.worker_db,
            state.log_storage.as_ref(),
            "00",
            &mut report,
        )
        .await
        .unwrap();
        assert_eq!(report.logs_scanned, 2);
        assert_eq!(report.orphan_logs_removed, 1);
        assert_eq!(log.list_shard("00").await.unwrap(), vec![kept]);
    }

    #[tokio::test]
    async fn pass_exec_outputs_removes_outputs_of_deleted_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let nar = NarStore::local(tmp.path()).unwrap();
        let j1 = uuid::Uuid::from_u128(0x0400);
        let j2 = uuid::Uuid::from_u128(0x0500);
        crate::test_support::store_exec_output(&nar, j1, staging.path()).await;
        crate::test_support::store_exec_output(&nar, j2, staging.path()).await;

        let db = mock_db()
            .append_query_results([id_row(j1)])
            .into_connection();
        let state = make_state(nar, Arc::new(NoopLogStorage), db);

        let mut report = DeepGcReport::default();
        pass_exec_outputs(&state.worker_db, &state.nar_storage, &mut report)
            .await
            .unwrap();
        assert_eq!(
            state.nar_storage.list_exec_output_jobs().await.unwrap(),
            vec![j1]
        );
        assert_eq!(
            (
                report.exec_output_jobs_scanned,
                report.orphan_exec_outputs_removed
            ),
            (2, 1)
        );
    }

    #[tokio::test]
    async fn a_channel_tarball_uploaded_within_the_grace_period_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let nar = NarStore::local(tmp.path()).unwrap();
        let key = gradient_storage::channel_tarball_key(
            uuid::Uuid::from_u128(0x0600),
            uuid::Uuid::from_u128(0x0900),
        );
        let staged = tmp.path().join("tarball.staged");
        std::fs::write(&staged, b"tarball").unwrap();
        nar.upload_tarball(&key, &staged).await.unwrap();

        let state = test_server_state_with_log(
            nar,
            Arc::new(NoopLogStorage),
            mock_db().into_connection(),
            |config| config.gc.nar_upload_grace_hours = 24,
        );
        let mut report = DeepGcReport::default();
        delete_unreferenced_channel_tarballs(
            &state.worker_db,
            &state.config,
            &state.nar_storage,
            &mut report,
        )
        .await
        .unwrap();
        assert_eq!(
            state
                .nar_storage
                .list_channel_tarballs()
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(report.orphan_channel_tarballs_removed, 0);
    }

    #[tokio::test]
    async fn channel_tarballs_without_a_channel_update_row_are_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let nar = NarStore::local(tmp.path()).unwrap();
        let task = uuid::Uuid::from_u128(0x0600);
        let kept = gradient_storage::channel_tarball_key(task, uuid::Uuid::from_u128(0x0700));
        let orphan = gradient_storage::channel_tarball_key(task, uuid::Uuid::from_u128(0x0800));
        for key in [&kept, &orphan] {
            let staged = tmp.path().join("tarball.staged");
            std::fs::write(&staged, b"tarball").unwrap();
            nar.upload_tarball(key, &staged).await.unwrap();
        }

        let db = mock_db()
            .append_query_results([vec![std::collections::BTreeMap::from([(
                "tarball",
                sea_orm::Value::from(kept.clone()),
            )])]])
            .into_connection();
        let state = make_state(nar, Arc::new(NoopLogStorage), db);

        let mut report = DeepGcReport::default();
        delete_unreferenced_channel_tarballs(
            &state.worker_db,
            &state.config,
            &state.nar_storage,
            &mut report,
        )
        .await
        .unwrap();
        let remaining = state.nar_storage.list_channel_tarballs().await.unwrap();
        assert_eq!(
            remaining.iter().map(|(key, _)| key).collect::<Vec<_>>(),
            [&kept]
        );
        assert_eq!(
            (
                report.channel_tarballs_listed,
                report.orphan_channel_tarballs_removed
            ),
            (2, 1)
        );
    }

    #[tokio::test]
    async fn deep_gc_partials_deletes_stale_uploads_and_orphan_chunks() {
        use gradient_db::chunked_upload_queries::{
            ChunkedUploadKey, UploadKind, insert_or_reset_upload,
        };
        use sea_orm::ConnectionTrait as _;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let nar_dir = tempfile::tempdir().unwrap();
        let nar = NarStore::local(nar_dir.path()).unwrap();
        let state =
            crate::test_support::test_server_state(nar.clone(), db.connection(), |config| {
                config.nar.partial_ttl_secs = 3600;
            });
        let owner = uuid::Uuid::now_v7();
        let (stale, fresh, orphan) = (
            uuid::Uuid::now_v7(),
            uuid::Uuid::now_v7(),
            uuid::Uuid::now_v7(),
        );
        for (name, upload_try_id) in [("stale", stale), ("fresh", fresh)] {
            let chunk = nar
                .write_upload_chunk(upload_try_id, b"nar".to_vec().into())
                .await
                .unwrap();
            let key = ChunkedUploadKey {
                kind: UploadKind::Nar,
                owner,
                name,
            };
            insert_or_reset_upload(&db.connection(), key, upload_try_id, chunk, 3)
                .await
                .unwrap();
        }
        db.connection()
            .execute_unprepared(&format!(
                "UPDATE chunked_uploads SET updated_at = updated_at - interval '2 hours' \
                 WHERE upload_try_id = '{stale}'"
            ))
            .await
            .unwrap();
        let orphan_chunk = nar
            .write_upload_chunk(orphan, b"nar".to_vec().into())
            .await
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(
                nar_dir
                    .path()
                    .join(format!("upload-chunks/{orphan}/{orphan_chunk}")),
            )
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))
            .unwrap();

        let mut report = DeepGcReport::default();
        pass_partials(&state.db(), &mut report).await.unwrap();

        let left: Vec<bool> = [stale, fresh, orphan]
            .iter()
            .map(|id| {
                nar_dir
                    .path()
                    .join(format!("upload-chunks/{id}"))
                    .read_dir()
                    .is_ok_and(|mut entries| entries.next().is_some())
            })
            .collect();
        assert_eq!(
            (
                report.stale_partials_removed,
                get_chunked_upload_try_ids(&db.connection()).await.unwrap(),
                left,
            ),
            (2, HashSet::from([fresh]), vec![false, true, false]),
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn aborts_upload_after_worker_disconnect_and_hold_end() {
        use gradient_db::open_multipart_upload_queries::record_nar_upload_grant;
        use gradient_entity::{ids::WorkerConnectionId, worker_connection};
        use gradient_storage::S3Timeouts;
        use sea_orm::{ActiveModelTrait as _, ConnectionTrait as _, IntoActiveModel as _};
        use wiremock::matchers::{body_string_contains, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/bucket/tmp/closed.nar.zst"))
            .and(query_param("uploadId", "up-closed"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(query_param("delete", ""))
            .and(body_string_contains("<Key>tmp/closed.nar.zst</Key>"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                "<DeleteResult><Deleted><Key>tmp/closed.nar.zst</Key></Deleted></DeleteResult>",
            ))
            .expect(1)
            .mount(&server)
            .await;
        let nar = NarStore::s3(
            "bucket",
            "us-east-1",
            Some(&server.uri()),
            Some("key"),
            Some("secret"),
            "",
            false,
            S3Timeouts::default(),
        )
        .unwrap();
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let state = crate::test_support::test_server_state(nar, db.connection(), |_| {});
        let past = chrono::Utc::now().naive_utc() - chrono::TimeDelta::hours(1);
        let (closed, live) = (WorkerConnectionId::now_v7(), WorkerConnectionId::now_v7());
        for (id, disconnected_at) in [(closed, Some(past)), (live, None)] {
            worker_connection::Model {
                id,
                worker_id: id.to_string(),
                connected_at: past,
                disconnected_at,
                jobs_held_until: disconnected_at,
                capabilities: serde_json::json!({}),
                ..Default::default()
            }
            .into_active_model()
            .insert(&db.connection())
            .await
            .unwrap();
        }
        for (key, upload_id, connection) in [
            ("tmp/closed.nar.zst", "up-closed", closed),
            ("tmp/live.nar.zst", "up-live", live),
        ] {
            record_nar_upload_grant(&db.connection(), key, upload_id, Some(connection), past)
                .await
                .unwrap();
        }

        let removed = abort_abandoned_multipart_uploads(&state.db())
            .await
            .unwrap_or_else(|e| panic!("{e:#}"));
        db.connection()
            .execute_unprepared(&format!(
                "UPDATE worker_connection SET disconnected_at = connected_at, \
                 jobs_held_until = connected_at WHERE id = '{live}'"
            ))
            .await
            .unwrap();
        let left = list_abandoned_multipart_uploads(&db.connection(), 10)
            .await
            .unwrap();

        assert_eq!(
            (
                removed,
                left.iter()
                    .map(|upload| upload.upload_id.as_str())
                    .collect::<Vec<_>>()
            ),
            (1, vec!["up-live"]),
        );
        db.finish().await;
    }
}
