/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::OpenQuestionKind::{FailedLockFile, ProgramWithoutPackageList};
use crate::UnreadLockFileReason::{self, Failed, ReaderBusy, ReaderTimedOut, ReleaseTimeUsedUp};
use crate::answers::InvalidAnswerError;

const GATEWAY: &str = "nix:gateway@2.4.0";
const TOP_LEVEL: &str = "src/Cargo.lock";
const NESTED: &str = "src/frontend/Cargo.lock";
const RING: &str = "cargo:ring@0.17.8";

type Read = Result<LockFileReadResult, UnreadLockFileReason>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    TopLevel,
    Subfolder,
    SubfolderWithConfiguredReader,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Question {
    Own,
    UseLockFile,
}

use Place::{Subfolder, SubfolderWithConfiguredReader, TopLevel};
use Question::{Own, UseLockFile};

struct ExpectedState {
    shown: Option<Question>,
    accepts_answers: &'static [Question],
    applies_answers: bool,
    lists_packages: bool,
    blocks_publishing: bool,
    timed_out: bool,
    reason_in_change_key: &'static str,
}

const READ: ExpectedState = ExpectedState {
    shown: None,
    accepts_answers: &[],
    applies_answers: true,
    lists_packages: true,
    blocks_publishing: false,
    timed_out: false,
    reason_in_change_key: "",
};
const PARTLY_READ: ExpectedState = ExpectedState {
    shown: Some(Own),
    accepts_answers: &[Own],
    ..READ
};
const READ_AND_NOT_USED: ExpectedState = ExpectedState {
    shown: Some(UseLockFile),
    accepts_answers: &[UseLockFile],
    lists_packages: false,
    ..READ
};
const NOT_READ_YET: ExpectedState = ExpectedState {
    accepts_answers: &[Own],
    applies_answers: false,
    lists_packages: false,
    blocks_publishing: true,
    reason_in_change_key: "not_read_yet",
    ..READ
};
const TIMED_OUT: ExpectedState = ExpectedState {
    shown: Some(Own),
    accepts_answers: &[Own],
    lists_packages: false,
    timed_out: true,
    reason_in_change_key: "reader_timed_out",
    ..READ
};
const PROGRAM_REFUSED: ExpectedState = ExpectedState {
    timed_out: false,
    reason_in_change_key: "failed",
    ..TIMED_OUT
};

impl Place {
    fn path(self) -> &'static str {
        match self {
            TopLevel => TOP_LEVEL,
            Subfolder | SubfolderWithConfiguredReader => NESTED,
        }
    }

    fn with_file(self, package: FactsBuilder, read: Read) -> MergeSbomInput {
        let package = package
            .lock("src/composer.lock", "read", Ok(listed([])))
            .lock(self.path(), "sha", read)
            .unread_text("a broken line");
        let mut input = input_with(match self {
            TopLevel => package,
            Subfolder | SubfolderWithConfiguredReader => package.in_subfolder(),
        });
        input.lock_packages[1].0.reader_configured = self == SubfolderWithConfiguredReader;
        input
    }

    fn input(self, read: Read) -> MergeSbomInput {
        self.with_file(complete("gateway", "2.4.0"), read)
    }

    fn question(self, question: Question) -> String {
        match question {
            Own => self.path().to_owned(),
            UseLockFile => format!("use-lock-file:{}", self.path()),
        }
    }
}

fn saved_answer(
    input: &MergeSbomInput,
    question: &str,
    value: Value,
) -> Result<PackageFieldOverride, InvalidAnswerError> {
    let bom = merge(input);
    let text = bom.answer_expected_text(GATEWAY, AnswerField::Contents, Some(question), &value)?;
    Ok(PackageFieldOverride {
        answer_id: Uuid::now_v7(),
        ..contents_answer(question, text.as_deref(), value)
    })
}

fn typed_packages(name: &str) -> Value {
    json!({ "packages": [{ "name": name, "version": "1.3" }] })
}

fn asked_contents(bom: &BillOfMaterials) -> Vec<String> {
    let questions = bom.questions.iter();
    questions.filter_map(|open| open.question.clone()).collect()
}

fn has_package_name(bom: &BillOfMaterials, name: &str) -> bool {
    let mut packages = bom.packages.iter();
    packages.any(|package| package.name.value == name)
}

#[test]
fn every_state_of_a_lock_file_has_the_same_rules_for_questions_answers_and_publishing() {
    let all = || Ok(listed([entry("ring", "0.17.8")]));
    let partly = || {
        Ok(LockFileReadResult {
            unread_lines: vec![5],
            ..listed([entry("ring", "0.17.8")])
        })
    };
    let timed_out = || Err(ReaderTimedOut("too long".into()));
    let refused = || Err(Failed("no function \"parse\"".into()));
    let use_or_own = ExpectedState {
        accepts_answers: &[Own, UseLockFile],
        ..NOT_READ_YET
    };
    let timed_out_use_or_own = ExpectedState {
        accepts_answers: &[Own, UseLockFile],
        ..TIMED_OUT
    };
    let mut checksums = BTreeMap::new();
    for (place, read, expected) in [
        (TopLevel, all(), &READ),
        (TopLevel, partly(), &PARTLY_READ),
        (TopLevel, Err(ReaderBusy), &NOT_READ_YET),
        (TopLevel, Err(ReleaseTimeUsedUp), &NOT_READ_YET),
        (TopLevel, timed_out(), &TIMED_OUT),
        (TopLevel, refused(), &PROGRAM_REFUSED),
        (Subfolder, all(), &READ_AND_NOT_USED),
        (Subfolder, partly(), &READ_AND_NOT_USED),
        (Subfolder, Err(ReaderBusy), &use_or_own),
        (Subfolder, Err(ReleaseTimeUsedUp), &use_or_own),
        (Subfolder, timed_out(), &timed_out_use_or_own),
        (Subfolder, refused(), &PROGRAM_REFUSED),
        (SubfolderWithConfiguredReader, all(), &READ),
        (SubfolderWithConfiguredReader, partly(), &PARTLY_READ),
        (
            SubfolderWithConfiguredReader,
            Err(ReaderBusy),
            &NOT_READ_YET,
        ),
        (
            SubfolderWithConfiguredReader,
            Err(ReleaseTimeUsedUp),
            &NOT_READ_YET,
        ),
        (SubfolderWithConfiguredReader, timed_out(), &TIMED_OUT),
        (SubfolderWithConfiguredReader, refused(), &PROGRAM_REFUSED),
    ] {
        let name = format!("{place:?} {read:?}");
        let input = place.input(read);
        let bom = merge(&input);
        let expected_shown = expected.shown.map(|shown| place.question(shown));
        assert_eq!(
            asked_contents(&bom),
            Vec::from_iter(expected_shown),
            "{name}"
        );
        assert_eq!(bom.ids().contains(&RING), expected.lists_packages, "{name}");
        let is_unread = |bom: &BillOfMaterials| bom.unread_lock_paths().eq([place.path()]);
        assert_eq!(is_unread(&bom), expected.blocks_publishing, "{name}");
        let is_timed_out = bom.timed_out_lock_paths == [place.path()];
        assert_eq!(is_timed_out, expected.timed_out, "{name}");
        let checksum = &bom.unread_lock_files_checksum;
        let key = (place.path(), expected.reason_in_change_key);
        let same_reason = checksums.entry(key).or_insert_with(|| checksum.clone());
        assert_eq!(same_reason, checksum, "{name}");

        for (question, value) in [
            (Own, typed_packages("zlib")),
            (Own, json!("no_other_packages")),
            (UseLockFile, json!("lists_no_packages")),
        ] {
            let name = format!("{name} {value}");
            let answer = saved_answer(&input, &place.question(question), value);
            if !expected.accepts_answers.contains(&question) {
                let refused = answer.expect_err(&name);
                assert_eq!(refused, InvalidAnswerError::PackageHasNoQuestion, "{name}");
                continue;
            }
            let answer = answer.unwrap_or_else(|error| panic!("{name}: {error:?}"));
            let types_packages = answer.value.get("packages").is_some();
            let merged = merge_with(&input, std::slice::from_ref(&answer));
            assert_eq!(asked_contents(&merged), [""; 0], "{name}");
            assert_eq!(merged.closure_known, expected.applies_answers, "{name}");
            assert_eq!(is_unread(&merged), expected.blocks_publishing, "{name}");
            let applied = types_packages && expected.applies_answers;
            assert_eq!(has_package_name(&merged, "zlib"), applied, "{name}");
            let checksum = &merged.unread_lock_files_checksum;
            assert_eq!(checksum, same_reason, "{name}");
            let replaced = merged.current_answer_id(
                std::slice::from_ref(&answer),
                GATEWAY,
                AnswerField::Contents,
                answer.question.as_deref(),
            );
            assert_eq!(replaced, Some(answer.answer_id), "{name}");
            if !expected.applies_answers {
                let read_later = merge_with(&place.input(timed_out()), &[answer]);
                assert_eq!(asked_contents(&read_later), [""; 0], "{name}");
                let applied = has_package_name(&read_later, "zlib");
                assert_eq!(applied, types_packages, "{name}");
            }
        }
    }
    let reasons = checksums.keys().map(|(path, _)| path).collect::<Vec<_>>();
    let distinct: BTreeSet<_> = checksums.values().collect();
    assert_eq!(reasons.len(), 8);
    assert_eq!(distinct.len(), 7, "only files with packages have no entry");
}

#[test]
fn every_path_of_a_busy_file_with_the_same_text_is_unread() {
    let paths = ["src/a/Cargo.lock", "src/b/Cargo.lock"];
    let mut package = complete("gateway", "2.4.0");
    for path in paths {
        package = package.lock(path, "same", Err(ReaderBusy)).in_subfolder();
    }
    let input = input_with(package);
    assert!(merge(&input).unread_lock_paths().eq(paths));
    for path in paths {
        saved_answer(&input, path, typed_packages("zlib")).expect("the answer is saved");
    }
}

#[test]
fn a_busy_lock_file_still_answers_the_question_of_its_program() {
    let question = "out/bin/gateway";
    let program = || compiled("bin/gateway", "rustc 1.99.1");
    let package = || complete("gateway", "2.4.0").files([program()]);
    let failed = TopLevel.with_file(package(), Err(Failed("line 1".into())));
    let bom = merge(&failed);
    let error = "line 1".to_owned();
    assert_eq!(
        bom.asked(),
        [
            (GATEWAY, &FailedLockFile { error }, Some(TOP_LEVEL)),
            (GATEWAY, &ProgramWithoutPackageList, Some(question)),
        ]
    );
    let answer = saved_answer(&failed, question, json!("use_lock_file")).expect("a lock file");
    for reason in [ReaderBusy, ReleaseTimeUsedUp] {
        let busy = TopLevel.with_file(package(), Err(reason));
        assert_eq!(
            merge_with(&busy, std::slice::from_ref(&answer)).questions,
            []
        );
        saved_answer(&busy, question, json!("use_lock_file")).expect("the answer is saved");
    }
}
