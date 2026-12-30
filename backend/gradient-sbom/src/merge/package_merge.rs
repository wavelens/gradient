/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, btree_map};

use harmonia_utils_hash::Algorithm;

use super::MergeState;
use super::creator::contact_from_answer;
use super::license::{
    decide_package_license, license_expression_from_user_answer, suggestion_from_text_and_source,
};
use super::nixos_file_suggestions::{NIXOS_PARTS, PackageLicenseAndCreatorSource};
use super::package_url::build_package_url;
use super::packages::{PackageDraft, PackageFacts};
use super::product_facts::{ResolvedProduct, referenced_custom_licenses};
use super::version::{decide_package_version, is_date_only_version};
use crate::address::{strip_qualifier_url_user, strip_secrets_from_address, strip_url_secrets};
use crate::answers::{
    AnswerField, AnswerLookupResult, ContentsQuestionText, EARLIER_ANSWER, PRODUCT_ANSWER_KEY,
    PRODUCT_LICENSE,
};
use crate::matchable_package_identifiers::{add_punctuation_backslashes, escape_cpe_punctuation};
use crate::model::{
    BillOfMaterials, CreatorContact, LicenseOrCreatorSuggestion, OpenQuestion, OpenQuestionKind,
    PackageOrFile, ValueWithSource,
};
use crate::{LicenseExpression, Manufacturer};

const MANUFACTURER: &str = "manufacturer";
const MAX_SAME_LICENSE_PACKAGES: usize = 50;
const STORE_HASH_START: usize = 8;

#[derive(PartialEq, Eq, Hash)]
struct PackageMatchFields {
    id: String,
    name: String,
    version: Option<String>,
    creator: Option<CreatorContact>,
    declared_license: Option<LicenseExpression>,
    license: Result<LicenseExpression, String>,
    purl: Option<String>,
    cpe: Option<String>,
    source_url: Option<String>,
    delivered: bool,
    contents: BTreeMap<String, ContentsQuestionText>,
}

struct PackageResolution {
    package: PackageOrFile,
    questions: Vec<OpenQuestion>,
}

struct CorrectedField<'a> {
    field: AnswerField,
    found: Option<String>,
    is_asked: bool,
    clean: &'a dyn Fn(&str) -> Option<String>,
}

impl MergeState<'_> {
    pub(super) fn into_bill_of_materials(self) -> BillOfMaterials {
        let values = self.compute_final_product();
        let build_only = self.build_only_packages();
        let mut packages: Vec<PackageOrFile> = Vec::new();
        let mut all_from_uploaded: Vec<bool> = Vec::new();
        let mut index_by_fields: HashMap<PackageMatchFields, usize> = HashMap::new();
        let mut used_ids: HashMap<String, usize> = HashMap::new();
        let mut merged_into: Vec<Option<usize>> = vec![None; self.packages.len()];
        let mut questions = Vec::new();
        let mut license_checksums_by_package: HashMap<String, String> = HashMap::new();
        let mut source_by_question: HashMap<(String, AnswerField), String> = HashMap::new();
        for (index, draft) in self.packages.iter().enumerate() {
            if draft.removed {
                continue;
            }
            let decided = self.decide_package_and_collect_questions(draft, &values);
            let mut package = PackageOrFile {
                build_only: build_only[index],
                ..decided.package
            };
            let fields = copy_package_match_fields(&package);
            let merged = match index_by_fields.entry(fields) {
                Entry::Occupied(same) => {
                    let same = *same.get();
                    let kept: &mut PackageOrFile = &mut packages[same];
                    kept.store_paths.append(&mut package.store_paths);
                    kept.files.append(&mut package.files);
                    let known = package.dependencies_known;
                    match (all_from_uploaded[same], draft.uploaded_as_answer) {
                        (true, false) => kept.dependencies_known = known,
                        (false, true) => {}
                        (true, true) | (false, false) => kept.dependencies_known &= known,
                    }
                    kept.uploaded_dependencies_incomplete |=
                        package.uploaded_dependencies_incomplete;
                    all_from_uploaded[same] &= draft.uploaded_as_answer;
                    kept.build_only &= package.build_only;
                    kept.current_texts
                        .merge_version_places(&package.current_texts);
                    same
                }
                Entry::Vacant(new) => {
                    package.id =
                        unique_package_id(package.id, &draft.facts.store_hash, &mut used_ids);
                    for question in decided.questions {
                        if let Some(source) = shared_source_text(&draft.facts, question.field) {
                            source_by_question.insert((package.id.clone(), question.field), source);
                        }
                        if question.field == AnswerField::License
                            && draft.facts.license.has_license_file()
                        {
                            license_checksums_by_package.insert(
                                package.id.clone(),
                                draft.facts.current_texts.license.clone(),
                            );
                        }
                        questions.push(OpenQuestion {
                            package: package.id.clone(),
                            ..question
                        });
                    }
                    packages.push(package);
                    all_from_uploaded.push(draft.uploaded_as_answer);
                    *new.insert(packages.len() - 1)
                }
            };
            merged_into[index] = Some(merged);
        }

        self.fill_dependencies_and_sort(&mut packages, &merged_into);
        let mut questions = merge_questions_by_source(questions, &source_by_question);
        add_packages_sharing_license_file(&mut questions, &license_checksums_by_package);
        questions.extend(self.questions_for_package_ids(&packages, &merged_into));
        let roots: BTreeSet<usize> = self
            .roots
            .iter()
            .filter_map(|&root| merged_into[root])
            .collect();
        let roots: Vec<&PackageOrFile> = roots.into_iter().map(|root| &packages[root]).collect();
        let product_questions = self.product_questions(&values, &roots);
        let asks_for_product_packages = product_questions
            .iter()
            .any(|question| question.kind == OpenQuestionKind::AddedPackagesNeedReview);
        questions.extend(product_questions);
        let mut roots: Vec<String> = roots.iter().map(|root| root.id.clone()).collect();
        roots.sort();
        packages.sort_by(|a, b| a.id.cmp(&b.id));
        let closure_reasons = self.unfixable_gaps(!roots.is_empty());
        let closure_known = closure_reasons.is_empty()
            && !asks_for_product_packages
            && !self.questions.iter().any(|open| {
                let mut places = open.places.iter();
                open.part_unknown && places.any(|place| merged_into[place.package].is_some())
            });

        let without_packages = serde_json::json!(self.lock_files_without_packages).to_string();

        BillOfMaterials {
            roots,
            closure_known,
            closure_reasons,
            timed_out_lock_paths: self.timed_out_lock_paths.into_iter().collect(),
            unread_lock_files_checksum: format!("{:x}", Algorithm::SHA256.digest(without_packages)),
            questions: sort_and_deduplicate_questions(questions),
            custom_licenses: referenced_custom_licenses(
                self.input,
                values.product.as_ref(),
                &packages,
            ),
            packages,
            product: values.product,
            release: values.release,
            manufacturer: values.manufacturer,
        }
    }

    fn fill_dependencies_and_sort(
        &self,
        packages: &mut [PackageOrFile],
        merged_into: &[Option<usize>],
    ) {
        let mut sorted_by_id: Vec<usize> = (0..packages.len()).collect();
        sorted_by_id.sort_by_key(|&package| packages[package].id.as_str());
        let mut positions = vec![0; packages.len()];
        for (position, &package) in sorted_by_id.iter().enumerate() {
            positions[package] = position;
        }
        let mut depends_on: Vec<Vec<usize>> = vec![Vec::new(); packages.len()];
        for (index, draft) in self.packages.iter().enumerate() {
            let Some(package) = merged_into[index] else {
                continue;
            };
            let dependencies = draft
                .dependency_indexes()
                .filter_map(|dependency| merged_into[dependency])
                .filter(|&dependency| dependency != package)
                .map(|dependency| positions[dependency]);
            depends_on[package].extend(dependencies);
        }
        for (index, mut dependencies) in depends_on.into_iter().enumerate() {
            dependencies.sort_unstable();
            dependencies.dedup();
            let ids = dependencies
                .into_iter()
                .map(|position| packages[sorted_by_id[position]].id.clone())
                .collect();
            let package = &mut packages[index];
            package.depends_on = ids;
            package.store_paths.sort();
            package.store_paths.dedup();
            package.files.sort();
            package.files.dedup();
        }
    }

    fn questions_for_package_ids(
        &self,
        packages: &[PackageOrFile],
        merged_into: &[Option<usize>],
    ) -> Vec<OpenQuestion> {
        self.questions
            .iter()
            .filter_map(|open| {
                let (package, question) = open.places.iter().find_map(|place| {
                    let package = &packages[merged_into[place.package]?];
                    Some((package, &place.question))
                })?;
                let places = open.places.iter();
                let mut merged_package_ids: BTreeSet<&str> = places
                    .filter_map(|place| merged_into[place.package])
                    .map(|merged| packages[merged].id.as_str())
                    .collect();
                merged_package_ids.remove(package.id.as_str());
                let mut package_question_names: Vec<(String, String)> = Vec::new();
                for place in &open.places {
                    if let Some(merged) = merged_into[place.package] {
                        let name = (packages[merged].id.clone(), place.question.clone());
                        if !package_question_names.contains(&name) {
                            package_question_names.push(name);
                        }
                    }
                }
                Some(OpenQuestion {
                    package: package.id.clone(),
                    kind: open.kind.clone(),
                    field: open.field,
                    question: Some(question.clone()),
                    file: open.kind.contents_file_path(question),
                    suggestions: open.suggestions.clone(),
                    same_license_file: Vec::new(),
                    other_package_ids: merged_package_ids.into_iter().map(Into::into).collect(),
                    package_question_names,
                    missing_dependency_names: open.missing_dependency_names.clone(),
                })
            })
            .collect()
    }

    fn decide_package_and_collect_questions(
        &self,
        draft: &PackageDraft<'_>,
        values: &ResolvedProduct,
    ) -> PackageResolution {
        let facts = &draft.facts;
        let (nixos_part, has_product_config) = match &facts.nixos_license_creator_source {
            Some(PackageLicenseAndCreatorSource::TableEntry(rule)) => (Some(*rule), false),
            Some(PackageLicenseAndCreatorSource::UserProductConfig) => (None, true),
            None => (None, false),
        };
        let is_plain_config = facts.is_own_config_output
            && nixos_part.is_none()
            && !facts.is_built_from_task_source
            && !draft.contains_binary_archive_or_unreadable();
        let from_product = is_plain_config.then_some(values);
        let is_product_suggested = !is_plain_config
            && nixos_part.is_none()
            && (facts.is_built_from_task_source
                || has_product_config
                || facts.is_own_config_output && !draft.is_only_a_compiled_program());
        let texts = &facts.current_texts;
        let mut questions = Vec::new();
        let mut ask = |kind, field, file: Option<&str>, suggestions| {
            questions.push(OpenQuestion {
                package: String::new(),
                kind,
                field,
                question: None,
                file: file.map(str::to_owned),
                suggestions,
                same_license_file: Vec::new(),
                other_package_ids: Vec::new(),
                package_question_names: Vec::new(),
                missing_dependency_names: Vec::new(),
            });
        };
        let is_asked_for_product = from_product.is_some() && values.product.is_some();

        let is_license_asked = draft.raises_questions;
        let license = match decide_package_license(facts, &self.answers, is_license_asked) {
            Ok(license) => Some(license),
            Err(mut suggestions) => {
                if is_product_suggested && let Some(license) = &values.license {
                    let license = license.value.to_string();
                    add_license_suggestion(&mut suggestions, license, PRODUCT_LICENSE);
                }
                if let Some(rule) = nixos_part {
                    let license = rule.license.to_owned();
                    add_license_suggestion(&mut suggestions, license, NIXOS_PARTS);
                }
                let license = from_product.and_then(|values| values.license.clone());
                if license.is_none() && is_license_asked && !is_asked_for_product {
                    ask(
                        OpenQuestionKind::MissingLicense,
                        AnswerField::License,
                        facts.license.root_license_path(),
                        suggestions,
                    );
                }
                license
            }
        };

        let suggested_creator = values
            .manufacturer
            .as_ref()
            .filter(|_| is_product_suggested);
        let creator = match self.decide_package_creator(draft, suggested_creator) {
            Ok(creator) => Some(creator),
            Err(mut suggestions) => {
                if let Some(rule) = nixos_part {
                    let creator = suggestion_from_text_and_source(rule.creator, NIXOS_PARTS);
                    suggestions.insert(0, creator);
                }
                let creator = from_product.and_then(|values| values.creator.clone());
                if creator.is_none() && draft.raises_questions && !is_asked_for_product {
                    ask(
                        OpenQuestionKind::MissingCreator,
                        AnswerField::Creator,
                        None,
                        suggestions,
                    );
                }
                creator
            }
        };

        let product_version = from_product.and_then(|values| values.version.as_ref());
        let version = decide_package_version(
            facts,
            product_version,
            &self.answers,
            draft.raises_questions,
        );
        let version = match version {
            Ok(version) => Some(version),
            Err(suggestions) => {
                if draft.raises_questions {
                    ask(
                        OpenQuestionKind::MissingVersion,
                        AnswerField::Version,
                        None,
                        suggestions,
                    );
                }
                None
            }
        };

        let name = self
            .answers
            .applying(&facts.answer_key, AnswerField::Name, texts)
            .and_then(|answer| {
                let name = answer.value.as_str().filter(|name| !name.is_empty())?;
                Some(ValueWithSource {
                    value: strip_secrets_from_address(name),
                    source: answer.source(),
                })
            })
            .unwrap_or_else(|| facts.name.clone());
        let declared_license = self
            .answers
            .applying(&facts.answer_key, AnswerField::DeclaredLicense, texts)
            .and_then(license_expression_from_user_answer)
            .or_else(|| facts.declared_license.clone());
        if let Some(suggestion) = &facts.declared_license_suggestion
            && declared_license.is_none()
            && is_license_asked
        {
            ask(
                OpenQuestionKind::MissingLicense,
                AnswerField::DeclaredLicense,
                None,
                vec![suggestion.clone()],
            );
        }
        let found_purl = facts.purl.clone().unwrap_or_else(|| {
            let version = version
                .as_ref()
                .filter(|version| !is_date_only_version(version));
            build_package_url(
                facts.ecosystem.as_deref(),
                &name.value,
                version.map(|version| version.value.as_str()),
                facts.github_repository.as_ref(),
            )
        });
        let mut corrected = |field, found, clean: &dyn Fn(&str) -> Option<String>| {
            let value = CorrectedField {
                field,
                found,
                is_asked: draft.raises_questions,
                clean,
            };
            let (value, question) = self.corrected_package_address(facts, value);
            questions.extend(question);
            value
        };
        let purl = corrected(
            AnswerField::Purl,
            Some(found_purl),
            &strip_qualifier_url_user,
        );
        let cpe = corrected(AnswerField::Cpe, facts.cpe.clone(), &escape_cpe_punctuation);
        let source_url = corrected(
            AnswerField::SourceUrl,
            facts.source_url.clone(),
            &strip_url_secrets,
        );
        let id = match facts.known_version_text() {
            "" => facts.answer_key.clone(),
            version => format!("{}@{version}", facts.answer_key),
        };

        PackageResolution {
            package: PackageOrFile {
                id,
                answer_key: facts.answer_key.clone(),
                name,
                version,
                creator,
                declared_license,
                license,
                purl,
                cpe,
                source_url,
                store_paths: facts.store_paths.clone(),
                files: facts.files.clone(),
                license_files: facts.license.root_license_files().cloned().collect(),
                depends_on: Vec::new(),
                dependencies_known: draft.dependencies_known
                    && !draft.contents_question_unanswered
                    && !draft.uploaded_dependencies_incomplete,
                uploaded_dependencies_incomplete: draft.uploaded_dependencies_incomplete,
                delivered: draft.delivered,
                build_only: false,
                current_texts: texts.clone(),
            },
            questions,
        }
    }

    fn corrected_package_address(
        &self,
        facts: &PackageFacts,
        corrected: CorrectedField<'_>,
    ) -> (Option<String>, Option<OpenQuestion>) {
        let CorrectedField {
            field,
            found,
            is_asked,
            clean,
        } = corrected;
        let texts = &facts.current_texts;
        let answer = self.answers.find(&facts.answer_key, field, None, texts);
        let (answer, applies) = match answer {
            AnswerLookupResult::Applies(answer) => (answer, true),
            AnswerLookupResult::Outdated(answer) => (answer, false),
            AnswerLookupResult::None => return (found, None),
        };
        let Some(value) = answer.value.as_str().and_then(clean) else {
            return (found, None);
        };
        if applies {
            return (Some(value), None);
        }
        let for_this_version = match (answer.expected_text.as_deref(), &texts.version) {
            (Some(earlier), Some(version)) if !earlier.is_empty() => match field {
                AnswerField::Cpe => value.replace(
                    &add_punctuation_backslashes(earlier),
                    &add_punctuation_backslashes(version),
                ),
                _ => value.replace(earlier, version),
            },
            _ => value,
        };
        let is_different = found.as_ref() != Some(&for_this_version);
        let question = (is_asked && is_different).then(|| OpenQuestion {
            package: String::new(),
            kind: OpenQuestionKind::CorrectedSourceDiffers,
            field,
            question: None,
            file: None,
            suggestions: vec![answer.make_answer_first_suggestion()],
            same_license_file: Vec::new(),
            other_package_ids: Vec::new(),
            package_question_names: Vec::new(),
            missing_dependency_names: Vec::new(),
        });
        (found, question)
    }

    fn decide_package_creator(
        &self,
        draft: &PackageDraft<'_>,
        suggested: Option<&Manufacturer>,
    ) -> Result<ValueWithSource<CreatorContact>, Vec<LicenseOrCreatorSuggestion>> {
        let facts = &draft.facts;
        let answer = self.answers.applying(
            &facts.answer_key,
            AnswerField::Creator,
            &facts.current_texts,
        );
        if let Some(answer) = answer
            && let Some(value) = contact_from_answer(&answer.value)
        {
            return Ok(ValueWithSource {
                value,
                source: answer.source(),
            });
        }
        if let Some(creator) = &facts.creator {
            return Ok(creator.clone());
        }
        let manufacturer = suggested.map(|manufacturer| LicenseOrCreatorSuggestion {
            value: format!("{} <{}>", manufacturer.name, manufacturer.contact),
            found_in: MANUFACTURER.to_owned(),
            confidence: None,
        });
        let suggested = facts.suggested_creator.clone();
        Err(manufacturer.into_iter().chain(suggested).collect())
    }
}

fn add_license_suggestion(
    suggestions: &mut Vec<LicenseOrCreatorSuggestion>,
    value: String,
    found_in: &str,
) {
    let is_earlier = |found: &LicenseOrCreatorSuggestion| found.found_in == EARLIER_ANSWER;
    let has_earlier = suggestions.first().is_some_and(is_earlier);
    if has_earlier && suggestions[0].value == value {
        return;
    }
    suggestions.retain(|found| found.value != value);
    let suggestion = LicenseOrCreatorSuggestion {
        value,
        found_in: found_in.to_owned(),
        confidence: None,
    };
    suggestions.insert(usize::from(has_earlier), suggestion);
}

fn copy_package_match_fields(package: &PackageOrFile) -> PackageMatchFields {
    PackageMatchFields {
        id: package.id.clone(),
        name: package.name.value.clone(),
        version: package
            .version
            .as_ref()
            .map(|version| version.value.clone()),
        creator: package
            .creator
            .as_ref()
            .map(|creator| creator.value.clone()),
        declared_license: package.declared_license.clone(),
        license: package
            .license
            .as_ref()
            .map(|license| license.value.clone())
            .ok_or_else(|| package.current_texts.license.clone()),
        purl: package.purl.clone(),
        cpe: package.cpe.clone(),
        source_url: package.source_url.clone(),
        delivered: package.delivered,
        contents: package.current_texts.contents.clone(),
    }
}

fn unique_package_id(
    id: String,
    store_hash: &str,
    used_ids: &mut HashMap<String, usize>,
) -> String {
    if !used_ids.contains_key(&id) {
        used_ids.insert(id.clone(), 0);
        return id;
    }
    let hash_start: String = store_hash.chars().take(STORE_HASH_START).collect();
    let with_hash = format!("{id}#{hash_start}");
    let mut number = used_ids.get(&with_hash).copied().unwrap_or_default();
    let unused = loop {
        number += 1;
        let candidate = match number {
            1 => with_hash.clone(),
            _ => format!("{with_hash}-{number}"),
        };
        if !used_ids.contains_key(&candidate) {
            break candidate;
        }
    };
    used_ids.insert(unused.clone(), 0);
    used_ids.insert(with_hash, number);
    unused
}

fn shared_source_text(facts: &PackageFacts, field: AnswerField) -> Option<String> {
    let source = facts.source_key.as_ref()?;
    match field {
        AnswerField::Creator => Some(source.clone()),
        AnswerField::License if facts.ecosystem.is_none() => {
            Some(format!("{source}\n{}", facts.current_texts.license))
        }
        _ => None,
    }
}

fn merge_questions_by_source(
    mut questions: Vec<OpenQuestion>,
    source_by_question: &HashMap<(String, AnswerField), String>,
) -> Vec<OpenQuestion> {
    questions.sort_by(|a, b| a.package.cmp(&b.package));
    let mut positions = HashMap::new();
    let mut merged: Vec<OpenQuestion> = Vec::new();
    for question in questions {
        let source = source_by_question.get(&(question.package.clone(), question.field));
        if let Some(source) = source {
            let shared = (source, question.field, question.suggestion_values());
            match positions.entry(shared) {
                Entry::Occupied(position) => {
                    let first: &mut OpenQuestion = &mut merged[*position.get()];
                    first.other_package_ids.push(question.package);
                    continue;
                }
                Entry::Vacant(position) => {
                    position.insert(merged.len());
                }
            }
        }
        merged.push(question);
    }
    merged
}

fn add_packages_sharing_license_file(
    questions: &mut [OpenQuestion],
    license_checksums_by_package: &HashMap<String, String>,
) {
    let checksums_and_licenses = |question: &OpenQuestion| {
        let can_share = question.field == AnswerField::License && !question.suggestions_differ();
        let checksums = license_checksums_by_package
            .get(&question.package)
            .filter(|_| can_share)?;
        Some((checksums.as_str(), question.suggestion_values()))
    };
    let mut packages: HashMap<_, BTreeSet<String>> = HashMap::new();
    for question in questions.iter() {
        if let Some(shared) = checksums_and_licenses(question) {
            let same = packages.entry(shared).or_default();
            same.insert(question.package.clone());
        }
    }
    for question in questions {
        let shared = checksums_and_licenses(question);
        question.same_license_file = shared
            .and_then(|shared| packages.get(&shared))
            .into_iter()
            .flatten()
            .filter(|id| **id != question.package)
            .take(MAX_SAME_LICENSE_PACKAGES)
            .cloned()
            .collect();
    }
}

fn sort_and_deduplicate_questions(questions: Vec<OpenQuestion>) -> Vec<OpenQuestion> {
    let mut by_place = BTreeMap::new();
    for question in questions {
        let place = (
            question_kind_rank(&question),
            question.package.clone(),
            question.kind.clone(),
            question.field,
            question.question.clone(),
        );
        match by_place.entry(place) {
            btree_map::Entry::Vacant(new) => {
                new.insert(question);
            }
            btree_map::Entry::Occupied(mut same) => {
                let same = same.get_mut();
                same.package_question_names
                    .extend(question.package_question_names);
                let ids = &mut same.other_package_ids;
                ids.extend(question.other_package_ids);
                ids.sort();
                ids.dedup();
            }
        }
    }
    by_place.into_values().collect()
}

fn question_kind_rank(question: &OpenQuestion) -> u8 {
    match question.kind {
        OpenQuestionKind::Manufacturer => 0,
        OpenQuestionKind::MissingLicense if question.package == PRODUCT_ANSWER_KEY => 1,
        OpenQuestionKind::MissingLicense => 2,
        OpenQuestionKind::MissingCreator => 3,
        OpenQuestionKind::UnknownLockFile
        | OpenQuestionKind::FailedLockFile { .. }
        | OpenQuestionKind::LockFileTooLarge
        | OpenQuestionKind::SubfolderLockFileListsProgram
        | OpenQuestionKind::ProgramWithoutPackageList
        | OpenQuestionKind::RemainingSourceFolderFiles { .. } => 4,
        OpenQuestionKind::SourceUnavailable => 5,
        OpenQuestionKind::ChecksumUnavailable => 6,
        OpenQuestionKind::AddedPackagesNeedReview => 7,
        OpenQuestionKind::MissingVersion => 8,
        OpenQuestionKind::CorrectedSourceDiffers => 9,
        OpenQuestionKind::StaticLibrariesLinked { .. } => 10,
        OpenQuestionKind::RequiredSoftwareNotDelivered => 11,
    }
}
