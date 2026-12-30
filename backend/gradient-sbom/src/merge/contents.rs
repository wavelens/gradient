/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap};
use std::hash::Hash;
use std::slice;
use std::sync::Arc;

use serde::Deserialize;
use uuid::Uuid;

use super::MergeState;
use super::dependencies::top_level_packages;
use super::files::store_path_for_output_or_source_file;
use super::packages::{PackageDraft, PackageList, PackageSource, collect_package_facts};
use crate::address::strip_secrets_from_address;
use crate::answers::{
    AnswerContent, AnswerContentKind, AnswerField, AnswerIdAndKind, ContentsQuestionTarget,
    ContentsQuestionText, LOCK_FILE_QUESTION_PREFIX, PackageFieldOverride, QuestionCoverage,
};
use crate::input::{LockFileAndProgram, LockFilePackage, LockFileReadResult, UnreadLockFileReason};
use crate::model::{LicenseOrCreatorSuggestion, OpenQuestionKind};

const MAX_LISTED_LINES_OR_PACKAGES: usize = 20;

pub(super) type ProgramLockFile = (
    LockFileAndProgram,
    Result<LockFileReadResult, UnreadLockFileReason>,
);

#[derive(Debug, Clone)]
pub(super) struct PackageQuestion {
    pub(super) package: usize,
    pub(super) question: String,
}

pub(super) struct OpenContentsQuestion {
    pub(super) places: Vec<PackageQuestion>,
    pub(super) kind: OpenQuestionKind,
    pub(super) field: AnswerField,
    pub(super) suggestions: Vec<LicenseOrCreatorSuggestion>,
    pub(super) missing_dependency_names: Vec<String>,
    pub(super) part_unknown: bool,
}

#[derive(Default)]
pub(super) struct SourceSnapshot<'q> {
    pub(super) text: &'q str,
    pub(super) unread_lines_text: Option<&'q str>,
    pub(super) has_lock_file: bool,
    pub(super) lock_file_packages: &'q [LockFilePackage],
    pub(super) lock_file_paths: &'q [String],
    pub(super) covered_files: Option<&'q QuestionCoverage>,
}

#[derive(Default)]
pub(super) struct SharedLockFileGroup<'a> {
    files: Vec<(&'a ProgramLockFile, Vec<PackageQuestion>)>,
    by_hash: HashMap<&'a str, Vec<usize>>,
}

impl<'a> SharedLockFileGroup<'a> {
    pub(super) fn add(&mut self, lock_file: &'a ProgramLockFile, package: usize) {
        let (file, read) = lock_file;
        let place = PackageQuestion {
            package,
            question: file.path.clone(),
        };
        let same_hash = self.by_hash.entry(&file.sha256).or_default();
        let same_file = same_hash
            .iter()
            .copied()
            .filter(|_| !file.sha256.is_empty())
            .find(|&index| self.files[index].0.1 == *read);
        match same_file {
            Some(index) => self.files[index].1.push(place),
            None => {
                same_hash.push(self.files.len());
                self.files.push((lock_file, vec![place]));
            }
        }
    }
}

impl<'a> MergeState<'a> {
    pub(super) fn add_lock_file_packages(&mut self, lock_files: SharedLockFileGroup<'a>) {
        for ((file, read), places) in lock_files.files {
            let source = PackageSource::LockFile { path: &file.path };
            let packages = read
                .as_ref()
                .map_or(&[][..], |read| read.packages.as_slice());
            let missing = PackageEntryIndex::new(packages).missing_dependencies();
            let (kind, unread_lines_text) = match read {
                Ok(read) if read.unread_lines.is_empty() && missing.is_empty() => {
                    self.add_packages_below_program(read, &source, &places);
                    continue;
                }
                Ok(read) => (
                    OpenQuestionKind::FailedLockFile {
                        error: lock_file_error_text(&read.unread_lines, &missing),
                    },
                    (!read.unread_lines.is_empty()).then_some(file.unread_lines_text.as_str()),
                ),
                Err(
                    UnreadLockFileReason::NoReader
                    | UnreadLockFileReason::ReaderBusy
                    | UnreadLockFileReason::ReleaseTimeUsedUp,
                ) => (OpenQuestionKind::UnknownLockFile, None),
                Err(
                    UnreadLockFileReason::TooLarge
                    | UnreadLockFileReason::TooManyFiles
                    | UnreadLockFileReason::TooManyPackages,
                ) => (OpenQuestionKind::LockFileTooLarge, None),
                Err(
                    UnreadLockFileReason::ReaderTimedOut(error)
                    | UnreadLockFileReason::Failed(error),
                ) => (
                    OpenQuestionKind::FailedLockFile {
                        error: strip_secrets_from_address(error),
                    },
                    None,
                ),
            };
            let current = SourceSnapshot {
                text: &file.sha256,
                unread_lines_text,
                lock_file_packages: packages,
                ..Default::default()
            };
            let is_unread = is_not_read_yet(read);
            for places in self.group_by_saved_answer(places, &kind, &current) {
                if is_unread {
                    let paths = places.iter().map(|place| place.question.clone());
                    self.unread_lock_paths.extend(paths);
                    self.register_question_without_applying_answer(&places, &kind, &current);
                    continue;
                }
                let answer = self.apply_answer_and_add_packages(&places, &kind, &current);
                let is_uploaded = matches!(answer, Ok(AnswerContent::UploadedSbom(_)));
                if let Ok(read) = read
                    && !is_uploaded
                {
                    self.add_packages_below_program(read, &source, &places);
                }
                if let Err(earlier) = answer {
                    self.record_unanswered_question_with_previous_answer(
                        places,
                        kind.clone(),
                        &current,
                        earlier,
                    );
                }
            }
        }
    }

    fn group_by_saved_answer(
        &mut self,
        places: Vec<PackageQuestion>,
        kind: &OpenQuestionKind,
        current: &SourceSnapshot<'_>,
    ) -> Vec<Vec<PackageQuestion>> {
        if places.len() == 1 {
            return vec![places];
        }
        let mut groups: Vec<(Option<Uuid>, Vec<PackageQuestion>)> = Vec::new();
        for place in places {
            let answer = self.find_fitting_answer(slice::from_ref(&place), kind, current);
            let answer_id = answer.ok().map(|(answer, _)| answer.answer_id);
            match groups.iter_mut().find(|(id, _)| *id == answer_id) {
                Some((_, places)) => places.push(place),
                None => groups.push((answer_id, vec![place])),
            }
        }
        groups.into_iter().map(|(_, places)| places).collect()
    }

    pub(super) fn answer_question_and_add_packages(
        &mut self,
        places: &[PackageQuestion],
        kind: OpenQuestionKind,
        current: &SourceSnapshot<'_>,
    ) -> Option<AnswerContent> {
        let earlier = match self.apply_answer_and_add_packages(places, &kind, current) {
            Ok(content) => return Some(content),
            Err(earlier) => earlier,
        };
        let places = places.to_vec();
        self.record_unanswered_question_with_previous_answer(places, kind, current, earlier);
        None
    }

    pub(super) fn record_unanswered_question_with_previous_answer(
        &mut self,
        places: Vec<PackageQuestion>,
        kind: OpenQuestionKind,
        current: &SourceSnapshot<'_>,
        earlier: Option<&PackageFieldOverride>,
    ) {
        let suggestion = earlier.map(PackageFieldOverride::make_answer_first_suggestion);
        self.record_contents_question(OpenContentsQuestion {
            places,
            kind,
            field: AnswerField::Contents,
            suggestions: suggestion.into_iter().collect(),
            missing_dependency_names: PackageEntryIndex::new(current.lock_file_packages)
                .missing_dependencies(),
            part_unknown: true,
        });
    }

    pub(super) fn apply_answer_and_add_packages(
        &mut self,
        places: &[PackageQuestion],
        kind: &OpenQuestionKind,
        current: &SourceSnapshot<'_>,
    ) -> Result<AnswerContent, Option<&'a PackageFieldOverride>> {
        let (answer, content) = self.find_fitting_answer(places, kind, current)?;
        self.add_packages_and_ask_missing(answer, &content, places, kind, current);
        Ok(content)
    }

    pub(super) fn add_packages_and_ask_missing(
        &mut self,
        answer: &'a PackageFieldOverride,
        content: &AnswerContent,
        places: &[PackageQuestion],
        kind: &OpenQuestionKind,
        current: &SourceSnapshot<'_>,
    ) {
        self.add_packages_from_answer(content, answer, places);
        let missing = remaining_missing_package_names(content, current.lock_file_packages);
        if !missing.is_empty() {
            self.record_contents_question(OpenContentsQuestion {
                places: places.to_vec(),
                kind: kind_after_missing_packages(kind.clone(), &missing),
                field: AnswerField::Contents,
                suggestions: vec![answer.make_answer_first_suggestion()],
                missing_dependency_names: missing,
                part_unknown: true,
            });
        }
        self.store_current_answer(places, kind, answer);
    }

    pub(super) fn register_question_without_applying_answer(
        &mut self,
        places: &[PackageQuestion],
        kind: &OpenQuestionKind,
        current: &SourceSnapshot<'_>,
    ) {
        if let Ok((answer, _)) = self.find_fitting_answer(places, kind, current) {
            self.store_current_answer(places, kind, answer);
        }
    }

    fn store_current_answer(
        &mut self,
        places: &[PackageQuestion],
        kind: &OpenQuestionKind,
        answer: &PackageFieldOverride,
    ) {
        let answered = AnswerIdAndKind {
            answer_id: answer.answer_id,
            kind: Arc::new(kind.clone()),
        };
        for place in places {
            let texts = &mut self.packages[place.package].facts.current_texts;
            let answered_questions = &mut texts.answer_and_kind_by_question;
            answered_questions.insert(place.question.clone(), answered.clone());
        }
    }

    pub(super) fn find_fitting_answer(
        &mut self,
        places: &[PackageQuestion],
        kind: &OpenQuestionKind,
        current: &SourceSnapshot<'_>,
    ) -> Result<(&'a PackageFieldOverride, AnswerContent), Option<&'a PackageFieldOverride>> {
        for place in places {
            let text = self.contents_question_text(place, kind, current);
            let contents = &mut self.packages[place.package].facts.current_texts.contents;
            contents.insert(place.question.clone(), text);
        }
        let saved_answers = |places: &[PackageQuestion]| {
            let asked_places = places.iter().map(|place| {
                let facts = &self.packages[place.package].facts;
                let answer_key = facts.answer_key.as_str();
                (answer_key, place.question.as_str(), &facts.current_texts)
            });
            self.answers
                .answers_for_places(asked_places, |answer, asked| {
                    match AnswerContentKind::deserialize(&answer.value) {
                        Ok(kind) if !asked.allows_answer_kind(&kind) => false,
                        Ok(AnswerContentKind::Package(name)) => {
                            self.delivered_packages_for_output(&name, places).is_some()
                        }
                        kind => kind.is_ok(),
                    }
                })
        };
        let answers = saved_answers(places);
        let mut fitting = answers.iter().filter(|(fit, _)| fit.applies());
        let applying = fitting.find_map(|&(_, answer)| {
            let content = AnswerContent::from_json(&answer.value)?;
            Some((answer, content))
        });
        applying.ok_or_else(|| {
            let mut earlier = places.iter().map(|place| {
                let answers = saved_answers(slice::from_ref(place));
                answers.first().map(|(_, answer)| *answer)
            });
            let first = earlier.next()??;
            let is_shared =
                earlier.all(|other| other.is_some_and(|other| other.value == first.value));
            is_shared.then_some(first)
        })
    }

    fn contents_question_text(
        &self,
        place: &PackageQuestion,
        kind: &OpenQuestionKind,
        current: &SourceSnapshot<'_>,
    ) -> ContentsQuestionText {
        let text = match current.text {
            "" => self.checksum_or_store_path(place),
            text => text.to_owned(),
        };
        let unread_lines = current.unread_lines_text.map(|lines| match lines {
            "" => text.clone(),
            lines if strip_secrets_from_address(lines) != lines => text.clone(),
            lines => lines.to_owned(),
        });
        let question = place.question.as_str();
        let path = question.strip_prefix(LOCK_FILE_QUESTION_PREFIX);
        let path = [path.unwrap_or(question).to_owned()];
        let covered = current.covered_files;
        let paths = match covered {
            Some(covered) => &covered.lock_file_paths,
            None if current.lock_file_paths.is_empty() => &path[..],
            None => current.lock_file_paths,
        };
        let mut paths = paths.iter();
        ContentsQuestionText {
            text,
            unread_lines,
            target: question_target_from_kind(kind, current),
            has_lock_file: current.has_lock_file,
            covered_files: covered.cloned(),
            lock_ecosystem_packages_present: paths
                .any(|path| self.lock_ecosystem_packages_present(place.package, path)),
        }
    }

    fn checksum_or_store_path(&self, place: &PackageQuestion) -> String {
        let package = &self.packages[place.package];
        let facts = &package.facts;
        let mut files = facts.files.iter().zip(&facts.file_places);
        let file = files.find(|(_, file_place)| file_place.question == place.question);
        file.and_then(|(file, _)| file.sha512.clone())
            .or_else(|| {
                let outputs = package.derivation_outputs();
                store_path_for_output_or_source_file(outputs, &place.question).map(str::to_owned)
            })
            .unwrap_or_else(|| {
                let texts = &facts.current_texts;
                texts.version_or_first_location().to_owned()
            })
    }

    pub(super) fn record_contents_question(&mut self, question: OpenContentsQuestion) {
        for place in &question.places {
            let package = &mut self.packages[place.package];
            package.has_contents = true;
            package.contents_question_unanswered = true;
        }
        self.questions.push(question);
    }

    pub(super) fn add_package_to_open_question(
        &mut self,
        place: &PackageQuestion,
        others: &[usize],
        earlier: Option<&PackageFieldOverride>,
    ) -> bool {
        let open = self.questions.iter_mut().find(|open| {
            let mut places = open.places.iter();
            places.any(|asked| asked.question == place.question && others.contains(&asked.package))
        });
        let Some(open) = open else {
            return false;
        };
        let earlier = earlier.map(PackageFieldOverride::make_answer_first_suggestion);
        open.suggestions
            .retain(|found| earlier.as_ref() == Some(found));
        open.places.push(place.clone());
        let package = &mut self.packages[place.package];
        package.has_contents = true;
        package.contents_question_unanswered = true;
        true
    }

    fn add_packages_from_answer(
        &mut self,
        content: &AnswerContent,
        answer: &'a PackageFieldOverride,
        places: &[PackageQuestion],
    ) {
        match content {
            AnswerContent::Libraries(libraries) => {
                let place = &places[0];
                let texts = &self.packages[place.package].facts.current_texts;
                let translated = texts.translate_answer_libraries(answer, libraries);
                for ticked in translated.as_ref().unwrap_or(libraries) {
                    for library in self.linked_libraries_for_ticked_name(place.package, ticked) {
                        let library = self.add_linked_library(&library, place);
                        self.packages[place.package].depends_on.insert(library);
                    }
                }
            }
            AnswerContent::NoOtherPackages
            | AnswerContent::ListsNoPackages
            | AnswerContent::UseLockFile
            | AnswerContent::UnreadLinesAreNoPackages => {}
            AnswerContent::Package(name) => {
                if let Some(packages) = self.delivered_packages_for_output(name, places) {
                    self.add_dependencies_to_place_packages(places, &packages);
                }
            }
            AnswerContent::Packages(packages) => {
                let read = LockFileReadResult {
                    packages: packages.clone(),
                    ..Default::default()
                };
                self.add_packages_below_program(&read, &PackageSource::Answer(answer), places);
            }
            AnswerContent::UploadedSbom(read) => {
                self.add_packages_below_program(read, &PackageSource::UploadedSbom, places);
                for place in places {
                    self.packages[place.package].uploaded_dependencies_incomplete |=
                        read.main_dependencies_incomplete;
                }
            }
        }
    }

    fn delivered_packages_for_output(
        &self,
        name: &str,
        places: &[PackageQuestion],
    ) -> Option<Vec<usize>> {
        let paths = self.input.named_package_outputs.get(name)?;
        let packages: Vec<usize> = paths
            .iter()
            .map(|path| {
                let package = self.package_by_store_path.get(path.as_str()).copied();
                package.filter(|&package| self.packages[package].delivered)
            })
            .collect::<Option<_>>()?;
        let every_place_has_another_package = places
            .iter()
            .all(|place| packages.iter().any(|&package| package != place.package));
        every_place_has_another_package.then_some(packages)
    }

    fn add_packages_below_program(
        &mut self,
        read: &LockFileReadResult,
        source: &PackageSource<'_>,
        places: &[PackageQuestion],
    ) {
        let owner = self.create_package_owners(places);
        let added = self.add_packages_with_dependencies(read, source, &owner);
        let top_level = top_level_packages(
            &added
                .clone()
                .map(|index| {
                    let dependencies = self.packages[index].depends_on.iter();
                    dependencies.map(|index| index - added.start).collect()
                })
                .collect::<Vec<_>>(),
        );
        let top_level: Vec<usize> = top_level.iter().map(|index| index + added.start).collect();
        self.add_dependencies_to_place_packages(places, &top_level);
    }

    fn add_dependencies_to_place_packages(
        &mut self,
        places: &[PackageQuestion],
        dependencies: &[usize],
    ) {
        for place in places {
            let package = &mut self.packages[place.package];
            package.has_contents = true;
            let others = dependencies.iter().filter(|&&other| other != place.package);
            package.depends_on.append(&mut others.copied().collect());
        }
    }

    pub(super) fn create_package_owners(&self, places: &[PackageQuestion]) -> PackageList {
        let first = &self.packages[places[0].package].facts;
        PackageList {
            places: places
                .iter()
                .map(|place| {
                    let answer_key = &self.packages[place.package].facts.answer_key;
                    format!("{answer_key} {}", place.question)
                })
                .collect(),
            store_hash: first.store_hash.clone(),
            first_stored: first.first_stored,
        }
    }

    pub(super) fn add_packages_with_dependencies(
        &mut self,
        read: &LockFileReadResult,
        source: &PackageSource<'_>,
        owner: &PackageList,
    ) -> std::ops::Range<usize> {
        let start = self.packages.len();
        let index = PackageEntryIndex::new(&read.packages);
        for (position, package) in read.packages.iter().enumerate() {
            let needed = package.dependencies.iter();
            let needed: Vec<DependencyLookup> = needed
                .map(|dependency| index.lookup_dependency(dependency))
                .collect();
            let optional = package.optional_dependencies.iter();
            let optional: Vec<DependencyLookup> = optional
                .map(|dependency| index.lookup_dependency(dependency))
                .filter(|found| *found != DependencyLookup::Missing)
                .collect();
            let found = || needed.iter().chain(&optional);
            let facts = collect_package_facts(
                package,
                read.has_no_versions,
                source,
                owner,
                &self.input.custom_licenses,
            );
            self.packages.push(PackageDraft {
                uploaded_as_answer: matches!(source, PackageSource::UploadedSbom),
                dependencies_known: read.records_dependencies
                    && !package.dependencies_incomplete
                    && found().all(|found| matches!(found, DependencyLookup::Found(_))),
                depends_on: found()
                    .filter_map(|found| match found {
                        DependencyLookup::Found(found) => Some(*found),
                        DependencyLookup::Multiple | DependencyLookup::Missing => None,
                    })
                    .filter(|&dependency| dependency != position)
                    .map(|dependency| start + dependency)
                    .collect(),
                ..PackageDraft::from_facts(facts)
            });
        }
        start..self.packages.len()
    }
}

pub(super) fn is_not_read_yet(read: &Result<LockFileReadResult, UnreadLockFileReason>) -> bool {
    read.as_ref()
        .is_err_and(UnreadLockFileReason::is_not_read_yet)
}

fn question_target_from_kind(
    kind: &OpenQuestionKind,
    current: &SourceSnapshot<'_>,
) -> ContentsQuestionTarget {
    let was_read = current.unread_lines_text.is_some() || !current.lock_file_packages.is_empty();
    match kind {
        OpenQuestionKind::StaticLibrariesLinked { .. } => {
            ContentsQuestionTarget::StaticallyLinkedLibraries
        }
        OpenQuestionKind::SubfolderLockFileListsProgram => {
            ContentsQuestionTarget::UnreadableLockFile
        }
        OpenQuestionKind::UnknownLockFile
        | OpenQuestionKind::FailedLockFile { .. }
        | OpenQuestionKind::LockFileTooLarge
            if !was_read =>
        {
            ContentsQuestionTarget::UnreadableLockFile
        }
        _ => ContentsQuestionTarget::Packages,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DependencyLookup {
    Found(usize),
    Multiple,
    Missing,
}

pub(super) struct PackageEntryIndex<'p> {
    packages: &'p [LockFilePackage],
    by_name: HashMap<&'p str, DependencyLookup>,
    by_name_and_version: HashMap<(&'p str, &'p str), DependencyLookup>,
}

impl<'p> PackageEntryIndex<'p> {
    pub(super) fn new(packages: &'p [LockFilePackage]) -> Self {
        let mut index = Self {
            packages,
            by_name: HashMap::new(),
            by_name_and_version: HashMap::new(),
        };
        for (position, package) in packages.iter().enumerate() {
            let name = package.name.as_str();
            insert_package_index(&mut index.by_name, name, packages, position);
            let name_and_version = (name, package.version.as_str());
            insert_package_index(
                &mut index.by_name_and_version,
                name_and_version,
                packages,
                position,
            );
        }
        index
    }

    fn lookup_dependency(&self, dependency: &str) -> DependencyLookup {
        dependency
            .rsplit_once('@')
            .and_then(|name_and_version| self.by_name_and_version.get(&name_and_version))
            .or_else(|| self.by_name.get(dependency))
            .copied()
            .unwrap_or(DependencyLookup::Missing)
    }

    fn missing_dependencies_without(&self, other: &PackageEntryIndex<'_>) -> Vec<String> {
        let names: BTreeSet<&str> = self
            .packages
            .iter()
            .flat_map(|package| &package.dependencies)
            .map(String::as_str)
            .filter(|dependency| {
                [self, other]
                    .iter()
                    .all(|index| index.lookup_dependency(dependency) == DependencyLookup::Missing)
            })
            .collect();
        names.into_iter().map(strip_secrets_from_address).collect()
    }

    pub(super) fn missing_dependencies(&self) -> Vec<String> {
        self.missing_dependencies_without(&PackageEntryIndex::new(&[]))
    }
}

fn insert_package_index<K: Eq + Hash>(
    indexes: &mut HashMap<K, DependencyLookup>,
    key: K,
    packages: &[LockFilePackage],
    position: usize,
) {
    indexes
        .entry(key)
        .and_modify(|found| {
            if !matches!(found, DependencyLookup::Found(found) if packages[*found] == packages[position])
            {
                *found = DependencyLookup::Multiple;
            }
        })
        .or_insert(DependencyLookup::Found(position));
}

fn remaining_missing_package_names(
    content: &AnswerContent,
    lock_file_packages: &[LockFilePackage],
) -> Vec<String> {
    let file = PackageEntryIndex::new(lock_file_packages);
    match content {
        AnswerContent::UnreadLinesAreNoPackages => file.missing_dependencies(),
        AnswerContent::Packages(packages) => {
            let typed = PackageEntryIndex::new(packages);
            let mut missing = typed.missing_dependencies_without(&file);
            missing.append(&mut file.missing_dependencies_without(&typed));
            missing.sort();
            missing.dedup();
            missing
        }
        AnswerContent::UploadedSbom(read) => {
            PackageEntryIndex::new(&read.packages).missing_dependencies()
        }
        AnswerContent::NoOtherPackages
        | AnswerContent::ListsNoPackages
        | AnswerContent::UseLockFile
        | AnswerContent::Package(_)
        | AnswerContent::Libraries(_) => Vec::new(),
    }
}

fn kind_after_missing_packages(kind: OpenQuestionKind, missing: &[String]) -> OpenQuestionKind {
    match kind {
        OpenQuestionKind::FailedLockFile { .. } => OpenQuestionKind::FailedLockFile {
            error: missing_lock_packages_error(missing),
        },
        kind => kind,
    }
}

fn lock_file_error_text(unread_lines: &[u32], missing: &[String]) -> String {
    let mut errors = Vec::new();
    if !unread_lines.is_empty() {
        errors.push(unreadable_lock_lines_error(unread_lines));
    }
    if !missing.is_empty() {
        errors.push(missing_lock_packages_error(missing));
    }
    errors.join(". ")
}

fn unreadable_lock_lines_error(lines: &[u32]) -> String {
    let lines = join_first_twenty_with_rest_count(lines);
    format!("Can't read lines: {lines}")
}

fn missing_lock_packages_error(names: &[String]) -> String {
    let names = join_first_twenty_with_rest_count(names);
    format!("Packages missing from the file: {names}")
}

fn join_first_twenty_with_rest_count(items: &[impl ToString]) -> String {
    let listed = items.iter().take(MAX_LISTED_LINES_OR_PACKAGES);
    let listed = listed
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    match items.len().saturating_sub(MAX_LISTED_LINES_OR_PACKAGES) {
        0 => listed,
        more => format!("{listed} and {more} more"),
    }
}
