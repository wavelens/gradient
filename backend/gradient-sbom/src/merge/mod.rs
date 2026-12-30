/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod compiled_program_queries;
mod content_answer_suggestions;
mod contents;
mod covered_ecosystems;
mod creator;
mod dependencies;
mod files;
mod license;
mod nixos_file_suggestions;
mod package_merge;
mod package_url;
mod packages;
mod product_facts;
mod same_source_values;
#[cfg(test)]
pub(crate) mod tests;
mod version;

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ops::Range;

use serde::Serialize;

pub(crate) use self::compiled_program_queries::program_path_from_list;
use self::contents::{OpenContentsQuestion, PackageEntryIndex, PackageQuestion};
pub use self::covered_ecosystems::{
    CoveredEcosystems, DELIVERED_DOC_TEST_WEB_FILES_ECOSYSTEM, UNKNOWN_ECOSYSTEM,
    VENDORED_C_ECOSYSTEM, WEB_FILES_ECOSYSTEM, detect_lockfile_ecosystem, is_archive_file,
    is_non_product_folder, is_web_file,
};
pub use self::creator::{
    contact_from_answer, registry_address_from_answer, repository_owner_and_path,
};
pub(crate) use self::dependencies::{STORE_FOLDER, top_level_packages};
use self::files::ExecutableArchivePatterns;
pub(crate) use self::files::{
    is_binary, last_path_part, linked_library_name, split_store_path, store_path_of_file,
};
use self::packages::{
    DerivationOutputs, PackageDraft, PackageList, PackageSource,
    collect_package_facts_from_outputs, group_facts_by_derivation,
};
pub(crate) use self::product_facts::with_product_source;
use self::same_source_values::SourceValueLookup;
use crate::answers::{
    ADDED_INSIDE, ADDED_NOT_DELIVERED, AnswerField, AnswerLookup, AnswerLookupResult,
    PRODUCT_ANSWER_KEY, PackageCurrentTexts, PackageFieldOverride, parse_added_packages,
};
use crate::input::{LockFilePackage, LockFileReadResult, MergeSbomInput};
use crate::model::{BillOfMaterials, OpenQuestionKind};

pub fn merge_sbom_inputs(input: &MergeSbomInput) -> BillOfMaterials {
    let mut state = MergeState::new(input);
    state.merge_program_packages();
    state.ask_unavailable_store_paths();
    state.add_reference_and_interpreter_dependencies();
    state.share_places_by_version();
    state.add_typed_packages();
    state.share_places_by_version();
    state.remove_packages_without_content();
    state.remove_excluded_packages_and_dependents();
    state.suggest_missing_answers();
    state.into_bill_of_materials()
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct LockFileWithoutPackages<'a> {
    path: &'a str,
    program_drv_path: Option<&'a str>,
    reason: &'static str,
}

/// Store path of the source, path of the lock file inside the source and checksum of the lock file.
type SourceLockFileKey<'a> = (&'a str, &'a str, &'a str);

struct MergeState<'a> {
    input: &'a MergeSbomInput,
    answers: AnswerLookup<'a>,
    patterns: ExecutableArchivePatterns<'a>,
    source_values: SourceValueLookup<'a>,
    derivations: Vec<DerivationOutputs<'a>>,
    derivation_by_library: HashMap<&'a str, usize>,
    packages: Vec<PackageDraft<'a>>,
    packages_to_check: VecDeque<usize>,
    package_by_store_path: HashMap<&'a str, usize>,
    package_by_derivation: HashMap<&'a str, usize>,
    package_by_library: HashMap<String, usize>,
    package_by_compiler: HashMap<String, usize>,
    packages_by_source_lock_hash: HashMap<SourceLockFileKey<'a>, Vec<usize>>,
    roots: BTreeSet<usize>,
    questions: Vec<OpenContentsQuestion>,
    unread_lock_paths: BTreeSet<String>,
    timed_out_lock_paths: BTreeSet<String>,
    lock_files_without_packages: BTreeSet<LockFileWithoutPackages<'a>>,
    is_needed_software_answered: bool,
}

impl<'a> MergeState<'a> {
    fn new(input: &'a MergeSbomInput) -> Self {
        let patterns = ExecutableArchivePatterns::new(&input.file_patterns);
        let derivations = group_facts_by_derivation(&input.derivations);
        let source_values = SourceValueLookup::new(&input.derivations);
        let mut packages = Vec::new();
        let mut package_by_store_path = HashMap::new();
        let mut package_by_derivation = HashMap::new();
        for group in &derivations {
            let shipped = group.shipped_outputs();
            let is_shipped = !shipped.outputs.is_empty();
            let outputs = match (is_shipped, input.include_build_dependencies) {
                (true, _) => shipped,
                (false, true) => group.clone(),
                (false, false) => continue,
            };
            for output in &outputs.outputs {
                package_by_store_path
                    .entry(output.store_path.as_str())
                    .or_insert(packages.len());
            }
            package_by_derivation.insert(group.key(), packages.len());
            let facts =
                collect_package_facts_from_outputs(&outputs, input, &patterns, &source_values);
            packages.push(PackageDraft {
                derivation: Some(outputs),
                delivered: is_shipped,
                raises_questions: is_shipped,
                ..PackageDraft::from_facts(facts)
            });
        }

        let roots: BTreeSet<usize> = input
            .root_paths
            .iter()
            .filter_map(|path| package_by_store_path.get(path.as_str()).copied())
            .collect();
        let packages_to_check = (0..packages.len())
            .filter(|&index| packages[index].raises_questions)
            .collect();

        Self {
            input,
            answers: AnswerLookup::new(&input.overrides),
            patterns,
            source_values,
            derivation_by_library: index_derivation_outputs(&derivations),
            derivations,
            packages,
            packages_to_check,
            package_by_store_path,
            package_by_derivation,
            package_by_library: HashMap::new(),
            package_by_compiler: HashMap::new(),
            packages_by_source_lock_hash: HashMap::new(),
            roots,
            questions: Vec::new(),
            unread_lock_paths: BTreeSet::new(),
            timed_out_lock_paths: BTreeSet::new(),
            lock_files_without_packages: BTreeSet::new(),
            is_needed_software_answered: false,
        }
    }

    fn add_typed_packages(&mut self) {
        let mut added_by_answer: HashMap<*const PackageFieldOverride, Range<usize>> =
            HashMap::new();
        for question in [ADDED_INSIDE, ADDED_NOT_DELIVERED] {
            let Some((answer, packages, _)) = self.find_answer_with_added_packages(
                PRODUCT_ANSWER_KEY,
                question,
                &Default::default(),
            ) else {
                continue;
            };
            let Some(packages) = packages else {
                continue;
            };
            let owner = self.owner_for_added_packages(question);
            let added = self.add_answer_packages(answer, packages, question, &owner);
            match question {
                ADDED_INSIDE => self.roots.extend(added.clone()),
                _ => self.is_needed_software_answered = true,
            }
            added_by_answer.insert(answer, added);
        }

        let mut index = 0;
        while index < self.packages.len() {
            for question in [ADDED_INSIDE, ADDED_NOT_DELIVERED] {
                let facts = &self.packages[index].facts;
                if !self.packages[index].raises_questions {
                    continue;
                }
                let Some((answer, packages, is_outdated)) = self.find_answer_with_added_packages(
                    &facts.answer_key,
                    question,
                    &facts.current_texts,
                ) else {
                    continue;
                };
                let place = PackageQuestion {
                    package: index,
                    question: question.to_owned(),
                };
                let is_inside = question == ADDED_INSIDE;
                let missing = packages
                    .as_ref()
                    .filter(|_| is_inside)
                    .map(|packages| PackageEntryIndex::new(packages).missing_dependencies())
                    .unwrap_or_default();
                let is_incomplete = packages.is_none() || !missing.is_empty();
                let added = match (added_by_answer.get(&std::ptr::from_ref(answer)), packages) {
                    (Some(added), _) => added.clone(),
                    (None, None) => 0..0,
                    (None, Some(packages)) => {
                        let owner = self.create_package_owners(std::slice::from_ref(&place));
                        let added = self.add_answer_packages(answer, packages, question, &owner);
                        added_by_answer.insert(answer, added.clone());
                        added
                    }
                };
                let others = added.filter(|&added| added != index);
                self.packages[index].depends_on.extend(others);
                self.packages[index].has_contents = true;
                if is_incomplete || is_outdated && is_inside {
                    self.record_contents_question(OpenContentsQuestion {
                        places: vec![place],
                        kind: OpenQuestionKind::AddedPackagesNeedReview,
                        field: AnswerField::AddedPackages,
                        suggestions: vec![answer.make_answer_first_suggestion()],
                        missing_dependency_names: missing,
                        part_unknown: is_incomplete && is_inside,
                    });
                }
            }
            index += 1;
        }
    }

    pub(super) fn find_answer_with_added_packages(
        &self,
        answer_key: &str,
        question: &str,
        texts: &PackageCurrentTexts,
    ) -> Option<(&'a PackageFieldOverride, Option<Vec<LockFilePackage>>, bool)> {
        let found = self.answers.find(
            answer_key,
            AnswerField::AddedPackages,
            Some(question),
            texts,
        );
        let (answer, is_outdated) = match found {
            AnswerLookupResult::Applies(answer) => (answer, false),
            AnswerLookupResult::Outdated(answer) => (answer, true),
            AnswerLookupResult::None => return None,
        };
        Some((answer, parse_added_packages(&answer.value), is_outdated))
    }

    fn add_answer_packages(
        &mut self,
        answer: &PackageFieldOverride,
        packages: Vec<LockFilePackage>,
        question: &str,
        owner: &PackageList,
    ) -> Range<usize> {
        let read = LockFileReadResult {
            packages,
            ..Default::default()
        };
        let added =
            self.add_packages_with_dependencies(&read, &PackageSource::Answer(answer), owner);
        for index in added.clone() {
            self.packages[index].delivered = question == ADDED_INSIDE;
        }
        added
    }

    fn owner_for_added_packages(&self, question: &str) -> PackageList {
        let root = self
            .roots
            .first()
            .map(|&package| &self.packages[package].facts);
        PackageList {
            places: [format!("{PRODUCT_ANSWER_KEY} {question}")].into(),
            store_hash: root.map(|root| root.store_hash.clone()).unwrap_or_default(),
            first_stored: root.map(|root| root.first_stored).unwrap_or_default(),
        }
    }
}

fn index_derivation_outputs<'a>(derivations: &[DerivationOutputs<'a>]) -> HashMap<&'a str, usize> {
    let mut by_name = HashMap::new();
    for is_shipped in [false, true] {
        for (index, group) in derivations.iter().enumerate() {
            if group.outputs.iter().any(|output| output.shipped) != is_shipped {
                continue;
            }
            for output in &group.outputs {
                let names = [
                    output.store_path.as_str(),
                    split_store_path(&output.store_path).1,
                    output.pname.as_str(),
                ];
                for name in names {
                    by_name.entry(name).or_insert(index);
                }
            }
        }
    }
    by_name
}
