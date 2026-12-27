/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use git2::{Oid, Repository, Tree};
use gradient_types::RepositoryUrl;

use super::checkout::fetch_commit_by_object_id_from_url_into_repository;
use super::git_blocking_thread::run_on_threads;
use super::git_repository_limits::UnpackedRepositoryTotals;
use super::repository_cache::FetchCache;

const GITLINK_FILE_MODE: i32 = 0o160000;
const MAX_GITMODULES_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SubmoduleEntry {
    pub(super) path: PathBuf,
    pub(super) url: RepositoryUrl,
    pub(super) commit: Oid,
}

pub(super) fn list_submodules_in_tree(
    repository: &Repository,
    tree: &Tree<'_>,
    superproject: &RepositoryUrl,
) -> Result<Vec<SubmoduleEntry>> {
    let Some(gitmodules) = tree.get_name(".gitmodules") else {
        return Ok(Vec::new());
    };
    let (size, _) = repository
        .odb()
        .and_then(|objects| objects.read_header(gitmodules.id()))
        .context("read .gitmodules")?;
    anyhow::ensure!(
        size <= MAX_GITMODULES_BYTES,
        "The .gitmodules file is larger than {MAX_GITMODULES_BYTES} bytes."
    );
    let contents = repository
        .find_blob(gitmodules.id())
        .context("read .gitmodules")?;
    let text = std::str::from_utf8(contents.content()).context("read .gitmodules as UTF-8")?;

    let mut submodules = Vec::new();
    for (name, fields) in parse_gitmodules_text(text) {
        let (Some(path), Some(url)) = fields else {
            continue;
        };
        let path = PathBuf::from(path);
        if !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            continue;
        }
        let Ok(gitlink) = tree.get_path(&path) else {
            continue;
        };
        if gitlink.filemode() != GITLINK_FILE_MODE {
            continue;
        }
        let url = superproject
            .resolve_submodule_url(&url)
            .with_context(|| format!("URL of submodule `{name}`"))?;
        submodules.push(SubmoduleEntry {
            path,
            url,
            commit: gitlink.id(),
        });
    }
    submodules.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(submodules)
}

pub(super) fn parse_gitmodules_text(
    text: &str,
) -> BTreeMap<String, (Option<String>, Option<String>)> {
    let mut declared: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
    let mut section = None;
    for line in text.lines() {
        let mut line = line.trim_start();
        if let Some(header) = line.strip_prefix('[') {
            let Some((name, rest)) = submodule_name_from_section(header) else {
                section = None;
                continue;
            };
            section = name;
            line = rest.trim_start();
        }
        let (Some(name), Some((key, value))) = (&section, line.split_once('=')) else {
            continue;
        };
        let slot = declared.entry(name.clone()).or_default();
        match key.trim().to_ascii_lowercase().as_str() {
            "path" => slot.0 = Some(parse_config_value(value)),
            "url" => slot.1 = Some(parse_config_value(value)),
            _ => {}
        }
    }
    declared
}

fn submodule_name_from_section(header: &str) -> Option<(Option<String>, &str)> {
    let end = header
        .find(|c: char| c == ']' || c == '"' || c.is_whitespace())
        .unwrap_or(header.len());
    let (section, after) = header.split_at(end);
    let after = after.trim_start();
    if let Some(rest) = after.strip_prefix(']') {
        let name = section
            .split_once('.')
            .filter(|(section, _)| section.eq_ignore_ascii_case("submodule"))
            .map(|(_, name)| name.to_ascii_lowercase());
        return Some((name, rest));
    }
    let quoted = after.strip_prefix('"')?;
    let mut name = String::new();
    let mut chars = quoted.char_indices();
    while let Some((index, c)) = chars.next() {
        match c {
            '\\' => name.push(chars.next()?.1),
            '"' => {
                let rest = quoted[index + 1..].strip_prefix(']')?;
                let is_submodule = section.eq_ignore_ascii_case("submodule");
                return Some((is_submodule.then_some(name), rest));
            }
            c => name.push(c),
        }
    }
    None
}

fn parse_config_value(raw: &str) -> String {
    let mut value = String::new();
    let mut quoted = false;
    let mut trailing_whitespace = 0;
    let mut chars = raw.trim_start().chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' => match chars.next() {
                Some('n') => value.push('\n'),
                Some('t') => value.push('\t'),
                Some('b') => {
                    value.pop();
                }
                Some(c) => value.push(c),
                None => {}
            },
            '#' | ';' if !quoted => break,
            c if c.is_whitespace() && !quoted => {
                value.push(c);
                trailing_whitespace += c.len_utf8();
                continue;
            }
            c => value.push(c),
        }
        trailing_whitespace = 0;
    }
    value.truncate(value.len() - trailing_whitespace);
    value
}

pub(super) fn fetch_submodules_into_repository(
    repository: &Repository,
    tree: &Tree<'_>,
    superproject: &RepositoryUrl,
    cache: Option<&FetchCache<'_>>,
    totals: &mut UnpackedRepositoryTotals,
    submodule_commits_by_path: &mut BTreeMap<PathBuf, Oid>,
) -> Result<()> {
    let mut fetched_commits = BTreeSet::new();
    let mut parents = vec![(PathBuf::new(), superproject.clone(), tree.id())];
    for depth in 1.. {
        let mut submodules = Vec::new();
        for (below, url, tree) in parents.drain(..) {
            let tree = repository.find_tree(tree)?;
            for submodule in list_submodules_in_tree(repository, &tree, &url)? {
                totals.add_submodule(depth)?;
                submodules.push(SubmoduleEntry {
                    path: below.join(&submodule.path),
                    ..submodule
                });
            }
        }
        if submodules.is_empty() {
            break;
        }

        let missing: BTreeMap<Oid, &SubmoduleEntry> = submodules
            .iter()
            .rev()
            .filter(|submodule| !fetched_commits.contains(&submodule.commit))
            .map(|submodule| (submodule.commit, submodule))
            .collect();
        fetched_commits.extend(missing.keys().copied());
        let missing: Vec<_> = missing.into_values().collect();
        let objects_directories = run_on_threads(&missing, {
            let directory = repository.path().join("submodules");
            move |submodule| {
                fetch_submodule_objects(&directory, submodule, cache)
                    .with_context(|| format!("fetch submodule {}", submodule.path.display()))
            }
        })?;
        add_object_alternates(repository, &objects_directories)?;

        for submodule in submodules {
            let tree = repository
                .find_commit(submodule.commit)
                .context("read the tree of the submodule")?
                .tree_id();
            submodule_commits_by_path.insert(submodule.path.clone(), submodule.commit);
            parents.push((submodule.path, submodule.url, tree));
        }
    }
    Ok(())
}

fn fetch_submodule_objects(
    directory: &Path,
    submodule: &SubmoduleEntry,
    cache: Option<&FetchCache<'_>>,
) -> Result<PathBuf> {
    let directory = directory.join(submodule.commit.to_string());
    let repository = Repository::init_bare(&directory).context("init the bare repository")?;
    fetch_commit_by_object_id_from_url_into_repository(
        &repository,
        submodule.url.git_connection_url(),
        submodule.commit,
        cache,
    )?;
    Ok(repository.path().join("objects"))
}

fn add_object_alternates(repository: &Repository, objects_directories: &[PathBuf]) -> Result<()> {
    let objects = repository.odb().context("open the Git objects")?;
    let mut alternates = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(repository.path().join("objects/info/alternates"))
        .context("open the list of object directories")?;
    for directory in objects_directories {
        let directory = directory
            .to_str()
            .context("The path of the repository isn't UTF-8.")?;
        writeln!(alternates, "{directory}").context("write the list of object directories")?;
        objects
            .add_disk_alternate(directory)
            .context("add the objects of the submodule")?;
    }
    Ok(())
}
