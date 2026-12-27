/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::Path;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::stream::{self, StreamExt as _};
use gradient_derivation::parse_drv;
use gradient_eval::pool::FolderGcRootHolder;
use gradient_util::store_path::strip_store_prefix;
use tokio::sync::Mutex;
use tracing::warn;

use super::gcroots::{GcRootHandle, GcRootKeeper};
use super::store::referenced_store_paths;

const MAX_PARALLEL_GC_ROOTS: usize = 16;

#[derive(Debug)]
pub(crate) struct WorkerGcRoots {
    gcroots: GcRootKeeper,
    state: Mutex<GcRootState>,
}

#[derive(Debug, Default)]
struct GcRootState {
    rooted_drvs: HashSet<OsString>,
    store_path_handles: HashMap<String, Option<GcRootHandle>>,
}

impl WorkerGcRoots {
    pub(crate) fn new(gcroots: GcRootKeeper) -> Self {
        Self {
            gcroots,
            state: Mutex::default(),
        }
    }
}

#[async_trait]
impl FolderGcRootHolder for WorkerGcRoots {
    async fn create_gc_roots_for_new_derivations(&self, folder: &Path) {
        let mut state = self.state.lock().await;
        let mut rooted_drvs = std::mem::take(&mut state.rooted_drvs);
        let scanned_folder = folder.to_owned();
        let collected = tokio::task::spawn_blocking(move || {
            let paths = collect_outside_store_paths(&scanned_folder, &mut rooted_drvs);
            (rooted_drvs, paths)
        });
        let Ok((rooted_drvs, paths)) = collected.await else {
            return;
        };
        state.rooted_drvs = rooted_drvs;
        for path in paths {
            state.store_path_handles.entry(path).or_default();
        }

        let paths_without_root: Vec<String> = state
            .store_path_handles
            .iter()
            .filter(|(_, handle)| handle.is_none())
            .map(|(path, _)| path.clone())
            .collect();
        let mut roots = stream::iter(paths_without_root)
            .map(|path| async move {
                let root = self.gcroots.try_add(&path).await;
                (path, root)
            })
            .buffer_unordered(MAX_PARALLEL_GC_ROOTS);
        let mut errors = Vec::new();
        while let Some((path, root)) = roots.next().await {
            match root {
                Ok(handle) => {
                    state.store_path_handles.insert(path, Some(handle));
                }
                Err(error) => errors.push(error),
            }
        }
        if let Some(error) = errors.first() {
            warn!(
                folder = %folder.display(),
                paths = errors.len(),
                error = %format!("{error:#}"),
                "The worker fails to create GC roots for some store paths. The worker can retry after the next evaluator for this folder has exited."
            );
        }
    }
}

fn collect_outside_store_paths(
    folder: &Path,
    rooted_drvs: &mut HashSet<OsString>,
) -> HashSet<String> {
    let new_drvs: Vec<OsString> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name())
        .filter(|name| Path::new(name).extension().is_some_and(|ext| ext == "drv"))
        .filter(|name| !rooted_drvs.contains(name))
        .collect();

    let mut outside = HashSet::new();
    for name in new_drvs {
        let file = folder.join(&name);
        match collect_input_store_paths(&file) {
            Ok(references) => {
                outside.extend(
                    references
                        .into_iter()
                        .filter(|path| !folder.join(strip_store_prefix(path)).exists()),
                );
                rooted_drvs.insert(name);
            }
            Err(error) => {
                warn!(
                    file = %file.display(),
                    error = %format!("{error:#}"),
                    "Can't read the derivation file for the evaluation. The input sources of that file have no garbage collector roots."
                );
            }
        }
    }
    outside
}

fn collect_input_store_paths(file: &Path) -> Result<Vec<String>> {
    let bytes = std::fs::read(file)?;
    let drv = parse_drv(&bytes).context("parse the derivation")?;
    Ok(referenced_store_paths(&drv))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::nix::store::tests::store_recording_imports;
    use gradient_eval::pool::PendingDerivationFolder;
    use gradient_test_support::content_address_and_store_path::compute_derivation_store_path_and_text_content_address;
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::sync::Arc;

    pub(crate) const SOURCE: &str = "/nix/store/00000000000000000000000000000001-source";
    const OTHER_SOURCE: &str = "/nix/store/00000000000000000000000000000002-other-source";
    const DRV_IN_STORE: &str = "/nix/store/00000000000000000000000000000003-stored.drv";

    pub(crate) fn make_locked_derivation_folder(parent: &Path) -> PendingDerivationFolder {
        PendingDerivationFolder::create_locked(&[parent.to_owned(), parent.to_owned()]).unwrap()
    }

    pub(crate) fn write_drv_file(
        folder: &Path,
        name: &str,
        input_drvs: &[&str],
        input_sources: &[&str],
    ) -> String {
        let mut input_drvs = input_drvs.to_vec();
        input_drvs.sort_unstable();
        let inputs: Vec<String> = input_drvs
            .iter()
            .map(|path| format!(r#"("{path}",["out"])"#))
            .collect();
        let sources: Vec<String> = input_sources
            .iter()
            .map(|path| format!(r#""{path}""#))
            .collect();
        let text = format!(
            r#"Derive([("out","/nix/store/00000000000000000000000000000009-out","","")],[{}],[{}],"x86_64-linux","/bin/sh",[],[("name","{name}")])"#,
            inputs.join(","),
            sources.join(",")
        );
        let references: Vec<String> = input_drvs
            .iter()
            .chain(input_sources)
            .map(|path| (*path).to_owned())
            .collect();
        let store_path = compute_derivation_store_path_and_text_content_address(
            &format!("{name}.drv"),
            text.as_bytes(),
            &references,
        )
        .store_path;
        std::fs::write(folder.join(strip_store_prefix(&store_path)), text).unwrap();
        store_path
    }

    pub(crate) fn sorted_gc_root_symlink_targets(gcroots_dir: &Path) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(gcroots_dir)
            .unwrap()
            .map(|entry| std::fs::read_link(entry.unwrap().path()).unwrap())
            .collect();
        paths.sort_unstable();
        paths
    }

    #[tokio::test]
    async fn failed_root_is_created_on_next_call_for_same_folder() {
        let (_socket, store, _) = store_recording_imports().await;
        let parent = tempfile::tempdir().unwrap();
        let gcroots_dir = parent.path().join("gcroots");
        let gcroots = GcRootKeeper::new(gcroots_dir.to_str().unwrap(), Arc::new(store));
        let folder = make_locked_derivation_folder(parent.path());
        folder.set_gc_roots_source(Arc::new(WorkerGcRoots::new(gcroots)));
        write_drv_file(folder.path(), "target", &[], &[SOURCE]);

        folder.create_gc_roots().await;
        std::fs::create_dir(&gcroots_dir).unwrap();
        folder.create_gc_roots().await;
        folder.create_gc_roots().await;

        assert_eq!(
            sorted_gc_root_symlink_targets(&gcroots_dir),
            [PathBuf::from(SOURCE)]
        );
    }

    #[tokio::test]
    async fn paths_outside_the_folder_keep_one_root_each_until_the_folder_is_gone() {
        let (_socket, store, _) = store_recording_imports().await;
        let parent = tempfile::tempdir().unwrap();
        let gcroots_dir = tempfile::tempdir().unwrap();
        let gcroots = GcRootKeeper::new(gcroots_dir.path().to_str().unwrap(), Arc::new(store));
        let folder = make_locked_derivation_folder(parent.path());
        folder.set_gc_roots_source(Arc::new(WorkerGcRoots::new(gcroots)));

        let input = write_drv_file(folder.path(), "input", &[], &[SOURCE]);
        write_drv_file(folder.path(), "target", &[&input, DRV_IN_STORE], &[SOURCE]);
        std::fs::write(folder.path().join("broken.drv"), "Derive(").unwrap();
        folder.create_gc_roots().await;
        assert_eq!(
            sorted_gc_root_symlink_targets(gcroots_dir.path()),
            [SOURCE, DRV_IN_STORE].map(PathBuf::from)
        );

        write_drv_file(folder.path(), "later", &[&input], &[SOURCE, OTHER_SOURCE]);
        folder.create_gc_roots().await;
        assert_eq!(
            sorted_gc_root_symlink_targets(gcroots_dir.path()),
            BTreeSet::from([SOURCE, OTHER_SOURCE, DRV_IN_STORE].map(PathBuf::from))
                .into_iter()
                .collect::<Vec<_>>()
        );

        drop(folder);
        for _ in 0..500 {
            if sorted_gc_root_symlink_targets(gcroots_dir.path()).is_empty() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the roots outlive the folder");
    }
}
