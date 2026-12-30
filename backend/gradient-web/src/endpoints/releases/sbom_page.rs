/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};

use gradient_api_types::{
    AnswerCounts, AnswerScope, AnswerSummary, ChangedSbomPage, CreatorWithSource, HistoryAnswer,
    LicenseExpressionCount, OpenQuestion, OpenQuestionKind, PackageField, PackageFile,
    PackageLicenseFile, PackageRow, PackageValueWithSource, ReleaseSbomProgress,
    ReleaseSbomResponse, ReleaseState, ReleaseVersion, SbomPackageDetails, SuggestedAnswer,
    UnknownDependencyReason, ValueOrigin,
};
use gradient_db::sbom::answer_releases::releases_for_answer;
use gradient_db::sbom::package_field_from_answer;
use gradient_db::sbom::release_values::merge_open_question_versions;
use gradient_sbom::{
    AnswerField, BillOfMaterials, CreatorContact, LicenseExpression, LicenseOrCreatorSuggestion,
    PRODUCT_ANSWER_KEY, PackageFieldOverride, PackageOrFile, ValueSource, ValueWithSource,
    contact_from_answer,
};
use gradient_sources::package_license::PackageLookupKey;
use gradient_types::{EvaluationId, MProductRelease};
use serde_json::Value;

use super::package_origins::{PackageRegistries, lookup_package_ids};

const MAX_FILES: usize = 1000;

type PublicRegistryLicenseMap = HashMap<(String, String), PackageLookupKey>;

pub(crate) fn build_unread_release_sbom_page(
    state: ReleaseState,
    evaluation: Option<EvaluationId>,
    release_scope: &AnswerScope,
    releases_by_version: Vec<ReleaseVersion>,
) -> ReleaseSbomResponse {
    ReleaseSbomResponse {
        evaluation,
        change_key: None,
        state,
        packages_being_read: false,
        license_lookup_host: None,
        product_license: None,
        totals: ReleaseSbomProgress::default(),
        licenses: Vec::new(),
        questions: Vec::new(),
        roots: Vec::new(),
        packages: Vec::new(),
        unread_lock_files: Vec::new(),
        release_scope: releases_for_answer(
            PRODUCT_ANSWER_KEY,
            PackageField::AddedPackages,
            release_scope,
        ),
        releases_by_version,
    }
}

pub(crate) fn build_release_sbom_page(
    bom: &BillOfMaterials,
    release: &MProductRelease,
    release_scope: &AnswerScope,
    releases_by_version: Vec<ReleaseVersion>,
    next_release_answers: &[PackageFieldOverride],
    public: &PublicRegistryLicenseMap,
) -> ReleaseSbomResponse {
    let packages: HashMap<&str, &PackageOrFile> = packages_by_id(bom);
    let mut open_questions = merge_open_question_versions(bom, release.product);
    suggest_next_release_answers(&mut open_questions, &packages, next_release_answers);
    let questions: Vec<OpenQuestion> = open_questions
        .iter()
        .map(|question| {
            let package = packages.get(&*question.package).copied();
            to_api_open_question(question, package, release_scope)
        })
        .collect();

    let packages = build_package_rows(bom, &open_questions, public);
    let product_license = bom
        .product
        .as_ref()
        .and_then(|found| found.license.as_ref());
    let unread_lock_files: Vec<String> = bom.unread_lock_paths().map(str::to_owned).collect();
    ReleaseSbomResponse {
        evaluation: release.evaluation,
        change_key: None,
        state: ReleaseState::Ready {
            open_questions: count(open_questions.len()),
            open_questions_can_change: !unread_lock_files.is_empty()
                || !bom.timed_out_lock_paths.is_empty(),
            has_unread_lock_files: !unread_lock_files.is_empty(),
            all_packages_known: bom.closure_known,
        },
        packages_being_read: false,
        license_lookup_host: None,
        product_license: product_license.map(ToString::to_string),
        totals: count_answered_packages(&packages, &open_questions),
        licenses: count_packages_by_license_expression(&packages),
        questions,
        roots: bom.roots.clone(),
        packages,
        unread_lock_files,
        release_scope: releases_for_answer(
            PRODUCT_ANSWER_KEY,
            PackageField::AddedPackages,
            release_scope,
        ),
        releases_by_version,
    }
}

pub(crate) fn build_package_rows(
    bom: &BillOfMaterials,
    questions: &[gradient_sbom::OpenQuestion],
    public: &PublicRegistryLicenseMap,
) -> Vec<PackageRow> {
    let public = lookup_package_ids(bom, public);
    let with_unknown_dependencies = bom.unknown_dependency_package_ids();
    let question_counts = count_open_questions_per_package(questions);
    let rows = bom.packages.iter().map(|package| PackageRow {
        id: package.id.clone(),
        name: package.name.value.clone(),
        version: package
            .version
            .as_ref()
            .filter(|found| found.source != ValueSource::FirstStoredDate)
            .map(|found| found.value.clone()),
        license: package
            .license
            .as_ref()
            .map(|found| found.value.to_string()),
        creator: package
            .creator
            .as_ref()
            .map(|found| creator_name(&found.value)),
        depends_on: package.depends_on.clone(),
        question_count: question_counts.get(&*package.id).copied().unwrap_or(0),
        delivered: package.delivered,
        from_product_settings: has_company_value(package),
        license_lookup_available: public.contains_key(&*package.id),
        dependencies_unknown: with_unknown_dependencies.contains(&*package.id),
        lacks_cpe_and_registry: !package.has_cpe_or_registry_or_github_purl(),
    });
    rows.collect()
}

pub(crate) fn build_package_change_response(
    before: Option<&[PackageRow]>,
    mut page: ReleaseSbomResponse,
) -> ChangedSbomPage {
    let all_packages_returned = before.is_none();
    let before = before
        .filter(|_| matches!(page.state, ReleaseState::Ready { .. }))
        .unwrap_or_default();
    let mut old: HashMap<&str, &PackageRow> =
        before.iter().map(|row| (row.id.as_str(), row)).collect();
    page.packages
        .retain(|row| old.remove(&*row.id) != Some(row));
    let removed = before.iter().filter(|row| old.contains_key(&*row.id));
    ChangedSbomPage {
        removed_packages: removed.map(|row| row.id.clone()).collect(),
        all_packages_returned,
        page,
    }
}

fn count_open_questions_per_package(
    questions: &[gradient_sbom::OpenQuestion],
) -> HashMap<&str, u32> {
    let mut counts = HashMap::new();
    let asked = questions.iter();
    for package in asked.flat_map(|question| question.asked_package_ids()) {
        *counts.entry(package).or_default() += 1;
    }
    counts
}

fn count(number: usize) -> u32 {
    u32::try_from(number).unwrap_or(u32::MAX)
}

fn packages_by_id(bom: &BillOfMaterials) -> HashMap<&str, &PackageOrFile> {
    let packages = bom.packages.iter();
    packages
        .map(|package| (package.id.as_str(), package))
        .collect()
}

fn has_company_value(package: &PackageOrFile) -> bool {
    let sources = [
        package.license.as_ref().map(|found| &found.source),
        package.creator.as_ref().map(|found| &found.source),
    ];
    sources
        .into_iter()
        .flatten()
        .any(|source| *source == ValueSource::CompanyConfigBuild)
}

fn count_answered_packages(
    packages: &[PackageRow],
    questions: &[gradient_sbom::OpenQuestion],
) -> ReleaseSbomProgress {
    let mut open_licenses: HashSet<&str> = HashSet::new();
    let mut open_creators: HashSet<&str> = HashSet::new();
    let mut open_contents: HashSet<&str> = HashSet::new();
    for question in questions {
        let open = match question.field {
            AnswerField::License | AnswerField::DeclaredLicense => &mut open_licenses,
            AnswerField::Creator => &mut open_creators,
            _ => &mut open_contents,
        };
        open.extend(question.asked_package_ids());
    }
    let counts = |open: &HashSet<&str>, has_value: fn(&PackageRow) -> bool| {
        let is_product_open = open.contains(PRODUCT_ANSWER_KEY);
        let is_open = |package: &&PackageRow| {
            open.contains(&*package.id) || (is_product_open && !has_value(package))
        };
        AnswerCounts {
            done: count(packages.iter().filter(|package| !is_open(package)).count()),
            total: count(packages.len()),
        }
    };
    ReleaseSbomProgress {
        licenses: counts(&open_licenses, |package| package.license.is_some()),
        creators: counts(&open_creators, |package| package.creator.is_some()),
        contents: counts(&open_contents, |_| true),
    }
}

fn count_packages_by_license_expression(packages: &[PackageRow]) -> Vec<LicenseExpressionCount> {
    let mut counts: HashMap<&str, u32> = HashMap::new();
    for license in packages.iter().filter_map(|row| row.license.as_deref()) {
        *counts.entry(license).or_default() += 1;
    }
    let mut counts: Vec<LicenseExpressionCount> = counts
        .into_iter()
        .map(|(expression, packages)| LicenseExpressionCount {
            expression: expression.to_owned(),
            packages,
        })
        .collect();
    counts.sort_by(|a, b| {
        (Reverse(a.packages), &a.expression).cmp(&(Reverse(b.packages), &b.expression))
    });
    counts
}

fn to_api_open_question(
    question: &gradient_sbom::OpenQuestion,
    package: Option<&PackageOrFile>,
    release_scope: &AnswerScope,
) -> OpenQuestion {
    let contents = package.map(|package| &package.current_texts.contents);
    let asked = question.question.as_ref();
    let asked_text = contents.zip(asked).and_then(|(all, asked)| all.get(asked));
    let field = package_field_from_answer(question.field);
    OpenQuestion {
        package: question.package.clone(),
        kind: question_kind(&question.kind),
        field,
        question: question.question.clone(),
        file: question.file.clone(),
        has_lock_file: asked_text.is_some_and(|text| text.has_lock_file),
        suggestions: question
            .suggestions
            .iter()
            .cloned()
            .map(|suggestion| to_api_suggestion(suggestion, question.field))
            .collect(),
        suggestions_differ: question.suggestions_differ(),
        other_package_ids: question.other_package_ids.clone(),
        same_license_file: question.same_license_file.clone(),
        missing_dependency_names: question.missing_dependency_names.clone(),
        release_scope: releases_for_answer(&question.package, field, release_scope),
    }
}

fn to_api_suggestion(
    suggestion: LicenseOrCreatorSuggestion,
    field: AnswerField,
) -> SuggestedAnswer {
    let is_license = matches!(field, AnswerField::License | AnswerField::DeclaredLicense);
    SuggestedAnswer {
        invalid_spdx_expression: is_license
            && suggestion.value.parse::<LicenseExpression>().is_err(),
        value: suggestion.value,
        found_in: suggestion.found_in,
        confidence: suggestion.confidence,
    }
}

fn question_kind(kind: &gradient_sbom::OpenQuestionKind) -> OpenQuestionKind {
    use gradient_sbom::OpenQuestionKind as Kind;
    match kind {
        Kind::Manufacturer => OpenQuestionKind::Manufacturer,
        Kind::MissingLicense => OpenQuestionKind::MissingLicense,
        Kind::MissingCreator => OpenQuestionKind::MissingCreator,
        Kind::UnknownLockFile => OpenQuestionKind::UnknownLockFile,
        Kind::FailedLockFile { error } => OpenQuestionKind::FailedLockFile {
            error: error.clone(),
        },
        Kind::LockFileTooLarge => OpenQuestionKind::LockFileTooLarge,
        Kind::SubfolderLockFileListsProgram => OpenQuestionKind::SubfolderLockFileListsProgram,
        Kind::ProgramWithoutPackageList => OpenQuestionKind::ProgramWithoutPackageList,
        Kind::RemainingSourceFolderFiles {
            lock_files,
            programs,
            lock_file_paths,
            program_paths,
        } => OpenQuestionKind::RemainingSourceFolderFiles {
            lock_files: count(*lock_files),
            programs: count(*programs),
            lock_file_paths: lock_file_paths.clone(),
            program_paths: program_paths.clone(),
        },
        Kind::StaticLibrariesLinked {
            libraries,
            unreadable_libraries,
        } => OpenQuestionKind::StaticLibrariesLinked {
            libraries: libraries.clone(),
            unreadable_libraries: unreadable_libraries.clone(),
        },
        Kind::SourceUnavailable => OpenQuestionKind::SourceUnavailable,
        Kind::ChecksumUnavailable => OpenQuestionKind::ChecksumUnavailable,
        Kind::RequiredSoftwareNotDelivered => OpenQuestionKind::RequiredSoftwareNotDelivered,
        Kind::MissingVersion => OpenQuestionKind::MissingVersion,
        Kind::CorrectedSourceDiffers => OpenQuestionKind::CorrectedSourceDiffers,
        Kind::AddedPackagesNeedReview => OpenQuestionKind::AddedPackagesNeedReview,
    }
}

fn suggest_next_release_answers(
    questions: &mut [gradient_sbom::OpenQuestion],
    packages: &HashMap<&str, &PackageOrFile>,
    answers: &[PackageFieldOverride],
) {
    if answers.is_empty() {
        return;
    }
    for question in questions {
        let package = packages.get(&*question.package);
        let answer_key = package.map_or(&*question.package, |package| &*package.answer_key);
        let newest = answers.iter().rev().find(|answer| {
            answer.answer_key == answer_key
                && answer.field == question.field
                && answer.question == question.question
        });
        if let Some(answer) = newest {
            let suggestion = answer.make_answer_first_suggestion();
            question
                .suggestions
                .retain(|other| other.value != suggestion.value);
            question.suggestions.insert(0, suggestion);
        }
    }
}

fn creator_name(creator: &CreatorContact) -> String {
    creator
        .name
        .clone()
        .unwrap_or_else(|| creator.email_or_url.clone())
}

fn value_origin_from_source(source: &ValueSource) -> ValueOrigin {
    match source {
        ValueSource::Answer { user, reason } => ValueOrigin::Answer {
            user: user.clone(),
            reason: reason.clone(),
        },
        ValueSource::Manifest { path } => ValueOrigin::Manifest { path: path.clone() },
        ValueSource::LockFile { path } => ValueOrigin::LockFile { path: path.clone() },
        ValueSource::Nixpkgs => ValueOrigin::Nixpkgs,
        ValueSource::Derivation => ValueOrigin::Derivation,
        ValueSource::SourceUrl => ValueOrigin::SourceUrl,
        ValueSource::UploadedSbom => ValueOrigin::UploadedSbom,
        ValueSource::CompanyConfigBuild => ValueOrigin::ProductSettings,
        ValueSource::FirstStoredDate => ValueOrigin::FirstStoredDate,
        ValueSource::GradientKnowledge => ValueOrigin::GradientKnowledge,
        ValueSource::TaskRepositoryCommit => ValueOrigin::TaskRepositoryCommit,
    }
}

fn value_with_source<T>(
    found: &ValueWithSource<T>,
    text: impl FnOnce(&T) -> String,
) -> PackageValueWithSource {
    PackageValueWithSource {
        value: text(&found.value),
        source: value_origin_from_source(&found.source),
    }
}

pub(crate) fn summarize_answer(field: PackageField, value: &Value) -> AnswerSummary {
    let text = |text: String| AnswerSummary::Text { text };
    let package_count = |packages: &Value| match packages {
        Value::Array(packages) => count(packages.len()),
        Value::Number(number) => number
            .as_u64()
            .map_or(0, |number| u32::try_from(number).unwrap_or(u32::MAX)),
        other => other["packages"]
            .as_array()
            .map_or(0, |all| count(all.len())),
    };
    match (field, value) {
        (PackageField::Version, Value::Null) => AnswerSummary::NoVersion,
        (PackageField::Included, Value::Bool(false)) => AnswerSummary::NotPartOfProduct,
        (PackageField::Creator, value) => match contact_from_answer(value) {
            Some(contact) => text(contact.to_string()),
            None => text(value.as_str().unwrap_or_default().to_owned()),
        },
        (PackageField::Contents, Value::String(answer)) => match answer.as_str() {
            "no_other_packages" => AnswerSummary::NoOtherPackages,
            "lists_no_packages" => AnswerSummary::ListsNoPackages,
            "use_lock_file" => AnswerSummary::UseLockFile,
            "unread_lines_are_no_packages" => AnswerSummary::UnreadLinesAreNoPackages,
            other => text(other.to_owned()),
        },
        (PackageField::AddedPackages, packages @ Value::Array(_)) => AnswerSummary::Packages {
            package_count: package_count(packages),
        },
        (_, Value::Object(answer)) => {
            if let Some(name) = answer.get("package").and_then(Value::as_str) {
                AnswerSummary::Package {
                    name: name.to_owned(),
                }
            } else if let Some(sbom) = answer.get("uploaded_sbom") {
                AnswerSummary::UploadedSbom {
                    package_count: package_count(sbom),
                }
            } else if let Some(packages) = answer.get("packages") {
                AnswerSummary::Packages {
                    package_count: package_count(packages),
                }
            } else if let Some(Value::Array(names)) = answer.get("libraries") {
                let names = names.iter().filter_map(Value::as_str);
                AnswerSummary::Libraries {
                    names: names.map(str::to_owned).collect(),
                }
            } else {
                text(value.to_string())
            }
        }
        (_, Value::String(answer)) => text(answer.clone()),
        (_, other) => text(other.to_string()),
    }
}

/// License files have their checksum as text until the caller loads them.
pub(super) fn build_package_details(
    bom: &BillOfMaterials,
    id: &str,
    answers: &[PackageFieldOverride],
    registries: &PackageRegistries,
    release_scope: &AnswerScope,
) -> Option<SbomPackageDetails> {
    let package = bom.packages.iter().find(|package| package.id == id)?;
    let answered_questions = &package.current_texts.answer_and_kind_by_question;
    let applying = answers.iter().filter(|answer| {
        if answer.field == AnswerField::Contents {
            let mut answered = answered_questions.values();
            return answered.any(|answered| answered.answer_id == answer.answer_id);
        }
        let question = answer.question.as_deref();
        answer.answer_key == package.answer_key
            && bom.current_answer_id(answers, id, answer.field, question) == Some(answer.answer_id)
    });
    let license_files = package.license_files.iter().map(|file| PackageLicenseFile {
        path: file.path.clone(),
        text: file.sha256.clone(),
    });
    let license = package.declared_license.as_ref();
    Some(SbomPackageDetails {
        id: package.id.clone(),
        name: value_with_source(&package.name, String::clone),
        version: package
            .version
            .as_ref()
            .map(|found| value_with_source(found, String::clone)),
        license: package
            .license
            .as_ref()
            .map(|found| value_with_source(found, ToString::to_string)),
        declared_license: license.map(ToString::to_string),
        creator: package.creator.as_ref().map(|found| CreatorWithSource {
            name: found.value.name.clone(),
            email_or_url: found.value.email_or_url.clone(),
            source: value_origin_from_source(&found.source),
        }),
        purl: package.purl.clone(),
        cpe: package.cpe.clone(),
        source_url: package.source_url.clone(),
        registry_page: package
            .version
            .as_ref()
            .and_then(|version| registries.page(&package.answer_key, &version.value)),
        store_paths: package.store_paths.clone(),
        files: package
            .files
            .iter()
            .take(MAX_FILES)
            .map(|file| PackageFile {
                path: file.path.clone(),
                size: file.size,
                executable: file.executable,
                archive: file.archive,
                sha512: file.sha512.clone(),
            })
            .collect(),
        file_count: count(package.files.len()),
        path_from_product: find_shortest_dependency_path(bom, id),
        depends_on: package.depends_on.clone(),
        unknown_dependency_reason: bom
            .unknown_dependency_package_ids()
            .contains(id)
            .then(|| unknown_dependency_reason(package)),
        delivered: package.delivered,
        license_files: license_files.collect(),
        answers: applying
            .map(|answer| {
                let field = package_field_from_answer(answer.field);
                let is_contents = answer.field == AnswerField::Contents;
                let displayed = is_contents.then(|| bom.question_for_answer(package, answer));
                let displayed = displayed.flatten();
                let has_typed_value =
                    displayed.is_some() || answer.field == AnswerField::AddedPackages;
                HistoryAnswer {
                    package: answer.answer_key.clone(),
                    field,
                    question: answer.question.clone(),
                    value: summarize_answer(field, &answer.value),
                    reason: answer.reason.clone(),
                    full_typed_value: has_typed_value
                        .then(|| package.current_texts.current_package_answer(answer))
                        .flatten(),
                    displayed_question: displayed.map(|question| {
                        to_api_open_question(&question, Some(package), release_scope)
                    }),
                }
            })
            .collect(),
        release_scope: releases_for_answer(id, PackageField::License, release_scope),
    })
}

fn unknown_dependency_reason(package: &PackageOrFile) -> UnknownDependencyReason {
    if !package.delivered {
        return UnknownDependencyReason::NotDelivered;
    }
    if package.uploaded_dependencies_incomplete {
        return UnknownDependencyReason::UploadedSbom;
    }
    if !package.store_paths.is_empty() {
        return UnknownDependencyReason::StorePathNotAssignedOrCached;
    }
    let version = package.version.as_ref().map(|version| &version.source);
    let sources = [Some(&package.name.source), version].into_iter().flatten();
    let found_by = sources
        .clone()
        .find(|source| !matches!(source, ValueSource::Answer { .. }))
        .unwrap_or(&package.name.source);
    match found_by {
        ValueSource::LockFile { path } => {
            UnknownDependencyReason::MissingDependencies { path: path.clone() }
        }
        ValueSource::UploadedSbom => UnknownDependencyReason::UploadedSbom,
        ValueSource::Answer { .. } => UnknownDependencyReason::TypedInForm,
        _ => UnknownDependencyReason::SourceWithoutDependencyInfo,
    }
}

fn find_shortest_dependency_path(bom: &BillOfMaterials, target: &str) -> Vec<String> {
    let packages = packages_by_id(bom);
    let mut needed_by: HashMap<&str, Option<&str>> = HashMap::new();
    let mut to_visit: VecDeque<&str> = VecDeque::new();
    for root in &bom.roots {
        needed_by.insert(root, None);
        to_visit.push_back(root);
    }
    while let Some(id) = to_visit.pop_front() {
        if id == target {
            let mut path = Vec::new();
            let mut next = Some(id);
            while let Some(id) = next {
                path.push(id.to_owned());
                next = needed_by.get(id).copied().flatten();
            }
            path.reverse();
            return path;
        }
        for dependency in packages.get(id).map_or(&[][..], |found| &found.depends_on) {
            if !needed_by.contains_key(dependency.as_str()) {
                needed_by.insert(dependency, Some(id));
                to_visit.push_back(dependency);
            }
        }
    }
    Vec::new()
}
