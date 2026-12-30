/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet};
use std::mem;

use serde_json::json;

use super::MergeState;
use super::compiled_program_queries::undelivered_windows_programs;
use super::contents::PackageQuestion;
use super::covered_ecosystems::{
    DELIVERED_DOC_TEST_WEB_FILES_ECOSYSTEM, PackageLanguageUse, UNKNOWN_ECOSYSTEM,
    WEB_FILES_ECOSYSTEM, detect_lockfile_ecosystem, first_auxiliary_folder_name,
    package_has_file_for_ecosystem, package_language_use, uses_dependency_attribute,
};
use super::files::{last_path_part, output_name, split_store_path};
use super::packages::{normalize_package_name, package_name_without_version};
use crate::answers::{
    AnswerField, FOUND_IN_DOC_AND_TEST_FOLDERS, FOUND_IN_SOURCE_AND_BUILD_INPUTS,
    FOUND_IN_WINDOWS_PROGRAMS, LOCK_FILE_QUESTION_PREFIX, STATIC_PROGRAM_REASON,
};
use crate::input::{DerivationFacts, LockFileReadResult};
use crate::lock_files::downloaded_package_ecosystem;
use crate::model::{LicenseOrCreatorSuggestion, OpenQuestionKind};

const NO_OTHER_PACKAGES: &str = "no_other_packages";
const WINDOWS_PROGRAM_ECOSYSTEM: &str = "nuget";
const C_LIBRARY_FILE_PREFIX: &str = "libc.";
const PATCH_AND_SIGNATURE_FILE_ENDINGS: [&str; 6] =
    [".asc", ".diff", ".minisig", ".patch", ".sig", ".sign"];
const SCRIPT_AND_CONFIG_ENDINGS_SAFE_IN_RECIPE: [&str; 5] =
    [".bash", ".conf", ".pl", ".sh", ".xsl"];
const DOWNLOADED_PACKAGE_FOLDER_ECOSYSTEMS: [(&str, &str); 12] = [
    ("cargo-deps", "cargo"),
    ("composer-repository", "composer"),
    ("go-modules", "golang"),
    ("gradle-deps", "maven"),
    ("maven-deps", "maven"),
    ("node-modules", "npm"),
    ("npm-deps", "npm"),
    ("nuget", "nuget"),
    ("offline", "npm"),
    ("vendor", "cargo"),
    ("vendor", "composer"),
    ("vendor", "golang"),
];
const LANGUAGE_PREFIXES: [&str; 4] = ["lua", "perl", "python", "ruby"];
const PROGRAM_FOLDERS: [&str; 3] = ["bin", "libexec", "sbin"];

impl MergeState<'_> {
    pub(super) fn suggest_missing_answers(&mut self) {
        let mut questions = mem::take(&mut self.questions);
        for open in &mut questions {
            if open.field == AnswerField::Contents && open.suggestions.is_empty() {
                let suggestion = self.suggest_answer(&open.places, &open.kind);
                open.suggestions.extend(suggestion);
            }
        }
        self.questions = questions;
    }

    pub(super) fn lock_ecosystem_packages_present(&self, package: usize, path: &str) -> bool {
        let Some(ecosystem) = detect_lockfile_ecosystem(path) else {
            return false;
        };
        let mut outputs = self.packages[package].derivation_outputs().iter();
        outputs.any(|output| {
            let in_sources = output.ecosystems_for_all_sources(path);
            let mut in_output = output.output_ecosystems.iter().flatten();
            let mut attributes = output.source_attributes.keys();
            in_sources.is_some_and(|found| found.contains(ecosystem))
                || in_output.any(|name| name == ecosystem)
                || attributes.any(|attribute| {
                    let name = attribute.split(['/', '.']).next().unwrap_or(attribute);
                    downloaded_package_ecosystem(name) == Some(ecosystem)
                })
        })
    }

    fn suggest_answer(
        &self,
        places: &[PackageQuestion],
        kind: &OpenQuestionKind,
    ) -> Option<LicenseOrCreatorSuggestion> {
        match kind {
            OpenQuestionKind::StaticLibrariesLinked { libraries, .. } => places
                .iter()
                .all(|place| self.has_only_build_environment_libraries(place.package))
                .then(|| LicenseOrCreatorSuggestion {
                    value: json!({ "libraries": libraries }).to_string(),
                    found_in: STATIC_PROGRAM_REASON.to_owned(),
                    confidence: None,
                }),
            OpenQuestionKind::SubfolderLockFileListsProgram | OpenQuestionKind::UnknownLockFile => {
                let evidence = places.iter().map(|place| {
                    let path = place.question.strip_prefix(LOCK_FILE_QUESTION_PREFIX);
                    let path = path.unwrap_or(&place.question);
                    self.evidence_no_locked_package_is_delivered(place.package, path)
                });
                suggest_no_other_packages(evidence.collect::<Option<_>>()?)
            }
            OpenQuestionKind::RemainingSourceFolderFiles {
                lock_files,
                programs,
                lock_file_paths,
                program_paths,
            } if lock_file_paths.len() == *lock_files && program_paths.len() == *programs => {
                let mut evidence = BTreeSet::new();
                for place in places {
                    for path in lock_file_paths {
                        let package = place.package;
                        evidence
                            .insert(self.evidence_no_locked_package_is_delivered(package, path)?);
                    }
                }
                for place in places {
                    evidence
                        .extend(self.undelivered_program_evidence(place.package, program_paths)?);
                }
                suggest_no_other_packages(evidence)
            }
            _ => None,
        }
    }

    fn evidence_no_locked_package_is_delivered<'p>(
        &self,
        package: usize,
        path: &'p str,
    ) -> Option<(&'static str, Option<&'p str>)> {
        let draft = &self.packages[package];
        let (attribute, inside) = path.split_once(['/', '!'])?;
        let ecosystem = detect_lockfile_ecosystem(path);
        let outputs = draft.derivation_outputs();
        let drv_path = &outputs.first()?.drv_path;
        let mut lock_files = self.input.lock_packages.iter();
        let listed =
            lock_files.find(|(file, _)| file.path == path && file.program_drv_path == *drv_path);
        let listed = listed.and_then(|(_, read)| read.as_ref().ok());
        let output_can_be_suggested = |output: &&DerivationFacts| {
            let in_output = output.output_ecosystems.as_ref();
            output.drv_path.is_some()
                && !output.unreadable
                && !output.read_stopped_at_size_limit
                && !output.is_fixed_output
                && output.source_attributes.contains_key(attribute)
                && output_name(output) != attribute
                && !ecosystems_may_match_lock_file(in_output, ecosystem)
                && !build_folder_at_or_below_lock_folder(output.build_folders.as_deref(), inside)
        };
        if draft.facts.is_built_from_task_source
            || package_has_file_for_ecosystem(draft, ecosystem)
            || !outputs.iter().all(output_can_be_suggested)
        {
            return None;
        }
        let build_could_not_get_packages = |output: &&DerivationFacts| {
            let mut in_sources = output.ecosystems_for_all_sources(path);
            if let Some(ecosystems) = &mut in_sources {
                ecosystems.remove(DELIVERED_DOC_TEST_WEB_FILES_ECOSYSTEM);
            }
            !ecosystems_may_match_lock_file(in_sources, ecosystem)
                && !uses_dependency_attribute(output)
                && !input_may_supply_locked_packages(output, ecosystem, listed)
        };
        if outputs.iter().all(build_could_not_get_packages) {
            return Some((FOUND_IN_SOURCE_AND_BUILD_INPUTS, None));
        }
        let folder = first_auxiliary_folder_name(inside)?;
        let may_deliver_packages = self.lock_ecosystem_packages_present(package, path)
            || (outputs.iter())
                .any(|output| has_downloaded_package_folder_input(output, ecosystem))
            || ecosystem
                .filter(|name| matches!(*name, "cargo" | "golang"))
                .is_some_and(|name| {
                    package_language_use(draft, name) != PackageLanguageUse::Unused
                });
        (outputs_build_outside_auxiliary_folders(outputs) && !may_deliver_packages)
            .then_some((FOUND_IN_DOC_AND_TEST_FOLDERS, Some(folder)))
    }

    fn undelivered_program_evidence<'p>(
        &self,
        package: usize,
        program_paths: &'p [String],
    ) -> Option<BTreeSet<(&'static str, Option<&'p str>)>> {
        let package = &self.packages[package];
        let outputs = package.derivation_outputs();
        let is_built_outside = outputs_build_outside_auxiliary_folders(outputs);
        if package.facts.is_built_from_task_source {
            return None;
        }
        let was_read = outputs.iter().all(|output| {
            output.drv_path.is_some() && !output.unreadable && !output.read_stopped_at_size_limit
        });
        let may_contain_windows_program = !was_read
            || (outputs.iter()).any(|output| output.may_contain_windows_program)
            || package_has_file_for_ecosystem(package, Some(WINDOWS_PROGRAM_ECOSYSTEM));
        let windows_programs = match may_contain_windows_program {
            true => BTreeSet::new(),
            false => undelivered_windows_programs(package),
        };
        let mut evidence = BTreeSet::new();
        for path in program_paths {
            let (attribute, inside) = path.split_once(['/', '!'])?;
            let is_delivered = outputs
                .iter()
                .any(|output| output_name(output) == attribute);
            let is_in_source = outputs
                .iter()
                .any(|output| output.source_attributes.contains_key(attribute));
            if is_delivered || !is_in_source {
                return None;
            }
            match first_auxiliary_folder_name(inside).filter(|_| is_built_outside) {
                Some(folder) => evidence.insert((FOUND_IN_DOC_AND_TEST_FOLDERS, Some(folder))),
                None if windows_programs.contains(path.as_str()) => {
                    evidence.insert((FOUND_IN_WINDOWS_PROGRAMS, None))
                }
                None => return None,
            };
        }
        Some(evidence)
    }

    fn has_only_build_environment_libraries(&self, package: usize) -> bool {
        let outputs = self.packages[package].derivation_outputs();
        let mut programs = outputs.iter().flat_map(|output| &output.files);
        outputs
            .iter()
            .all(|output| output.linked_libraries.is_empty())
            && programs.all(|file| {
                let is_in_program_folder = (file.path.split_once('/'))
                    .is_some_and(|(folder, _)| PROGRAM_FOLDERS.contains(&folder));
                !last_path_part(&file.path).starts_with(C_LIBRARY_FILE_PREFIX)
                    && (!file.static_binary || file.path.is_empty() || is_in_program_folder)
            })
    }
}

impl DerivationFacts {
    fn ecosystems_for_all_sources(&self, lock_file: &str) -> Option<BTreeSet<&str>> {
        let sources = self.main_and_additional_ecosystems_by_source.as_ref()?;
        let own_source = lock_file.split(['/', '!']).next();
        let ecosystems = sources.iter().flat_map(|(attribute, found)| {
            let is_first_download = !attribute.starts_with("srcs.") || attribute == "srcs.0";
            if own_source == Some(attribute) && is_first_download {
                &found.main_source_ecosystems
            } else {
                &found.other_source_ecosystems
            }
        });
        Some(ecosystems.map(String::as_str).collect())
    }
}

fn suggest_no_other_packages(
    evidence: BTreeSet<(&str, Option<&str>)>,
) -> Option<LicenseOrCreatorSuggestion> {
    let mut folders_by_reason: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (reason, folder) in evidence {
        folders_by_reason.entry(reason).or_default().extend(folder);
    }
    let evidence = folders_by_reason.into_iter().rev();
    let evidence = evidence.map(|(reason, folders)| match folders.is_empty() {
        true => reason.to_owned(),
        false => format!("{reason}: {}", folders.join(", ")),
    });
    let evidence: Vec<String> = evidence.collect();
    (!evidence.is_empty()).then(|| LicenseOrCreatorSuggestion {
        value: NO_OTHER_PACKAGES.to_owned(),
        found_in: evidence.join("; "),
        confidence: None,
    })
}

fn ecosystems_may_match_lock_file(
    found: Option<impl IntoIterator<Item = impl AsRef<str>>>,
    lock_file_ecosystem: Option<&str>,
) -> bool {
    let web_files = [WEB_FILES_ECOSYSTEM, DELIVERED_DOC_TEST_WEB_FILES_ECOSYSTEM];
    let may_match = |name: &str| match lock_file_ecosystem {
        None => true,
        Some("npm") if web_files.contains(&name) => true,
        Some(ecosystem) => name == UNKNOWN_ECOSYSTEM || name == ecosystem,
    };
    found.is_none_or(|found| found.into_iter().any(|name| may_match(name.as_ref())))
}

fn build_folder_at_or_below_lock_folder(build_folders: Option<&str>, lock_file: &str) -> bool {
    let Some(build_folders) = build_folders else {
        return true;
    };
    let folder = lock_file.rsplit_once('/').map_or("", |(folder, _)| folder);
    let folder = last_path_part(folder);
    let mut build_folders = build_folders
        .split(['\n', '/'])
        .filter(|name| !matches!(*name, "" | "."));
    build_folders.any(|name| folder.is_empty() || name == folder)
}

fn outputs_build_outside_auxiliary_folders(outputs: &[&DerivationFacts]) -> bool {
    outputs.iter().all(|output| {
        let folders = output.build_folders.as_deref();
        folders.is_some_and(|folders| {
            let mut folders = folders.lines();
            folders.all(|folder| {
                let folder = format!("{}/", folder.trim_start_matches('/'));
                first_auxiliary_folder_name(&folder).is_none()
            })
        })
    })
}

fn has_downloaded_package_folder_input(output: &DerivationFacts, ecosystem: Option<&str>) -> bool {
    let direct = output.build_input_names.iter().flatten();
    let mut inputs = direct.chain(&output.second_level_build_input_names);
    inputs.any(|name| is_downloaded_package_folder(name, ecosystem))
}

fn is_downloaded_package_folder(input_name: &str, lock_file_ecosystem: Option<&str>) -> bool {
    let name = normalize_package_name(input_name);
    let mut folders = DOWNLOADED_PACKAGE_FOLDER_ECOSYSTEMS
        .iter()
        .filter(|(folder, _)| name.contains(folder))
        .peekable();
    match folders.peek() {
        _ if input_name.ends_with(".sh") => false,
        None => name.split('-').any(|word| word == "deps"),
        Some(_) => folders.any(|(_, ecosystem)| {
            lock_file_ecosystem.is_none_or(|expected| expected == *ecosystem)
        }),
    }
}

fn is_patch_or_signature(name: &str) -> bool {
    let name = name.split('?').next().unwrap_or(name);
    let mut endings = PATCH_AND_SIGNATURE_FILE_ENDINGS.iter();
    endings.any(|ending| name.ends_with(ending))
}

fn recipe_file_may_add_lock_file_language_packages(name: &str, ecosystem: Option<&str>) -> bool {
    let mut endings = SCRIPT_AND_CONFIG_ENDINGS_SAFE_IN_RECIPE.iter();
    let is_python_unrelated =
        name.ends_with(".py") && ecosystem.is_some_and(|ecosystem| ecosystem != "pypi");
    !is_python_unrelated
        && !is_patch_or_signature(name)
        && !endings.any(|ending| name.ends_with(ending))
}

fn input_may_supply_locked_packages(
    output: &DerivationFacts,
    ecosystem: Option<&str>,
    listed: Option<&LockFileReadResult>,
) -> bool {
    let (Some(inputs), Some(recipe), Some(downloads)) = (
        &output.build_input_names,
        &output.recipe_folder_entry_names,
        &output.download_and_result_names,
    ) else {
        return true;
    };
    let mut recipe = recipe.iter();
    if recipe.any(|name| recipe_file_may_add_lock_file_language_packages(name, ecosystem))
        || !downloads.iter().all(|name| is_patch_or_signature(name))
        || has_downloaded_package_folder_input(output, ecosystem)
    {
        return true;
    }
    let may_list_python_packages = ecosystem.is_none_or(|ecosystem| ecosystem == "pypi");
    let listed = listed.map(|read| {
        let names = read.packages.iter();
        names.map(|package| normalize_package_name(&package.name))
    });
    let listed: Option<BTreeSet<String>> = listed.map(Iterator::collect);
    if listed.is_none() && ecosystem == Some("pypi") {
        return true;
    }
    let shipped = output
        .references
        .iter()
        .map(|path| split_store_path(path).1);
    let mut inputs = inputs.iter().map(String::as_str).chain(shipped);
    inputs.any(|input| {
        let name = package_name_without_version(input, None);
        let language_and_name = name.split_once('-').filter(|(language, _)| {
            let mut languages = LANGUAGE_PREFIXES.iter();
            languages.any(|prefix| language.starts_with(prefix))
        });
        let is_python_library =
            language_and_name.is_some_and(|(language, _)| language.starts_with("python"));
        let is_python_environment = input.starts_with("python") && input.ends_with("-env");
        let name = normalize_package_name(language_and_name.map_or(name, |(_, name)| name));
        let may_be_listed = may_list_python_packages && is_python_library;
        is_downloaded_package_folder(input, None)
            || may_list_python_packages && is_python_environment
            || (listed.as_ref()).map_or(may_be_listed, |listed| listed.contains(&name))
    })
}
