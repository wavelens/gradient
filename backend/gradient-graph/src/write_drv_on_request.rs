/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use anyhow::Context as _;
use futures::future::join_all;
use gradient_db::DbContext;
use gradient_storage::{
    UploadedStorePathAndContentAddress, compress_nar_and_compute_hashes_and_sizes,
};
use gradient_types::{ProjectId, StorePath, StorePathMapper};
use gradient_util::nar::single_file_nar;
use gradient_util::sync::Mutex;
use tokio::sync::watch;

use crate::read_derivation_from_trusted_nar::{
    StorePathVerifiedDerivationRecord, TrustedDerivationFiles,
};
use crate::{Graph, NarCommit, NarCommitContent, StoredContentProducer};

const FILES_PER_CHUNK: usize = 64;

#[derive(Default)]
pub(crate) struct DrvWritesInProgress(Mutex<HashMap<String, watch::Receiver<bool>>>);

struct DrvWriteGuard<'a> {
    writes: &'a DrvWritesInProgress,
    drv_path: &'a str,
    saved: watch::Sender<bool>,
}

impl DrvWritesInProgress {
    fn reserve_or_wait<'a>(
        &'a self,
        drv_paths: &[&'a str],
    ) -> (
        Vec<DrvWriteGuard<'a>>,
        Vec<(&'a str, watch::Receiver<bool>)>,
    ) {
        let mut writes = self.0.lock();
        let (mut reserved, mut written_by_others) = (Vec::new(), Vec::new());
        for &drv_path in drv_paths {
            match writes.entry(drv_path.to_owned()) {
                Entry::Occupied(write) => {
                    written_by_others.push((drv_path, write.get().clone()));
                }
                Entry::Vacant(free) => {
                    let (saved, receiver) = watch::channel(false);
                    free.insert(receiver);
                    reserved.push(DrvWriteGuard {
                        writes: self,
                        drv_path,
                        saved,
                    });
                }
            }
        }
        (reserved, written_by_others)
    }
}

impl Drop for DrvWriteGuard<'_> {
    fn drop(&mut self) {
        self.writes.0.lock().remove(self.drv_path);
    }
}

pub async fn write_drv_on_request(
    graph: &Graph,
    ctx: &DbContext,
    mapper: &StorePathMapper,
    project: ProjectId,
    drv_paths: &[String],
) -> anyhow::Result<()> {
    let mut unsaved: Vec<&str> = drv_paths.iter().map(String::as_str).collect();
    while !unsaved.is_empty() {
        let mut written_by_others = Vec::new();
        for chunk in unsaved.chunks(FILES_PER_CHUNK) {
            let (mut reserved, others) = graph.drv_writes_in_progress.reserve_or_wait(chunk);
            written_by_others.extend(others);
            let reserved_paths: Vec<String> = reserved
                .iter()
                .map(|write| write.drv_path.to_owned())
                .collect();
            let files = TrustedDerivationFiles::lookup_trusted_copies(
                &ctx.worker_db,
                &ctx.storage.nar_storage,
                mapper,
                project,
                &reserved_paths,
            )
            .await?;
            reserved.retain(|write| files.is_derivation_readable(write.drv_path));
            write_reserved_drvs(graph, ctx, mapper, &files, reserved).await?;
        }
        unsaved.clear();
        for (drv_path, mut saved) in written_by_others {
            if saved.wait_for(|saved| *saved).await.is_err() {
                unsaved.push(drv_path);
            }
        }
    }
    Ok(())
}

async fn write_reserved_drvs(
    graph: &Graph,
    ctx: &DbContext,
    mapper: &StorePathMapper,
    files: &TrustedDerivationFiles<'_, gradient_db::WorkerDb>,
    reserved: Vec<DrvWriteGuard<'_>>,
) -> anyhow::Result<()> {
    let warn = |drv_path: &str, error: &anyhow::Error| {
        tracing::warn!(
            "The server can't store derivation file {drv_path} as a cache object. Workers get no response for this path. {error:#}"
        );
    };
    let mut objects = Vec::with_capacity(reserved.len());
    let mut commits = Vec::with_capacity(reserved.len());
    for write in reserved {
        match prepare_drv_write(files, mapper, write.drv_path).await {
            Ok(Some(((key, nar), commit))) => {
                objects.push((key, nar.into()));
                commits.push((write, commit));
            }
            Ok(None) => {}
            Err(error) => warn(write.drv_path, &error),
        }
    }
    ctx.storage
        .nar_storage
        .write_batch_and_sync(objects)
        .await?;
    join_all(commits.into_iter().map(|(write, commit)| async move {
        match graph.commit_nar(commit).await {
            Ok(_) => {
                write.saved.send_replace(true);
            }
            Err(error) => warn(write.drv_path, &error),
        }
    }))
    .await;
    Ok(())
}

async fn prepare_drv_write(
    files: &TrustedDerivationFiles<'_, gradient_db::WorkerDb>,
    mapper: &StorePathMapper,
    drv_path: &str,
) -> anyhow::Result<Option<((String, Vec<u8>), NarCommit)>> {
    let Some(record) = files.read_verified_derivation(drv_path).await? else {
        return Ok(None);
    };
    let mapper = mapper.clone();
    let stored = StorePath::parse_stored(drv_path)?;
    tokio::task::spawn_blocking(move || build_nar_and_commit(&record, &mapper, &stored))
        .await
        .context("A background task failed before it returned a result. The failure happened during compression of a derivation file that a worker requested.")?
        .map(Some)
}

fn build_nar_and_commit(
    record: &StorePathVerifiedDerivationRecord,
    mapper: &StorePathMapper,
    stored: &StorePath,
) -> anyhow::Result<((String, Vec<u8>), NarCommit)> {
    let derivation = record.to_discovered_derivation();
    let references = derivation
        .dependencies
        .iter()
        .chain(&derivation.input_sources)
        .map(|path| StorePath::parse_stored(path))
        .collect::<Result<Vec<_>, _>>()?;
    let client_references: Vec<String> = references
        .iter()
        .map(|path| mapper.outbound(path).base())
        .collect();
    let content_address = record.text_content_address();
    let ca = content_address.to_string();
    let (compressed, hashes) = compress_nar_and_compute_hashes_and_sizes(
        &single_file_nar(record.verified_derivation_file_bytes(), false),
        &client_references,
        UploadedStorePathAndContentAddress {
            store_path: record.original_client_derivation_store_path(),
            content_address: Some(content_address),
        },
    )?;
    let key =
        hashes.object_storage_key_for_store_path_hash_and_compressed_file_sha256(stored.hash());
    Ok((
        (key, compressed),
        NarCommit {
            store_path: stored.full(),
            content: NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(hashes),
            references: references.iter().map(StorePath::base).collect(),
            deriver: None,
            ca: Some(ca),
            producer: StoredContentProducer::DerivationFile,
        },
    ))
}
