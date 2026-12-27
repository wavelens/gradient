/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use git2::{Oid, Repository};
use std::collections::{HashSet, VecDeque};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tempfile::TempDir;
use tracing::debug;
use url::Url;

const KEPT_REPO_BYTE_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
pub(super) const MAX_PACK_FILES: usize = 20;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct CachedRepositoryKey {
    project_id: String,
    pub(super) url: String,
}

pub(super) struct CachedRepository {
    pub(super) key: CachedRepositoryKey,
    commit: Oid,
    pub(super) directory: TempDir,
    packs: usize,
    bytes: u64,
}

pub struct RepositoryCache {
    root_directory: PathBuf,
    pub(super) byte_limit: u64,
    pub(super) repositories: Mutex<VecDeque<CachedRepository>>,
}

impl RepositoryCache {
    pub fn create_fresh(root_directory: PathBuf) -> io::Result<Self> {
        match std::fs::remove_dir_all(&root_directory) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        std::fs::create_dir_all(&root_directory)?;
        std::fs::set_permissions(&root_directory, PermissionsExt::from_mode(0o700))?;
        Ok(Self {
            root_directory,
            byte_limit: KEPT_REPO_BYTE_LIMIT,
            repositories: Mutex::default(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<CachedRepository>> {
        self.repositories
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct FetchCache {
    cache: Arc<RepositoryCache>,
    project_id: Option<String>,
    linked_or_filled_repo_keys: Mutex<HashSet<CachedRepositoryKey>>,
    kept_repo_packs_linked: AtomicBool,
}

impl FetchCache {
    pub fn new(cache: Arc<RepositoryCache>, project_id: Option<String>) -> Self {
        Self {
            cache,
            project_id,
            linked_or_filled_repo_keys: Mutex::default(),
            kept_repo_packs_linked: AtomicBool::new(false),
        }
    }

    pub fn remove_used_kept(&self) {
        let used = std::mem::take(&mut *self.lock_linked_repo_keys());
        self.cache.lock().retain(|kept| !used.contains(&kept.key));
    }

    pub(super) fn root_directory(&self) -> &Path {
        &self.cache.root_directory
    }

    fn lock_linked_repo_keys(&self) -> MutexGuard<'_, HashSet<CachedRepositoryKey>> {
        self.linked_or_filled_repo_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn kept_repository_key(&self, url: &str) -> Option<CachedRepositoryKey> {
        Some(CachedRepositoryKey {
            project_id: self.project_id.clone()?,
            url: repository_url_without_credentials(url)?,
        })
    }

    pub(super) fn kept_repo_packs_linked(&self) -> bool {
        self.kept_repo_packs_linked.load(Ordering::Relaxed)
    }

    pub(super) fn link_packs_into(
        &self,
        url: &str,
        repository: &Repository,
    ) -> io::Result<Option<Oid>> {
        let Some(key) = self.kept_repository_key(url) else {
            return Ok(None);
        };
        let mut repositories = self.cache.lock();
        let Some(kept) = repositories
            .iter()
            .position(|kept| kept.key == key)
            .and_then(|index| repositories.remove(index))
        else {
            return Ok(None);
        };
        self.kept_repo_packs_linked.store(true, Ordering::Relaxed);
        self.lock_linked_repo_keys().insert(key);
        link_pack_files(
            kept.directory.path(),
            &repository.path().join("objects/pack"),
        )?;
        let commit = kept.commit;
        repositories.push_back(kept);
        Ok(Some(commit))
    }

    pub(super) fn keep_pack_links(&self, url: &str, repository: &Repository, commit: Oid) {
        let Some(key) = self.kept_repository_key(url) else {
            return;
        };
        let linked = tempfile::Builder::new()
            .prefix("gradient-kept-repository-")
            .tempdir_in(self.root_directory())
            .and_then(|directory| {
                let packs = repository.path().join("objects/pack");
                let (packs, bytes) = link_pack_files(&packs, directory.path())?;
                Ok(CachedRepository {
                    key: key.clone(),
                    commit,
                    directory,
                    packs,
                    bytes,
                })
            })
            .inspect_err(|error| debug!(%error, "fetched repository not kept"));

        let mut repositories = self.cache.lock();
        repositories.retain(|kept| kept.key != key);
        repositories.extend(
            linked
                .ok()
                .filter(|kept| kept.packs <= MAX_PACK_FILES && kept.bytes <= self.cache.byte_limit),
        );
        let mut bytes: u64 = repositories.iter().map(|kept| kept.bytes).sum();
        while bytes > self.cache.byte_limit
            && let Some(removed) = repositories.pop_front()
        {
            bytes -= removed.bytes;
        }
        drop(repositories);
        self.lock_linked_repo_keys().insert(key);
    }
}

fn repository_url_without_credentials(url: &str) -> Option<String> {
    let mut url = Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.query().is_some() {
        return None;
    }
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    Some(url.into())
}

fn link_pack_files(from: &Path, to: &Path) -> io::Result<(usize, u64)> {
    let mut packs = 0;
    let mut bytes = 0;
    for file in std::fs::read_dir(from)? {
        let file = file?;
        std::fs::hard_link(file.path(), to.join(file.file_name()))?;
        bytes += file.metadata()?.len();
        packs += usize::from(file.path().extension().is_some_and(|kind| kind == "pack"));
    }
    Ok((packs, bytes))
}
