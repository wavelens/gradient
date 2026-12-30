/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;

use super::answer_expiry::save_answer;
use super::*;
use crate::OpenQuestionKind::{
    FailedLockFile, ProgramWithoutPackageList, RemainingSourceFolderFiles,
    SubfolderLockFileListsProgram, UnknownLockFile,
};
use crate::UnreadLockFileReason::{
    self, Failed, NoReader, ReaderBusy, ReaderTimedOut, ReleaseTimeUsedUp, TooManyFiles,
    TooManyPackages,
};

type ReadResult = Result<LockFileReadResult, UnreadLockFileReason>;

const GATEWAY: &str = "nix:gateway@2.4.0";
const NESTED: &str = "src/frontend/Cargo.lock";
const REMAINING: &str = "remaining-source-files";
const USE_NESTED: &str = "use-lock-file:src/frontend/Cargo.lock";

fn gateway() -> FactsBuilder {
    complete("gateway", "2.4.0")
}

fn with_nested_list(package: FactsBuilder) -> FactsBuilder {
    package
        .lock(NESTED, "a", Ok(listed([entry("ring", "0.17.8")])))
        .in_subfolder()
}

#[test]
fn a_lock_file_in_a_subfolder_is_asked_and_not_used_without_an_answer() {
    let bom = merge(&input_with(with_nested_list(gateway())));
    assert_eq!(
        bom.asked(),
        [(GATEWAY, &SubfolderLockFileListsProgram, Some(USE_NESTED))]
    );
    assert_eq!(bom.questions[0].file.as_deref(), Some(NESTED));
    assert_eq!(bom.ids(), [GATEWAY]);
    assert!(!bom.closure_known);
}

#[test]
fn other_requirements_files_next_to_requirements_txt_are_asked() {
    let list = |name: &str| Ok(listed([entry(name, "1.0.0")]));
    let main = "src/requirements.txt";
    let development = "src/requirements-dev.txt";
    let dependencies = store_path("gateway-python-packages");
    let python_program = || {
        gateway().change(|facts| {
            facts
                .source_attributes
                .insert("pythonDeps".into(), dependencies.clone());
        })
    };
    let own = || python_program().lock(main, "a", list("flask"));
    let in_repository = "requirements-dev.txt";
    let of_repository = |main: Option<&str>| {
        let package = if main.is_some() { gateway() } else { own() };
        let package = package.change(|facts| facts.source_in_repository = true);
        let mut input = input_with(package);
        let mut add = |path: &str, name: &str| {
            let file = LockFileAndProgram {
                path: path.into(),
                sha256: path.into(),
                ..Default::default()
            };
            input.lock_packages.push((file, list(name)));
        };
        if let Some(main) = main {
            add(main, "flask");
        }
        add(in_repository, "pytest");
        input
    };
    let of_package = input_with(own().lock(development, "b", list("pytest")));
    for (case, development, input) in [
        ("package source", development, of_package),
        (
            "repository",
            in_repository,
            of_repository(Some("requirements.txt")),
        ),
        (
            "package source and repository",
            in_repository,
            of_repository(None),
        ),
    ] {
        let question = format!("use-lock-file:{development}");
        let bom = merge(&input);
        assert_eq!(
            bom.asked(),
            [(GATEWAY, &SubfolderLockFileListsProgram, Some(&*question))],
            "{case}"
        );
        assert!(bom.ids().contains(&"cargo:flask@1.0.0"), "{case}");
        assert!(!bom.ids().contains(&"cargo:pytest@1.0.0"), "{case}");

        for (value, is_listed) in [("use_lock_file", true), ("lists_no_packages", false)] {
            let answer = contents_answer(&question, None, json!(value));
            let bom = merge_with(&input, &[answer]);
            assert_eq!(bom.questions, [], "{case} {value}");
            let found = bom.ids().contains(&"cargo:pytest@1.0.0");
            assert_eq!(found, is_listed, "{case} {value}");
        }
    }

    for path in [development, "src/requirements/base.txt"] {
        let alone = input_with(python_program().lock(path, "b", list("pytest")));
        assert_eq!(merge(&alone).questions, [], "{path}");
    }
}

#[test]
fn one_answer_uses_or_drops_a_lock_file_in_a_subfolder() {
    let input = input_with(with_nested_list(gateway()));
    for (value, used) in [
        (json!("use_lock_file"), true),
        (json!("lists_no_packages"), false),
    ] {
        let bom = merge_with(&input, &[contents_answer(USE_NESTED, None, value)]);
        assert_eq!(bom.questions, []);
        assert!(bom.closure_known);
        assert_eq!(bom.ids().contains(&"cargo:ring@0.17.8"), used);
    }
}

#[test]
fn a_used_lock_file_with_unread_lines_is_asked_under_its_own_path() {
    let partly_read = LockFileReadResult {
        unread_lines: vec![5],
        ..listed([entry("ring", "0.17.8")])
    };
    let input = input_with(gateway().lock(NESTED, "a", Ok(partly_read)).in_subfolder());
    let used = contents_answer(USE_NESTED, None, json!("use_lock_file"));
    let bom = merge_with(&input, &[used]);
    assert_eq!(bom.questions.len(), 1);
    assert_eq!(bom.questions[0].question.as_deref(), Some(NESTED));
}

fn npm_list() -> LockFileReadResult {
    let left_pad = LockFilePackage {
        ecosystem: Some("npm".into()),
        ..entry("left-pad", "1.3.0")
    };
    listed([left_pad])
}

#[test]
fn a_read_list_covers_its_own_language_and_the_test_folders() {
    let rust_list = || Ok(listed([entry("ring", "0.17.8")]));
    for (root, nested, read, asked) in [
        ("Cargo.lock", "app/Cargo.lock", rust_list(), false),
        ("Cargo.lock", "app/yarn.lock", Ok(npm_list()), true),
        (
            "Cargo.lock",
            "app/npm-shrinkwrap.json",
            Ok(npm_list()),
            true,
        ),
        ("Cargo.lock", "app/custom.lock", Err(NoReader), true),
        ("Cargo.lock", "app/go.sum", Err(Failed("a".into())), true),
        ("Cargo.lock", "tests/yarn.lock", Ok(npm_list()), false),
        (
            "Cargo.lock",
            "a/Examples/b/custom.lock",
            Err(NoReader),
            false,
        ),
        (
            "npm-shrinkwrap.json",
            "app/yarn.lock",
            Ok(npm_list()),
            false,
        ),
    ] {
        let package = gateway()
            .lock(&format!("src/{root}"), "root", Ok(listed([])))
            .lock(&format!("src/{nested}"), "nested", read)
            .in_subfolder();
        let bom = merge(&input_with(package));
        assert_eq!(bom.questions.len(), usize::from(asked), "{root} {nested}");
        assert_eq!(bom.closure_known, !asked, "{root} {nested}");
    }
}

#[test]
fn a_configured_reader_reads_a_covered_language_outside_of_test_folders() {
    for (folder, is_used) in [("app", true), ("tests/app", false)] {
        let mut input = input_with(
            gateway()
                .lock("src/yarn.lock", "root", Ok(npm_list()))
                .lock(
                    &format!("src/{folder}/package-lock.json"),
                    "nested",
                    Ok(listed([entry("ring", "0.17.8")])),
                )
                .in_subfolder(),
        );
        input.lock_packages[1].0.reader_configured = true;
        let bom = merge(&input);
        assert_eq!(bom.questions, []);
        assert_eq!(bom.ids().contains(&"cargo:ring@0.17.8"), is_used);
    }
}

#[test]
fn an_unreadable_lock_file_in_a_subfolder_has_the_questions_of_any_lock_file() {
    let bom = merge(&input_with(
        gateway()
            .lock("src/a/custom.lock", "a", Err(NoReader))
            .in_subfolder()
            .lock("src/b/yarn.lock", "", Err(Failed("unread".into())))
            .in_subfolder(),
    ));
    let failed = FailedLockFile {
        error: "unread".into(),
    };
    assert_eq!(
        bom.asked(),
        [
            (GATEWAY, &UnknownLockFile, Some("src/a/custom.lock")),
            (GATEWAY, &failed, Some("src/b/yarn.lock")),
        ]
    );
}

#[test]
fn a_configured_reader_is_the_answer_for_its_lock_file() {
    let mut input = input_with(with_nested_list(gateway()));
    input.lock_packages[0].0.reader_configured = true;
    let bom = merge(&input);
    assert_eq!(bom.questions, []);
    assert!(bom.ids().contains(&"cargo:ring@0.17.8"));
}

#[test]
fn a_program_is_asked_once_until_its_lock_file_in_a_subfolder_is_refused() {
    let gateway = gateway().files([compiled("bin/gateway", "rustc 1.99.1")]);
    let input = input_with(with_nested_list(gateway));
    let contents = |bom: &BillOfMaterials| -> Vec<OpenQuestionKind> {
        bom.questions.iter().map(|open| open.kind.clone()).collect()
    };
    assert_eq!(contents(&merge(&input)), [SubfolderLockFileListsProgram]);

    let refused = contents_answer(USE_NESTED, None, json!("lists_no_packages"));
    assert_eq!(
        contents(&merge_with(&input, &[refused])),
        [ProgramWithoutPackageList]
    );
}

fn with_source_programs(paths: impl IntoIterator<Item = String>) -> FactsBuilder {
    gateway().change(|facts| facts.source_executables = paths.into_iter().collect())
}

#[test]
fn compiled_programs_outside_of_the_product_folders_share_one_question() {
    let summed_up = [
        "src/.github/helper",
        "src/Documentation/sphinx/helper",
        "src/node_modules/esbuild/bin/esbuild",
        "src/test/fuzz/a",
        "src/test/fuzz/b",
        "src/vendor/tool/bin",
    ]
    .map(str::to_owned);
    let own = ["src/test", "src/tools/helper", "src/tools/helper.py"].map(str::to_owned);
    let input = input_with(with_source_programs(
        own.into_iter().chain(summed_up.clone()),
    ));
    let remaining = RemainingSourceFolderFiles {
        lock_files: 0,
        programs: 6,
        lock_file_paths: vec![],
        program_paths: summed_up.to_vec(),
    };
    let program = &ProgramWithoutPackageList;
    assert_eq!(
        merge(&input).asked(),
        [
            (GATEWAY, program, Some("src/test")),
            (GATEWAY, program, Some("src/tools/helper")),
            (GATEWAY, &remaining, Some(REMAINING)),
        ]
    );
}

fn files_above_the_limit() -> MergeSbomInput {
    let mut package = with_source_programs((0..23).map(|i| format!("src/tools/{i:02}")));
    for path in ["src/a/Cargo.lock", "src/b/yarn.lock"] {
        package = package.lock(path, path, Err(TooManyFiles)).in_subfolder();
    }
    input_with(package)
}

#[test]
fn files_above_the_limit_are_summed_up_with_their_paths() {
    let input = files_above_the_limit();
    let bom = merge(&input);
    assert_eq!(bom.questions.len(), 21);
    let last = &bom.questions[20];
    let remaining = RemainingSourceFolderFiles {
        lock_files: 2,
        programs: 3,
        lock_file_paths: vec!["src/a/Cargo.lock".into(), "src/b/yarn.lock".into()],
        program_paths: ["src/tools/20", "src/tools/21", "src/tools/22"]
            .map(Into::into)
            .into(),
    };
    assert_eq!(last.kind, remaining);
    assert_eq!(last.question.as_deref(), Some(REMAINING));
    assert_eq!(last.file, None);

    let answered = answer_for(&input, REMAINING, json!("no_other_packages"));
    assert_eq!(merge_with(&input, &[answered]).questions.len(), 20);
}

#[test]
fn a_file_of_the_summed_up_question_can_be_answered_alone() {
    let input = files_above_the_limit();
    let bom = merge(&input);
    let mut answers = Vec::new();
    for (question, value) in [
        ("use-lock-file:src/a/Cargo.lock", json!("lists_no_packages")),
        ("src/tools/21", json!("no_other_packages")),
    ] {
        let text = bom
            .answer_expected_text(GATEWAY, AnswerField::Contents, Some(question), &value)
            .expect("the file can be answered");
        answers.push(contents_answer(question, text.as_deref(), value));
    }
    let bom = merge_with(&input, &answers);
    let remaining = RemainingSourceFolderFiles {
        lock_files: 1,
        programs: 2,
        lock_file_paths: vec!["src/b/yarn.lock".into()],
        program_paths: ["src/tools/20", "src/tools/22"].map(Into::into).into(),
    };
    assert_eq!(bom.questions[20].kind, remaining);
}

#[test]
fn a_summed_up_question_lists_at_most_200_paths() {
    let input = input_with(with_source_programs(
        (0..250).map(|i| format!("src/tests/{i:03}")),
    ));
    let bom = merge(&input);
    assert_eq!(bom.questions.len(), 1);
    let RemainingSourceFolderFiles {
        programs,
        program_paths,
        ..
    } = &bom.questions[0].kind
    else {
        panic!("{:?}", bom.questions);
    };
    assert_eq!((*programs, program_paths.len()), (250, 200));
}

const REMAINING_LOCKS: &str = "remaining-lock-files";

fn answer_for(input: &MergeSbomInput, question: &str, value: Value) -> PackageFieldOverride {
    let text = merge(input)
        .answer_expected_text(GATEWAY, AnswerField::Contents, Some(question), &value)
        .expect("the question can be answered");
    contents_answer(question, text.as_deref(), value)
}

fn with_unread_files(paths: &[&str], reason: &UnreadLockFileReason) -> MergeSbomInput {
    let mut package = gateway().lock("src/composer.lock", "read", Ok(listed([])));
    for path in paths {
        package = package.lock(path, path, Err(reason.clone()));
        if path.matches('/').count() > 1 {
            package = package.in_subfolder();
        }
    }
    input_with(package)
}

#[test]
fn files_beyond_the_limits_of_a_release_share_one_question_until_the_files_change() {
    let unread = ["src/Cargo.lock", "src/a/yarn.lock"];
    let input = with_unread_files(&unread, &TooManyPackages);
    let bom = merge(&input);
    let kind = RemainingSourceFolderFiles {
        lock_files: 2,
        programs: 0,
        lock_file_paths: unread.map(Into::into).into(),
        program_paths: vec![],
    };
    assert_eq!(bom.asked(), [(GATEWAY, &kind, Some(REMAINING_LOCKS))]);
    assert!(!bom.closure_known);

    let answer = answer_for(&input, REMAINING_LOCKS, json!("no_other_packages"));
    let answered = merge_with(&input, std::slice::from_ref(&answer));
    assert_eq!(answered.questions, []);
    assert!(answered.closure_known);

    let other = with_unread_files(&["src/Cargo.lock", "src/b/yarn.lock"], &TooManyPackages);
    assert_eq!(merge_with(&other, &[answer]).questions.len(), 1);

    let one = answer_for(&input, "src/Cargo.lock", json!("lists_no_packages"));
    let RemainingSourceFolderFiles {
        lock_file_paths, ..
    } = &merge_with(&input, &[one]).questions[0].kind
    else {
        panic!("the other file is still asked");
    };
    assert_eq!(lock_file_paths, &unread[1..]);
}

#[test]
fn subfolder_files_no_other_packages_is_asked_again_when_new_version_brings_npm_packages_with_same_lock_files()
 {
    let build = |version: &str, brings_npm: bool| {
        let mut package = complete("gateway", version);
        for path in ["src/Cargo.lock", "src/yarn.lock"] {
            package = package.lock(path, path, Err(TooManyPackages));
        }
        input_with(package.change(|facts| {
            if brings_npm {
                let deps = store_path("web");
                facts.source_attributes.insert("pnpmDeps".into(), deps);
            }
        }))
    };
    let answers = |input: &MergeSbomInput| {
        [answer_for(
            input,
            REMAINING_LOCKS,
            json!("no_other_packages"),
        )]
    };
    let ignored = answers(&build("2.4.0", false));
    for (version, brings_npm, is_asked) in [
        ("2.4.0", false, false),
        ("2.4.0", true, false),
        ("2.5.0", false, false),
        ("2.5.0", true, true),
    ] {
        let bom = merge_with(&build(version, brings_npm), &ignored);
        let case = format!("{version} {brings_npm}");
        assert_eq!(!bom.questions.is_empty(), is_asked, "{case}");
        for open in &bom.questions {
            assert_eq!(open.question.as_deref(), Some(REMAINING_LOCKS));
            assert_eq!(open.suggestions[0].value, "no_other_packages");
            assert_eq!(open.suggestions[0].found_in, "earlier answer");
        }
    }
    let known = build("2.4.0", true);
    assert_eq!(merge_with(&known, &answers(&known)).questions, []);
}

#[test]
fn an_answer_is_asked_again_when_packages_of_a_lock_file_after_the_first_200_enter_the_build() {
    let build = |version: &str| {
        let mut package = complete("gateway", version).change(|facts| {
            let deps = store_path("web");
            facts.source_attributes.insert("pnpmDeps".into(), deps);
        });
        for index in 0..200 {
            let path = format!("src/{index:03}/Cargo.lock");
            package = package.lock(&path, &path, Err(TooManyPackages));
        }
        input_with(package.lock("src/web/yarn.lock", "web", Err(TooManyPackages)))
    };
    let first = build("2.4.0");
    let answer = [answer_for(
        &first,
        REMAINING_LOCKS,
        json!("no_other_packages"),
    )];
    assert_eq!(merge_with(&first, &answer).questions, []);
    assert_eq!(merge_with(&build("2.5.0"), &answer).questions.len(), 1);
}

#[test]
fn files_of_a_busy_reader_are_a_gap_without_a_question() {
    let unread = ["src/Cargo.lock", "src/a/yarn.lock"];
    let input = with_unread_files(&unread, &ReaderBusy);
    let bom = merge(&input);
    let after_limit = merge(&with_unread_files(&unread, &ReleaseTimeUsedUp));
    assert_eq!(after_limit.closure_reasons, bom.closure_reasons);
    assert_eq!(bom.asked(), []);
    assert!(!bom.closure_known);
    assert!(bom.unread_lock_paths().eq(unread));

    let answers = unread.map(|path| match path {
        "src/a/yarn.lock" => contents_answer(
            "use-lock-file:src/a/yarn.lock",
            None,
            json!("lists_no_packages"),
        ),
        _ => contents_answer(path, None, json!("lists_no_packages")),
    });
    let answered = merge_with(&input, &answers);
    assert!(answered.unread_lock_paths().eq(unread));
    assert!(!answered.closure_known);
}

#[test]
fn a_file_whose_reader_timed_out_has_a_question_with_the_reason_and_can_still_change() {
    let paths = ["src/Cargo.lock", "src/a/yarn.lock"];
    let reason = "The program ran too long at https://jane:secret@example.com".to_owned();
    let input = with_unread_files(&paths, &ReaderTimedOut(reason));
    let bom = merge(&input);
    let failed = FailedLockFile {
        error: "The program ran too long at https://example.com".into(),
    };
    assert_eq!(
        bom.asked(),
        paths.map(|path| (GATEWAY, &failed, Some(path)))
    );
    assert_eq!(bom.unread_lock_paths().count(), 0);
    assert!(bom.timed_out_lock_paths.iter().eq(&paths));

    let answers = paths.map(|path| answer_for(&input, path, json!("lists_no_packages")));
    let answered = merge_with(&input, &answers);
    assert_eq!(answered.questions, []);
    assert!(answered.closure_known);
    assert!(answered.timed_out_lock_paths.iter().eq(&paths));
}

#[test]
fn an_answer_for_a_file_in_a_subfolder_applies_unless_the_reader_was_busy() {
    let list = Ok(listed([entry("ring", "0.17.8")]));
    let read = input_with(gateway().lock(NESTED, NESTED, list).in_subfolder());
    let timed_out = with_unread_files(&[NESTED], &ReaderTimedOut("too long".into()));
    let not_used = answer_for(&read, USE_NESTED, json!("lists_no_packages"));
    let own = answer_for(&timed_out, NESTED, json!("lists_no_packages"));
    let used = answer_for(&read, USE_NESTED, json!("use_lock_file"));
    for reason in [
        ReaderTimedOut("too long".into()),
        ReaderBusy,
        ReleaseTimeUsedUp,
        TooManyPackages,
    ] {
        let input = with_unread_files(&[NESTED], &reason);
        for answer in [&not_used, &own] {
            let bom = merge_with(&input, std::slice::from_ref(answer));
            let question = answer.question.as_deref();
            let is_unread = matches!(reason, ReaderBusy | ReleaseTimeUsedUp);
            assert_eq!(bom.questions, [], "{reason:?} {question:?}");
            assert_eq!(bom.closure_known, !is_unread, "{reason:?} {question:?}");
            let unread = is_unread.then_some(NESTED);
            assert!(
                bom.unread_lock_paths().eq(unread),
                "{reason:?} {question:?}"
            );
        }
        let bom = merge_with(&input, std::slice::from_ref(&used));
        assert!(!bom.closure_known, "the packages are missing: {reason:?}");
        let both = merge_with(&input, &[own.clone(), used.clone()]);
        let is_timed_out = matches!(reason, ReaderTimedOut(_));
        assert_eq!(both.closure_known, is_timed_out, "{reason:?}");
    }
}

#[test]
fn the_checksum_of_unread_lock_files_changes_with_the_files_that_have_packages() {
    let failed = |error: &str| Failed(error.into());
    let outcomes = [
        None,
        Some(ReaderBusy),
        Some(ReaderTimedOut("too long".into())),
        Some(failed("line 1")),
        Some(TooManyPackages),
    ];
    for path in [NESTED, "src/Cargo.lock"] {
        let answers = [path, &format!("use-lock-file:{path}")]
            .map(|question| contents_answer(question, None, json!("lists_no_packages")));
        let checksum = |outcome: &Option<UnreadLockFileReason>| {
            let mut input = with_unread_files(&[path], &NoReader);
            input.lock_packages[1].1 = match outcome {
                Some(reason) => Err(reason.clone()),
                None => Ok(listed([entry("ring", "0.17.8")])),
            };
            merge_with(&input, &answers).unread_lock_files_checksum
        };
        let checksums: BTreeSet<_> = outcomes.iter().map(checksum).collect();
        assert_eq!(checksums.len(), outcomes.len(), "{path}");
        for (outcome, same) in [
            (ReaderBusy, ReleaseTimeUsedUp),
            (failed("line 1"), failed("line 2")),
            (
                ReaderTimedOut("too long".into()),
                ReaderTimedOut("too slow".into()),
            ),
        ] {
            assert_eq!(checksum(&Some(outcome)), checksum(&Some(same)), "{path}");
        }
    }
}

#[test]
fn the_checksum_names_every_reader_that_timed_out_for_the_same_file() {
    let with_outcomes = |outcomes: [UnreadLockFileReason; 2]| {
        let mut input = MergeSbomInput::default();
        for (name, outcome) in ["gateway", "helper"].into_iter().zip(outcomes) {
            let package = complete(name, "2.4.0").lock("src/custom.lock", "a", Err(outcome));
            let package = input_with(package);
            input.root_paths.extend(package.root_paths);
            input.derivations.extend(package.derivations);
            input.lock_packages.extend(package.lock_packages);
        }
        merge(&input).unread_lock_files_checksum
    };
    let timed_out = || ReaderTimedOut("too long".into());
    let failed = || Failed("line 1".into());
    let first = with_outcomes([timed_out(), failed()]);
    assert_ne!(first, with_outcomes([failed(), timed_out()]));
    assert_eq!(first, with_outcomes([timed_out(), failed()]));
}

#[test]
fn a_reader_that_timed_out_for_an_unused_file_does_not_keep_the_question_count_open() {
    let timed_out = || Err(ReaderTimedOut("too long".into()));
    let list = || Ok(listed([entry("ring", "0.17.8")]));
    let covered = gateway()
        .lock("src/Cargo.lock", "a", list())
        .lock("src/tests/custom.lock", "b", timed_out())
        .in_subfolder();
    let program_has_a_list = gateway()
        .files([compiled("bin/gateway", "rustc 1.99.1")])
        .lock("src/Cargo.lock", "a", timed_out())
        .lock("out/bin/gateway!/.dep-v0", "b", list());
    for (name, package) in [
        ("a covered test folder", covered),
        ("a program with an own list", program_has_a_list),
    ] {
        let bom = merge(&input_with(package));
        assert_eq!(bom.questions, [], "{name}");
        assert!(bom.closure_known, "{name}");
        assert_eq!(bom.timed_out_lock_paths, [""; 0], "{name}");
    }

    let input = with_unread_files(&[NESTED], &ReaderTimedOut("too long".into()));
    let not_used = contents_answer(USE_NESTED, None, json!("lists_no_packages"));
    let bom = merge_with(&input, &[not_used]);
    assert_eq!(bom.timed_out_lock_paths, [NESTED]);
}

#[test]
fn a_file_that_moved_up_stays_covered_by_the_summed_up_answer() {
    let moved = |input: &MergeSbomInput| {
        let mut input = input.clone();
        input.lock_packages[0].1 = Ok(listed([entry("ring", "0.17.8")]));
        input
    };
    let input = files_above_the_limit();
    let summed = answer_for(&input, REMAINING, json!("no_other_packages"));
    let used = contents_answer(
        "use-lock-file:src/a/Cargo.lock",
        None,
        json!("use_lock_file"),
    );
    let bom = merge_with(&moved(&input), std::slice::from_ref(&summed));
    assert_eq!(bom.questions.len(), 20, "only programs: {:?}", bom.asked());
    assert!(!bom.ids().contains(&"cargo:ring@0.17.8"));
    let bom = merge_with(&moved(&input), &[summed, used]);
    assert!(bom.ids().contains(&"cargo:ring@0.17.8"));
}

fn with_subfolder_files(version: &str, paths: &[&str]) -> MergeSbomInput {
    let mut package = complete("gateway", version);
    for path in paths {
        package = package.lock(path, path, Err(TooManyFiles)).in_subfolder();
    }
    input_with(package)
}

#[test]
fn a_summed_up_answer_covers_the_lock_file_paths_it_was_given_for() {
    let (a, b, c) = ("src/docs/a.lock", "src/docs/b.lock", "src/docs/c.lock");
    let before = with_subfolder_files("2.4.0", &[a, b]);
    let none = answer_for(&before, REMAINING, json!("no_other_packages"));
    let packages = json!({ "packages": [entry("zlib", "1.3")] });
    let typed = answer_for(&before, REMAINING, packages);
    for (answer, version, paths, asked) in [
        (&none, "2.4.0", &[a, b][..], false),
        (&none, "2.4.0", &[b], false),
        (&none, "2.4.0", &[a, b, c], true),
        (&none, "2.5.0", &[a, b], false),
        (&none, "2.5.0", &[a, c], true),
        (&typed, "2.4.0", &[a, b], false),
        (&typed, "2.4.0", &[a, b, c], true),
        (&typed, "2.5.0", &[a, b], true),
    ] {
        let input = with_subfolder_files(version, paths);
        let bom = merge_with(&input, std::slice::from_ref(answer));
        let is_asked = !bom.questions.is_empty();
        assert_eq!(is_asked, asked, "{version} {paths:?} {}", answer.value);
        if asked {
            assert_eq!(bom.questions[0].suggestions.len(), 1);
        }
    }
}

#[test]
fn a_summed_up_answer_for_programs_ends_with_the_version() {
    let build = |version: &str| {
        let programs = |facts: &mut DerivationFacts| {
            facts.source_executables = ["src/tests/helper".into()].into();
        };
        input_with(complete("gateway", version).change(programs))
    };
    let none = answer_for(&build("2.4.0"), REMAINING, json!("no_other_packages"));
    let answers = [none];
    assert_eq!(merge_with(&build("2.4.0"), &answers).questions, []);
    assert_eq!(merge_with(&build("2.5.0"), &answers).questions.len(), 1);
}

#[test]
fn a_saved_answer_for_a_lock_file_counts_before_the_folder_rule() {
    let docs = "src/docs/custom.lock";
    let use_docs = "use-lock-file:src/docs/custom.lock";
    let typed = json!({ "packages": [entry("ring", "0.17.8")] });
    let uploaded = json!({ "uploaded_sbom": typed });
    let read = Ok(listed([entry("ring", "0.17.8")]));
    for (question, text, value, reads) in [
        (use_docs, None, json!("use_lock_file"), vec![read.clone()]),
        (
            use_docs,
            Some("2.4.0"),
            typed.clone(),
            vec![read.clone(), Err(TooManyFiles)],
        ),
        (
            use_docs,
            Some("b"),
            uploaded.clone(),
            vec![read, Err(TooManyFiles)],
        ),
        (
            docs,
            Some("2.4.0"),
            typed,
            vec![Err(NoReader), Err(TooManyFiles)],
        ),
        (
            docs,
            Some("b"),
            uploaded,
            vec![Err(NoReader), Err(TooManyFiles)],
        ),
    ] {
        for read in reads {
            for has_root_list in [true, false] {
                let mut package = gateway();
                if has_root_list {
                    package = package.lock("src/yarn.lock", "a", Ok(npm_list()));
                }
                let package = package.lock(docs, "b", read.clone()).in_subfolder();
                let answer = contents_answer(question, text, value.clone());
                let bom = merge_with(&input_with(package), &[answer]);
                let case = format!("{question} {value} {read:?} {has_root_list}");
                assert!(bom.ids().contains(&"cargo:ring@0.17.8"), "{case}");
                assert_eq!(bom.questions, [], "{case}");
            }
        }
    }
}

#[test]
fn packages_typed_for_a_docs_lock_file_are_asked_again_for_the_next_version() {
    let package = complete("gateway", "2.5.0")
        .lock("src/yarn.lock", "a", Ok(npm_list()))
        .lock("src/docs/custom.lock", "b", Err(NoReader))
        .in_subfolder();
    let typed = json!({ "packages": [{ "name": "zlib", "version": "1.3" }] });
    let answer = contents_answer("src/docs/custom.lock", Some("2.4.0"), typed);
    let bom = merge_with(&input_with(package), &[answer]);
    assert_eq!(bom.questions.len(), 1);
    assert_eq!(bom.questions[0].suggestions.len(), 1);
}

#[test]
fn an_ignored_lock_file_is_ignored_in_every_version() {
    let build = |version: &str, path: &str, read: ReadResult| {
        input_with(
            complete("gateway", version)
                .lock(path, version, read)
                .in_subfolder(),
        )
    };
    let read = || Ok(listed([entry("ring", "0.17.8")]));
    for (read, question) in [
        (read as fn() -> ReadResult, USE_NESTED),
        (|| Err(NoReader), NESTED),
        (|| Err(Failed("broken".into())), NESTED),
    ] {
        let answer = answer_for(
            &build("2.4.0", NESTED, read()),
            question,
            json!("no_other_packages"),
        );
        assert_eq!(answer.expected_text.as_deref(), Some("2.4.0"));
        let answers = [answer];
        let next = merge_with(&build("2.5.0", NESTED, read()), &answers);
        assert_eq!(next.questions, [], "{question}");
        assert_eq!(next.ids(), ["nix:gateway@2.5.0"]);
        let moved = merge_with(&build("2.5.0", "src/web/Cargo.lock", read()), &answers);
        assert_eq!(moved.questions.len(), 1, "{question}");
    }
}

#[test]
fn an_ignored_lock_file_is_asked_again_when_a_new_version_brings_its_packages() {
    type Change = fn(&mut DerivationFacts);
    const LOCK: &str = "src/ui/pnpm-lock.yaml";
    let build = |version: &str, summed_up: bool, change: Change| {
        let read = if summed_up { TooManyFiles } else { NoReader };
        let package = complete("gateway", version).lock(LOCK, version, Err(read));
        input_with(package.in_subfolder().change(change))
    };
    let unknown: Change = |facts| facts.main_and_additional_ecosystems_by_source = None;
    let changes: [(Change, bool); 6] = [
        (unknown, false),
        (
            |facts| {
                facts.main_and_additional_ecosystems_by_source =
                    same_ecosystems_for_source(&["unknown", "cargo", "web-files"])
            },
            false,
        ),
        (
            |facts| {
                facts.main_and_additional_ecosystems_by_source =
                    same_ecosystems_for_source(&["npm"])
            },
            true,
        ),
        (
            |facts| facts.output_ecosystems = Some(["npm".to_owned()].into()),
            true,
        ),
        (
            |facts| {
                drop(
                    facts
                        .source_attributes
                        .insert("pnpmDeps".into(), store_path("web")),
                )
            },
            true,
        ),
        (
            |facts| {
                drop(
                    facts
                        .source_attributes
                        .insert("goModules".into(), store_path("go")),
                )
            },
            false,
        ),
    ];
    for (summed_up, question) in [
        (false, LOCK),
        (true, crate::REMAINING_SOURCE_SUBFOLDER_FILES),
    ] {
        let value = json!("no_other_packages");
        let answer = answer_for(&build("2.4.0", summed_up, unknown), question, value);
        for (index, (change, is_asked)) in changes.into_iter().enumerate() {
            let case = format!("{index} {question}");
            let answers = [answer.clone()];
            let same = merge_with(&build("2.4.0", summed_up, change), &answers);
            assert_eq!(same.questions, [], "{case}");
            let next = merge_with(&build("2.5.0", summed_up, change), &answers);
            assert_eq!(!next.questions.is_empty(), is_asked, "{case}");
            for open in &next.questions {
                assert_eq!(open.suggestions[0].value, "no_other_packages");
                assert_eq!(open.suggestions[0].found_in, "earlier answer");
            }
        }
    }
}

const UI_LOCK: &str = "src/ui/package-lock.json";

fn with_shared_source(name: &str, version: &str, brings_npm: bool) -> FactsBuilder {
    let package = complete(name, version).change(|facts| {
        facts.source_attributes = [("src".into(), store_path("gateway-source"))].into();
        facts.main_and_additional_ecosystems_by_source = same_ecosystems_for_source(&[]);
        facts.output_ecosystems = Some([].into());
        facts.build_input_names = Some(["cmake-4.1.2".to_owned()].into());
        if brings_npm {
            facts.output_ecosystems = Some(["npm".to_owned()].into());
        }
    });
    let list = Ok(listed([entry("left-pad", "1.3.0")]));
    package.lock(UI_LOCK, "a", list).in_subfolder()
}

#[test]
fn other_package_answer_is_shown_for_new_package_only_when_it_fits_and_earlier_answer_only_for_own_package()
 {
    let build = with_shared_source;
    let first = input_of([build("gateway", "2.4.0", false)]);
    let question = format!("use-lock-file:{UI_LOCK}");
    let ignored = answer_for(&first, &question, json!("no_other_packages"));
    let suggested = |packages: Vec<FactsBuilder>, answer: &PackageFieldOverride| {
        let input = input_of(packages);
        let bom = merge_with(&input, std::slice::from_ref(answer));
        assert_eq!(bom.questions.len(), 1, "{:?}", bom.asked());
        let suggestions = bom.questions[0].suggestions.iter();
        let suggestions: Vec<_> = suggestions
            .map(|found| (found.value.clone(), found.found_in == "earlier answer"))
            .collect();
        suggestions
    };
    let from_evidence = [("no_other_packages".to_owned(), false)];
    let from_earlier = [("no_other_packages".to_owned(), true)];
    let ui = |brings_npm| build("gateway-ui", "2.4.0", brings_npm);
    let server = |version, brings_npm| build("gateway", version, brings_npm);

    let added = suggested(vec![server("2.4.0", false), ui(false)], &ignored);
    assert_eq!(added, from_evidence);
    assert_eq!(
        suggested(vec![server("2.4.0", false), ui(true)], &ignored),
        []
    );
    let alone = suggested(vec![server("2.5.0", true)], &ignored);
    assert_eq!(alone, from_earlier);
    for packages in [
        vec![server("2.5.0", true), ui(false)],
        vec![ui(false), server("2.5.0", true)],
    ] {
        assert_eq!(suggested(packages, &ignored), []);
    }

    let unknown = |name: &str| complete(name, "2.4.0").lock("src/custom.lock", "a", Err(NoReader));
    let custom = contents_answer("src/custom.lock", None, json!("lists_no_packages"));
    let other = suggested(vec![unknown("gateway"), unknown("gateway-ui")], &custom);
    assert_eq!(other, []);
}

#[test]
fn a_shared_lock_file_is_suggested_only_with_evidence_for_every_package() {
    let build = |name: &str, brings_npm| with_shared_source(name, "2.4.0", brings_npm);
    for (server, ui, count) in [(false, false, 1), (false, true, 0), (true, false, 0)] {
        let input = input_of([build("gateway", server), build("gateway-ui", ui)]);
        let bom = merge(&input);
        assert_eq!(bom.questions.len(), 1);
        assert_eq!(bom.questions[0].other_package_ids.len(), 1);
        assert_eq!(bom.questions[0].suggestions.len(), count, "{server} {ui}");
    }
}

#[test]
fn a_lock_file_of_a_language_the_package_does_not_use_is_left_out() {
    let python = facts("python3", "3.14.1").path();
    let c_program = || gateway().files([compiled("bin/gateway", "gcc 15.2.0")]);
    let with_rust = gateway().files([
        compiled("bin/gateway", "gcc 15.2.0"),
        compiled("bin/helper", "rustc 1.99.1"),
    ]);
    let with_cargo_deps = c_program().change(|facts| {
        let deps = store_path("gateway-vendor");
        facts.source_attributes.insert("cargoDeps".into(), deps);
    });
    let own = c_program().change(|facts| facts.source_in_repository = true);
    let library = gateway().files([
        compiled("bin/gateway", "gcc 15.2.0"),
        archive("lib/libgateway.a"),
    ]);
    let partly_read = c_program().change(|facts| facts.read_stopped_at_size_limit = true);
    let with_python = c_program().change(|facts| facts.references.push(python));
    for (case, package, lock_file, is_listed) in [
        ("C program", c_program(), "Cargo.lock", false),
        ("C program", c_program(), "go.sum", false),
        ("C program", c_program(), "requirements.txt", false),
        ("C program", c_program(), "yarn.lock", true),
        ("no compiled program", gateway(), "Cargo.lock", true),
        ("Rust program", with_rust, "Cargo.lock", true),
        ("static library", library, "requirements.txt", false),
        ("vendored crates", with_cargo_deps, "Cargo.lock", true),
        ("own source", own, "Cargo.lock", true),
        ("partly read", partly_read, "Cargo.lock", true),
        ("Python", with_python, "requirements.txt", true),
    ] {
        let read = || Ok(listed([entry("ring", "0.17.8")]));
        let root = package.lock(&format!("src/{lock_file}"), "a", read());
        let bom = merge(&input_with(root));
        let found = bom.ids().contains(&"cargo:ring@0.17.8");
        assert_eq!(found, is_listed, "{case} {lock_file}");
    }
    let nested = c_program().lock(NESTED, "a", Ok(listed([entry("ring", "0.17.8")])));
    let input = input_with(nested.in_subfolder());
    assert_eq!(merge(&input).questions, []);
    let used = contents_answer(USE_NESTED, None, json!("use_lock_file"));
    let bom = merge_with(&input, &[used]);
    assert!(bom.ids().contains(&"cargo:ring@0.17.8"));
}

#[test]
fn a_compiler_among_the_build_inputs_asks_whether_the_lock_file_is_used() {
    for (input, lock_file, is_asked) in [
        ("rustc-wrapper-1.99.1", "Cargo.lock", true),
        ("cargo-1.99.1", "Cargo.lock", true),
        ("go-1.26.0", "go.sum", true),
        ("go-md2man-2.0.7", "go.sum", false),
        ("python3-3.14.1-env", "requirements-dev.txt", true),
        ("python3.14-pyinstaller-6.16.0", "uv.lock", true),
        ("gcc-15.2.0", "Cargo.lock", false),
        ("gcc-15.2.0", "requirements.txt", false),
    ] {
        let package = gateway().files([compiled("bin/gateway", "gcc 15.2.0")]);
        let package = package.change(|facts| {
            facts.build_input_names = Some([input.to_owned()].into());
        });
        let read = Ok(listed([entry("ring", "0.17.8")]));
        let bom = merge(&input_with(package.lock(
            &format!("src/{lock_file}"),
            "a",
            read,
        )));
        assert_eq!(!bom.questions.is_empty(), is_asked, "{input} {lock_file}");
    }
}

#[test]
fn an_unknown_compiler_asks_whether_the_lock_file_is_used() {
    let ring = || Ok(listed([entry("ring", "0.17.8")]));
    let c_program = || compiled("bin/gateway", "gcc 15.2.0");
    let skipped = |path: &str| {
        let path = format!("out/{path}");
        gateway()
            .files([c_program()])
            .change(|facts| facts.skipped_files = vec![path])
    };
    for (case, package) in [
        (
            "packed program",
            gateway().files([c_program(), program("bin/packed")]),
        ),
        (
            "WebAssembly",
            gateway().files([c_program(), plain_file("share/filter.wasm")]),
        ),
        ("unread WebAssembly", skipped("share/filter.wasm")),
        ("unread program", skipped("bin/agent")),
        (
            "archive",
            gateway().files([c_program(), archive("share/plugins.zip")]),
        ),
        (
            "compilers of Rust and Go as input",
            gateway().files([c_program()]).change(|facts| {
                facts.build_input_names = Some(["cargo-1.99.1".into(), "go-1.26.0".into()].into());
            }),
        ),
    ] {
        for lock_file in ["src/Cargo.lock", "src/go.sum"] {
            let question = format!("use-lock-file:{lock_file}");
            let nested = lock_file.replace("src/", "src/web/");
            let package = package.clone().lock(lock_file, "a", ring());
            let bom = merge(&input_with(package.clone()));
            let mut asked = bom.asked().into_iter();
            let expected = (
                GATEWAY,
                &SubfolderLockFileListsProgram,
                Some(question.as_str()),
            );
            assert!(asked.any(|asked| asked == expected), "{case} {lock_file}");
            assert!(!bom.ids().contains(&"cargo:ring@0.17.8"), "{case}");

            let used = contents_answer(&question, None, json!("use_lock_file"));
            let bom = merge_with(&input_with(package.clone()), &[used]);
            assert!(bom.ids().contains(&"cargo:ring@0.17.8"), "{case}");

            let ignored = contents_answer(&question, None, json!("lists_no_packages"));
            let bom = merge_with(&input_with(package), &[ignored]);
            assert!(!bom.ids().contains(&"cargo:ring@0.17.8"), "{case}");
            let about_lock_file = |asked: &str| asked == question || asked == nested;
            let mut questions = bom.questions.iter();
            assert!(
                !questions.any(|open| open.question.as_deref().is_some_and(about_lock_file)),
                "{case}"
            );
        }
    }
}

#[test]
fn a_python_lock_file_is_asked_about_unless_python_is_known_to_be_absent() {
    let c_program = || compiled("bin/gateway", "gcc 15.2.0");
    let python_input = |facts: &mut DerivationFacts| {
        facts.build_input_names = Some(["python3-3.14.1".into()].into());
    };
    let skipped = |path: &str| {
        let path = format!("out/{path}");
        gateway()
            .files([c_program()])
            .change(|facts| facts.skipped_files = vec![path])
    };
    for (case, package, is_asked) in [
        (
            "Python packed into a program",
            gateway().files([c_program()]).change(python_input),
            true,
        ),
        (
            "Python packed into a program of an unknown compiler",
            gateway().files([program("bin/gateway")]),
            true,
        ),
        (
            "only bytecode",
            gateway().files([program("lib/app/main.pyc")]),
            true,
        ),
        (
            "bytecode next to a C program",
            gateway().files([c_program(), program("lib/app/main.pyc")]),
            true,
        ),
        (
            "extension module of one Python version",
            gateway().files([compiled(
                "lib/app/main.cpython-314-x86_64-linux-gnu.so",
                "gcc 15.2.0",
            )]),
            true,
        ),
        (
            "extension module for several Python versions",
            gateway().files([compiled("lib/app/main.abi3.so", "rustc 1.99.1")]),
            true,
        ),
        (
            "extension module with a plain name",
            gateway()
                .files([compiled("lib/app/main.so", "gcc 15.2.0")])
                .change(python_input),
            true,
        ),
        (
            "extension module in the folder of Python packages",
            gateway().files([compiled(
                "lib/python3.14/site-packages/main.so",
                "gcc 15.2.0",
            )]),
            true,
        ),
        ("no program", gateway(), true),
        (
            "archive",
            gateway().files([c_program(), archive("function.zip")]),
            true,
        ),
        ("unread program", skipped("bin/agent"), true),
        ("unread static library", skipped("lib/libgateway.a"), false),
        ("C program", gateway().files([c_program()]), false),
    ] {
        for name in ["poetry.lock", "uv.lock", "requirements.txt"] {
            for path in [format!("src/{name}"), format!("src/web/{name}")] {
                let list = || Ok(listed([entry("requests", "2.32.0")]));
                let mut package = package.clone().lock(&path, "a", list());
                if path.contains("/web/") {
                    package = package.in_subfolder();
                }
                let question = format!("use-lock-file:{path}");
                let bom = merge(&input_with(package.clone()));
                let mut questions = bom.questions.iter();
                let found = questions.any(|open| open.question.as_deref() == Some(&question));
                assert_eq!(found, is_asked, "{case} {path}");
                assert!(!bom.ids().contains(&"cargo:requests@2.32.0"), "{case}");

                let used = contents_answer(&question, None, json!("use_lock_file"));
                let bom = merge_with(&input_with(package), &[used]);
                assert!(bom.ids().contains(&"cargo:requests@2.32.0"), "{case}");
            }
        }
    }
}

#[test]
fn packages_with_the_same_source_share_the_question_about_a_lock_file() {
    let source = store_path("python-source");
    let build = |name: &str, source: &str| {
        let package = complete(name, "2.4.0").change(|facts| {
            facts.source_attributes = [("src".into(), source.into())].into();
        });
        with_nested_list(package)
    };
    let docs_id = "nix:gateway-doc@2.4.0";
    let input = input_of([build("gateway", &source), build("gateway-doc", &source)]);
    let bom = merge(&input);
    assert_eq!(bom.questions.len(), 1, "{:?}", bom.asked());
    assert_eq!(bom.questions[0].other_package_ids, [docs_id]);

    for package in [GATEWAY, docs_id] {
        let answers = |value: &str| {
            let mut answers = Vec::new();
            let asked = OpenQuestion {
                package: package.into(),
                ..bom.questions[0].clone()
            };
            save_answer(&bom, &mut answers, &asked, &json!(value));
            answers
        };
        let used = merge_with(&input, &answers("use_lock_file"));
        assert_eq!(used.questions, []);
        for id in [GATEWAY, docs_id] {
            assert_eq!(used.package(id).depends_on, ["cargo:ring@0.17.8"], "{id}");
        }
        let dropped = merge_with(&input, &answers("lists_no_packages"));
        assert_eq!(dropped.questions, []);
        assert_eq!(dropped.ids().len(), 2);
    }

    let dropped = contents_answer(USE_NESTED, None, json!("lists_no_packages"));
    let bom = merge_with(&input, &[dropped]);
    let asked = [(docs_id, &SubfolderLockFileListsProgram, Some(USE_NESTED))];
    assert_eq!(bom.asked(), asked, "a package that was never listed");
    assert_eq!(bom.questions[0].suggestions, []);

    let another = store_path("another-source");
    let input = input_of([build("gateway", &source), build("gateway-doc", &another)]);
    assert_eq!(merge(&input).questions.len(), 2);
}
