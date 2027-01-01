/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use gradient_wire::messages::{BuildSpec, ClientMessage};
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;

use crate::nix::gcroots::GcRootKeeper;
use crate::nix::store::LocalNixStore;
use crate::proto::early_input_download::{EarlyDownloadDiskSpace, EarlyInputDownload};
use crate::proto::job::JobUpdater;
use crate::proto::prefetch::prefetch_pending_inputs;

/// The worker can download the inputs of builds that wait for other builds, one by one in order.
/// Inputs stay protected from garbage collection until a stop from the server or an end to the
/// connection.
pub(super) struct EarlyInputDownloadWorker {
    downloads: HashMap<String, AbortOnDropHandle<()>>,
    download_turn: Arc<tokio::sync::Mutex<()>>,
    disk_space: Arc<EarlyDownloadDiskSpace>,
}

impl EarlyInputDownloadWorker {
    pub(super) fn new(dirs: [PathBuf; 2]) -> Self {
        Self {
            downloads: HashMap::new(),
            download_turn: Arc::default(),
            disk_space: Arc::new(EarlyDownloadDiskSpace::new(dirs)),
        }
    }

    pub(super) fn start(
        &mut self,
        updater: JobUpdater,
        store: Arc<LocalNixStore>,
        gc_roots: GcRootKeeper,
        build: BuildSpec,
        pending_input_paths: Vec<String>,
    ) {
        let download_id = updater.job_id.clone();
        let download_turn = Arc::clone(&self.download_turn);
        let early_download = Arc::new(EarlyInputDownload::new(
            Arc::clone(&self.disk_space),
            gc_roots,
        ));
        let updater = updater.with_early_input_download(Arc::clone(&early_download));
        #[expect(
            clippy::disallowed_methods,
            reason = "aborted together with its handle"
        )]
        let download = tokio::spawn(async move {
            let turn = download_turn.lock().await;
            let downloaded = download_and_report_inputs(
                &updater,
                &store,
                &early_download,
                &build,
                &pending_input_paths,
            )
            .await;
            early_download.drop_unimported_reservations();
            drop(turn);
            if let Err(e) = downloaded {
                debug!(build_id = %build.build_id, error = format!("{e:#}"), "early input download failed; the build downloads the other inputs itself");
            }
            std::future::pending::<()>().await;
        });
        self.downloads
            .insert(download_id, AbortOnDropHandle::new(download));
    }

    pub(super) fn stop(&mut self, download_id: &str) -> bool {
        self.downloads.remove(download_id).is_some()
    }

    pub(super) fn stop_all(&mut self) -> Vec<String> {
        self.downloads.drain().map(|(id, _)| id).collect()
    }
}

async fn download_and_report_inputs(
    updater: &JobUpdater,
    store: &LocalNixStore,
    early_download: &EarlyInputDownload,
    build: &BuildSpec,
    pending_input_paths: &[String],
) -> Result<()> {
    prefetch_pending_inputs(store, build, updater, early_download, pending_input_paths).await?;
    let download_id = updater.job_id.clone();
    updater
        .writer
        .send_now(ClientMessage::EarlyInputsDownloaded { download_id })
        .await
        .context("report the early input download")
}
