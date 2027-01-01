/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::num::NonZeroUsize;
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
const MAX_PARALLEL_DERIVATION_READERS: usize = 4;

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
            let paths = collect_outside_store_paths(
                &scanned_folder,
                &mut rooted_drvs,
                collect_input_store_paths,
            );
            (rooted_drvs, paths)
        });
        let (rooted_drvs, paths) = match collected.await {
            Ok(collected) => collected,
            Err(error) => {
                warn!(
                    folder = %folder.display(),
                    %error,
                    "The worker failed to read the derivation files of this folder. The worker can create the GC roots after the next evaluator for this folder has exited."
                );
                return;
            }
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
    collect_input_paths: impl Fn(&Path) -> Result<Vec<String>> + Sync,
) -> HashSet<String> {
    let new_drvs: Vec<OsString> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name())
        .filter(|name| Path::new(name).extension().is_some_and(|ext| ext == "drv"))
        .filter(|name| !rooted_drvs.contains(name))
        .collect();

    let readers = std::thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .min(MAX_PARALLEL_DERIVATION_READERS);
    let drvs_per_reader = new_drvs.len().div_ceil(readers).max(1);
    let mut inputs = HashSet::new();
    std::thread::scope(|scope| {
        let readers: Vec<_> = new_drvs
            .chunks(drvs_per_reader)
            .map(|drvs| {
                scope.spawn(|| collect_derivation_inputs(folder, drvs, &collect_input_paths))
            })
            .collect();
        for reader in readers {
            let (read_drvs, paths) = reader
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            rooted_drvs.extend(read_drvs);
            inputs.extend(paths);
        }
    });
    inputs.retain(|path| !folder.join(strip_store_prefix(path)).exists());
    inputs
}

fn collect_derivation_inputs(
    folder: &Path,
    drvs: &[OsString],
    collect_input_paths: &impl Fn(&Path) -> Result<Vec<String>>,
) -> (Vec<OsString>, HashSet<String>) {
    let mut read_drvs = Vec::with_capacity(drvs.len());
    let mut inputs = HashSet::new();
    for name in drvs {
        let file = folder.join(name);
        match collect_input_paths(&file) {
            Ok(references) => {
                inputs.extend(references);
                read_drvs.push(name.clone());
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
    (read_drvs, inputs)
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
    use rand::{RngExt as _, SeedableRng as _};
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    const GC_ROOT_DELETE_TIMEOUT: Duration = Duration::from_secs(60);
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
            .filter_map(|entry| std::fs::read_link(entry.unwrap().path()).ok())
            .collect();
        paths.sort_unstable();
        paths
    }

    async fn wait_until_dir_empty(dir: &Path) {
        tokio::time::timeout(GC_ROOT_DELETE_TIMEOUT, async {
            while std::fs::read_dir(dir).unwrap().next().is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Garbage collector roots disappear after the folder.");
    }

    fn reference_check_roots(
        folder: &Path,
        rooted_drvs: &mut HashSet<OsString>,
    ) -> HashSet<String> {
        let mut outside = HashSet::new();
        for entry in std::fs::read_dir(folder).unwrap() {
            let name = entry.unwrap().file_name();
            if Path::new(&name).extension().is_none_or(|ext| ext != "drv")
                || rooted_drvs.contains(&name)
            {
                continue;
            }
            if let Ok(references) = collect_input_store_paths(&folder.join(&name)) {
                outside.extend(
                    references
                        .into_iter()
                        .filter(|path| !folder.join(strip_store_prefix(path)).exists()),
                );
                rooted_drvs.insert(name);
            }
        }
        outside
    }

    #[test]
    fn parallel_roots_match_sequential() {
        for (seed, drvs_per_round) in [0, 1, 3, 40, 300].into_iter().enumerate() {
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed as u64);
            let folder = tempfile::tempdir().unwrap();
            let (mut rooted, mut expected_rooted) = (HashSet::new(), HashSet::new());
            let mut known = vec![DRV_IN_STORE.to_owned()];
            for round in 0..3 {
                for number in 0..drvs_per_round {
                    let mut pick = |kind: &str| match rng.random_range(0..4) {
                        0 => format!(
                            "/nix/store/n45zkr96a2m7w5y042sns6vj2wzbblif-{}-{kind}",
                            rng.random_range(0..50)
                        ),
                        _ => known[rng.random_range(0..known.len())].clone(),
                    };
                    let drvs = BTreeSet::from([pick("a.drv"), pick("b.drv"), pick("c.drv")]);
                    let sources = BTreeSet::from([pick("source"), SOURCE.to_owned()]);
                    let path = write_drv_file(
                        folder.path(),
                        &format!("drv-{round}-{number}"),
                        &drvs.iter().map(String::as_str).collect::<Vec<_>>(),
                        &sources.iter().map(String::as_str).collect::<Vec<_>>(),
                    );
                    let file = folder.path().join(strip_store_prefix(&path));
                    match rng.random_range(0..12) {
                        0 => std::fs::remove_file(file).unwrap(),
                        1 => std::fs::write(file, "Derive(").unwrap(),
                        2 => {
                            std::fs::remove_file(&file).unwrap();
                            std::os::unix::fs::symlink("missing-target", file).unwrap();
                        }
                        3 => std::fs::write(file.with_extension("txt"), "").unwrap(),
                        _ => {}
                    }
                    known.push(path);
                }

                assert_eq!(
                    collect_outside_store_paths(
                        folder.path(),
                        &mut rooted,
                        collect_input_store_paths
                    ),
                    reference_check_roots(folder.path(), &mut expected_rooted)
                );
                assert_eq!(rooted, expected_rooted);
            }
        }
    }

    #[test]
    fn test_drv_read_once_and_threads_capped() {
        let folder = tempfile::tempdir().unwrap();
        for number in 0..64 {
            std::fs::write(folder.path().join(format!("{number}.drv")), "").unwrap();
        }
        let reads = std::sync::Mutex::new(Vec::new());

        collect_outside_store_paths(folder.path(), &mut HashSet::new(), |file| {
            let read = (file.to_owned(), std::thread::current().id());
            reads.lock().unwrap().push(read);
            Ok(vec![SOURCE.to_owned()])
        });

        let (files, threads): (Vec<_>, HashSet<_>) =
            reads.into_inner().unwrap().into_iter().unzip();
        assert_eq!(files.len(), 64);
        assert_eq!(files.into_iter().collect::<HashSet<_>>().len(), 64);
        let cpus = std::thread::available_parallelism().unwrap().get();
        assert_eq!(threads.len(), cpus.min(MAX_PARALLEL_DERIVATION_READERS));
    }

    #[test]
    #[should_panic(expected = "reader failed")]
    fn drv_reader_thread_panic_propagates() {
        let folder = tempfile::tempdir().unwrap();
        for number in 0..64 {
            std::fs::write(folder.path().join(format!("{number}.drv")), "").unwrap();
        }

        collect_outside_store_paths(folder.path(), &mut HashSet::new(), |file| {
            assert!(!file.ends_with("7.drv"), "reader failed");
            Ok(Vec::new())
        });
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
        wait_until_dir_empty(gcroots_dir.path()).await;
    }
}
