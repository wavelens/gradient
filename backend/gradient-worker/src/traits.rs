/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub use gradient_wire::traits::{DrvReader, JobReporter};

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use gradient_derivation::parse_drv;
use gradient_eval::pool::PendingDerivationFolder;
use gradient_util::store_path::nix_store_path;
use gradient_util::sync::Mutex;
use gradient_wire::types::BuildFailureKind;

use crate::executor::failure::{BuildError, classify_job_failure};
use crate::nix::gcroots::{GcRootHandle, GcRootKeeper};
use crate::nix::store::LocalNixStore;
use crate::nix::worker_gc_roots::WorkerGcRoots;

#[derive(Debug)]
pub struct FsDrvReader {
    memory_search_folders: Mutex<Vec<Arc<PendingDerivationFolder>>>,
    store: Arc<LocalNixStore>,
    stored_drv_paths: tokio::sync::Mutex<HashSet<String>>,
    gcroots: GcRootKeeper,
    gc_root_handles: Mutex<Vec<GcRootHandle>>,
}

impl FsDrvReader {
    pub fn new(gcroots: GcRootKeeper, store: Arc<LocalNixStore>) -> Self {
        Self {
            memory_search_folders: Mutex::default(),
            store,
            stored_drv_paths: tokio::sync::Mutex::default(),
            gcroots,
            gc_root_handles: Mutex::default(),
        }
    }

    pub(crate) fn add_search_folder(&self, folder: &Arc<PendingDerivationFolder>) {
        let mut folders = self.memory_search_folders.lock();
        if folders.iter().any(|known| Arc::ptr_eq(known, folder)) {
            return;
        }
        folder.set_gc_roots_source(Arc::new(WorkerGcRoots::new(self.gcroots.clone())));
        folders.push(Arc::clone(folder));
    }

    pub(crate) fn exclude_folders_if_retryable(&self, error: &anyhow::Error) {
        if classify_job_failure(error).is_some_and(|(kind, _)| kind == BuildFailureKind::Transient)
        {
            for folder in self.memory_search_folders.lock().iter() {
                folder.close_to_new_evaluations();
            }
        }
    }

    fn find_drv_in_search_folders(&self, store_path: &str) -> Option<PathBuf> {
        let file_name = Path::new(store_path).file_name()?;
        self.memory_search_folders
            .lock()
            .iter()
            .map(|folder| folder.path().join(file_name))
            .find(|file| file.exists())
    }

    async fn create_gc_root(&self, store_path: &str) {
        let handle = self.gcroots.add(&nix_store_path(store_path)).await;
        self.gc_root_handles.lock().push(handle);
    }

    async fn write_drv_and_inputs(&self, store_path: &str) -> Result<()> {
        let mut stored = self.stored_drv_paths.lock().await;
        let mut pending: Vec<(String, Option<Vec<u8>>)> = vec![(nix_store_path(store_path), None)];
        while let Some((drv_path, drv_bytes)) = pending.pop() {
            if let Some(drv_bytes) = drv_bytes {
                self.store.write_derivation(&drv_path, &drv_bytes).await?;
                stored.insert(drv_path);
            } else if !stored.contains(&drv_path) {
                let Some(file) = self.find_drv_in_search_folders(&drv_path) else {
                    stored.insert(drv_path);
                    continue;
                };
                let drv_bytes = tokio::fs::read(&file).await?;
                let inputs = parse_drv(&drv_bytes)?.input_derivations;
                pending.push((drv_path, Some(drv_bytes)));
                pending.extend(inputs.into_iter().map(|input| (input.path, None)));
            }
        }
        Ok(())
    }
}

#[async_trait]
impl DrvReader for FsDrvReader {
    async fn read_drv(&self, store_path: &str) -> Result<Vec<u8>> {
        let file = self
            .find_drv_in_search_folders(store_path)
            .unwrap_or_else(|| nix_store_path(store_path).into());
        tokio::fs::read(file).await.map_err(|error| {
            if error.kind() != ErrorKind::NotFound {
                return error.into();
            }
            let drv = nix_store_path(store_path);
            BuildError::transient(anyhow::Error::from(error).context(format!(
                "The derivation file {drv} does not exist, neither in memory nor in the Nix store"
            )))
            .into()
        })
    }

    async fn keep_derivation_file(&self, store_path: &str) {
        if self.find_drv_in_search_folders(store_path).is_none() {
            self.create_gc_root(store_path).await;
        }
    }

    async fn store_drv_and_deps(&self, store_path: &str) -> Result<()> {
        self.write_drv_and_inputs(store_path)
            .await
            .with_context(|| {
                format!("cannot write the derivation {store_path} and its inputs to the Nix store")
            })
            .map_err(BuildError::transient)?;
        self.create_gc_root(store_path).await;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::executor::failure::wire_failure;
    use crate::nix::store::tests::store_recording_imports;
    use crate::nix::worker_gc_roots::tests::{
        SOURCE, make_locked_derivation_folder, sorted_gc_root_symlink_targets, write_drv_file,
    };

    pub(crate) fn reader_without_nix_daemon(gcroots_dir: &str) -> FsDrvReader {
        let store =
            Arc::new(LocalNixStore::connect_at("/var/empty/gradient-nonexistent.sock", 1).unwrap());
        FsDrvReader::new(GcRootKeeper::new(gcroots_dir, Arc::clone(&store)), store)
    }

    #[tokio::test]
    async fn a_drv_comes_from_the_folder_before_the_store() {
        let store_dir = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let in_both = store_dir.path().join("both.drv");
        let in_store = store_dir.path().join("stored.drv");
        std::fs::write(&in_both, "store").unwrap();
        std::fs::write(&in_store, "store").unwrap();
        let folder = Arc::new(make_locked_derivation_folder(parent.path()));
        std::fs::write(folder.path().join("both.drv"), "folder").unwrap();
        let reader = reader_without_nix_daemon("");
        reader.add_search_folder(&folder);

        for (path, expected) in [(&in_both, "folder"), (&in_store, "store")] {
            let read = reader.read_drv(path.to_str().unwrap()).await.unwrap();
            assert_eq!(read, expected.as_bytes());
        }
        let missing = store_dir.path().join("missing.drv");
        assert!(reader.read_drv(missing.to_str().unwrap()).await.is_err());
    }

    #[tokio::test]
    async fn only_a_drv_outside_the_folders_gets_its_own_gc_root() {
        let (_socket, store, _) = store_recording_imports().await;
        let store = Arc::new(store);
        let parent = tempfile::tempdir().unwrap();
        let gcroots_dir = tempfile::tempdir().unwrap();
        let gcroots = GcRootKeeper::new(gcroots_dir.path().to_str().unwrap(), Arc::clone(&store));
        let folder = Arc::new(make_locked_derivation_folder(parent.path()));
        let in_folder = write_drv_file(folder.path(), "target", &[], &[]);
        let in_store = "/nix/store/00000000000000000000000000000003-stored.drv";
        let reader = FsDrvReader::new(gcroots, store);
        reader.add_search_folder(&folder);

        reader.keep_derivation_file(&in_folder).await;
        reader.keep_derivation_file(in_store).await;

        assert_eq!(
            sorted_gc_root_symlink_targets(gcroots_dir.path()),
            [PathBuf::from(in_store)]
        );
    }

    #[tokio::test]
    async fn a_stored_drv_follows_its_inputs_and_each_path_is_written_once() {
        let (_socket, store, imported) = store_recording_imports().await;
        let store = Arc::new(store);
        let parent = tempfile::tempdir().unwrap();
        let gcroots_dir = tempfile::tempdir().unwrap();
        let gcroots = GcRootKeeper::new(gcroots_dir.path().to_str().unwrap(), Arc::clone(&store));
        let folder = Arc::new(make_locked_derivation_folder(parent.path()));
        let in_store = "/nix/store/00000000000000000000000000000003-stored.drv";
        let shared = write_drv_file(folder.path(), "shared", &[in_store], &[SOURCE]);
        let left = write_drv_file(folder.path(), "left", &[&shared], &[]);
        let right = write_drv_file(folder.path(), "right", &[&shared], &[]);
        let top = write_drv_file(folder.path(), "top", &[&left, &right], &[]);
        let other = write_drv_file(folder.path(), "other", &[&left], &[]);
        let reader = FsDrvReader::new(gcroots, store);
        reader.add_search_folder(&folder);

        for drv_path in [&top, &left, &other] {
            reader.store_drv_and_deps(drv_path).await.unwrap();
        }

        let written: Vec<String> = imported
            .lock()
            .iter()
            .map(|info| info.info.store_dir.display(&info.path).to_string())
            .collect();
        let at = |path: &String| written.iter().position(|w| w == path).unwrap();
        assert_eq!(written.len(), 5, "{written:?}");
        assert!(at(&shared) < at(&left) && at(&shared) < at(&right));
        assert!(at(&left) < at(&top) && at(&right) < at(&top));
        assert_eq!(at(&other), 4);
        assert!(sorted_gc_root_symlink_targets(gcroots_dir.path()).contains(&PathBuf::from(&top)));
    }

    #[tokio::test]
    async fn a_failed_write_to_the_store_is_retryable_and_names_the_derivation() {
        let parent = tempfile::tempdir().unwrap();
        let folder = Arc::new(make_locked_derivation_folder(parent.path()));
        let top = write_drv_file(folder.path(), "top", &[], &[]);
        let reader = reader_without_nix_daemon("");
        reader.add_search_folder(&folder);

        let error = reader.store_drv_and_deps(&top).await.unwrap_err();

        assert_eq!(wire_failure(&error).0, BuildFailureKind::Transient);
        assert!(format!("{error:#}").contains(&top), "{error:#}");
    }

    #[tokio::test]
    async fn only_a_retryable_failure_closes_the_folders() {
        let parent = tempfile::tempdir().unwrap();
        let folder = Arc::new(make_locked_derivation_folder(parent.path()));
        let reader = reader_without_nix_daemon("");
        reader.add_search_folder(&folder);

        reader.exclude_folders_if_retryable(&anyhow::anyhow!("the evaluation is wrong"));
        assert!(!folder.needs_replacement());

        let retryable = BuildError::transient(anyhow::anyhow!("an input source is missing"));
        reader.exclude_folders_if_retryable(&retryable.into());
        assert!(folder.needs_replacement());
    }
}
