/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use harmonia_utils_hash::Algorithm;

use super::contents::{
    OpenContentsQuestion, PackageQuestion, ProgramLockFile, SharedLockFileGroup, SourceSnapshot,
    is_not_read_yet,
};
use super::covered_ecosystems::{
    CoveredEcosystems, PackageLanguageUse, compiler_package_ecosystem, detect_lockfile_ecosystem,
    is_dev_requirements_with_main, is_non_product_folder, lockfile_ecosystems,
    package_uses_ecosystem_language,
};
use super::files::{
    has_image_extension, has_interpreted_extension, is_binary, is_compressed_single_file,
    is_flake_lock_file, is_man_or_info_page, is_package_lock_file, is_program_or_archive,
    is_static_library, last_path_part, linked_library_name, output_name, store_path_of_file,
};
use super::packages::{
    PackageDraft, PackageFacts, PackageList, PackageSource, collect_package_facts_from_outputs,
    package_name_without_version,
};
use super::{LockFileWithoutPackages, MergeState, SourceLockFileKey};
use crate::answers::{
    AnswerContent, AnswerField, AnswerLookupResult, LOCK_FILE_QUESTION_PREFIX, QuestionCoverage,
    REMAINING_LOCK_FILES, REMAINING_SOURCE_SUBFOLDER_FILES, STATIC_LIBRARIES, UNREADABLE_SOURCES,
};
use crate::input::{
    DerivationFacts, LockFileAndProgram, LockFilePackage, LockFileReadResult,
    MAX_FILES_ASKED_PER_PACKAGE, MergeSbomInput, UNREAD_LOCK_FILE_REASON, UnreadLockFileReason,
};
use crate::lock_files::is_in_third_party_package;
use crate::model::{OpenQuestionKind, PackageFile};
use crate::{is_license_or_manifest, standard_library_package};

const LISTS_IN_PROGRAMS: [&str; 2] = [".dep-v0", ".go.buildinfo"];
const MAX_REMAINING_SOURCE_FILE_COUNT: usize = 200;

#[derive(Default)]
struct SubfolderLockFiles<'a> {
    used: Vec<&'a ProgramLockFile>,
    unanswered: Vec<&'a ProgramLockFile>,
    above_limit: Vec<String>,
}

struct RepoLockFileEcosystemUse<'a> {
    lock_file: &'a ProgramLockFile,
    listed_ecosystems: BTreeSet<&'a str>,
    has_own_compiled_program: bool,
}

struct InputLockFiles<'a> {
    lock_files_by_drv_path: HashMap<&'a str, Vec<&'a ProgramLockFile>>,
    repo_lock_files: Vec<RepoLockFileEcosystemUse<'a>>,
    all_own_packages_have_compiled_program: bool,
}

impl<'a> InputLockFiles<'a> {
    fn new(input: &'a MergeSbomInput, packages: &[PackageDraft<'_>]) -> Self {
        let own_ecosystems: Vec<BTreeSet<&str>> = packages
            .iter()
            .filter(|package| package.delivered && package.facts.is_built_from_task_source)
            .map(|package| compiled_program_ecosystems(&package.facts))
            .collect();
        let mut lock_files: Vec<_> = input
            .lock_packages
            .iter()
            .filter(|(file, _)| !is_flake_lock_file(&file.path))
            .collect();
        lock_files.sort_by_key(|(file, _)| (&file.path, &file.sha256));
        let mut lock_files_by_drv_path: HashMap<_, Vec<_>> = HashMap::new();
        let mut repo_lock_files = Vec::new();
        for lock_file in lock_files {
            match &lock_file.0.program_drv_path {
                Some(program) => lock_files_by_drv_path
                    .entry(program.as_str())
                    .or_default()
                    .push(lock_file),
                None => {
                    let listed_ecosystems = lockfile_ecosystems(lock_file);
                    let mut own = own_ecosystems.iter();
                    repo_lock_files.push(RepoLockFileEcosystemUse {
                        lock_file,
                        has_own_compiled_program: own
                            .any(|programs| !programs.is_disjoint(&listed_ecosystems)),
                        listed_ecosystems,
                    });
                }
            }
        }
        Self {
            lock_files_by_drv_path,
            repo_lock_files,
            all_own_packages_have_compiled_program: own_ecosystems
                .iter()
                .all(|programs| !programs.is_empty()),
        }
    }

    fn select_lock_files_for_package(
        &self,
        facts: &PackageFacts,
    ) -> impl Iterator<Item = &'a ProgramLockFile> {
        let programs = compiled_program_ecosystems(facts);
        let own = self
            .repo_lock_files
            .iter()
            .filter(|_| facts.is_built_from_task_source);
        own.filter(move |file| {
            if file.has_own_compiled_program {
                !programs.is_disjoint(&file.listed_ecosystems)
            } else {
                programs.is_empty()
                    || file.listed_ecosystems.is_empty()
                    || self.all_own_packages_have_compiled_program
            }
        })
        .map(|file| file.lock_file)
    }
}

fn remaining_source_files(
    mut lock_file_paths: Vec<String>,
    mut program_paths: Vec<String>,
) -> OpenQuestionKind {
    let (lock_files, programs) = (lock_file_paths.len(), program_paths.len());
    lock_file_paths.truncate(MAX_REMAINING_SOURCE_FILE_COUNT);
    program_paths.truncate(MAX_REMAINING_SOURCE_FILE_COUNT);
    OpenQuestionKind::RemainingSourceFolderFiles {
        lock_files,
        programs,
        lock_file_paths,
        program_paths,
    }
}

fn lock_file_use_question(
    package: usize,
    file: &LockFileAndProgram,
) -> (PackageQuestion, OpenQuestionKind, SourceSnapshot<'_>) {
    let place = PackageQuestion {
        package,
        question: format!("{LOCK_FILE_QUESTION_PREFIX}{}", file.path),
    };
    let current = SourceSnapshot {
        text: &file.sha256,
        has_lock_file: true,
        ..Default::default()
    };
    let kind = OpenQuestionKind::SubfolderLockFileListsProgram;
    (place, kind, current)
}

impl<'a> MergeState<'a> {
    pub(super) fn merge_program_packages(&mut self) {
        let input_lock_files = InputLockFiles::new(self.input, &self.packages);
        self.packages_by_source_lock_hash = self.shared_source_lock_questions();
        let repo_lock_files: Vec<&ProgramLockFile> = input_lock_files
            .repo_lock_files
            .iter()
            .map(|file| file.lock_file)
            .collect();
        let mut same_lock_files = SharedLockFileGroup::default();
        while let Some(package) = self.packages_to_check.pop_front() {
            let derivation = self.packages[package].derivation.as_ref();
            let own_lock_files = derivation
                .and_then(|derivation| {
                    input_lock_files
                        .lock_files_by_drv_path
                        .get(derivation.key())
                })
                .cloned()
                .unwrap_or_default();
            let (mut in_subfolders, mut lock_files, mut unknown_use) =
                (Vec::new(), Vec::new(), Vec::new());
            let root_names = own_lock_files
                .iter()
                .filter(|(file, _)| !file.in_subfolder)
                .map(|(file, _)| last_path_part(&file.path));
            let lock_file_paths: HashSet<&str> = own_lock_files
                .iter()
                .chain(&repo_lock_files)
                .map(|(file, _)| file.path.as_str())
                .chain(root_names)
                .collect();
            for lock_file in own_lock_files {
                let file = &lock_file.0;
                let language_use = detect_lockfile_ecosystem(&file.path)
                    .map_or(PackageLanguageUse::Used, |ecosystem| {
                        package_uses_ecosystem_language(&self.packages[package], ecosystem)
                    });
                let has_contents_answer = self.has_package_contents_answer(package, &file.path);
                let is_listed = language_use == PackageLanguageUse::Used || has_contents_answer;
                if file.in_subfolder {
                    if is_listed
                        || language_use == PackageLanguageUse::Unknown
                        || self.has_lock_file_answer(package, file)
                    {
                        in_subfolders.push(lock_file);
                    }
                } else if is_listed
                    && !has_contents_answer
                    && is_dev_requirements_with_main(&file.path, &lock_file_paths)
                {
                    unknown_use.push(lock_file);
                } else if is_listed {
                    lock_files.push(lock_file);
                } else if language_use == PackageLanguageUse::Unknown
                    || self.has_lock_file_answer(package, file)
                {
                    unknown_use.push(lock_file);
                }
            }
            let facts = &self.packages[package].facts;
            let own_paths: HashSet<&str> = lock_files
                .iter()
                .map(|(file, _)| file.path.as_str())
                .collect();
            let of_repository = input_lock_files.select_lock_files_for_package(facts);
            let of_repository =
                of_repository.filter(|(file, _)| !own_paths.contains(file.path.as_str()));
            for lock_file in of_repository {
                let path = &lock_file.0.path;
                if is_dev_requirements_with_main(path, &lock_file_paths)
                    && !self.has_package_contents_answer(package, path)
                {
                    unknown_use.push(lock_file);
                } else {
                    lock_files.push(lock_file);
                }
            }
            let mut covered = CoveredEcosystems::default();
            for lock_file in &lock_files {
                covered.add(lock_file);
            }
            for lock_file in &unknown_use {
                let (place, kind, current) = lock_file_use_question(package, &lock_file.0);
                let answer = self.find_fitting_answer(&[place], &kind, &current);
                if !answer.is_ok_and(|(_, content)| content != AnswerContent::UseLockFile) {
                    covered.add(lock_file);
                }
            }
            let mut needed: Vec<_> = in_subfolders
                .into_iter()
                .filter(|(file, _)| {
                    covered.is_needed(&file.path, file.reader_configured)
                        || self.has_lock_file_answer(package, file)
                })
                .collect();
            needed.extend(unknown_use);
            for (file, read) in lock_files.iter().chain(&needed) {
                if let Err(reason) = read {
                    self.lock_files_without_packages
                        .insert(LockFileWithoutPackages {
                            path: &file.path,
                            program_drv_path: file.program_drv_path.as_deref(),
                            reason: reason.name_without_error(),
                        });
                }
            }
            let is_unread = |(_, read): &mut &ProgramLockFile| is_not_read_yet(read);
            let mut unread: Vec<_> = needed.extract_if(.., is_unread).collect();
            for lock_file in &unread {
                if !lock_file.0.reader_configured {
                    let (place, kind, current) = lock_file_use_question(package, &lock_file.0);
                    self.register_question_without_applying_answer(&[place], &kind, &current);
                }
            }
            unread.extend(lock_files.extract_if(.., is_unread));
            for lock_file in &unread {
                same_lock_files.add(lock_file, package);
            }
            let is_too_large = |(_, read): &mut &ProgramLockFile| {
                *read == Err(UnreadLockFileReason::TooManyPackages)
            };
            let too_large = lock_files.extract_if(.., is_too_large);
            let too_large = too_large.chain(needed.extract_if(.., is_too_large));
            let too_large =
                self.ask_about_unanswered_package_lock_files(package, too_large.collect());
            let mut subfolder_files = self.request_package_lock_file_use(package, &needed);
            subfolder_files.unanswered.extend(too_large);
            let used_paths: HashSet<&str> = subfolder_files
                .used
                .iter()
                .map(|(file, _)| file.path.as_str())
                .collect();
            needed.retain(|(file, _)| !used_paths.contains(file.path.as_str()));
            lock_files.extend(subfolder_files.used);
            lock_files.sort_by_key(|(file, _)| (&file.path, &file.sha256));
            let unanswered = &subfolder_files.unanswered;
            let used = self.lock_files_for_programs(package, &lock_files, &unread, unanswered);
            let timed_out = used
                .iter()
                .chain(&needed)
                .filter(|(_, read)| matches!(read, Err(UnreadLockFileReason::ReaderTimedOut(_))));
            self.timed_out_lock_paths
                .extend(timed_out.map(|(file, _)| file.path.clone()));
            for lock_file in used {
                same_lock_files.add(lock_file, package);
            }
            self.append_standard_library(package);
            self.program_static_libraries(package);
            self.request_missing_content(package, &lock_files);
            self.ask_about_unmatched_compiled_programs(package, subfolder_files.above_limit);
        }
        self.add_lock_file_packages(same_lock_files);
    }

    fn shared_source_lock_questions(&self) -> HashMap<SourceLockFileKey<'a>, Vec<usize>> {
        let mut packages: HashMap<_, Vec<usize>> = HashMap::new();
        for (file, _) in &self.input.lock_packages {
            let program = file.program_drv_path.as_deref().unwrap_or_default();
            if let Some(&package) = self.package_by_derivation.get(program)
                && let Some(key) = self.lock_file_key(package, file)
            {
                packages.entry(key).or_default().push(package);
            }
        }
        packages
    }

    fn lock_file_key(
        &self,
        package: usize,
        file: &'a LockFileAndProgram,
    ) -> Option<SourceLockFileKey<'a>> {
        let attribute = file.path.split(['/', '!']).next()?;
        let mut outputs = self.packages[package].derivation_outputs().iter();
        let source = outputs.find_map(|output| output.source_attributes.get(attribute))?;
        (!file.sha256.is_empty()).then_some((source, &file.path, &file.sha256))
    }

    fn other_packages_from_same_source(
        &self,
        package: usize,
        file: &'a LockFileAndProgram,
    ) -> Vec<usize> {
        let key = self.lock_file_key(package, file);
        let packages = key.and_then(|key| self.packages_by_source_lock_hash.get(&key));
        let others = packages.into_iter().flatten().copied();
        others.filter(|&other| other != package).collect()
    }

    fn ask_about_unanswered_package_lock_files(
        &mut self,
        package: usize,
        mut lock_files: Vec<&'a ProgramLockFile>,
    ) -> Vec<&'a ProgramLockFile> {
        lock_files.sort_by_key(|(file, _)| (&file.path, &file.sha256));
        lock_files.retain(|(file, _)| {
            let answer = self.apply_answer_for_lock_file(package, file);
            answer.is_none_or(|answer| answer == AnswerContent::UseLockFile)
        });
        if lock_files.is_empty() {
            return lock_files;
        }
        let mut listed = String::new();
        for (file, _) in &lock_files {
            listed.extend([&file.path, "\0", &file.sha256, "\0"]);
        }
        let paths = lock_files.iter().map(|(file, _)| file.path.clone());
        let paths: Vec<String> = paths.collect();
        let current = SourceSnapshot {
            text: &format!("{:x}", Algorithm::SHA256.digest(listed)),
            lock_file_paths: &paths,
            ..Default::default()
        };
        let kind = remaining_source_files(paths.clone(), Vec::new());
        let place = PackageQuestion {
            package,
            question: REMAINING_LOCK_FILES.to_owned(),
        };
        match self.answer_question_and_add_packages(&[place], kind, &current) {
            Some(_) => Vec::new(),
            None => lock_files,
        }
    }

    fn apply_answer_for_lock_file_use(
        &mut self,
        package: usize,
        file: &LockFileAndProgram,
    ) -> Option<AnswerContent> {
        let (place, kind, current) = lock_file_use_question(package, file);
        self.apply_answer_and_add_packages(&[place], &kind, &current)
            .ok()
    }

    fn apply_answer_for_lock_file(
        &mut self,
        package: usize,
        file: &LockFileAndProgram,
    ) -> Option<AnswerContent> {
        let answer_for_use = file
            .in_subfolder
            .then(|| self.apply_answer_for_lock_file_use(package, file))
            .flatten();
        answer_for_use.or_else(|| {
            let place = PackageQuestion {
                package,
                question: file.path.clone(),
            };
            let current = SourceSnapshot {
                text: &file.sha256,
                ..Default::default()
            };
            let kind = OpenQuestionKind::LockFileTooLarge;
            self.apply_answer_and_add_packages(&[place], &kind, &current)
                .ok()
        })
    }

    fn has_lock_file_answer(&self, package: usize, file: &LockFileAndProgram) -> bool {
        let question_about_use = format!("{LOCK_FILE_QUESTION_PREFIX}{}", file.path);
        self.has_package_contents_answer(package, &question_about_use)
            || self.has_package_contents_answer(package, &file.path)
    }

    fn has_package_contents_answer(&self, package: usize, question: &str) -> bool {
        let facts = &self.packages[package].facts;
        let field = AnswerField::Contents;
        let texts = &facts.current_texts;
        let answer = self
            .answers
            .find(&facts.answer_key, field, Some(question), texts);
        answer != AnswerLookupResult::None
    }

    fn applying_answer_lock_paths(
        &mut self,
        package: usize,
        above_limit: &[String],
    ) -> HashSet<&'a str> {
        if above_limit.is_empty() {
            return HashSet::new();
        }
        let place = PackageQuestion {
            package,
            question: REMAINING_SOURCE_SUBFOLDER_FILES.to_owned(),
        };
        let kind = remaining_source_files(above_limit.to_vec(), Vec::new());
        let covered = QuestionCoverage {
            lock_file_paths: above_limit.to_vec(),
            has_compiled_programs: false,
        };
        let current = SourceSnapshot {
            covered_files: Some(&covered),
            ..Default::default()
        };
        let answer = self.find_fitting_answer(&[place], &kind, &current);
        let text = answer
            .ok()
            .and_then(|(answer, _)| answer.expected_text.as_deref());
        text.into_iter()
            .flat_map(|text| text.lines().skip(1))
            .collect()
    }

    fn request_package_lock_file_use(
        &mut self,
        package: usize,
        in_subfolders: &[&'a ProgramLockFile],
    ) -> SubfolderLockFiles<'a> {
        let mut files = SubfolderLockFiles::default();
        let (above_limit, within_limit): (Vec<_>, Vec<_>) = in_subfolders
            .iter()
            .copied()
            .partition(|(_, read)| *read == Err(UnreadLockFileReason::TooManyFiles));
        for (file, _) in above_limit {
            let answer = self.apply_answer_for_lock_file(package, file);
            if answer.is_none_or(|answer| answer == AnswerContent::UseLockFile) {
                files.above_limit.push(file.path.clone());
            }
        }
        let covered = self.applying_answer_lock_paths(package, &files.above_limit);
        for lock_file in within_limit {
            let (file, read) = lock_file;
            if covered.contains(file.path.as_str())
                && !file.reader_configured
                && !self.has_lock_file_answer(package, file)
            {
                files.above_limit.push(file.path.clone());
                continue;
            }
            if read.is_err() || file.reader_configured {
                let is_timed_out = matches!(read, Err(UnreadLockFileReason::ReaderTimedOut(_)));
                let answer = (is_timed_out && !file.reader_configured)
                    .then(|| self.apply_answer_for_lock_file_use(package, file))
                    .flatten();
                if answer.is_none_or(|answer| answer == AnswerContent::UseLockFile) {
                    files.used.push(lock_file);
                }
                continue;
            }
            let (place, kind, current) = lock_file_use_question(package, file);
            let place = [place];
            match self.apply_answer_and_add_packages(&place, &kind, &current) {
                Ok(AnswerContent::UseLockFile) => files.used.push(lock_file),
                Ok(_) => {}
                Err(earlier) => {
                    let others = self.other_packages_from_same_source(package, file);
                    if !self.add_package_to_open_question(&place[0], &others, earlier) {
                        self.record_unanswered_question_with_previous_answer(
                            place.to_vec(),
                            kind,
                            &current,
                            earlier,
                        );
                    }
                    files.unanswered.push(lock_file);
                }
            }
        }
        files
    }

    fn ask_about_unmatched_compiled_programs(
        &mut self,
        package: usize,
        mut lock_file_paths: Vec<String>,
    ) {
        let draft = &self.packages[package];
        let outputs = draft.derivation_outputs();
        let shipped: HashSet<&str> = outputs
            .iter()
            .flat_map(|output| &output.files)
            .map(|file| last_path_part(&file.path))
            .collect();
        let programs: BTreeSet<String> = outputs
            .iter()
            .flat_map(|output| &output.source_executables)
            .filter(|path| {
                !shipped.contains(last_path_part(path)) && !has_interpreted_extension(path)
            })
            .cloned()
            .collect();
        let windows_programs = undelivered_windows_programs(draft);
        let (mut remaining, mut asked): (Vec<_>, Vec<_>) = programs.into_iter().partition(|path| {
            is_in_third_party_package(path)
                || is_non_product_folder(path)
                || windows_programs.contains(path.as_str())
        });
        let one_by_one = asked.len().min(MAX_FILES_ASKED_PER_PACKAGE);
        remaining.extend(asked.split_off(one_by_one));
        remaining.sort();
        let current = SourceSnapshot::default();
        for question in asked {
            let place = PackageQuestion { package, question };
            let kind = OpenQuestionKind::ProgramWithoutPackageList;
            self.answer_question_and_add_packages(&[place], kind, &current);
        }
        remaining.retain(|path| {
            let place = PackageQuestion {
                package,
                question: path.clone(),
            };
            let kind = OpenQuestionKind::ProgramWithoutPackageList;
            let answer = self.apply_answer_and_add_packages(&[place], &kind, &current);
            answer.is_err()
        });
        if !lock_file_paths.is_empty() || !remaining.is_empty() {
            lock_file_paths.sort();
            let covered = QuestionCoverage {
                lock_file_paths: lock_file_paths.clone(),
                has_compiled_programs: !remaining.is_empty(),
            };
            let current = SourceSnapshot {
                covered_files: Some(&covered),
                ..Default::default()
            };
            let place = PackageQuestion {
                package,
                question: REMAINING_SOURCE_SUBFOLDER_FILES.to_owned(),
            };
            let kind = remaining_source_files(lock_file_paths, remaining);
            self.answer_question_and_add_packages(&[place], kind, &current);
        }
    }

    fn lock_files_for_programs(
        &mut self,
        package: usize,
        lock_files: &[&'a ProgramLockFile],
        unread: &[&'a ProgramLockFile],
        unanswered: &[&'a ProgramLockFile],
    ) -> Vec<&'a ProgramLockFile> {
        let has_lock_file = lock_files.iter().chain(unread).any(|(file, read)| {
            let may_list_packages = read.as_ref().map_or(true, |read| {
                !read.packages.is_empty() || !read.unread_lines.is_empty()
            });
            may_list_packages && program_path_from_list(&file.path).is_none()
        });
        let mut uses_lock_file = false;
        let listed = [lock_files, unread, unanswered].concat();
        for question in self.request_compiled_program_package_lists(package, &listed) {
            let place = PackageQuestion { package, question };
            let current = SourceSnapshot {
                has_lock_file,
                ..Default::default()
            };
            let answer = self.answer_question_and_add_packages(
                &[place],
                OpenQuestionKind::ProgramWithoutPackageList,
                &current,
            );
            uses_lock_file |= answer == Some(AnswerContent::UseLockFile);
        }

        let programs_with_read_lists: HashSet<&str> = lock_files
            .iter()
            .filter(|(_, read)| read.is_ok())
            .filter_map(|(file, _)| program_path_from_list(&file.path))
            .collect();
        let facts = &self.packages[package].facts;
        let mut every_program_has_a_list: BTreeMap<&str, bool> = BTreeMap::new();
        for (file, place) in facts.files.iter().zip(&facts.file_places) {
            if let Some(ecosystem) = compiler_package_ecosystem(file) {
                *every_program_has_a_list.entry(ecosystem).or_insert(true) &=
                    programs_with_read_lists.contains(place.question.as_str());
            }
        }
        lock_files
            .iter()
            .copied()
            .filter(|(file, _)| {
                uses_lock_file || !lock_file_is_unused(&file.path, &every_program_has_a_list)
            })
            .collect()
    }

    fn request_compiled_program_package_lists(
        &self,
        package: usize,
        lock_files: &[&ProgramLockFile],
    ) -> BTreeSet<String> {
        let draft = &self.packages[package];
        let outputs = draft.derivation_outputs();
        let facts = &draft.facts;
        let compiled_in_source: HashSet<&str> = outputs
            .iter()
            .flat_map(|output| &output.source_executables)
            .map(|path| last_path_part(path))
            .collect();
        let listed_programs: HashSet<&str> = lock_files
            .iter()
            .filter_map(|(file, _)| program_path_from_list(&file.path))
            .collect();

        let lists_ecosystem = |ecosystem: &str| {
            let mut lock_files = lock_files.iter();
            lock_files.any(|lock_file| lock_file_matches_program_ecosystem(lock_file, ecosystem))
        };

        let mut questions = BTreeSet::new();
        for (index, output) in outputs.iter().enumerate() {
            let files: Vec<(&PackageFile, &str)> = facts
                .files
                .iter()
                .zip(&facts.file_places)
                .filter(|(_, place)| place.output == index)
                .map(|(file, place)| (file, place.question.as_str()))
                .collect();
            for &(file, question) in &files {
                let needs_list = match compiler_package_ecosystem(file) {
                    Some(ecosystem) => !lists_ecosystem(ecosystem),
                    None => {
                        file.static_binary
                            && output.static_packages.is_empty()
                            && output.linked_libraries.is_empty()
                            && !output.server_reads_static_libs
                    }
                };
                let was_already_compiled = is_binary(file)
                    && (output.drv_path.is_none()
                        || compiled_in_source.contains(last_path_part(&file.path)));
                if needs_list
                    || was_already_compiled
                    || is_disk_or_container_image(file, &files, output, &facts.store_paths)
                {
                    questions.insert(question.to_owned());
                }
            }
            if output.read_stopped_at_size_limit {
                questions.insert(output_name(output).to_owned());
            }
            let skipped = output.skipped_files.iter();
            let skipped = skipped.filter(|path| {
                files.iter().any(|(_, question)| question == path) || is_program_or_archive(path)
            });
            questions.extend(skipped.cloned());
        }
        questions.retain(|question| !listed_programs.contains(question.as_str()));
        if !lists_ecosystem("pypi") {
            let files = facts.files.iter().zip(&facts.file_places);
            let packaged = files.filter(|(file, _)| file.python_packaged);
            questions.extend(packaged.map(|(_, place)| place.question.clone()));
        }
        questions
    }

    fn append_standard_library(&mut self, package: usize) {
        let compilers: BTreeSet<String> = self.packages[package]
            .facts
            .files
            .iter()
            .filter(|file| compiler_package_ecosystem(file).is_some())
            .filter_map(|file| file.compiler.clone())
            .collect();
        for compiler in compilers {
            let Some(library) = standard_library_package(&compiler) else {
                continue;
            };
            let index = match self.package_by_compiler.get(&compiler) {
                Some(&index) => index,
                None => {
                    let read = LockFileReadResult {
                        packages: vec![library],
                        ..Default::default()
                    };
                    let facts = &self.packages[package].facts;
                    let owner = PackageList {
                        places: [compiler.clone()].into(),
                        store_hash: facts.store_hash.clone(),
                        first_stored: facts.first_stored,
                    };
                    let added = self.add_packages_with_dependencies(
                        &read,
                        &PackageSource::GradientKnowledge,
                        &owner,
                    );
                    self.package_by_compiler.insert(compiler, added.start);
                    added.start
                }
            };
            self.packages[package].depends_on.insert(index);
        }
    }

    fn program_static_libraries(&mut self, package: usize) {
        let draft = &self.packages[package];
        let files = &draft.facts.files;
        if !files.iter().any(is_binary) {
            return;
        }
        let outputs = draft.derivation_outputs();
        if outputs.iter().any(|output| output.server_reads_static_libs) {
            self.packages[package].contents_question_unanswered = true;
            return;
        }
        let is_static = files.iter().any(|file| file.static_binary);
        let libraries: BTreeMap<&str, String> = outputs
            .iter()
            .flat_map(|output| {
                let runtime = output.static_packages.iter().filter(|_| is_static);
                output.linked_libraries.iter().chain(runtime)
            })
            .map(|library| {
                let name = self.linked_library_package_name(library);
                (linked_library_name(library), name)
            })
            .collect();
        if libraries.is_empty() {
            return;
        }
        let lines = libraries
            .iter()
            .map(|(listed, name)| format!("{name}\t{listed}"));
        let lines: Vec<String> = lines.collect();
        let place = PackageQuestion {
            package,
            question: STATIC_LIBRARIES.to_owned(),
        };
        let current = SourceSnapshot {
            text: &lines.join("\n"),
            ..Default::default()
        };
        let unreadable: BTreeSet<&str> = outputs
            .iter()
            .flat_map(|output| &output.unread_static_library_paths)
            .map(|library| linked_library_name(library))
            .collect();
        let kind = OpenQuestionKind::StaticLibrariesLinked {
            unreadable_libraries: unreadable.into_iter().map(str::to_owned).collect(),
            libraries: libraries.into_keys().map(str::to_owned).collect(),
        };
        let places = vec![place];
        let Err(earlier) = self.apply_answer_and_add_packages(&places, &kind, &current) else {
            return;
        };
        let others = match earlier {
            Some(_) => Vec::new(),
            None => self.packages_with_same_libraries_question(package, &kind),
        };
        if !self.add_package_to_open_question(&places[0], &others, earlier) {
            self.record_unanswered_question_with_previous_answer(places, kind, &current, earlier);
        }
    }

    fn packages_with_same_libraries_question(
        &self,
        package: usize,
        kind: &OpenQuestionKind,
    ) -> Vec<usize> {
        let source_of = |package: usize| self.packages[package].facts.source_key.as_ref();
        let Some(source) = source_of(package) else {
            return Vec::new();
        };
        let same = (self.questions.iter())
            .filter(|open| open.kind == *kind && open.suggestions.is_empty());
        same.flat_map(|open| open.places.iter().map(|place| place.package))
            .filter(|&package| source_of(package) == Some(source))
            .collect()
    }

    fn linked_library_package_name(&self, library: &str) -> String {
        let listed_name = linked_library_name(library);
        let derivation = self.derivation_by_library.get(library);
        let group = derivation.map(|&index| &self.derivations[index]);
        let without_version = match group {
            Some(group) => {
                let name = group.package_name();
                let output = group.version().and_then(|version| {
                    let after_name = listed_name.strip_prefix(&name)?.strip_prefix('-')?;
                    let output = after_name.strip_prefix(version)?;
                    (output.is_empty() || output.starts_with('-')).then_some(output)
                });
                name + output.unwrap_or_default()
            }
            None => package_name_without_version(listed_name, None).to_owned(),
        };
        without_version.replace(char::is_whitespace, " ")
    }

    pub(super) fn linked_libraries_for_ticked_name(
        &self,
        package: usize,
        ticked: &str,
    ) -> BTreeSet<String> {
        let outputs = self.packages[package].derivation_outputs().iter();
        let mut libraries: BTreeSet<String> = outputs
            .flat_map(|output| {
                output
                    .linked_libraries
                    .iter()
                    .chain(&output.static_packages)
            })
            .filter(|library| linked_library_name(library) == linked_library_name(ticked))
            .cloned()
            .collect();
        if libraries.is_empty() {
            libraries.insert(ticked.to_owned());
        }
        libraries
    }

    pub(super) fn add_linked_library(&mut self, name: &str, place: &PackageQuestion) -> usize {
        if let Some(&index) = self.package_by_library.get(name) {
            return index;
        }
        let library = self.derivation_by_library.get(name).copied();
        let index = match library {
            Some(library) => self.add_linked_library_package(library),
            None => {
                let name = linked_library_name(name);
                let short_name = package_name_without_version(name, None);
                let version = name[short_name.len()..].trim_start_matches('-');
                let read = LockFileReadResult {
                    packages: vec![LockFilePackage {
                        name: short_name.to_owned(),
                        version: version.to_owned(),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                let owner = self.create_package_owners(std::slice::from_ref(place));
                let index = self
                    .add_packages_with_dependencies(&read, &PackageSource::Derivation, &owner)
                    .start;
                self.packages[index].facts.answer_key = format!("nix:{short_name}");
                index
            }
        };
        self.package_by_library.insert(name.to_owned(), index);
        index
    }

    fn add_linked_library_package(&mut self, library: usize) -> usize {
        let group = &self.derivations[library];
        let index = match self.package_by_derivation.get(group.key()) {
            Some(&index) => index,
            None => {
                let index = self.packages.len();
                for output in &group.outputs {
                    let package = self.package_by_store_path.entry(&output.store_path);
                    package.or_insert(index);
                }
                self.package_by_derivation.insert(group.key(), index);
                let facts = collect_package_facts_from_outputs(
                    group,
                    self.input,
                    &self.patterns,
                    &self.source_values,
                );
                self.packages.push(PackageDraft {
                    derivation: Some(group.clone()),
                    raises_questions: false,
                    ..PackageDraft::from_facts(facts)
                });
                index
            }
        };
        let package = &mut self.packages[index];
        if !package.raises_questions {
            package.facts.clear_files_and_places();
            package.delivered = true;
            package.raises_questions = true;
            self.packages_to_check.push_back(index);
        }
        index
    }

    fn request_missing_content(&mut self, package: usize, lock_files: &[&ProgramLockFile]) {
        self.ask_uncached_and_unreadable_sources(package);
        self.ask_for_outputs_without_cached_sha512(package);
        self.worker_skipped_lock_files_and_archives(package, lock_files);
    }

    fn ask_uncached_and_unreadable_sources(&mut self, package: usize) {
        let mut missing: BTreeMap<&str, &str> = BTreeMap::new();
        for output in self.packages[package].derivation_outputs() {
            for (attribute, path) in &output.source_attributes {
                if self.input.unavailable_paths.contains(path) {
                    missing.insert(attribute, path);
                }
            }
            if output.unreadable {
                let path = output.drv_path.as_deref().unwrap_or_default();
                missing.insert(UNREADABLE_SOURCES, path);
            }
        }
        for (question, text) in missing {
            let place = PackageQuestion {
                package,
                question: question.to_owned(),
            };
            let current = SourceSnapshot {
                text,
                ..Default::default()
            };
            self.answer_question_and_add_packages(
                &[place],
                OpenQuestionKind::SourceUnavailable,
                &current,
            );
        }
    }

    fn ask_for_outputs_without_cached_sha512(&mut self, package: usize) {
        let draft = &self.packages[package];
        let outputs = draft.derivation_outputs();
        let mut without_checksum: BTreeSet<&str> = outputs
            .iter()
            .filter(|output| {
                output.shipped && self.input.unavailable_paths.contains(&output.store_path)
            })
            .map(|output| output_name(output))
            .collect();
        for (file, place) in draft.facts.files.iter().zip(&draft.facts.file_places) {
            if file.sha512.is_none() {
                without_checksum.insert(output_name(outputs[place.output]));
            }
        }
        let questions: Vec<String> = without_checksum.into_iter().map(str::to_owned).collect();
        for question in questions {
            self.record_contents_question(OpenContentsQuestion {
                places: vec![PackageQuestion { package, question }],
                kind: OpenQuestionKind::ChecksumUnavailable,
                field: AnswerField::Contents,
                suggestions: Vec::new(),
                missing_dependency_names: Vec::new(),
                part_unknown: true,
            });
        }
    }

    fn worker_skipped_lock_files_and_archives(
        &mut self,
        package: usize,
        lock_files: &[&ProgramLockFile],
    ) {
        let with_question: HashSet<&str> = lock_files
            .iter()
            .map(|(file, _)| file.path.as_str())
            .collect();
        let draft = &self.packages[package];
        let programs = draft.facts.file_places.iter();
        let programs: HashSet<&str> = programs.map(|place| place.question.as_str()).collect();
        let skipped: BTreeSet<String> = draft
            .derivation_outputs()
            .iter()
            .flat_map(|output| &output.skipped_files)
            .filter(|path| {
                !is_flake_lock_file(path)
                    && !with_question.contains(path.as_str())
                    && !programs.contains(path.as_str())
                    && !is_program_or_archive(path)
                    && !is_man_or_info_page(path)
                    && (is_package_lock_file(path) || !is_license_or_manifest(path))
            })
            .cloned()
            .collect();
        for question in skipped {
            let place = PackageQuestion { package, question };
            let kind = OpenQuestionKind::FailedLockFile {
                error: UNREAD_LOCK_FILE_REASON.to_owned(),
            };
            self.answer_question_and_add_packages(&[place], kind, &SourceSnapshot::default());
        }
    }
}

pub(super) fn undelivered_windows_programs<'p>(package: &'p PackageDraft<'_>) -> BTreeSet<&'p str> {
    let outputs = package.derivation_outputs();
    let is_delivered = |path: &str| {
        let folder = path.split('/').next();
        let mut outputs = outputs.iter();
        outputs.any(|output| folder == Some(output_name(output)))
    };
    let programs = outputs
        .iter()
        .flat_map(|output| &output.windows_program_paths);
    let programs: BTreeSet<&str> = programs.map(String::as_str).collect();
    match programs.iter().any(|path| is_delivered(path)) {
        true => BTreeSet::new(),
        false => programs,
    }
}

pub(crate) fn program_path_from_list(path: &str) -> Option<&str> {
    let (program, list) = path.rsplit_once("!/")?;
    LISTS_IN_PROGRAMS.contains(&list).then_some(program)
}

fn compiled_program_ecosystems(facts: &PackageFacts) -> BTreeSet<&'static str> {
    let files = facts.files.iter();
    files.filter_map(compiler_package_ecosystem).collect()
}

fn lock_file_is_unused(path: &str, every_program_has_a_list: &BTreeMap<&str, bool>) -> bool {
    program_path_from_list(path).is_none()
        && detect_lockfile_ecosystem(path)
            .and_then(|ecosystem| every_program_has_a_list.get(ecosystem).copied())
            .unwrap_or(false)
}

fn lock_file_matches_program_ecosystem((file, read): &ProgramLockFile, ecosystem: &str) -> bool {
    let lists_ecosystem = read.as_ref().is_ok_and(|read| {
        let mut packages = read.packages.iter();
        packages.any(|package| package.ecosystem.as_deref() == Some(ecosystem))
    });
    lists_ecosystem
        && program_path_from_list(&file.path).is_none()
        && detect_lockfile_ecosystem(&file.path).is_none_or(|found| found == ecosystem)
}

fn is_disk_or_container_image(
    file: &PackageFile,
    files_of_output: &[(&PackageFile, &str)],
    output: &DerivationFacts,
    own_paths: &[String],
) -> bool {
    if !file.archive || is_static_library(&file.path) || is_man_or_info_page(&file.path) {
        return false;
    }
    let mut references = output
        .references
        .iter()
        .map(|path| store_path_of_file(path));
    let only_own_references = references.all(|path| own_paths.iter().any(|own| own == path));
    match files_of_output {
        [_] => only_own_references,
        files => {
            let may_have_packages = !file.executable && !is_compressed_single_file(&file.path);
            has_image_extension(&file.path)
                || may_have_packages && files.iter().all(|(file, _)| file.archive)
        }
    }
}
