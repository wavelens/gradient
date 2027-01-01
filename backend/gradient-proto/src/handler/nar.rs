/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::DbContext;
use gradient_db::store_path_content_variant_trust::{
    ProvenWorkerCredentialIds, find_worker_credentials_for_project_job,
    verified_ids_without_trusted_producer,
};
use gradient_db::unapproved_fork_store_paths::insert_missing_evaluation_paths;
use gradient_graph::{Graph, NarCommit, NarCommitContent, StoredContentProducer};
use gradient_scheduler::Scheduler;
use gradient_storage::ServerComputedNarAndCompressedFileHashesAndSizes;
use gradient_types::events::cache::NarSigned;
use gradient_types::ids::{CachedPathId, DispatchedJobId, ProjectId};
use gradient_types::*;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::warn;

use super::SessionHandles;

pub(super) struct NarUploadRecord<'a> {
    pub verified: &'a ServerComputedNarAndCompressedFileHashesAndSizes,
    pub references: &'a [String],
    pub deriver: Option<&'a str>,
    pub ca: Option<&'a str>,
}

pub(super) struct NarUploadWorkerSession<'a> {
    pub scheduler: &'a Scheduler,
    pub worker_id: &'a str,
    pub project: ProjectId,
    pub dispatched_job: Option<DispatchedJobId>,
    pub fork_evaluation_id: Option<EvaluationId>,
}

pub(super) async fn mark_nar_stored(
    graph: &Graph,
    db: &DbContext,
    worker: &NarUploadWorkerSession<'_>,
    credentials: ProvenWorkerCredentialIds,
    store_path: &str,
    record: &NarUploadRecord<'_>,
) -> anyhow::Result<()> {
    if StorePath::parse_stored(store_path).is_err() {
        return Ok(());
    }

    let committed = graph
        .commit_nar(NarCommit {
            store_path: store_path.to_owned(),
            content: NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(
                record.verified.clone(),
            ),
            references: record.references.to_vec(),
            deriver: record.deriver.map(str::to_owned),
            ca: record.ca.map(str::to_owned),
            producer: StoredContentProducer::Worker {
                project: worker.project,
                credentials,
                dispatched_job: worker.dispatched_job,
            },
        })
        .await?;
    worker
        .scheduler
        .fetch_substitute_logs(committed.substitute_logs);
    announce_stored_nar(db, worker, store_path, &committed.signed).await
}

pub(super) async fn announce_stored_nar(
    db: &DbContext,
    worker: &NarUploadWorkerSession<'_>,
    store_path: &str,
    signed: &[CacheId],
) -> anyhow::Result<()> {
    let Ok(path) = StorePath::parse_stored(store_path) else {
        return Ok(());
    };
    if let Some(evaluation) = worker.fork_evaluation_id {
        insert_missing_evaluation_paths(
            &db.worker_db,
            worker.project,
            evaluation,
            &[path.hash().to_owned()],
        )
        .await?;
    }

    for event in signed_events(&db.store_path_mapping, signed, &path, worker.dispatched_job) {
        db.events.publish(event);
    }

    Ok(())
}

pub(super) fn commit_existing_paths(
    handles: &SessionHandles,
    worker_id: &str,
    project: ProjectId,
    rows: Vec<MCachedPath>,
) {
    if handles.db.config.trust.isolate_projects || rows.is_empty() {
        return;
    }
    let (spawned, worker_id) = (handles.clone(), worker_id.to_owned());
    handles.db.shutdown.spawn(async move {
        if let Err(error) =
            commit_unclaimed_rows_for_project(&spawned, &worker_id, project, rows).await
        {
            warn!(%project, worker = %worker_id, error = format!("{error:#}"), "commit of already stored paths for project failed");
        }
    });
}

async fn commit_unclaimed_rows_for_project(
    handles: &SessionHandles,
    worker_id: &str,
    project: ProjectId,
    rows: Vec<MCachedPath>,
) -> anyhow::Result<()> {
    let db = &handles.db;
    let ids: Vec<CachedPathId> = rows.iter().map(|row| row.id).collect();
    let unclaimed: HashSet<CachedPathId> =
        verified_ids_without_trusted_producer(&db.worker_db, project, &ids)
            .await?
            .into_iter()
            .collect();
    if unclaimed.is_empty() {
        return Ok(());
    }
    let credentials =
        find_worker_credentials_for_project_job(&db.worker_db, worker_id, project).await?;
    if credentials.worker_registrations.is_empty() && credentials.team_worker.is_none() {
        return Ok(());
    }
    let commits = rows
        .into_iter()
        .filter(|row| unclaimed.contains(&row.id))
        .map(|row| {
            let path = row.as_store_path();
            let commit = handles.graph.commit_nar(NarCommit {
                store_path: path.full(),
                content: NarCommitContent::ExistingServerVerifiedCachedPathId(row.id),
                references: row
                    .references
                    .as_deref()
                    .unwrap_or_default()
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect(),
                deriver: row.deriver.clone(),
                ca: row.ca.clone(),
                producer: StoredContentProducer::Worker {
                    project,
                    credentials: credentials.clone(),
                    dispatched_job: None,
                },
            });
            async move { (path, commit.await) }
        });
    for (path, committed) in futures::future::join_all(commits).await {
        match committed {
            Ok(committed) => {
                for event in signed_events(&db.store_path_mapping, &committed.signed, &path, None) {
                    db.events.publish(event);
                }
            }
            Err(error) => {
                warn!(%project, store_path = %path.full(), error = format!("{error:#}"), "commit of already stored path for project failed");
            }
        }
    }
    Ok(())
}

fn signed_events(
    mapping: &Arc<dyn StorePathMapping>,
    caches: &[CacheId],
    path: &StorePath,
    dispatched_job: Option<DispatchedJobId>,
) -> Vec<NarSigned> {
    caches
        .iter()
        .map(|&cache| NarSigned {
            cache,
            hash: StorePathMapper::for_cache(Arc::clone(mapping), cache)
                .outbound(path)
                .hash()
                .to_string(),
            dispatched_job,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};

    #[test]
    fn a_signed_nar_is_announced_with_its_original_hash() {
        let mapping: Arc<dyn StorePathMapping> = Arc::new(RotatedHashMapping);
        let path = StorePath::parse_stored(&format!("/nix/store/{EXAMPLE_STORED_HASH}-hello"))
            .expect("a stored path");
        let caches = vec![CacheId::now_v7(), CacheId::now_v7()];
        let job = DispatchedJobId::now_v7();

        let events = signed_events(&mapping, &caches, &path, Some(job));

        assert_eq!(events.len(), 2);
        for (event, cache) in events.iter().zip(&caches) {
            assert_eq!(event.cache, *cache);
            assert_eq!(event.hash, EXAMPLE_ORIGINAL_HASH);
            assert_eq!(event.dispatched_job, Some(job));
        }
    }
}
