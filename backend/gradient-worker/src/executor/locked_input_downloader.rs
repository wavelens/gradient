/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result, ensure};
use gradient_sources::flake_lock::narhash::FlatTarball;
use gradient_util::http::{HttpClientForUserSuppliedUrls, HttpProtocolSelection};
use gradient_wire::traits::{InputProgressSink, WorkerStore};
use tokio::sync::Semaphore;

use super::input_fetch::MAX_INPUT_DOWNLOAD_TIME;
use super::source::add_flat_tarball_to_store;

const MAX_CONCURRENT_INPUT_ARCHIVE_DOWNLOADS: usize = 8;

pub(super) struct LockedInputDownloader<'a> {
    store: &'a dyn WorkerStore,
    http_client: HttpClientForUserSuppliedUrls,
    running: Semaphore,
}

impl<'a> LockedInputDownloader<'a> {
    pub(super) fn new(
        store: &'a dyn WorkerStore,
        http_client: &HttpClientForUserSuppliedUrls,
    ) -> Self {
        Self {
            store,
            http_client: http_client.clone(),
            running: Semaphore::new(MAX_CONCURRENT_INPUT_ARCHIVE_DOWNLOADS),
        }
    }

    pub(super) async fn download_and_add_to_store(
        &self,
        url: &str,
        expected_store_path: &str,
        progress: &dyn InputProgressSink,
    ) -> Result<()> {
        let _permit = self.running.acquire().await?;
        let tarball = tokio::time::timeout(MAX_INPUT_DOWNLOAD_TIME, async {
            let response = self
                .http_client
                .download_get_request_builder(url, HttpProtocolSelection::Negotiated, None)?
                .send()
                .await?
                .error_for_status()?;
            FlatTarball::from_compressed_response(response, progress).await
        })
        .await
        .context("the download of the archive took too long")??;
        let store_path = add_flat_tarball_to_store(self.store, tarball).await?;
        ensure!(
            store_path == expected_store_path,
            "the archive has the store path {store_path}"
        );
        Ok(())
    }
}
