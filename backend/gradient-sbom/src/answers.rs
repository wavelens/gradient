/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::LicenseExpression;
use crate::address::{
    remove_secrets_from_addresses, strip_qualifier_url_user, strip_secrets_from_address,
    strip_url_secrets,
};
use crate::input::{LockFilePackage, LockFileReadResult};
use crate::matchable_package_identifiers::escape_cpe_punctuation;
use crate::merge::{linked_library_name, program_path_from_list};
use crate::model::{
    BillOfMaterials, LicenseOrCreatorSuggestion, OpenQuestion, OpenQuestionKind, PackageOrFile,
    ValueSource,
};

pub const PRODUCT_ANSWER_KEY: &str = "product";
pub const ADDED_INSIDE: &str = "inside";
pub const ADDED_NOT_DELIVERED: &str = "not-delivered";
pub const STATIC_LIBRARIES: &str = "static-libraries";
pub const LOCK_FILE_QUESTION_PREFIX: &str = "use-lock-file:";
pub const REMAINING_SOURCE_SUBFOLDER_FILES: &str = "remaining-source-files";
pub const REMAINING_LOCK_FILES: &str = "remaining-lock-files";
pub const UNREADABLE_SOURCES: &str = "sources";

pub(crate) const EARLIER_ANSWER: &str = "earlier answer";
pub(crate) const PRODUCT_LICENSE: &str = "product license";
pub(crate) const FOUND_IN_DOC_AND_TEST_FOLDERS: &str = "folders for documentation, tests and CI";
pub(crate) const STATIC_PROGRAM_REASON: &str = "the build environment of the static program";
pub(crate) const FOUND_IN_SOURCE_AND_BUILD_INPUTS: &str =
    "the source and the build inputs, which bring no packages of this lock file";
pub(crate) const FOUND_IN_WINDOWS_PROGRAMS: &str =
    "Windows programs in the source of a package without a Windows program";
const UPLOADED_SBOM: &str = "uploaded_sbom";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AnswerField {
    Name,
    License,
    DeclaredLicense,
    Creator,
    Version,
    Purl,
    Cpe,
    SourceUrl,
    Contents,
    Included,
    AddedPackages,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PackageFieldOverride {
    pub answer_id: Uuid,
    pub answer_key: String,
    pub field: AnswerField,
    pub question: Option<String>,
    pub expected_text: Option<String>,
    pub other_package_questions: Vec<ExtraAnsweredQuestion>,
    pub value: Value,
    pub reason: Option<String>,
    pub user: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraAnsweredQuestion {
    pub answer_key: String,
    pub question: String,
    pub expected_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerContent {
    NoOtherPackages,
    ListsNoPackages,
    UseLockFile,
    UnreadLinesAreNoPackages,
    Package(String),
    Packages(Vec<LockFilePackage>),
    UploadedSbom(LockFileReadResult),
    Libraries(Vec<String>),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AnswerContentKind {
    NoOtherPackages,
    ListsNoPackages,
    UseLockFile,
    UnreadLinesAreNoPackages,
    Package(String),
    Packages(IgnoredAny),
    UploadedSbom(IgnoredAny),
    Libraries(IgnoredAny),
}

impl AnswerContent {
    pub fn from_json(value: &Value) -> Option<Self> {
        let content = Self::deserialize(value).ok()?;
        let is_usable = match &content {
            Self::Package(name) => !name.trim().is_empty(),
            Self::Packages(packages) => !packages.is_empty() && has_only_named_packages(packages),
            Self::UploadedSbom(read) => {
                read.unread_lines.is_empty()
                    && !read.packages.is_empty()
                    && has_only_named_packages(&read.packages)
            }
            Self::Libraries(names) => names.iter().all(|name| !name.trim().is_empty()),
            Self::NoOtherPackages
            | Self::ListsNoPackages
            | Self::UseLockFile
            | Self::UnreadLinesAreNoPackages => true,
        };
        is_usable.then_some(content)
    }
}

fn has_only_named_packages(packages: &[LockFilePackage]) -> bool {
    let mut names = packages.iter().map(|package| package.name.trim());
    names.all(|name| !name.is_empty())
}

pub(crate) fn parse_added_packages(value: &Value) -> Option<Vec<LockFilePackage>> {
    let packages = Vec::deserialize(value).ok()?;
    has_only_named_packages(&packages).then_some(packages)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct PackageCurrentTexts {
    pub version: Option<String>,
    pub version_places: Arc<[String]>,
    pub from_lock_or_list: bool,
    pub license: String,
    pub contents: BTreeMap<String, ContentsQuestionText>,
    pub answer_and_kind_by_question: BTreeMap<String, AnswerIdAndKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AnswerIdAndKind {
    pub answer_id: Uuid,
    pub kind: Arc<OpenQuestionKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct ContentsQuestionText {
    pub text: String,
    pub unread_lines: Option<String>,
    pub target: ContentsQuestionTarget,
    pub has_lock_file: bool,
    pub covered_files: Option<QuestionCoverage>,
    pub lock_ecosystem_packages_present: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct QuestionCoverage {
    pub lock_file_paths: Vec<String>,
    pub has_compiled_programs: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ContentsQuestionTarget {
    StaticallyLinkedLibraries,
    UnreadableLockFile,
    #[default]
    Packages,
}

impl ContentsQuestionText {
    pub(crate) fn allows_answer_kind(&self, kind: &AnswerContentKind) -> bool {
        let asks_for_libraries = self.target == ContentsQuestionTarget::StaticallyLinkedLibraries;
        match kind {
            AnswerContentKind::Libraries(_) => asks_for_libraries,
            _ if asks_for_libraries => false,
            AnswerContentKind::ListsNoPackages => {
                self.target == ContentsQuestionTarget::UnreadableLockFile
            }
            AnswerContentKind::UseLockFile => self.has_lock_file,
            AnswerContentKind::UnreadLinesAreNoPackages => self.unread_lines.is_some(),
            AnswerContentKind::NoOtherPackages
            | AnswerContentKind::Package(_)
            | AnswerContentKind::Packages(_)
            | AnswerContentKind::UploadedSbom(_) => true,
        }
    }
}

impl PackageCurrentTexts {
    pub(crate) fn version_or_first_location(&self) -> &str {
        self.version
            .as_ref()
            .or_else(|| self.version_places.first())
            .map_or("", String::as_str)
    }

    pub(crate) fn translate_answer_libraries(
        &self,
        answer: &PackageFieldOverride,
        checked: &[String],
    ) -> Option<Vec<String>> {
        let question = answer.question.as_deref()?;
        let current = self.contents.get(question)?;
        translate_checked_libraries(checked, answer.expected_text.as_deref()?, &current.text)
    }

    pub fn current_package_answer(&self, answer: &PackageFieldOverride) -> Option<Value> {
        let translated = match AnswerContent::from_json(&answer.value) {
            Some(AnswerContent::Libraries(checked)) => {
                self.translate_answer_libraries(answer, &checked)
            }
            _ => None,
        };
        match translated {
            Some(libraries) => Some(serde_json::json!({ "libraries": libraries })),
            None => answer.full_typed_value(),
        }
    }

    fn correction_texts(&self) -> RequiredTexts {
        RequiredTexts::AnyLineIsStorePath(match &self.version {
            Some(version) if self.from_lock_or_list => self
                .version_places
                .iter()
                .map(|place| format!("{place} {version}"))
                .collect(),
            _ => self.version_places.to_vec(),
        })
    }

    pub(crate) fn merge_version_places(&mut self, other: &Self) {
        if self.version_places != other.version_places {
            let places = self.version_places.iter().chain(&*other.version_places);
            let places: BTreeSet<&String> = places.collect();
            self.version_places = places.into_iter().cloned().collect();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidAnswerError {
    PackageNotInBillOfMaterials,
    PackageHasNoQuestion,
    AnswerValueUnreadable,
    AnswerKindMismatch,
    LibraryNotLinked(String),
}

impl BillOfMaterials {
    pub fn answer_expected_text(
        &self,
        package_id: &str,
        field: AnswerField,
        question: Option<&str>,
        value: &Value,
    ) -> Result<Option<String>, InvalidAnswerError> {
        let address = value.as_str().unwrap_or_default();
        let is_readable = match field {
            AnswerField::AddedPackages => parse_added_packages(value).is_some(),
            AnswerField::Purl => strip_qualifier_url_user(address).is_some(),
            AnswerField::Cpe => escape_cpe_punctuation(address).is_some(),
            AnswerField::SourceUrl => strip_url_secrets(address).is_some(),
            _ => true,
        };
        if !is_readable {
            return Err(InvalidAnswerError::AnswerValueUnreadable);
        }
        if package_id == PRODUCT_ANSWER_KEY {
            return Ok(None);
        }
        let package = self
            .packages
            .iter()
            .find(|package| package.id == package_id)
            .ok_or(InvalidAnswerError::PackageNotInBillOfMaterials)?;
        let texts = &package.current_texts;
        if field == AnswerField::Contents {
            let asked = question
                .and_then(|question| texts.contents.get(question))
                .ok_or(InvalidAnswerError::PackageHasNoQuestion)?;
            let kind = AnswerContent::from_json(value)
                .and_then(|_| AnswerContentKind::deserialize(value).ok())
                .ok_or(InvalidAnswerError::AnswerValueUnreadable)?;
            if !asked.allows_answer_kind(&kind) {
                return Err(InvalidAnswerError::AnswerKindMismatch);
            }
            if let Some(AnswerContent::Libraries(ticked)) = AnswerContent::from_json(value) {
                let current = parse_question_libraries(&asked.text);
                let is_unknown = |name: &String| {
                    let name = linked_library_name(name);
                    !current.iter().any(|library| library.listed_name == name)
                };
                if let Some(unknown) = ticked.into_iter().find(is_unknown) {
                    return Err(InvalidAnswerError::LibraryNotLinked(unknown));
                }
            }
        }
        match required_texts_for_kind(&package.answer_key, field, question, value, None, texts) {
            RequiredTexts::NoTextAllVersions => Ok(None),
            RequiredTexts::NoTextUnlessPackagesPresent { version, .. } => Ok(Some(version)),
            RequiredTexts::ExactText(text)
            | RequiredTexts::SameLicenses(text)
            | RequiredTexts::SameLibraryNames(text) => Ok(Some(text)),
            RequiredTexts::LockChecksumAndPackageVersion {
                checksum, version, ..
            } => Ok(Some(format!("{checksum}\n{version}"))),
            RequiredTexts::EveryPathIsStored { version, paths, .. } => {
                let lines = std::iter::once(version).chain(paths);
                Ok(Some(lines.collect::<Vec<_>>().join("\n")))
            }
            RequiredTexts::AnyLineIsStorePath(mut places) => {
                if texts.from_lock_or_list {
                    places.truncate(1);
                }
                if places.is_empty() {
                    return Err(InvalidAnswerError::AnswerValueUnreadable);
                }
                Ok(Some(places.join("\n")))
            }
        }
    }

    pub fn other_packages_with_same_answer(
        &self,
        package_id: &str,
        question: &str,
        value: &Value,
    ) -> Vec<ExtraAnsweredQuestion> {
        let packages: HashMap<&str, &PackageOrFile> = self
            .packages
            .iter()
            .map(|package| (package.id.as_str(), package))
            .collect();
        let answer_id_of = |package: &PackageOrFile, question: &str| {
            let answered = &package.current_texts.answer_and_kind_by_question;
            answered.get(question).map(|answered| answered.answer_id)
        };
        let current_answer = packages
            .get(package_id)
            .and_then(|package| answer_id_of(package, question));
        let open_questions = self
            .questions
            .iter()
            .map(|open| &open.package_question_names);
        let of_open_questions = open_questions
            .filter(|asked| {
                let mut asked = asked.iter();
                asked.any(|(id, name)| id == package_id && name == question)
            })
            .flatten()
            .map(|(id, name)| (id.as_str(), name.as_str()));
        let of_current_answer = self.packages.iter().flat_map(|package| {
            let answered = package.current_texts.answer_and_kind_by_question.iter();
            answered
                .filter(|(_, answered)| Some(answered.answer_id) == current_answer)
                .map(|(name, _)| (package.id.as_str(), name.as_str()))
        });
        let mut others = Vec::new();
        for (id, name) in of_open_questions.chain(of_current_answer) {
            if (id, name) == (package_id, question) {
                continue;
            }
            let expected_text =
                self.answer_expected_text(id, AnswerField::Contents, Some(name), value);
            if let (Some(package), Ok(expected_text)) = (packages.get(id), expected_text) {
                let other = ExtraAnsweredQuestion {
                    answer_key: package.answer_key.clone(),
                    question: name.to_owned(),
                    expected_text,
                };
                if !others.contains(&other) {
                    others.push(other);
                }
            }
        }
        others
    }

    pub fn current_answer_id(
        &self,
        overrides: &[PackageFieldOverride],
        package_id: &str,
        field: AnswerField,
        question: Option<&str>,
    ) -> Option<Uuid> {
        let of_product = PackageCurrentTexts::default();
        let (answer_key, texts) = if package_id == PRODUCT_ANSWER_KEY {
            (PRODUCT_ANSWER_KEY, &of_product)
        } else {
            let mut packages = self.packages.iter();
            let package = packages.find(|package| package.id == package_id)?;
            (package.answer_key.as_str(), &package.current_texts)
        };
        if field == AnswerField::Contents {
            let answered = texts.answer_and_kind_by_question.get(question?);
            return answered.map(|answered| answered.answer_id);
        }
        match find_answer_or_suggestion(overrides, answer_key, field, question, texts) {
            AnswerLookupResult::Applies(answer) => Some(answer.answer_id),
            _ => None,
        }
    }

    pub fn question_for_answer(
        &self,
        package: &PackageOrFile,
        answer: &PackageFieldOverride,
    ) -> Option<OpenQuestion> {
        let answered_questions = |package: &'_ PackageOrFile| {
            let answered = &package.current_texts.answer_and_kind_by_question;
            let own_key = answer
                .question
                .as_ref()
                .and_then(|own| answered.get_key_value(own));
            own_key
                .into_iter()
                .chain(answered)
                .find(|(_, answered)| answered.answer_id == answer.answer_id)
                .map(|(question, answered)| (question.clone(), Arc::clone(&answered.kind)))
        };
        let (question, kind) = answered_questions(package)?;
        let others = self.packages.iter().filter(|other| other.id != package.id);
        let others =
            others.filter_map(|other| Some((other.id.clone(), answered_questions(other)?.0)));
        let own = (package.id.clone(), question.clone());
        let package_question_names: Vec<_> = std::iter::once(own).chain(others).collect();
        let others = package_question_names[1..].iter();
        Some(OpenQuestion {
            other_package_ids: others.map(|(id, _)| id.clone()).collect(),
            package_question_names,
            package: package.id.clone(),
            file: kind.contents_file_path(&question),
            kind: Arc::unwrap_or_clone(kind),
            field: AnswerField::Contents,
            question: Some(question),
            suggestions: Vec::new(),
            same_license_file: Vec::new(),
            missing_dependency_names: Vec::new(),
        })
    }
}

/// Answers with no matching text or an empty list of places apply to no version.
#[derive(Debug, PartialEq, Eq)]
enum RequiredTexts {
    NoTextAllVersions,
    NoTextUnlessPackagesPresent {
        version: String,
        lock_ecosystem_packages_present: bool,
    },
    LockChecksumAndPackageVersion {
        checksum: String,
        version: String,
        needs_same_version: bool,
    },
    ExactText(String),
    SameLicenses(String),
    SameLibraryNames(String),
    AnyLineIsStorePath(Vec<String>),
    EveryPathIsStored {
        version: String,
        needs_same_version: bool,
        paths: Vec<String>,
    },
}

impl RequiredTexts {
    fn from_text(text: Option<String>) -> Self {
        text.map_or(Self::AnyLineIsStorePath(Vec::new()), Self::ExactText)
    }
}

fn required_texts_for_kind(
    answer_key: &str,
    field: AnswerField,
    question: Option<&str>,
    value: &Value,
    stored_text: Option<&str>,
    texts: &PackageCurrentTexts,
) -> RequiredTexts {
    use RequiredTexts::{AnyLineIsStorePath, ExactText, NoTextAllVersions};

    if answer_key == PRODUCT_ANSWER_KEY {
        return NoTextAllVersions;
    }
    let version = || match &texts.version {
        Some(version) => ExactText(version.clone()),
        None => AnyLineIsStorePath(texts.version_places.to_vec()),
    };
    match field {
        AnswerField::Name
        | AnswerField::Creator
        | AnswerField::DeclaredLicense
        | AnswerField::Included => NoTextAllVersions,
        AnswerField::License => RequiredTexts::SameLicenses(texts.license.clone()),
        AnswerField::Version => texts.correction_texts(),
        AnswerField::Purl | AnswerField::Cpe | AnswerField::SourceUrl => {
            let versions = [texts.version.as_deref(), stored_text];
            if correction_has_version(field, value, versions) {
                version()
            } else {
                NoTextAllVersions
            }
        }
        AnswerField::AddedPackages if question == Some(ADDED_NOT_DELIVERED) => NoTextAllVersions,
        AnswerField::AddedPackages => version(),
        AnswerField::Contents => {
            let current = question.and_then(|question| texts.contents.get(question));
            let Ok(kind) = AnswerContentKind::deserialize(value) else {
                return AnyLineIsStorePath(Vec::new());
            };
            let covered = current.and_then(|current| current.covered_files.as_ref());
            let lock_ecosystem_packages_present =
                current.is_some_and(|current| current.lock_ecosystem_packages_present);
            let is_list_in_program =
                question.is_some_and(|question| program_path_from_list(question).is_some());
            let is_about_lock_file = question
                .is_some_and(|question| question.starts_with(LOCK_FILE_QUESTION_PREFIX))
                || current.is_some_and(|current| {
                    current.target == ContentsQuestionTarget::UnreadableLockFile
                });
            match kind {
                AnswerContentKind::ListsNoPackages
                | AnswerContentKind::UseLockFile
                | AnswerContentKind::Package(_) => NoTextAllVersions,
                AnswerContentKind::NoOtherPackages if is_about_lock_file && !is_list_in_program => {
                    RequiredTexts::NoTextUnlessPackagesPresent {
                        version: texts.version_or_first_location().to_owned(),
                        lock_ecosystem_packages_present,
                    }
                }
                AnswerContentKind::NoOtherPackages
                | AnswerContentKind::Packages(_)
                | AnswerContentKind::UploadedSbom(_)
                    if let Some(covered) = covered =>
                {
                    let is_typed = !matches!(kind, AnswerContentKind::NoOtherPackages);
                    RequiredTexts::EveryPathIsStored {
                        version: texts.version_or_first_location().to_owned(),
                        needs_same_version: is_typed
                            || covered.has_compiled_programs
                            || lock_ecosystem_packages_present,
                        paths: covered.lock_file_paths.clone(),
                    }
                }
                AnswerContentKind::NoOtherPackages
                | AnswerContentKind::Packages(_)
                | AnswerContentKind::UploadedSbom(_)
                    if question == Some(REMAINING_LOCK_FILES)
                        && let Some(current) = current =>
                {
                    RequiredTexts::LockChecksumAndPackageVersion {
                        checksum: current.text.clone(),
                        version: texts.version_or_first_location().to_owned(),
                        needs_same_version: lock_ecosystem_packages_present,
                    }
                }
                AnswerContentKind::NoOtherPackages | AnswerContentKind::Packages(_) => version(),
                AnswerContentKind::UploadedSbom(_) => {
                    RequiredTexts::from_text(current.map(|current| current.text.clone()))
                }
                AnswerContentKind::Libraries(_) => current
                    .map_or(AnyLineIsStorePath(Vec::new()), |current| {
                        RequiredTexts::SameLibraryNames(current.text.clone())
                    }),
                AnswerContentKind::UnreadLinesAreNoPackages => RequiredTexts::from_text(
                    current.and_then(|current| current.unread_lines.clone()),
                ),
            }
        }
    }
}

fn correction_has_version(field: AnswerField, value: &Value, versions: [Option<&str>; 2]) -> bool {
    let Some(text) = value.as_str() else {
        return false;
    };
    match field {
        AnswerField::Purl => has_version_after_name(text),
        AnswerField::Cpe => has_version(text),
        _ => versions
            .into_iter()
            .flatten()
            .any(|version| !version.is_empty() && text.contains(version)),
    }
}

fn has_version_after_name(purl: &str) -> bool {
    let package = purl.split(['?', '#']).next().unwrap_or_default();
    let name = package.rsplit('/').next().unwrap_or_default();
    name.rsplit_once('@')
        .is_some_and(|(name, version)| !name.is_empty() && !version.is_empty())
}

fn has_version(cpe: &str) -> bool {
    let cpe = cpe.replace("\\:", "");
    let version_position = if cpe.starts_with("cpe:/") { 4 } else { 5 };
    cpe.split(':')
        .nth(version_position)
        .is_some_and(|version| !matches!(version, "" | "*" | "-"))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AnswerLookupResult<'a> {
    Applies(&'a PackageFieldOverride),
    Outdated(&'a PackageFieldOverride),
    None,
}

pub fn find_answer_or_suggestion<'a>(
    overrides: &'a [PackageFieldOverride],
    answer_key: &str,
    field: AnswerField,
    question: Option<&str>,
    texts: &PackageCurrentTexts,
) -> AnswerLookupResult<'a> {
    let answers = overrides.iter().filter(|answer| {
        answer.answer_key == answer_key
            && answer.field == field
            && answer.question.as_deref() == question
    });
    let fits = answers.map(|answer| {
        let stored_text = answer.expected_text.as_deref();
        (answer_fit(answer, question, stored_text, texts), answer)
    });
    fits.max_by_key(|(fit, _)| *fit).into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AnswerFit {
    WrongQuestion,
    OtherVersion,
    NoText,
    SameText,
}

impl AnswerFit {
    pub(crate) fn applies(self) -> bool {
        self >= Self::NoText
    }
}

fn answer_fit(
    answer: &PackageFieldOverride,
    question: Option<&str>,
    stored_text: Option<&str>,
    texts: &PackageCurrentTexts,
) -> AnswerFit {
    let required = required_texts_for_kind(
        &answer.answer_key,
        answer.field,
        question,
        &answer.value,
        stored_text,
        texts,
    );
    let is_same_text = match required {
        RequiredTexts::NoTextAllVersions => return AnswerFit::NoText,
        RequiredTexts::NoTextUnlessPackagesPresent {
            version,
            lock_ecosystem_packages_present,
        } => {
            let applies = !lock_ecosystem_packages_present || stored_text == Some(version.as_str());
            return if applies {
                AnswerFit::NoText
            } else {
                AnswerFit::OtherVersion
            };
        }
        RequiredTexts::LockChecksumAndPackageVersion {
            checksum,
            version,
            needs_same_version,
        } => stored_text
            .and_then(|text| text.split_once('\n'))
            .is_some_and(|(stored_checksum, stored_version)| {
                stored_checksum == checksum && (!needs_same_version || stored_version == version)
            }),
        RequiredTexts::ExactText(required) => stored_text == Some(required.as_str()),
        RequiredTexts::SameLicenses(current) => stored_text.is_some_and(|stored| {
            license_lines_with_current_ids(stored) == license_lines_with_current_ids(&current)
        }),
        RequiredTexts::SameLibraryNames(current) => {
            return library_answer_fit(answer, stored_text.unwrap_or_default(), &current);
        }
        RequiredTexts::EveryPathIsStored {
            version,
            needs_same_version,
            paths,
        } => stored_text.is_some_and(|text| {
            let mut lines = text.lines();
            let is_same_version = lines.next() == Some(version.as_str());
            let stored: HashSet<&str> = lines.collect();
            (is_same_version || !needs_same_version)
                && paths.iter().all(|path| stored.contains(path.as_str()))
        }),
        RequiredTexts::AnyLineIsStorePath(places) => stored_text.is_some_and(|text| {
            places
                .iter()
                .any(|place| place == text || text.lines().any(|line| line == place))
        }),
    };
    if is_same_text {
        AnswerFit::SameText
    } else {
        AnswerFit::OtherVersion
    }
}

fn license_lines_with_current_ids(text: &str) -> BTreeSet<String> {
    let with_current_ids = |line: &str| {
        let license = line.parse::<LicenseExpression>();
        license.map_or_else(|_| line.to_owned(), |license| license.to_string())
    };
    text.split('\n').map(with_current_ids).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ProgramLibrary<'a> {
    name_without_version: Option<&'a str>,
    listed_name: &'a str,
}

fn parse_question_libraries(text: &str) -> BTreeSet<ProgramLibrary<'_>> {
    text.lines()
        .map(|line| match line.split_once('\t') {
            Some((name, listed_name)) => ProgramLibrary {
                name_without_version: Some(name),
                listed_name,
            },
            None => ProgramLibrary {
                name_without_version: None,
                listed_name: line,
            },
        })
        .collect()
}

fn library_answer_fit(answer: &PackageFieldOverride, stored: &str, current: &str) -> AnswerFit {
    let listed_names = |text| -> BTreeSet<&str> {
        let libraries = parse_question_libraries(text).into_iter();
        libraries.map(|library| library.listed_name).collect()
    };
    if listed_names(stored) == listed_names(current) {
        return AnswerFit::SameText;
    }
    match AnswerContent::from_json(&answer.value) {
        Some(AnswerContent::Libraries(checked))
            if translate_checked_libraries(&checked, stored, current).is_some() =>
        {
            AnswerFit::NoText
        }
        _ => AnswerFit::OtherVersion,
    }
}

fn translate_checked_libraries(
    checked: &[String],
    stored: &str,
    current: &str,
) -> Option<Vec<String>> {
    let checked: BTreeSet<&str> = checked
        .iter()
        .map(|name| linked_library_name(name))
        .collect();
    let by_name = |text| {
        let mut by_name: BTreeMap<_, BTreeSet<&str>> = BTreeMap::new();
        for library in parse_question_libraries(text) {
            let listed_names = by_name.entry(library.name_without_version?).or_default();
            listed_names.insert(library.listed_name);
        }
        Some(by_name)
    };
    let (stored, current) = (by_name(stored)?, by_name(current)?);
    if stored.len() != current.len() {
        return None;
    }
    let mut translated = Vec::new();
    for (name, old) in &stored {
        let new = current.get(name).filter(|new| new.len() == old.len())?;
        let still_checked: BTreeSet<&str> = old.intersection(&checked).copied().collect();
        if old == new {
            translated.extend(still_checked);
        } else if still_checked.len() == old.len() {
            translated.extend(new);
        } else if !still_checked.is_empty() {
            return None;
        }
    }
    Some(translated.into_iter().map(str::to_owned).collect())
}

impl<'a> From<Option<(AnswerFit, &'a PackageFieldOverride)>> for AnswerLookupResult<'a> {
    fn from(best: Option<(AnswerFit, &'a PackageFieldOverride)>) -> Self {
        match best {
            Some((fit, answer)) if fit.applies() => Self::Applies(answer),
            Some((_, answer)) => Self::Outdated(answer),
            None => Self::None,
        }
    }
}

impl PackageFieldOverride {
    pub(crate) fn source(&self) -> ValueSource {
        ValueSource::Answer {
            user: self.user.clone(),
            reason: self.reason.as_deref().map(strip_secrets_from_address),
        }
    }

    pub fn full_typed_value(&self) -> Option<Value> {
        let is_upload = self.value.get(UPLOADED_SBOM).is_some();
        (!is_upload).then(|| remove_secrets_from_addresses(&self.value))
    }

    pub fn make_answer_first_suggestion(&self) -> LicenseOrCreatorSuggestion {
        let value = if self.value.get(UPLOADED_SBOM).is_some() {
            UPLOADED_SBOM.to_owned()
        } else {
            match remove_secrets_from_addresses(&self.value) {
                Value::String(text) => text,
                other => other.to_string(),
            }
        };
        LicenseOrCreatorSuggestion {
            value,
            found_in: EARLIER_ANSWER.to_owned(),
            confidence: None,
        }
    }
}

type AnswerPlace<'a> = (&'a str, AnswerField, Option<&'a str>);

type AgeAnswerAndExpectedText<'a> = (usize, &'a PackageFieldOverride, Option<&'a str>);

pub(crate) struct AnswerLookup<'a> {
    answers: HashMap<AnswerPlace<'a>, Vec<AgeAnswerAndExpectedText<'a>>>,
}

impl<'a> AnswerLookup<'a> {
    pub(crate) fn new(overrides: &'a [PackageFieldOverride]) -> Self {
        let mut answers: HashMap<_, Vec<_>> = HashMap::new();
        for (age_position, answer) in overrides.iter().enumerate() {
            let own = (
                answer.answer_key.as_str(),
                answer.question.as_deref(),
                answer.expected_text.as_deref(),
            );
            let others = answer.other_package_questions.iter().map(|other| {
                let expected_text = other.expected_text.as_deref();
                let question = Some(other.question.as_str());
                (other.answer_key.as_str(), question, expected_text)
            });
            for (answer_key, question, expected_text) in std::iter::once(own).chain(others) {
                let place = (answer_key, answer.field, question);
                let of_place = answers.entry(place).or_default();
                of_place.push((age_position, answer, expected_text));
            }
        }
        Self { answers }
    }

    fn of_place<'p>(&'p self, place: AnswerPlace<'p>) -> &'p [AgeAnswerAndExpectedText<'a>] {
        self.answers.get(&place).map_or(&[][..], Vec::as_slice)
    }

    pub(crate) fn find(
        &self,
        answer_key: &str,
        field: AnswerField,
        question: Option<&str>,
        texts: &PackageCurrentTexts,
    ) -> AnswerLookupResult<'a> {
        let answers = self.of_place((answer_key, field, question)).iter();
        let fits = answers.map(|&(_, answer, expected_text)| {
            let fit = answer_fit(answer, question, expected_text, texts);
            (fit, answer)
        });
        fits.max_by_key(|(fit, _)| *fit).into()
    }

    pub(crate) fn answers_for_places<'p>(
        &'p self,
        places: impl Iterator<Item = (&'p str, &'p str, &'p PackageCurrentTexts)>,
        is_allowed: impl Fn(&PackageFieldOverride, &ContentsQuestionText) -> bool,
    ) -> Vec<(AnswerFit, &'a PackageFieldOverride)> {
        let mut answers: Vec<_> = places
            .flat_map(|(answer_key, question, texts)| {
                let place = (answer_key, AnswerField::Contents, Some(question));
                let answers = self.of_place(place).iter();
                answers.map(move |&answer| (texts, question, answer))
            })
            .map(|(texts, question, (age_position, answer, expected_text))| {
                let asked = texts.contents.get(question);
                let fit = if asked.is_some_and(|asked| is_allowed(answer, asked)) {
                    answer_fit(answer, Some(question), expected_text, texts)
                } else {
                    AnswerFit::WrongQuestion
                };
                (fit, age_position, answer)
            })
            .collect();
        answers.sort_by_key(|&(fit, age_position, _)| std::cmp::Reverse((fit, age_position)));
        let answers = answers.into_iter();
        answers.map(|(fit, _, answer)| (fit, answer)).collect()
    }

    pub(crate) fn applying(
        &self,
        answer_key: &str,
        field: AnswerField,
        texts: &PackageCurrentTexts,
    ) -> Option<&'a PackageFieldOverride> {
        match self.find(answer_key, field, None, texts) {
            AnswerLookupResult::Applies(answer) => Some(answer),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn answer(value: &str, expected_text: Option<&str>) -> PackageFieldOverride {
        PackageFieldOverride {
            answer_id: Uuid::nil(),
            answer_key: "cargo:ring".into(),
            field: AnswerField::License,
            question: None,
            expected_text: expected_text.map(Into::into),
            other_package_questions: Vec::new(),
            value: json!(value),
            reason: None,
            user: Some("anna".into()),
        }
    }

    fn texts() -> PackageCurrentTexts {
        PackageCurrentTexts {
            version: Some("2.4.0".into()),
            version_places: ["/nix/store/a-gateway".to_owned()].into(),
            from_lock_or_list: false,
            license: "a".into(),
            contents: [(
                "src/custom.lock".to_owned(),
                ContentsQuestionText {
                    text: "sha".into(),
                    unread_lines: Some("broken line".into()),
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_newest_answer_for_the_current_text_applies() {
        use AnswerLookupResult::{Applies, None as NoAnswer, Outdated};
        let answers = [
            answer("MIT", Some("a")),
            answer("ISC", Some("a")),
            answer("Apache-2.0", Some("b")),
        ];
        let find = |overrides, key, license: &str| {
            let texts = PackageCurrentTexts {
                license: license.into(),
                ..texts()
            };
            find_answer_or_suggestion(overrides, key, AnswerField::License, None, &texts)
        };
        assert_eq!(find(&answers, "cargo:ring", "a"), Applies(&answers[1]));
        assert_eq!(find(&answers, "cargo:ring", "b"), Applies(&answers[2]));
        assert_eq!(find(&answers, "cargo:ring", "c"), Outdated(&answers[2]));
        assert_eq!(find(&answers, "cargo:cc", "a"), NoAnswer);
        assert_eq!(
            find_answer_or_suggestion(&answers, "cargo:ring", AnswerField::Creator, None, &texts()),
            NoAnswer
        );

        let without_text = [answer("MIT", None), answer("ISC", Some("a"))];
        assert_eq!(
            find(&without_text, "cargo:ring", "c"),
            Outdated(&without_text[1])
        );
    }

    #[test]
    fn an_answer_is_tied_to_the_text_of_its_kind() {
        let file = Some("src/custom.lock");
        let purl = "pkg:generic/%40acme/gateway";
        for (field, question, value, expected) in [
            (AnswerField::Name, None, json!("Gateway"), None),
            (AnswerField::Creator, None, json!("a@b.example"), None),
            (AnswerField::DeclaredLicense, None, json!("MIT"), None),
            (AnswerField::Included, None, json!(false), None),
            (AnswerField::License, None, json!("MIT"), Some("a")),
            (
                AnswerField::Version,
                None,
                json!("2.4.1"),
                Some("/nix/store/a-gateway"),
            ),
            (AnswerField::Purl, None, json!(purl), None),
            (
                AnswerField::Purl,
                None,
                json!(format!("{purl}@2.4.0?arch=x86")),
                Some("2.4.0"),
            ),
            (
                AnswerField::Cpe,
                None,
                json!("cpe:2.3:a:acme\\:x:gateway:*:*:*:*:*:*:*:*"),
                None,
            ),
            (
                AnswerField::Cpe,
                None,
                json!("cpe:2.3:a:acme:gateway:2.4.0:*:*:*:*:*:*:*"),
                Some("2.4.0"),
            ),
            (
                AnswerField::Cpe,
                None,
                json!("cpe:/a:acme:gateway:2.4.0"),
                Some("2.4.0"),
            ),
            (
                AnswerField::SourceUrl,
                None,
                json!("https://acme.example/source"),
                None,
            ),
            (
                AnswerField::SourceUrl,
                None,
                json!("https://acme.example/v2.4.0.tar.gz"),
                Some("2.4.0"),
            ),
            (
                AnswerField::AddedPackages,
                Some(ADDED_INSIDE),
                json!([]),
                Some("2.4.0"),
            ),
            (
                AnswerField::AddedPackages,
                Some(ADDED_NOT_DELIVERED),
                json!([]),
                None,
            ),
            (
                AnswerField::Contents,
                file,
                json!("no_other_packages"),
                Some("2.4.0"),
            ),
            (
                AnswerField::Contents,
                file,
                json!({"packages": [{"name": "ring"}]}),
                Some("2.4.0"),
            ),
            (
                AnswerField::Contents,
                file,
                json!("lists_no_packages"),
                None,
            ),
            (AnswerField::Contents, file, json!("use_lock_file"), None),
            (AnswerField::Contents, file, json!({"package": "box"}), None),
            (
                AnswerField::Contents,
                file,
                json!({"uploaded_sbom": {"packages": [{"name": "ring"}]}}),
                Some("sha"),
            ),
            (
                AnswerField::Contents,
                file,
                json!({"libraries": ["zlib"]}),
                Some("sha"),
            ),
            (
                AnswerField::Contents,
                file,
                json!("unread_lines_are_no_packages"),
                Some("broken line"),
            ),
        ] {
            let required =
                required_texts_for_kind("nix:gateway", field, question, &value, None, &texts());
            let expected = match expected {
                None => RequiredTexts::NoTextAllVersions,
                Some(text) if field == AnswerField::Version => {
                    RequiredTexts::AnyLineIsStorePath(vec![text.to_owned()])
                }
                Some(text) if value.get("libraries").is_some() => {
                    RequiredTexts::SameLibraryNames(text.to_owned())
                }
                Some(text) if field == AnswerField::License => {
                    RequiredTexts::SameLicenses(text.to_owned())
                }
                Some(text) => RequiredTexts::ExactText(text.to_owned()),
            };
            assert_eq!(required, expected, "{field:?} {value}");
            let of_product =
                required_texts_for_kind("product", field, question, &value, None, &texts());
            assert_eq!(of_product, RequiredTexts::NoTextAllVersions);
        }
    }

    #[test]
    fn a_source_address_with_the_version_of_its_time_is_not_for_all_versions() {
        let old = json!("https://acme.example/v2.3.0.tar.gz");
        let field = AnswerField::SourceUrl;
        let required = |stored_text| {
            required_texts_for_kind("nix:gateway", field, None, &old, stored_text, &texts())
        };
        assert_eq!(
            required(Some("2.3.0")),
            RequiredTexts::ExactText("2.4.0".to_owned())
        );
        assert_eq!(required(None), RequiredTexts::NoTextAllVersions);
    }

    #[test]
    fn contents_answers_have_one_stored_form() {
        for (value, expected) in [
            (json!("no_other_packages"), AnswerContent::NoOtherPackages),
            (json!("lists_no_packages"), AnswerContent::ListsNoPackages),
            (json!("use_lock_file"), AnswerContent::UseLockFile),
            (
                json!("unread_lines_are_no_packages"),
                AnswerContent::UnreadLinesAreNoPackages,
            ),
            (
                json!({"package": "nixosConfigurations.box"}),
                AnswerContent::Package("nixosConfigurations.box".into()),
            ),
            (
                json!({"packages": [{"name": "zlib", "version": "1.3.1"}]}),
                AnswerContent::Packages(vec![LockFilePackage {
                    name: "zlib".into(),
                    version: "1.3.1".into(),
                    ..Default::default()
                }]),
            ),
            (
                json!({"uploaded_sbom": {"packages": [{"name": "zlib"}]}}),
                AnswerContent::UploadedSbom(LockFileReadResult {
                    packages: vec![LockFilePackage {
                        name: "zlib".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            ),
            (
                json!({"libraries": ["zlib"]}),
                AnswerContent::Libraries(vec!["zlib".into()]),
            ),
        ] {
            let read = AnswerContent::from_json(&value).expect("stored form is read");
            assert_eq!(read, expected);
            let written = serde_json::to_value(&read).expect("answer is written");
            assert_eq!(AnswerContent::from_json(&written), Some(expected));
        }
    }
}
