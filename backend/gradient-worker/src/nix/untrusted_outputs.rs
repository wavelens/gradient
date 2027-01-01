/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gradient_util::store_path::{nix_store_path, strip_store_prefix};
use gradient_util::sync::Mutex;
use tokio::fs;
use tokio::sync::Notify;
use tokio::time::{Instant, timeout_at};
use tracing::warn;

use crate::executor::failure::ReturnJobError;

const MAX_STORE_PATH_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 30 });

/// Outputs of builds that ran before the server committed the inputs. Other parts of the worker treat these store paths as nonexistent. The worker can keep one file per path on disk so a crash won't lose the set. Each file can store the NAR hashes of the uncommitted inputs. Files that are empty or corrupt give an unknown hash and the worker can never use those outputs.
#[derive(Clone, Default)]
pub(crate) struct UntrustedOutputs {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    dir: Option<PathBuf>,
    outputs: Mutex<HashMap<String, OutputState>>,
    paths_freed: Notify,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StorePathUse {
    Unused,
    EarlyBuild,
    Deletion,
}

struct OutputState {
    used_by: StorePathUse,
    uncommitted_input_hashes: Option<BTreeMap<String, String>>,
}

impl UntrustedOutputs {
    pub(crate) fn open(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let outputs = std::fs::read_dir(&dir)?
            .map(|file| {
                let file = file?;
                let state = OutputState {
                    used_by: StorePathUse::Unused,
                    uncommitted_input_hashes: serde_json::from_slice(&std::fs::read(file.path())?)
                        .ok(),
                };
                Ok((file.file_name().to_string_lossy().into_owned(), state))
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            inner: Arc::new(Inner {
                dir: Some(dir),
                outputs: Mutex::new(outputs),
                paths_freed: Notify::new(),
            }),
        })
    }

    pub(crate) fn contains(&self, store_path: &str) -> bool {
        self.inner
            .outputs
            .lock()
            .contains_key(strip_store_prefix(store_path))
    }

    pub(crate) fn is_from_stopped_build(&self, store_path: &str) -> bool {
        self.inner
            .outputs
            .lock()
            .get(strip_store_prefix(store_path))
            .is_some_and(|output| output.used_by != StorePathUse::EarlyBuild)
    }

    pub(crate) fn uncommitted_input_hashes(
        &self,
        store_path: &str,
    ) -> Result<BTreeMap<String, String>> {
        find_uncommitted_input_hashes(&self.inner.outputs.lock(), store_path)
    }

    pub(crate) fn remove_committed_input(&self, store_path: &str, nar_hash: &str) {
        let store_path = nix_store_path(store_path);
        for output in self.inner.outputs.lock().values_mut() {
            if let Some(hashes) = &mut output.uncommitted_input_hashes
                && hashes.get(&store_path).is_some_and(|hash| hash == nar_hash)
            {
                hashes.remove(&store_path);
            }
        }
    }

    pub(crate) fn unused_store_paths(&self) -> Vec<String> {
        self.inner
            .outputs
            .lock()
            .iter()
            .filter(|(_, output)| output.used_by == StorePathUse::Unused)
            .map(|(name, _)| nix_store_path(name))
            .collect()
    }

    pub(crate) fn filter_store_paths_used_by_early_build(
        &self,
        store_paths: &[String],
    ) -> Result<Vec<String>, ReturnJobError> {
        find_unused_early_build_outputs(&self.inner.outputs.lock(), store_paths)
    }

    pub(crate) async fn wait_for_unused_early_build_store_paths(
        &self,
        store_paths: &[String],
    ) -> Result<Vec<String>, ReturnJobError> {
        let deadline = Instant::now() + MAX_STORE_PATH_WAIT;
        loop {
            let mut freed = pin!(self.inner.paths_freed.notified());
            freed.as_mut().enable();
            let unused = self.filter_store_paths_used_by_early_build(store_paths);
            if unused.is_ok() || timeout_at(deadline, freed).await.is_err() {
                return unused;
            }
        }
    }

    pub(crate) async fn claim(&self, store_paths: &[String]) -> Result<EarlyBuildOutputClaim> {
        let dir = self
            .inner
            .dir
            .as_ref()
            .context("no directory for the outputs of early builds")?;
        let (claim, replaces_marker) = {
            let mut known = self.inner.outputs.lock();
            find_unused_early_build_outputs(&known, store_paths)?;
            let names: Vec<String> = store_paths
                .iter()
                .map(|path| strip_store_prefix(path).to_owned())
                .collect();
            let mut replaces_marker = false;
            for name in &names {
                let claimed = OutputState {
                    used_by: StorePathUse::EarlyBuild,
                    uncommitted_input_hashes: None,
                };
                replaces_marker |= known.insert(name.clone(), claimed).is_some();
            }
            let claim = EarlyBuildOutputClaim {
                outputs: self.clone(),
                names,
            };
            (claim, replaces_marker)
        };
        for name in &claim.names {
            let marker = fs::File::create(dir.join(name)).await?;
            if replaces_marker {
                marker.sync_all().await?;
            }
        }
        fs::File::open(dir).await?.sync_all().await?;
        Ok(claim)
    }

    pub(crate) fn claim_for_deletion(
        &self,
        store_paths: &HashSet<String>,
    ) -> Result<EarlyBuildOutputClaim> {
        let mut known = self.inner.outputs.lock();
        let mut names = Vec::new();
        for path in store_paths {
            let name = strip_store_prefix(path);
            ensure!(
                known
                    .get(name)
                    .is_some_and(|output| output.used_by == StorePathUse::Unused),
                "The store path {path} is no longer an unused output of an early build. The worker did not delete it."
            );
            names.push(name.to_owned());
        }
        for name in &names {
            if let Some(output) = known.get_mut(name) {
                output.used_by = StorePathUse::Deletion;
            }
        }
        Ok(EarlyBuildOutputClaim {
            outputs: self.clone(),
            names,
        })
    }

    pub(crate) fn remove_store_paths(&self, store_paths: &[String]) {
        let mut known = self.inner.outputs.lock();
        for path in store_paths {
            let name = strip_store_prefix(path);
            if known
                .get(name)
                .is_some_and(|output| output.used_by == StorePathUse::Unused)
            {
                known.remove(name);
                self.inner.remove_output_marker(name);
            }
        }
    }
}

fn find_uncommitted_input_hashes(
    known: &HashMap<String, OutputState>,
    store_path: &str,
) -> Result<BTreeMap<String, String>> {
    match known.get(strip_store_prefix(store_path)) {
        None => Ok(BTreeMap::new()),
        Some(output) => output.uncommitted_input_hashes.clone().with_context(|| {
            format!("an early build on this worker did not record the content of the inputs of {store_path}")
        }),
    }
}

fn find_unused_early_build_outputs(
    known: &HashMap<String, OutputState>,
    store_paths: &[String],
) -> Result<Vec<String>, ReturnJobError> {
    let mut found = Vec::new();
    for path in store_paths {
        match known
            .get(strip_store_prefix(path))
            .map(|output| output.used_by)
        {
            None => {}
            Some(StorePathUse::Unused) => found.push(path.clone()),
            Some(StorePathUse::EarlyBuild | StorePathUse::Deletion) => {
                return Err(ReturnJobError::StorePathStillHeld(path.clone()));
            }
        }
    }
    Ok(found)
}

impl Inner {
    fn remove_output_marker(&self, name: &str) {
        let Some(dir) = &self.dir else {
            return;
        };
        if let Err(error) = std::fs::remove_file(dir.join(name))
            && error.kind() != ErrorKind::NotFound
        {
            warn!(path = %name, %error, "The worker can't delete the marker file of an early build output. The inputs for that output get a re-check on the next start before the worker can use the output.");
        }
    }
}

pub(crate) struct EarlyBuildOutputClaim {
    outputs: UntrustedOutputs,
    names: Vec<String>,
}

impl EarlyBuildOutputClaim {
    pub(crate) async fn save_input_nar_hashes(
        &self,
        direct_inputs: BTreeMap<String, String>,
    ) -> Result<()> {
        let inner = &self.outputs.inner;
        let hashes = {
            let mut known = inner.outputs.lock();
            let mut hashes = BTreeMap::new();
            for store_path in direct_inputs.keys() {
                hashes.extend(find_uncommitted_input_hashes(&known, store_path)?);
            }
            hashes.extend(direct_inputs);
            for name in &self.names {
                if let Some(output) = known.get_mut(name) {
                    output.uncommitted_input_hashes = Some(hashes.clone());
                }
            }
            hashes
        };
        let content = serde_json::to_vec(&hashes)?;
        if let Some(dir) = &inner.dir {
            for name in &self.names {
                fs::write(dir.join(name), &content).await?;
            }
        }
        Ok(())
    }

    pub(crate) fn commit_inputs(mut self) {
        let names = std::mem::take(&mut self.names);
        let inner = &self.outputs.inner;
        let mut known = inner.outputs.lock();
        for name in &names {
            known.remove(name);
            inner.remove_output_marker(name);
        }
    }
}

impl Drop for EarlyBuildOutputClaim {
    fn drop(&mut self) {
        let mut known = self.outputs.inner.outputs.lock();
        for name in &self.names {
            if let Some(output) = known.get_mut(name) {
                output.used_by = StorePathUse::Unused;
            }
        }
        self.outputs.inner.paths_freed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUT: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-target";

    fn paths() -> Vec<String> {
        vec![OUTPUT.to_owned()]
    }

    #[tokio::test]
    async fn outputs_of_an_early_build_stay_untrusted_after_a_restart_until_removed() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = UntrustedOutputs::open(dir.path().join("outputs")).unwrap();
        drop(outputs.claim(&paths()).await.unwrap());

        let restarted = UntrustedOutputs::open(dir.path().join("outputs")).unwrap();
        assert!(restarted.contains(OUTPUT));
        assert_eq!(restarted.unused_store_paths(), paths());

        restarted.remove_store_paths(&paths());
        assert!(!restarted.contains(OUTPUT));
        let restarted = UntrustedOutputs::open(dir.path().join("outputs")).unwrap();
        assert!(!restarted.contains(OUTPUT));
    }

    #[tokio::test]
    async fn outputs_count_as_normal_store_paths_after_the_commit_of_the_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = UntrustedOutputs::open(dir.path().to_owned()).unwrap();
        let claim = outputs.claim(&paths()).await.unwrap();
        assert!(outputs.contains(OUTPUT));

        claim.commit_inputs();

        assert!(!outputs.contains(OUTPUT));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn outputs_of_a_running_early_build_can_be_neither_claimed_nor_removed() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = UntrustedOutputs::open(dir.path().to_owned()).unwrap();
        let running = outputs.claim(&paths()).await.unwrap();

        assert!(outputs.claim(&paths()).await.is_err());
        assert!(
            outputs
                .filter_store_paths_used_by_early_build(&paths())
                .is_err()
        );
        assert_eq!(outputs.unused_store_paths(), Vec::<String>::new());
        outputs.remove_store_paths(&paths());
        assert!(outputs.contains(OUTPUT));

        drop(running);
        assert_eq!(
            outputs
                .filter_store_paths_used_by_early_build(&paths())
                .unwrap(),
            paths()
        );
        assert!(outputs.claim(&paths()).await.is_ok());
    }

    #[tokio::test]
    async fn a_wait_for_a_store_path_ends_with_the_build_that_uses_it() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = UntrustedOutputs::open(dir.path().to_owned()).unwrap();
        for (committed, expected) in [(false, paths()), (true, Vec::new())] {
            let early_build = outputs.claim(&paths()).await.unwrap();
            let store_paths = paths();
            let mut wait = pin!(outputs.wait_for_unused_early_build_store_paths(&store_paths));
            assert!(futures::poll!(&mut wait).is_pending());

            match committed {
                true => early_build.commit_inputs(),
                false => drop(early_build),
            }

            assert_eq!(wait.await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn outputs_reserved_for_deletion_can_be_neither_confirmed_nor_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = UntrustedOutputs::open(dir.path().to_owned()).unwrap();
        let hashes = BTreeMap::from([("/nix/store/input".to_owned(), "sha256:abc".to_owned())]);
        let early_build = outputs.claim(&paths()).await.unwrap();
        early_build
            .save_input_nar_hashes(hashes.clone())
            .await
            .unwrap();
        let to_delete: HashSet<String> = paths().into_iter().collect();
        assert!(outputs.claim_for_deletion(&to_delete).is_err());
        drop(early_build);

        let deletion = outputs.claim_for_deletion(&to_delete).unwrap();
        outputs.remove_store_paths(&paths());
        assert!(outputs.contains(OUTPUT));
        assert!(outputs.is_from_stopped_build(OUTPUT));
        assert!(outputs.claim(&paths()).await.is_err());
        assert!(outputs.claim_for_deletion(&to_delete).is_err());

        drop(deletion);
        assert_eq!(outputs.uncommitted_input_hashes(OUTPUT).unwrap(), hashes);
        outputs
            .claim_for_deletion(&to_delete)
            .unwrap()
            .commit_inputs();
        assert!(!outputs.contains(OUTPUT));
        assert!(outputs.claim_for_deletion(&to_delete).is_err());
    }

    #[tokio::test]
    async fn input_hashes_survive_a_restart_but_not_a_new_claim_or_a_damaged_file() {
        let dir = tempfile::tempdir().unwrap();
        let open = || UntrustedOutputs::open(dir.path().to_owned()).unwrap();
        let hashes = BTreeMap::from([("/nix/store/input".to_owned(), "sha256:abc".to_owned())]);
        let outputs = open();
        assert_eq!(
            outputs.uncommitted_input_hashes(OUTPUT).unwrap(),
            BTreeMap::new()
        );
        let claim = outputs.claim(&paths()).await.unwrap();
        assert!(outputs.uncommitted_input_hashes(OUTPUT).is_err());
        claim.save_input_nar_hashes(hashes.clone()).await.unwrap();
        assert_eq!(outputs.uncommitted_input_hashes(OUTPUT).unwrap(), hashes);
        drop(claim);

        assert_eq!(open().uncommitted_input_hashes(OUTPUT).unwrap(), hashes);

        let marker = dir.path().join(strip_store_prefix(OUTPUT));
        let content = std::fs::read(&marker).unwrap();
        std::fs::write(&marker, &content[..content.len() - 1]).unwrap();
        assert!(open().contains(OUTPUT));
        assert!(open().uncommitted_input_hashes(OUTPUT).is_err());

        std::fs::write(&marker, &content).unwrap();
        let outputs = open();
        drop(outputs.claim(&paths()).await.unwrap());
        assert!(outputs.uncommitted_input_hashes(OUTPUT).is_err());
        assert!(open().uncommitted_input_hashes(OUTPUT).is_err());
    }

    #[tokio::test]
    async fn commit_with_recorded_hash_drops_indirect_output() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = UntrustedOutputs::open(dir.path().to_owned()).unwrap();
        let [first, second, third] =
            ["1", "2", "3"].map(|digit| format!("/nix/store/{}-step", digit.repeat(32)));
        let hash_of = |path: &String, hash: &str| BTreeMap::from([(path.clone(), hash.to_owned())]);
        let build_of_second = outputs.claim(std::slice::from_ref(&second)).await.unwrap();
        let used_by_second = hash_of(&first, "sha256:one");
        build_of_second
            .save_input_nar_hashes(used_by_second)
            .await
            .unwrap();
        let build_of_third = outputs.claim(std::slice::from_ref(&third)).await.unwrap();
        let used_by_third = hash_of(&second, "sha256:two");
        build_of_third
            .save_input_nar_hashes(used_by_third.clone())
            .await
            .unwrap();
        let recorded = || outputs.uncommitted_input_hashes(&third).unwrap();
        assert_eq!(recorded().len(), 2);

        outputs.remove_committed_input(&first, "sha256:other");
        assert_eq!(recorded().len(), 2);
        outputs.remove_committed_input(&first, "sha256:one");
        assert_eq!(recorded(), used_by_third);

        let restarted = UntrustedOutputs::open(dir.path().to_owned()).unwrap();
        assert_eq!(restarted.uncommitted_input_hashes(&third).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn no_early_build_without_a_directory_for_its_outputs() {
        assert!(UntrustedOutputs::default().claim(&paths()).await.is_err());
    }
}
