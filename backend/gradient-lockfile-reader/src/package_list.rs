/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use crate::{LockFilePackage, LockFileReadResult};

const MAX_DEPENDENCY_TEXT_BYTES: usize = 64 * 1024 * 1024;
const MAX_VERSION_CHARS: usize = 1024;

pub fn version_or_empty(version: &str) -> &str {
    match version.chars().nth(MAX_VERSION_CHARS) {
        Some(_) => "",
        None => version,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PackageOrigin {
    #[default]
    ThirdParty,
    OwnRepository,
    DevelopmentOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dependency {
    Entry(usize),
    Name(String),
}

#[derive(Debug, Default)]
pub struct LockFileEntry {
    pub package: LockFilePackage,
    pub origin: PackageOrigin,
    pub dependencies: Vec<Dependency>,
    pub optional_dependencies: Vec<Dependency>,
}

impl LockFileEntry {
    pub fn new(ecosystem: &str, name: &str, version: &str) -> Self {
        Self {
            package: LockFilePackage {
                ecosystem: Some(ecosystem.to_owned()),
                name: name.to_owned(),
                version: version.to_owned(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    pub fn add_dependency(&mut self, dependency: Dependency, is_optional: bool) {
        if is_optional {
            self.optional_dependencies.push(dependency);
        } else {
            self.dependencies.push(dependency);
        }
    }

    pub fn shift_dependency_positions(&mut self, offset: usize) {
        let dependencies = self.dependencies.iter_mut();
        for dependency in dependencies.chain(&mut self.optional_dependencies) {
            if let Dependency::Entry(position) = dependency {
                *position += offset;
            }
        }
    }

    fn all_dependencies(&self) -> impl Iterator<Item = &Dependency> {
        self.dependencies.iter().chain(&self.optional_dependencies)
    }
}

#[derive(Debug, Default)]
pub struct PackageEntryPositions {
    versions: HashMap<String, HashMap<String, usize>>,
}

impl PackageEntryPositions {
    pub fn insert(&mut self, name: String, version: &str, index: usize) {
        let versions = self.versions.entry(name).or_default();
        versions.entry(version.to_owned()).or_insert(index);
    }

    pub fn versions_with_positions(&self, name: &str) -> Option<&HashMap<String, usize>> {
        self.versions.get(name)
    }

    pub fn find(&self, name: &str, version: Option<&str>) -> Dependency {
        let Some(versions) = self.versions.get(name) else {
            return Dependency::Name(name.to_owned());
        };
        let exact = version.and_then(|version| versions.get(version));
        let only = versions.values().next().filter(|_| versions.len() == 1);
        match exact.or(only) {
            Some(index) => Dependency::Entry(*index),
            None => Dependency::Name(name.to_owned()),
        }
    }
}

pub fn mark_unreachable_as_dev(entries: &mut [LockFileEntry]) {
    let own: Vec<usize> = entry_positions_with_origin(entries, PackageOrigin::OwnRepository);
    if own.is_empty() {
        return;
    }
    let reached = reachable_from_starts(entries, own);
    for (entry, is_reached) in entries.iter_mut().zip(reached) {
        if !is_reached {
            entry.origin = PackageOrigin::DevelopmentOnly;
        }
    }
}

pub fn build_package_list(
    mut entries: Vec<LockFileEntry>,
    unread_lines: Vec<u32>,
    records_dependencies: bool,
) -> Result<LockFileReadResult, String> {
    for entry in &mut entries {
        if version_or_empty(&entry.package.version).is_empty() {
            entry.package.version.clear();
        }
    }
    let third_party = entry_positions_with_origin(&entries, PackageOrigin::ThirdParty);
    let reached = reachable_from_starts(&entries, third_party);
    let is_kept: Vec<bool> = entries
        .iter()
        .zip(reached)
        .map(|(entry, is_reached)| is_reached && entry.origin != PackageOrigin::DevelopmentOnly)
        .collect();
    let texts: Vec<Option<String>> = entries
        .iter()
        .zip(&is_kept)
        .map(|(entry, is_kept)| is_kept.then(|| package_label(&entry.package)))
        .collect();
    let mut kept_names: HashMap<String, bool> = HashMap::new();
    for (entry, is_kept) in entries.iter().zip(&is_kept) {
        *kept_names.entry(entry.package.name.clone()).or_default() |= is_kept;
    }

    let mut text_bytes = 0;
    let mut dependency_texts = |dependencies: &[Dependency], is_optional: bool| {
        let mut found = Vec::new();
        for dependency in dependencies {
            let text = match dependency {
                Dependency::Entry(index) => texts[*index].as_deref(),
                Dependency::Name(name) => Some(name.as_str())
                    .filter(|name| *kept_names.get(*name).unwrap_or(&!is_optional)),
            };
            let Some(text) = text else { continue };
            text_bytes += text.len();
            if text_bytes > MAX_DEPENDENCY_TEXT_BYTES {
                return Err("the names and versions of all dependencies are too long".to_owned());
            }
            found.push(text.to_owned());
        }
        Ok(found)
    };
    let mut packages = Vec::new();
    for (entry, is_kept) in entries.into_iter().zip(is_kept) {
        if is_kept {
            let mut package = entry.package;
            package.dependencies = dependency_texts(&entry.dependencies, false)?;
            package.optional_dependencies = dependency_texts(&entry.optional_dependencies, true)?;
            packages.push(package);
        }
    }
    Ok(LockFileReadResult {
        packages: merge_package_entries(packages),
        unread_lines,
        records_dependencies,
        ..Default::default()
    })
}

fn entry_positions_with_origin(entries: &[LockFileEntry], origin: PackageOrigin) -> Vec<usize> {
    let numbered = entries.iter().enumerate();
    numbered
        .filter(|(_, entry)| entry.origin == origin)
        .map(|(index, _)| index)
        .collect()
}

fn reachable_from_starts(entries: &[LockFileEntry], mut waiting: Vec<usize>) -> Vec<bool> {
    let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        by_name.entry(&entry.package.name).or_default().push(index);
    }
    let mut reached = vec![false; entries.len()];
    while let Some(index) = waiting.pop() {
        if std::mem::replace(&mut reached[index], true) {
            continue;
        }
        for dependency in entries[index].all_dependencies() {
            match dependency {
                Dependency::Entry(index) => waiting.push(*index),
                Dependency::Name(name) => {
                    waiting.extend(by_name.remove(name.as_str()).unwrap_or_default());
                }
            }
        }
    }
    reached
}

fn package_label(package: &LockFilePackage) -> String {
    if package.version.is_empty() {
        package.name.clone()
    } else {
        format!("{}@{}", package.name, package.version)
    }
}

pub fn merge_package_entries(packages: Vec<LockFilePackage>) -> Vec<LockFilePackage> {
    let (with_source, without_source): (Vec<_>, Vec<_>) = packages
        .into_iter()
        .partition(|package| package.source.is_some());
    let mut merged: Vec<LockFilePackage> = Vec::new();
    let mut positions: HashMap<_, usize> = HashMap::new();
    for package in with_source.into_iter().chain(without_source) {
        let key_with_source = |source: Option<String>| {
            let ecosystem = package.ecosystem.clone();
            (
                package.name.clone(),
                package.version.clone(),
                ecosystem,
                source,
            )
        };
        let any_source = key_with_source(None);
        let same_source = key_with_source(package.source.clone());
        if let Some(position) = positions.get(&same_source) {
            let first = &mut merged[*position];
            first.license = first.license.take().or(package.license);
            first.author = first.author.take().or(package.author);
            first.repository = first.repository.take().or(package.repository);
            first.checksum = first.checksum.take().or(package.checksum);
            first.dependencies.extend(package.dependencies);
            first
                .optional_dependencies
                .extend(package.optional_dependencies);
        } else {
            positions.insert(same_source, merged.len());
            positions.entry(any_source).or_insert(merged.len());
            merged.push(package);
        }
    }
    for package in &mut merged {
        let own_text = package_label(package);
        package.dependencies.sort_unstable();
        package.dependencies.dedup();
        package.dependencies.retain(|text| *text != own_text);
        let needed = &package.dependencies;
        package.optional_dependencies.sort_unstable();
        package.optional_dependencies.dedup();
        package
            .optional_dependencies
            .retain(|text| *text != own_text && needed.binary_search(text).is_err());
    }
    merged.sort_by(|a, b| {
        (&a.name, &a.version, &a.ecosystem, &a.source).cmp(&(
            &b.name,
            &b.version,
            &b.ecosystem,
            &b.source,
        ))
    });
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_of_two_ecosystems_with_one_name_and_version_stay_apart() {
        let package = |ecosystem: &str, source: Option<&str>| LockFilePackage {
            name: "protobuf".into(),
            version: "5.29.0".into(),
            ecosystem: Some(ecosystem.into()),
            source: source.map(Into::into),
            ..LockFilePackage::default()
        };
        let merged = merge_package_entries(vec![
            package("pypi", None),
            package("npm", Some("https://a.example/protobuf.tgz")),
            package("npm", None),
            package("pypi", None),
        ]);
        assert_eq!(
            merged,
            [
                package("npm", Some("https://a.example/protobuf.tgz")),
                package("pypi", None),
            ]
        );
    }
}
