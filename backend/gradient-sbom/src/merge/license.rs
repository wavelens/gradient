/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap, HashSet};

use super::packages::{PackageFacts, group_facts_by_derivation};
use super::same_source_values::source_store_path;
use crate::address::strip_secrets_from_address;
use crate::answers::{AnswerField, AnswerLookup, AnswerLookupResult, PackageFieldOverride};
use crate::input::{LicenseFile, ManifestFile, MergeSbomInput};
use crate::license::common_license_spdx_id;
use crate::model::{CustomLicense, LicenseOrCreatorSuggestion, ValueSource, ValueWithSource};
use crate::{DetectedLicense, LicenseExpression, NixMetaLicense};

#[derive(Debug, Clone, Default)]
pub(super) struct PackageLicense {
    pub(super) found: Option<ValueWithSource<LicenseExpression>>,
    suggested_licenses: Vec<LicenseOrCreatorSuggestion>,
    files: Vec<LicenseFile>,
}

impl PackageLicense {
    pub(super) fn from_metadata_and_files(
        license: &NixMetaLicense,
        manifests: &[&ManifestFile],
        files: Vec<LicenseFile>,
        custom_licenses: &[CustomLicense],
    ) -> Self {
        let mut found: Vec<ValueWithSource<LicenseExpression>> = Vec::new();
        let mut unknown = Vec::new();
        for manifest in manifests {
            let source = ValueSource::Manifest {
                path: manifest.path.clone(),
            };
            let text = manifest.package.license.as_deref();
            let stated =
                Self::from_lock_entry(text, source, &manifest.path, Vec::new(), custom_licenses);
            found.extend(stated.found);
            unknown.extend(stated.suggested_licenses);
        }
        let nixpkgs = ValueSource::Nixpkgs;
        let manifests_match_nixpkgs_licenses = |list: &LicenseExpression| {
            let mut stated = found.iter();
            !found.is_empty() && stated.all(|stated| stated.value.same_license_set(list))
        };
        match license {
            NixMetaLicense::LicenseList(list) if manifests_match_nixpkgs_licenses(list) => {}
            NixMetaLicense::Expression(license) | NixMetaLicense::LicenseList(license)
                if !all_license_texts_known(license, custom_licenses) =>
            {
                unknown.push(suggestion_from_text_and_source(
                    &license.to_string(),
                    nixpkgs.source_label(),
                ));
            }
            NixMetaLicense::Expression(license) | NixMetaLicense::LicenseList(license) => found
                .push(ValueWithSource {
                    value: license.clone(),
                    source: nixpkgs,
                }),
            NixMetaLicense::NameOnly(name) => unknown.push(suggestion_from_text_and_source(
                name,
                nixpkgs.source_label(),
            )),
            NixMetaLicense::SuggestedFromPackage { license, pname } if found.is_empty() => {
                let found_in = nixpkgs_package_label(pname);
                unknown.push(suggestion_from_text_and_source(license, &found_in));
            }
            NixMetaLicense::SuggestedFromPackage { .. } | NixMetaLicense::Missing => {}
        }
        let agree = found.iter().all(|other| other.value == found[0].value);
        let files = sort_and_dedup_by_depth(files);
        if agree && (unknown.is_empty() || found.is_empty()) {
            return Self {
                found: found.into_iter().next(),
                suggested_licenses: unknown,
                files,
            };
        }
        let mut known = HashSet::new();
        found.retain(|stated| known.insert(stated.value.clone()));
        let stated = found.iter().map(|stated| {
            let found_in = stated.source.source_label();
            suggestion_from_text_and_source(&stated.value.to_string(), found_in)
        });
        Self {
            found: None,
            suggested_licenses: stated.chain(unknown).collect(),
            files,
        }
    }

    pub(super) fn from_lock_entry(
        text: Option<&str>,
        source: ValueSource,
        found_in: &str,
        files: Vec<LicenseFile>,
        custom_licenses: &[CustomLicense],
    ) -> Self {
        let text = text.map(str::trim).filter(|text| !text.is_empty());
        let found =
            text.and_then(|text| parse_license_expression_from_source(text, custom_licenses));
        let unknown = text.filter(|_| found.is_none());
        let suggested_licenses = unknown
            .map(|text| suggestion_from_text_and_source(text, found_in))
            .into_iter()
            .collect();
        Self {
            found: found.map(|value| ValueWithSource { value, source }),
            suggested_licenses,
            files: sort_and_dedup_by_depth(files),
        }
    }

    pub(super) fn license_text(&self) -> String {
        let names = self.suggested_licenses.iter();
        let mut lines: Vec<&str> = names.map(|name| name.value.as_str()).collect();
        if !self.files.is_empty() {
            if !self.has_different_licenses() {
                lines.clear();
            }
            lines.extend(self.min_depth_license_hash());
        }
        match &self.found {
            Some(found) if lines.is_empty() => found.value.to_string(),
            _ => lines.join("\n"),
        }
    }

    fn has_different_licenses(&self) -> bool {
        self.suggested_licenses.len() > 1
    }

    pub(super) fn has_declared_license(&self) -> bool {
        self.found.is_some() || !self.suggested_licenses.is_empty()
    }

    pub(super) fn has_license_file(&self) -> bool {
        !self.files.is_empty()
    }

    pub(super) fn root_license_path(&self) -> Option<&str> {
        self.files.first().map(|file| file.path.as_str())
    }

    fn is_license_in_subfolder(&self, file: &LicenseFile) -> bool {
        self.root_license_path()
            .is_some_and(|top| parent_folder_count(&file.path) > parent_folder_count(top))
    }

    pub(super) fn root_license_files(&self) -> impl Iterator<Item = &LicenseFile> {
        let mut known = HashSet::new();
        self.files
            .iter()
            .filter(|file| !self.is_license_in_subfolder(file))
            .filter(move |file| known.insert(&file.sha256))
    }

    fn min_depth_license_hash(&self) -> BTreeSet<&str> {
        self.root_license_files()
            .map(|file| file.sha256.as_str())
            .collect()
    }

    fn license_suggestions(&self) -> Vec<LicenseOrCreatorSuggestion> {
        let mut known = HashSet::new();
        let mut top_or_subfolder_license_suggestions = |in_subfolder: bool| {
            let mut suggestions = Vec::new();
            for file in &self.files {
                if self.is_license_in_subfolder(file) == in_subfolder
                    && let Some((license, confidence)) = &file.detected
                    && known.insert(license)
                {
                    suggestions.push(LicenseOrCreatorSuggestion {
                        value: license.to_string(),
                        found_in: if in_subfolder {
                            format!("license file of a subfolder: {}", file.path)
                        } else {
                            file.path.clone()
                        },
                        confidence: Some(*confidence),
                    });
                }
            }
            suggestions
        };
        let stated = self.suggested_licenses.iter().cloned();
        let mut suggestions: Vec<_> = stated.map(suggestion_with_spdx_id).collect();
        suggestions.extend(top_or_subfolder_license_suggestions(false));
        suggestions.extend(top_or_subfolder_license_suggestions(true));
        suggestions
    }
}

impl MergeSbomInput {
    pub fn collect_license_file_checksums_for_recheck(&self) -> BTreeSet<&str> {
        let license_answers = self
            .overrides
            .iter()
            .filter(|answer| answer.field == AnswerField::License);
        let answered: HashSet<&str> = license_answers
            .filter_map(|answer| Some(answer.answer_key.split_once(':')?.1))
            .collect();

        let sources_with_license: HashSet<&str> = self
            .derivations
            .iter()
            .filter(|output| {
                matches!(
                    output.nix_license,
                    NixMetaLicense::Expression(_) | NixMetaLicense::LicenseList(_)
                )
            })
            .filter_map(source_store_path)
            .collect();
        let mut files: Vec<&LicenseFile> = Vec::new();
        for package in group_facts_by_derivation(&self.derivations) {
            let license = PackageLicense::from_metadata_and_files(
                package.nixpkgs_license(),
                &package.find_matching_manifests(self),
                Vec::new(),
                &self.custom_licenses,
            );
            if license.found.is_none() || answered.contains(package.package_name().as_str()) {
                files.extend(
                    package
                        .outputs
                        .iter()
                        .flat_map(|output| &output.license_files),
                );
                let outputs = package.outputs.into_iter().filter(|output| {
                    let source = source_store_path(output);
                    source.is_some_and(|source| sources_with_license.contains(source))
                });
                let in_sources = outputs.flat_map(|output| &output.source_tree_license_files);
                files.extend(in_sources.flatten().filter(|file| !file.sha256.is_empty()));
            }
        }
        let lock_files = self.lock_packages.iter();
        for package in lock_files.flat_map(|(_, read)| read.iter().flat_map(|read| &read.packages))
        {
            let is_known = || {
                let license = package.license.as_deref().map(str::trim);
                license.is_some_and(|text| {
                    parse_license_expression_from_source(text, &self.custom_licenses).is_some()
                })
            };
            let needs_check = !package.license_files.is_empty()
                && (answered.contains(package.name.as_str()) || !is_known());
            if needs_check {
                files.extend(&package.license_files);
            }
        }
        files.into_iter().map(|file| file.sha256.as_str()).collect()
    }

    pub fn apply_detected_licenses(&mut self, detected: &HashMap<String, DetectedLicense>) {
        let of_derivations = self.derivations.iter_mut().flat_map(|output| {
            let in_source = output.source_tree_license_files.iter_mut().flatten();
            in_source.chain(&mut output.license_files)
        });
        let of_lock_files = self
            .lock_packages
            .iter_mut()
            .filter_map(|(_, read)| read.as_mut().ok())
            .flat_map(|read| &mut read.packages)
            .flat_map(|package| &mut package.license_files);
        for file in of_derivations.chain(of_lock_files) {
            file.detected = detected.get(&file.sha256).cloned();
        }
    }
}

pub(super) fn decide_package_license(
    facts: &PackageFacts,
    answers: &AnswerLookup<'_>,
    is_asked: bool,
) -> Result<ValueWithSource<LicenseExpression>, Vec<LicenseOrCreatorSuggestion>> {
    let license = &facts.license;
    let texts = &facts.current_texts;
    let answer = answers.find(&facts.answer_key, AnswerField::License, None, texts);
    if let AnswerLookupResult::Applies(answer) = answer
        && let Some(value) = license_expression_from_user_answer(answer)
    {
        return Ok(ValueWithSource {
            value,
            source: answer.source(),
        });
    }
    let earlier = match answer {
        AnswerLookupResult::Outdated(answer) if is_asked => Some(answer),
        _ => None,
    };
    if let Some(found) = &license.found {
        let is_corrected = earlier
            .and_then(license_expression_from_user_answer)
            .is_some_and(|earlier| earlier != found.value);
        if !is_corrected {
            return Ok(found.clone());
        }
    }
    let found = license.found.as_ref().map(|found| {
        suggestion_from_text_and_source(&found.value.to_string(), found.source.source_label())
    });
    Err(earlier
        .map(PackageFieldOverride::make_answer_first_suggestion)
        .into_iter()
        .chain(found)
        .chain(license.license_suggestions())
        .collect())
}

pub(super) fn license_expression_from_user_answer(
    answer: &PackageFieldOverride,
) -> Option<LicenseExpression> {
    answer.value.as_str()?.parse().ok()
}

pub(super) fn parse_license_expression_from_source(
    text: &str,
    custom_licenses: &[CustomLicense],
) -> Option<LicenseExpression> {
    text.parse()
        .or_else(|_| text.replace('/', " OR ").parse())
        .ok()
        .filter(|license| all_license_texts_known(license, custom_licenses))
}

fn all_license_texts_known(license: &LicenseExpression, custom_licenses: &[CustomLicense]) -> bool {
    let is_custom_license = |id: &str| {
        let mut custom_licenses = custom_licenses.iter();
        custom_licenses.any(|custom| custom.license_ref == id)
    };
    license
        .custom_license_ids_without_text(&is_custom_license)
        .is_empty()
}

pub(super) fn suggestion_from_text_and_source(
    value: &str,
    found_in: &str,
) -> LicenseOrCreatorSuggestion {
    LicenseOrCreatorSuggestion {
        value: strip_secrets_from_address(value),
        found_in: found_in.to_owned(),
        confidence: None,
    }
}

pub(super) fn suggestion_with_spdx_id(
    suggestion: LicenseOrCreatorSuggestion,
) -> LicenseOrCreatorSuggestion {
    match common_license_spdx_id(&suggestion.value) {
        Some(id) if id != suggestion.value => LicenseOrCreatorSuggestion {
            value: id.to_owned(),
            found_in: format!("{}: {}", suggestion.found_in, suggestion.value),
            ..suggestion
        },
        _ => suggestion,
    }
}

pub(super) fn nixpkgs_package_label(pname: &str) -> String {
    format!("{}: {pname}", ValueSource::Nixpkgs.source_label())
}

fn parent_folder_count(path: &str) -> usize {
    path.matches('/').count()
}

fn sort_and_dedup_by_depth(mut files: Vec<LicenseFile>) -> Vec<LicenseFile> {
    files.sort_by(|a, b| {
        (parent_folder_count(&a.path), &a.path, &a.sha256).cmp(&(
            parent_folder_count(&b.path),
            &b.path,
            &b.sha256,
        ))
    });
    files.dedup_by(|a, b| a.path == b.path && a.sha256 == b.sha256);
    files
}
