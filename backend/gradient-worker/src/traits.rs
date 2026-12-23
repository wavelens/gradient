/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub use gradient_wire::traits::{DrvReader, JobReporter};

use anyhow::Result;
use async_trait::async_trait;
use gradient_util::store_path::nix_store_path;
use gradient_util::sync::Mutex;

use crate::nix::gcroots::{GcRootHandle, GcRootKeeper};

pub struct FsDrvReader {
    gcroots: GcRootKeeper,
    gc_root_handles: Mutex<Vec<GcRootHandle>>,
}

impl FsDrvReader {
    pub fn new(gcroots: GcRootKeeper) -> Self {
        Self {
            gcroots,
            gc_root_handles: Mutex::default(),
        }
    }
}

#[async_trait]
impl DrvReader for FsDrvReader {
    async fn read_drv(&self, store_path: &str) -> Result<Vec<u8>> {
        let full_path = nix_store_path(store_path);
        let bytes = tokio::fs::read(&full_path).await?;
        Ok(bytes)
    }

    async fn keep_derivation_file(&self, store_path: &str) {
        let handle = self.gcroots.add(&nix_store_path(store_path)).await;
        self.gc_root_handles.lock().push(handle);
    }
}
