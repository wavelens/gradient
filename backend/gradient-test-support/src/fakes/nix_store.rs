/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use async_trait::async_trait;
use gradient_wire::traits::{FinishedNarArchive, WorkerStore};
use std::collections::HashSet;
use std::sync::Mutex;

#[derive(Debug, Default)]
pub struct FakeNixStoreProvider {
    present: Mutex<HashSet<String>>,
}

impl FakeNixStoreProvider {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_present_path(self, path: impl Into<String>) -> Self {
        self.present.lock().unwrap().insert(path.into());
        self
    }

    pub fn with_present_paths<I, S>(self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        {
            let mut p = self.present.lock().unwrap();
            for path in paths {
                p.insert(path.into());
            }
        }
        self
    }

    pub fn present_paths(&self) -> HashSet<String> {
        self.present.lock().unwrap().clone()
    }

    pub fn remove_present_path(&self, path: &str) {
        self.present.lock().unwrap().remove(path);
    }
}

#[async_trait]
impl WorkerStore for FakeNixStoreProvider {
    async fn has_path(&self, store_path: &str) -> Result<bool> {
        Ok(self.present.lock().unwrap().contains(store_path))
    }

    async fn add_nar(&self, name: &str, mut nar: FinishedNarArchive) -> Result<String> {
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut nar.file, &mut contents)?;
        let path = super::worker_store::fake_nar_path(name, &contents);
        self.present.lock().unwrap().insert(path.clone());
        Ok(path)
    }

    async fn local_store_valid_path_hashes(&self) -> Result<Vec<String>> {
        Ok(super::worker_store::fake_store_path_hashes(
            &self.present.lock().unwrap(),
        ))
    }
}
