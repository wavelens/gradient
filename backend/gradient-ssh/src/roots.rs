/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::session::SessionIdentity;
use rand::distr::{Alphanumeric, SampleString};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_TEMPORARY_ROOTS_PER_USER: usize = 256;

struct Dir {
    owner: SessionIdentity,
    created: Instant,
    links: HashMap<PathBuf, String>,
}

pub struct Roots {
    ttl: Duration,
    dirs: Mutex<HashMap<PathBuf, Dir>>,
}

impl Roots {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            dirs: Mutex::new(HashMap::new()),
        }
    }

    pub fn make_dir(&self, owner: SessionIdentity, pattern: &str) -> PathBuf {
        let random = Alphanumeric.sample_string(&mut rand::rng(), pattern.len());
        let name: String = pattern
            .chars()
            .zip(random.chars())
            .map(|(p, r)| match p {
                'X' => r,
                '/' => '_',
                other => other,
            })
            .collect();
        let name = if name.chars().all(|c| c == '.') {
            random
        } else {
            name
        };

        let dir = Path::new("/tmp").join(name);
        self.with_dirs(|dirs| {
            let owned = dirs.values().filter(|dir| dir.owner == owner).count();
            if owned >= MAX_TEMPORARY_ROOTS_PER_USER
                && let Some(oldest) = dirs
                    .iter()
                    .filter(|(_, dir)| dir.owner == owner)
                    .min_by_key(|(_, dir)| dir.created)
                    .map(|(path, _)| path.clone())
            {
                dirs.remove(&oldest);
            }
            dirs.insert(
                dir.clone(),
                Dir {
                    owner,
                    created: Instant::now(),
                    links: HashMap::new(),
                },
            );
        });
        dir
    }

    pub fn add(&self, owner: SessionIdentity, root: &Path, target: String) -> bool {
        let Some(parent) = root.parent() else {
            return false;
        };

        self.with_dirs(|dirs| match dirs.get_mut(parent) {
            Some(dir) if dir.owner == owner => {
                dir.links.insert(root.to_path_buf(), target);
                true
            }
            _ => false,
        })
    }

    pub fn resolve(&self, owner: SessionIdentity, path: &Path) -> Option<String> {
        let parent = path.parent()?;
        self.with_dirs(|dirs| {
            dirs.get(parent)
                .filter(|dir| dir.owner == owner)
                .and_then(|dir| dir.links.get(path).cloned())
        })
    }

    pub fn remove_dir(&self, owner: SessionIdentity, dir: &Path) {
        self.with_dirs(|dirs| {
            if dirs.get(dir).is_some_and(|d| d.owner == owner) {
                dirs.remove(dir);
            }
        });
    }

    fn with_dirs<T>(&self, f: impl FnOnce(&mut HashMap<PathBuf, Dir>) -> T) -> T {
        let mut dirs = self.dirs.lock().unwrap_or_else(|e| e.into_inner());
        let ttl = self.ttl;
        dirs.retain(|_, dir| dir.created.elapsed() < ttl);
        f(&mut dirs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn making_more_temp_directories_than_user_limit_evicts_oldest_temp_directory() {
        let roots = Roots::new(Duration::from_secs(3600));
        let owner = SessionIdentity::User(gradient_types::UserId::now_v7());
        let other = SessionIdentity::ProjectSshKey(gradient_types::SshKeyId::now_v7());
        let others = roots.make_dir(other, "tmp.XXXXXXXX");
        let oldest = roots.make_dir(owner, "tmp.XXXXXXXX");
        for _ in 0..MAX_TEMPORARY_ROOTS_PER_USER {
            roots.make_dir(owner, "tmp.XXXXXXXX");
        }

        assert!(!roots.add(owner, &oldest.join("result"), "/nix/store/x".to_owned()));
        assert!(roots.add(other, &others.join("result"), "/nix/store/x".to_owned()));
        let held = roots.with_dirs(|dirs| dirs.values().filter(|dir| dir.owner == owner).count());
        assert_eq!(held, MAX_TEMPORARY_ROOTS_PER_USER);
    }

    #[test]
    fn a_root_in_a_made_dir_resolves() {
        let roots = Roots::new(Duration::from_secs(3600));
        let owner = SessionIdentity::User(gradient_types::UserId::now_v7());
        let dir = roots.make_dir(owner, "nixos-rebuild.XXXXX");
        let suffix = dir
            .to_string_lossy()
            .strip_prefix("/tmp/nixos-rebuild.")
            .map(str::to_owned)
            .expect("the pattern prefix is kept");
        assert_eq!(suffix.len(), 5);
        assert!(suffix.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(suffix, "XXXXX");

        let root = dir.join("f00");
        assert!(roots.add(owner, &root, "/nix/store/aaa-system".into()));
        assert_eq!(
            roots.resolve(owner, &root).as_deref(),
            Some("/nix/store/aaa-system")
        );
    }

    #[test]
    fn another_user_cannot_resolve_or_add() {
        let roots = Roots::new(Duration::from_secs(3600));
        let owner = SessionIdentity::User(gradient_types::UserId::now_v7());
        let dir = roots.make_dir(owner, "x.XXXXX");
        roots.add(owner, &dir.join("r"), "/nix/store/aaa-x".into());

        let other = SessionIdentity::User(gradient_types::UserId::now_v7());
        assert!(roots.resolve(other, &dir.join("r")).is_none());
        assert!(!roots.add(other, &dir.join("s"), "/nix/store/bbb-y".into()));
    }

    #[test]
    fn removing_the_dir_drops_its_roots() {
        let roots = Roots::new(Duration::from_secs(3600));
        let owner = SessionIdentity::User(gradient_types::UserId::now_v7());
        let dir = roots.make_dir(owner, "x.XXXXX");
        roots.add(owner, &dir.join("r"), "/nix/store/aaa-x".into());
        roots.remove_dir(owner, &dir);
        assert!(roots.resolve(owner, &dir.join("r")).is_none());
    }

    #[test]
    fn expired_dirs_are_gone() {
        let roots = Roots::new(Duration::ZERO);
        let owner = SessionIdentity::User(gradient_types::UserId::now_v7());
        let dir = roots.make_dir(owner, "x.XXXXX");
        assert!(!roots.add(owner, &dir.join("r"), "/nix/store/aaa-x".into()));
    }

    #[test]
    fn a_pattern_cannot_leave_tmp() {
        let roots = Roots::new(Duration::from_secs(3600));
        let dir = roots.make_dir(
            SessionIdentity::User(gradient_types::UserId::now_v7()),
            "../etc/XXXX",
        );
        assert_eq!(dir.parent(), Some(std::path::Path::new("/tmp")));
    }
}
