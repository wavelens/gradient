/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub use gradient_wire::traits::{DrvReader, JobReporter};

use anyhow::Result;
use async_trait::async_trait;
use gradient_util::store_path::nix_store_path;

/// Reads derivation files from the worker's store. The store is scratch without GC roots, so a
/// derivation file needs no pinning.
#[derive(Default)]
pub struct FsDrvReader;

impl FsDrvReader {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl DrvReader for FsDrvReader {
    async fn read_drv(&self, store_path: &str) -> Result<Vec<u8>> {
        let full_path = nix_store_path(store_path);
        let bytes = tokio::fs::read(&full_path).await?;
        Ok(bytes)
    }

    async fn keep_derivation_file(&self, _store_path: &str) {}
}
