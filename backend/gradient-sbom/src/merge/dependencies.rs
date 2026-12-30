/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::MergeState;
use super::contents::{PackageQuestion, SourceSnapshot};
use super::files::{is_flake_lock_file, split_store_path, store_path_of_file};
use super::packages::{PackageDraft, output_group_key};
use crate::answers::{AnswerField, STATIC_LIBRARIES};
use crate::model::{OpenQuestionKind, UnfixableGaps};

pub(crate) const STORE_FOLDER: &str = "/nix/store/";

pub(crate) fn top_level_packages(dependencies: &[Vec<usize>]) -> Vec<usize> {
    let mut has_dependent = vec![false; dependencies.len()];
    for (package, needed) in dependencies.iter().enumerate() {
        for &dependency in needed {
            has_dependent[dependency] |= dependency != package;
        }
    }

    let mut reached = vec![false; dependencies.len()];
    let mut top_level = Vec::new();
    let without_dependent = (0..dependencies.len()).filter(|&package| !has_dependent[package]);
    for package in without_dependent.chain(0..dependencies.len()) {
        if reached[package] {
            continue;
        }
        top_level.push(package);
        let mut open = vec![package];
        while let Some(package) = open.pop() {
            if !std::mem::replace(&mut reached[package], true) {
                open.extend(&dependencies[package]);
            }
        }
    }
    top_level
}

fn reachable_packages<'p, I: Iterator<Item = usize>>(
    packages: &'p [PackageDraft<'_>],
    starts: impl Iterator<Item = usize>,
    is_followed: impl Fn(usize) -> bool,
    dependencies: impl Fn(&'p PackageDraft<'_>) -> I,
) -> Vec<bool> {
    let mut reached = vec![false; packages.len()];
    let mut open: Vec<usize> = starts.filter(|&start| is_followed(start)).collect();
    while let Some(package) = open.pop() {
        if !std::mem::replace(&mut reached[package], true) {
            let dependencies = dependencies(&packages[package]);
            open.extend(dependencies.filter(|&dependency| is_followed(dependency)));
        }
    }
    reached
}

fn replace_removed_packages<I: Iterator<Item = usize>>(
    starts: impl Iterator<Item = usize>,
    is_removed: &[bool],
    dependencies: impl Fn(usize) -> I,
) -> (BTreeSet<usize>, HashSet<usize>) {
    let mut kept = BTreeSet::new();
    let mut replaced = HashSet::new();
    let mut open: Vec<usize> = starts.collect();
    while let Some(dependency) = open.pop() {
        if !is_removed[dependency] {
            kept.insert(dependency);
        } else if replaced.insert(dependency) {
            open.extend(dependencies(dependency));
        }
    }
    (kept, replaced)
}

impl MergeState<'_> {
    pub(super) fn add_reference_and_interpreter_dependencies(&mut self) {
        for index in 0..self.packages.len() {
            let package = &self.packages[index];
            if package.derivation.is_none() {
                continue;
            }
            let outputs = package.derivation_outputs();
            let package_at_path = |path: &str| {
                let package = self.package_by_store_path.get(store_path_of_file(path));
                package.copied()
            };
            let question_names_path = |path: &str| {
                let path = store_path_of_file(path);
                let asked = &package.facts.current_texts.contents;
                asked
                    .get(split_store_path(path).1)
                    .is_some_and(|asked| asked.text.lines().any(|asked| asked == path))
            };
            let mut depends_on = BTreeSet::new();
            let mut references_known = outputs
                .iter()
                .all(|output| !self.input.unavailable_paths.contains(&output.store_path));
            for path in outputs.iter().flat_map(|output| &output.references) {
                let found = package_at_path(path);
                references_known &= found.is_some() || question_names_path(path);
                depends_on.extend(found);
            }
            let mut interpreters_known = true;
            for path in package
                .facts
                .files
                .iter()
                .filter_map(|f| f.interpreter.as_deref())
            {
                let found = package_at_path(path);
                interpreters_known &=
                    found.is_some() || !path.starts_with(STORE_FOLDER) || question_names_path(path);
                depends_on.extend(found);
            }
            let build_inputs = outputs.iter().flat_map(|output| &output.build_inputs);
            let build_inputs: BTreeSet<usize> = build_inputs
                .filter_map(|path| package_at_path(path))
                .filter(|&input| input != index)
                .collect();

            let package = &mut self.packages[index];
            package.build_depends_on = build_inputs;
            package.depends_on.extend(depends_on);
            package.depends_on.remove(&index);
            package.dependencies_known =
                package.delivered && references_known && interpreters_known;
        }
    }

    pub(super) fn ask_unavailable_store_paths(&mut self) {
        let no_question = self.store_paths_needing_no_question();
        let mut paths_by_store_name: BTreeMap<&str, (BTreeSet<&str>, BTreeSet<usize>)> =
            BTreeMap::new();
        for (index, package) in self.packages.iter().enumerate() {
            let outputs = package.derivation_outputs();
            if !package.delivered || outputs.is_empty() {
                continue;
            }
            let shipped = outputs.iter().filter(|output| output.shipped);
            let shipped_references: HashSet<&str> = shipped
                .flat_map(|output| &output.references)
                .map(|path| store_path_of_file(path))
                .collect();
            for (path, name) in self.needed_store_paths(package) {
                let is_unavailable =
                    self.input.unavailable_paths.contains(path) && !no_question.contains(path);
                let is_missing =
                    shipped_references.contains(path) && !self.belongs_to_delivered_package(path);
                if is_unavailable || is_missing {
                    let (paths, packages) = paths_by_store_name.entry(name).or_default();
                    paths.insert(path);
                    packages.insert(index);
                }
            }
        }

        let questions: Vec<(String, Vec<PackageQuestion>)> = paths_by_store_name
            .into_iter()
            .map(|(name, (paths, packages))| {
                let places = packages.into_iter().map(|package| PackageQuestion {
                    package,
                    question: name.to_owned(),
                });
                let paths: Vec<&str> = paths.into_iter().collect();
                (paths.join("\n"), places.collect())
            })
            .collect();
        for (paths, places) in questions {
            let current = SourceSnapshot {
                text: &paths,
                ..Default::default()
            };
            self.answer_question_and_add_packages(
                &places,
                OpenQuestionKind::SourceUnavailable,
                &current,
            );
        }
    }

    fn needed_store_paths<'s>(&'s self, package: &'s PackageDraft<'_>) -> Vec<(&'s str, &'s str)> {
        let outputs = package.derivation_outputs();
        let linked = outputs.iter().flat_map(|output| {
            output
                .linked_libraries
                .iter()
                .chain(&output.static_packages)
        });
        let own = outputs.iter().map(|output| &output.store_path);
        let interpreters = package.facts.files.iter();
        let interpreters = interpreters.filter_map(|file| file.interpreter.as_deref());
        let references = outputs.iter().flat_map(|output| &output.references);
        let references = references.map(String::as_str).chain(interpreters);

        let mut needed: Vec<(&str, &str)> = references
            .chain(linked.clone().map(String::as_str))
            .filter(|path| path.starts_with(STORE_FOLDER))
            .map(|path| {
                let path = store_path_of_file(path);
                (path, split_store_path(path).1)
            })
            .collect();
        for name in linked.chain(own) {
            let derivation = self.derivation_by_library.get(name.as_str());
            for output in derivation.map_or(&[][..], |&index| &self.derivations[index].outputs) {
                let name = split_store_path(&output.store_path).1;
                let sources = output.source_attributes.values();
                needed.extend(sources.map(|source| (source.as_str(), name)));
                needed.push((&output.store_path, name));
            }
        }
        needed
    }

    fn belongs_to_delivered_package(&self, path: &str) -> bool {
        let package = self.package_by_store_path.get(path);
        package.is_some_and(|&package| self.packages[package].delivered)
    }

    pub(super) fn unfixable_gaps(&self, has_roots: bool) -> Vec<UnfixableGaps> {
        let no_question = self.store_paths_needing_no_question();
        let packages = self.packages.iter().filter(|package| package.delivered);
        let needed: HashSet<&str> = packages
            .flat_map(|package| self.needed_store_paths(package))
            .map(|(path, _)| path)
            .collect();
        let known_programs: HashSet<&str> = self
            .input
            .derivations
            .iter()
            .map(output_group_key)
            .collect();

        let roots = self.input.root_paths.iter();
        let roots = roots
            .filter(|path| !self.belongs_to_delivered_package(path))
            .cloned()
            .map(UnfixableGaps::RootPathWithoutFacts);
        let unavailable = self.input.unavailable_paths.iter();
        let unneeded = unavailable
            .filter(|path| {
                !no_question.contains(path.as_str())
                    && !needed.contains(path.as_str())
                    && !self.input.root_paths.contains(path)
            })
            .cloned()
            .map(UnfixableGaps::UnneededPath);
        let lock_files = self.input.lock_packages.iter();
        let programs = lock_files
            .filter(|(file, _)| !is_flake_lock_file(&file.path))
            .filter_map(|(file, _)| file.program_drv_path.as_deref())
            .filter(|program| !known_programs.contains(program))
            .map(|program| UnfixableGaps::ProgramLockWithoutFacts(program.to_owned()));
        let unread = self.unread_lock_paths.iter().cloned();
        let gaps: BTreeSet<UnfixableGaps> = (!has_roots)
            .then_some(UnfixableGaps::NoRootPackage)
            .into_iter()
            .chain(roots)
            .chain(unneeded)
            .chain(programs)
            .chain(unread.map(UnfixableGaps::ReaderBusy))
            .collect();
        gaps.into_iter().collect()
    }

    fn store_paths_needing_no_question(&self) -> HashSet<&str> {
        let delivered = self.packages.iter().filter(|package| package.delivered);
        let offered = self.offered_library_derivation_indexes();
        let offered = offered.flat_map(|index| &self.derivations[index].outputs);
        delivered
            .flat_map(PackageDraft::derivation_outputs)
            .chain(offered)
            .flat_map(|output| {
                let sources = output.source_attributes.values().map(String::as_str);
                sources.chain([output.store_path.as_str()])
            })
            .collect()
    }

    fn offered_library_derivation_indexes(&self) -> impl Iterator<Item = usize> {
        self.packages
            .iter()
            .filter(|package| {
                let texts = &package.facts.current_texts;
                texts.contents.contains_key(STATIC_LIBRARIES)
            })
            .flat_map(PackageDraft::derivation_outputs)
            .flat_map(|output| {
                output
                    .linked_libraries
                    .iter()
                    .chain(&output.static_packages)
            })
            .filter_map(|name| self.derivation_by_library.get(name.as_str()).copied())
    }

    pub(super) fn build_only_packages(&self) -> Vec<bool> {
        let starts = (0..self.packages.len())
            .filter(|index| self.packages[*index].raises_questions || self.roots.contains(index));
        let is_kept = |index: usize| !self.packages[index].removed;
        let needed_at_runtime = reachable_packages(&self.packages, starts, is_kept, |package| {
            let dependencies = package.depends_on.iter().copied();
            dependencies.filter(|_| package.delivered)
        });
        needed_at_runtime
            .into_iter()
            .map(|needed| !needed)
            .collect()
    }

    pub(super) fn remove_packages_without_content(&mut self) {
        let without_content: Vec<bool> = self
            .packages
            .iter()
            .enumerate()
            .map(|(index, package)| {
                package.facts.is_own_config_output
                    && package.facts.files.is_empty()
                    && !package.contains_binary_archive_or_unreadable()
                    && !package.has_contents
                    && !self.roots.contains(&index)
            })
            .collect();

        for index in 0..self.packages.len() {
            let package = &self.packages[index];
            let needs_removed = package
                .dependency_indexes()
                .any(|package| without_content[package]);
            if without_content[index] || !needs_removed {
                continue;
            }
            let (mut depends_on, replaced) = replace_removed_packages(
                package.depends_on.iter().copied(),
                &without_content,
                |package| self.packages[package].depends_on.iter().copied(),
            );
            let build_inputs = replaced
                .iter()
                .flat_map(|&package| &self.packages[package].build_depends_on);
            let (mut build_depends_on, _) = replace_removed_packages(
                package.build_depends_on.iter().chain(build_inputs).copied(),
                &without_content,
                |package| self.packages[package].dependency_indexes(),
            );
            depends_on.remove(&index);
            build_depends_on.remove(&index);
            let mut replaced = replaced.iter();
            let known = replaced.all(|&package| self.packages[package].dependencies_known);

            let package = &mut self.packages[index];
            package.depends_on = depends_on;
            package.build_depends_on = build_depends_on;
            package.dependencies_known &= known;
        }
        for (package, without_content) in self.packages.iter_mut().zip(without_content) {
            package.removed |= without_content;
        }
    }

    pub(super) fn remove_excluded_packages_and_dependents(&mut self) {
        let excluded: HashSet<usize> = (0..self.packages.len())
            .filter(|&index| {
                let facts = &self.packages[index].facts;
                !self.packages[index].removed
                    && self
                        .answers
                        .applying(
                            &facts.answer_key,
                            AnswerField::Included,
                            &facts.current_texts,
                        )
                        .is_some_and(|answer| answer.value == false)
            })
            .collect();
        if excluded.is_empty() {
            return;
        }

        let below_excluded = reachable_packages(
            &self.packages,
            excluded.iter().copied(),
            |_| true,
            |package| package.dependency_indexes(),
        );
        let starts = (0..self.packages.len())
            .filter(|index| !below_excluded[*index] || self.roots.contains(index));
        let kept = reachable_packages(
            &self.packages,
            starts,
            |index| !excluded.contains(&index),
            |package| package.dependency_indexes(),
        );
        for (package, kept) in self.packages.iter_mut().zip(kept) {
            package.removed |= !kept;
        }
    }
}
