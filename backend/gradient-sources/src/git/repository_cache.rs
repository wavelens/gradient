/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use git2::{Oid, Repository};
use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use tempfile::TempDir;
use tracing::debug;
use url::Url;

const KEPT_REPO_BYTE_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
pub(super) const MAX_PACK_FILES: usize = 20;

pub(super) struct CachedRepository {
    url: String,
    commit: Oid,
    pub(super) directory: TempDir,
    packs: usize,
    bytes: u64,
}

pub struct RepositoryCache {
    byte_limit: u64,
    pub(super) repositories: Mutex<VecDeque<CachedRepository>>,
}

impl Default for RepositoryCache {
    fn default() -> Self {
        Self::with_byte_limit(KEPT_REPO_BYTE_LIMIT)
    }
}

impl RepositoryCache {
    pub(super) fn with_byte_limit(byte_limit: u64) -> Self {
        Self {
            byte_limit,
            repositories: Mutex::default(),
        }
    }

    pub fn clear_kept(&self) {
        self.lock().clear();
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<CachedRepository>> {
        self.repositories
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

pub(super) struct FetchCache<'a> {
    cache: &'a RepositoryCache,
    kept_repo_packs_linked: AtomicBool,
}

impl<'a> FetchCache<'a> {
    pub(super) fn new(cache: &'a RepositoryCache) -> Self {
        Self {
            cache,
            kept_repo_packs_linked: AtomicBool::new(false),
        }
    }

    pub(super) fn kept_repo_packs_linked(&self) -> bool {
        self.kept_repo_packs_linked.load(Ordering::Relaxed)
    }

    pub(super) fn link_packs_into(
        &self,
        url: &str,
        repository: &Repository,
    ) -> io::Result<Option<Oid>> {
        let Some(url) = repository_url_without_credentials(url) else {
            return Ok(None);
        };
        let mut repositories = self.cache.lock();
        let Some(kept) = repositories
            .iter()
            .position(|kept| kept.url == url)
            .and_then(|index| repositories.remove(index))
        else {
            return Ok(None);
        };
        self.kept_repo_packs_linked.store(true, Ordering::Relaxed);
        link_pack_files(
            kept.directory.path(),
            &repository.path().join("objects/pack"),
        )?;
        let commit = kept.commit;
        repositories.push_back(kept);
        Ok(Some(commit))
    }

    pub(super) fn keep_pack_links(&self, url: &str, repository: &Repository, commit: Oid) {
        let Some(url) = repository_url_without_credentials(url) else {
            return;
        };
        let linked = tempfile::Builder::new()
            .prefix("gradient-kept-repository-")
            .tempdir()
            .and_then(|directory| {
                let packs = repository.path().join("objects/pack");
                let (packs, bytes) = link_pack_files(&packs, directory.path())?;
                Ok(CachedRepository {
                    url: url.clone(),
                    commit,
                    directory,
                    packs,
                    bytes,
                })
            })
            .inspect_err(|error| debug!(%error, "fetched repository not kept"));

        let mut repositories = self.cache.lock();
        repositories.retain(|kept| kept.url != url);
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
