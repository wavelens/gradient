/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;
use crate::InvalidAnswerError::{
    AnswerKindMismatch, AnswerValueUnreadable, LibraryNotLinked, PackageHasNoQuestion,
    PackageNotInBillOfMaterials,
};
use crate::OpenQuestionKind::{
    MissingCreator, MissingLicense, MissingVersion, ProgramWithoutPackageList,
    StaticLibrariesLinked, UnknownLockFile,
};
use crate::UnreadLockFileReason::{Failed, NoReader, TooLarge};

const LOCK_FILE: &str = "src/custom.lock";

fn uploaded(name: &str) -> Value {
    json!({"uploaded_sbom": {"packages": [entry(name, "1.0")]}})
}

fn unknown_lock_file(version: &str, sha256: &str) -> MergeSbomInput {
    input_with(complete("gateway", version).lock(LOCK_FILE, sha256, Err(NoReader)))
}

fn suggested(bom: &BillOfMaterials) -> Vec<&str> {
    bom.questions
        .iter()
        .flat_map(|open| &open.suggestions)
        .map(|suggestion| suggestion.value.as_str())
        .collect()
}

#[test]
fn a_replaced_answer_does_not_come_back() {
    let mut answers = Vec::new();
    for value in [json!("lists_no_packages"), uploaded("busybox")] {
        let input = unknown_lock_file("2.4.0", "old");
        let open = &merge(&input).questions[0];
        save_answer(&merge_with(&input, &answers), &mut answers, open, &value);
    }
    let same_file = merge_with(&unknown_lock_file("2.4.0", "old"), &answers);
    assert_eq!(same_file.questions, []);
    assert!(same_file.ids().contains(&"cargo:busybox@1.0"));

    let changed_file = merge_with(&unknown_lock_file("2.4.0", "new"), &answers);
    assert_eq!(
        changed_file.asked(),
        [("nix:gateway@2.4.0", &UnknownLockFile, Some(LOCK_FILE))]
    );
    assert!(!changed_file.closure_known);
}

#[test]
fn an_older_answer_for_the_current_text_still_applies() {
    let answers = [
        contents_answer(LOCK_FILE, Some("first"), uploaded("a")),
        contents_answer(LOCK_FILE, Some("second"), uploaded("b")),
    ];
    let bom = merge_with(&unknown_lock_file("2.4.0", "first"), &answers);
    assert_eq!(bom.questions, []);
    assert!(bom.ids().contains(&"cargo:a@1.0"));

    let with_newer = [
        answers[0].clone(),
        contents_answer(LOCK_FILE, None, json!("lists_no_packages")),
    ];
    let bom = merge_with(&unknown_lock_file("2.4.0", "first"), &with_newer);
    assert!(bom.ids().contains(&"cargo:a@1.0"));
    let bom = merge_with(&unknown_lock_file("2.5.0", "third"), &with_newer);
    assert_eq!(bom.ids(), ["nix:gateway@2.5.0"]);
    assert_eq!(bom.questions, []);
}

#[test]
fn an_answer_for_all_versions_stays_when_the_answer_of_one_version_changes() {
    let input = two_versions_of_one_tool();
    let mut answers = Vec::new();
    for (package, value) in [
        ("nix:tool@2.0", uploaded("busybox")),
        ("nix:tool@1.0", json!("lists_no_packages")),
        ("nix:tool@2.0", uploaded("cc")),
    ] {
        let of_lock_file = |open: &OpenQuestion| {
            open.package == package && open.question.as_deref() == Some(LOCK_FILE)
        };
        let first = merge(&input);
        let open = first.questions.iter().find(|open| of_lock_file(open));
        let bom = merge_with(&input, &answers);
        let open = open.expect("the file is asked without answers");
        save_answer(&bom, &mut answers, open, &value);
    }
    let bom = merge_with(&input, &answers);
    let asked = bom.asked();
    assert!(
        asked
            .iter()
            .all(|(_, _, question)| *question != Some(LOCK_FILE))
    );
    let added = |id| {
        let depends_on = bom.package(id).depends_on.iter();
        let added = depends_on.filter(|id| id.starts_with("cargo:"));
        added.cloned().collect::<Vec<_>>()
    };
    assert_eq!(added("nix:tool@2.0"), ["cargo:cc@1.0"]);
    assert!(added("nix:tool@1.0").is_empty());
}

#[test]
fn a_purl_for_this_version_wins_over_a_newer_one_without_version() {
    let purl = |text: Option<&str>, value: &str| {
        answer("nix:gateway", AnswerField::Purl, None, text, json!(value))
    };
    let answers = [
        purl(Some("2.4.0"), "pkg:generic/gateway@2.4.0"),
        purl(None, "pkg:generic/acme-gateway"),
    ];
    for (version, expected) in [
        ("2.4.0", "pkg:generic/gateway@2.4.0"),
        ("2.5.0", "pkg:generic/acme-gateway"),
    ] {
        let bom = merge_with(&input_with(complete("gateway", version)), &answers);
        assert_eq!(bom.packages[0].purl.as_deref(), Some(expected));
        assert_eq!(bom.questions, []);
    }
}

#[test]
fn the_best_answer_for_a_shared_file_counts_in_any_package_order() {
    let with_file = |name| complete(name, "2.4.0").lock(LOCK_FILE, "sha", Err(NoReader));
    let of = |name: &str, text: Option<&str>, value| {
        let field = AnswerField::Contents;
        let other = if name == "worker" {
            "nix:gateway"
        } else {
            "nix:worker"
        };
        PackageFieldOverride {
            other_package_questions: vec![ExtraAnsweredQuestion {
                answer_key: other.into(),
                question: LOCK_FILE.into(),
                expected_text: text.map(Into::into),
            }],
            ..answer(&format!("nix:{name}"), field, Some(LOCK_FILE), text, value)
        }
    };
    let none = || json!("lists_no_packages");
    for (a, b) in [("gateway", "worker"), ("worker", "gateway")] {
        for (answers, expected) in [
            (
                [
                    of(a, Some("sha"), uploaded("older")),
                    of(b, Some("sha"), uploaded("newer")),
                ],
                "cargo:newer@1.0",
            ),
            (
                [of(a, Some("sha"), uploaded("fits")), of(b, None, none())],
                "cargo:fits@1.0",
            ),
            (
                [of(a, None, none()), of(b, Some("sha"), uploaded("fits"))],
                "cargo:fits@1.0",
            ),
            (
                [
                    of(a, Some("sha"), uploaded("fits")),
                    of(b, Some("sha"), json!({"uploaded_sbom": {"packages": []}})),
                ],
                "cargo:fits@1.0",
            ),
        ] {
            let input = input_of([with_file("gateway"), with_file("worker")]);
            let bom = merge_with(&input, &answers);
            assert_eq!(bom.questions, [], "{a} {expected}");
            let added = bom.ids().into_iter().filter(|id| id.starts_with("cargo:"));
            assert_eq!(added.collect::<Vec<_>>(), [expected], "{a}");
        }
    }
}

#[test]
fn an_older_answer_of_another_kind_applies_until_it_is_replaced() {
    let read = LockFileReadResult {
        unread_lines: vec![5],
        ..listed([entry("ring", "0.17.8")])
    };
    let input = input_with(
        complete("gateway", "2.4.0")
            .lock(LOCK_FILE, "new", Ok(read))
            .unread_text("broken line"),
    );
    let newer = contents_answer(LOCK_FILE, Some("old"), uploaded("busybox"));
    for (expected_text, value) in [
        ("new", uploaded("cc")),
        ("2.4.0", json!("no_other_packages")),
        ("2.4.0", json!({"packages": [entry("cc", "1.1.0")]})),
        ("broken line", json!("unread_lines_are_no_packages")),
    ] {
        let older = contents_answer(LOCK_FILE, Some(expected_text), value.clone());
        let bom = merge_with(&input, &[older, newer.clone()]);
        assert_eq!(bom.questions, [], "{value}");
        assert!(bom.closure_known, "{value}");
    }

    let bom = merge_with(&input, &[newer]);
    assert_eq!(bom.questions.len(), 1);
    assert_eq!(suggested(&bom), ["uploaded_sbom"]);
    assert!(!bom.closure_known);
}

pub(super) fn save_answer(
    bom: &BillOfMaterials,
    answers: &mut Vec<PackageFieldOverride>,
    open: &OpenQuestion,
    value: &Value,
) {
    let question = open.question.as_deref();
    let expected_text = bom
        .answer_expected_text(&open.package, open.field, question, value)
        .expect("the question takes this answer");
    let newest = answers.iter().map(|answer| answer.answer_id).max();
    let others = question
        .map(|question| bom.other_packages_with_same_answer(&open.package, question, value));
    let replaced = bom.current_answer_id(answers, &open.package, open.field, question);
    answers.retain(|answer| Some(answer.answer_id) != replaced);
    answers.push(PackageFieldOverride {
        answer_id: Uuid::from_u128(newest.map_or(1, |id| id.as_u128() + 1)),
        answer_key: bom.package(&open.package).answer_key.clone(),
        field: open.field,
        question: open.question.clone(),
        expected_text,
        value: value.clone(),
        other_package_questions: others.unwrap_or_default(),
        reason: None,
        user: Some("anna".into()),
    });
}

fn dependency_ids_of_answer(value: &Value) -> Vec<String> {
    match AnswerContent::from_json(value) {
        Some(AnswerContent::Package(name)) => vec![match name.as_str() {
            "tool-1" => "nix:tool@1.0".to_owned(),
            "tool-2" => "nix:tool@2.0".to_owned(),
            name => format!("nix:{name}@1.0"),
        }],
        Some(
            AnswerContent::Packages(packages)
            | AnswerContent::UploadedSbom(LockFileReadResult { packages, .. }),
        ) => packages
            .iter()
            .map(|package| format!("cargo:{}@{}", package.name, package.version))
            .collect(),
        _ => Vec::new(),
    }
}

fn two_versions_of_one_tool() -> MergeSbomInput {
    let tool = |version: &str, name: &str| {
        let file = PackageFile {
            sha512: Some(format!("sha of {version}")),
            ..compiled("bin/tool", "rustc 1.99.1")
        };
        complete(name, version)
            .files([file])
            .lock(LOCK_FILE, version, Err(NoReader))
    };
    let mut input = input_of([
        tool("1.0", "tool"),
        tool("2.0", "tool"),
        complete("box", "1.0"),
    ]);
    input.named_package_outputs = ["tool-1", "tool-2", "box"]
        .iter()
        .zip(&input.derivations)
        .map(|(name, facts)| ((*name).to_owned(), vec![facts.store_path.clone()]))
        .collect();
    input
}

#[test]
fn two_versions_of_a_package_keep_answers_of_different_kinds() {
    let input = two_versions_of_one_tool();
    let common = [
        json!("no_other_packages"),
        json!({"packages": [entry("cc", "1.1.0")]}),
        uploaded("busybox"),
        json!({"package": "box"}),
    ];
    let for_file = [&common[..], &[json!("lists_no_packages")]].concat();
    let with_output = |name: &str| [&common[..], &[json!({ "package": name })]].concat();
    for (question, of_first, of_second) in [
        ("out/bin/tool", with_output("tool-2"), with_output("tool-1")),
        (LOCK_FILE, for_file.clone(), for_file),
    ] {
        for (first, second) in of_first
            .iter()
            .flat_map(|first| of_second.iter().map(move |second| (first, second)))
        {
            for newest_version_first in [false, true] {
                let mut answers = Vec::new();
                let mut saved = Vec::new();
                for _ in 0..4 {
                    let bom = merge_with(&input, &answers);
                    let mut open: Vec<_> = bom
                        .questions
                        .iter()
                        .filter(|open| open.question.as_deref() == Some(question))
                        .collect();
                    if newest_version_first {
                        open.reverse();
                    }
                    let Some(open) = open.first() else {
                        break;
                    };
                    let value = if open.package == "nix:tool@1.0" {
                        first
                    } else {
                        second
                    };
                    save_answer(&bom, &mut answers, open, value);
                    if value["package"].is_string() {
                        saved.retain(|(_, value): &(_, &Value)| !value["package"].is_string());
                    }
                    saved.push((open.package.clone(), value));
                }
                let bom = merge_with(&input, &answers);
                assert!(!saved.is_empty());
                for (id, value) in saved {
                    let depends_on = &bom.package(&id).depends_on;
                    let expected = dependency_ids_of_answer(value);
                    assert!(
                        expected.iter().all(|name| depends_on.contains(name)),
                        "{id} {value} {newest_version_first} {answers:?}"
                    );
                }
                let left = bom.questions;
                assert!(
                    left.iter()
                        .all(|open| open.question.as_deref() != Some(question)),
                    "{first} {second} {newest_version_first} {answers:?}"
                );
            }
        }
    }
}

#[test]
fn a_changed_answer_replaces_only_the_one_that_applied() {
    let input = two_versions_of_one_tool();
    let mut answers = Vec::new();
    for value in [json!("no_other_packages"), uploaded("busybox")] {
        let bom = merge_with(&input, &answers);
        let open = bom
            .questions
            .iter()
            .find(|open| open.question.as_deref() == Some("out/bin/tool"));
        save_answer(
            &bom,
            &mut answers,
            open.expect("a question is open"),
            &value,
        );
    }
    let bom = merge_with(&input, &answers);
    let current = |bom: &BillOfMaterials, answers: &[PackageFieldOverride], id: &str| {
        let question = Some("out/bin/tool");
        bom.current_answer_id(answers, id, AnswerField::Contents, question)
    };
    let ids = [answers[0].answer_id, answers[1].answer_id];
    assert_eq!(current(&bom, &answers, "nix:tool@1.0"), Some(ids[0]));
    assert_eq!(current(&bom, &answers, "nix:tool@2.0"), Some(ids[1]));
    assert_eq!(current(&bom, &answers, "nix:box@1.0"), None);

    let changed = OpenQuestion {
        package: "nix:tool@1.0".into(),
        ..merge(&input)
            .questions
            .into_iter()
            .find(|open| open.question.as_deref() == Some("out/bin/tool"))
            .expect("a question is open")
    };
    save_answer(&bom, &mut answers, &changed, &uploaded("cc"));
    let kept: Vec<_> = answers.iter().map(|answer| answer.answer_id).collect();
    assert_eq!(kept, [ids[1], Uuid::from_u128(3)]);

    answers.pop();
    let bom = merge_with(&input, &answers);
    let asked = bom.asked();
    let of_program = asked
        .iter()
        .filter(|(_, _, question)| *question == Some("out/bin/tool"))
        .map(|(package, _, _)| *package);
    assert_eq!(of_program.collect::<Vec<_>>(), ["nix:tool@1.0"]);
}

#[test]
fn the_answer_of_a_value_or_a_shared_file_is_known() {
    let with_file = |name| complete(name, "2.4.0").lock(LOCK_FILE, "sha", Err(NoReader));
    let input = input_of([with_file("gateway"), with_file("worker")]);
    let of_id = |id: u128, answer: PackageFieldOverride| PackageFieldOverride {
        answer_id: Uuid::from_u128(id),
        ..answer
    };
    let license = |text| {
        let field = AnswerField::License;
        answer("nix:gateway", field, None, Some(text), json!("ISC"))
    };
    let of_worker = ExtraAnsweredQuestion {
        answer_key: "nix:worker".into(),
        question: LOCK_FILE.into(),
        expected_text: Some("sha".into()),
    };
    let of_file = PackageFieldOverride {
        other_package_questions: vec![of_worker],
        ..contents_answer(LOCK_FILE, Some("sha"), uploaded("cc"))
    };
    let answers = [
        of_id(1, license("MIT")),
        of_id(2, license("another license")),
        of_id(3, of_file),
        of_id(4, value_answer("product", AnswerField::Name, json!("Box"))),
    ];
    let bom = merge_with(&input, &answers);
    let current = |package, field, question| {
        let id = bom.current_answer_id(&answers, package, field, question);
        id.map(|id| id.as_u128())
    };
    let gateway = "nix:gateway@2.4.0";
    let worker = "nix:worker@2.4.0";
    assert_eq!(current(gateway, AnswerField::License, None), Some(1));
    assert_eq!(current(worker, AnswerField::License, None), None);
    for package in [gateway, worker] {
        let of_file = current(package, AnswerField::Contents, Some(LOCK_FILE));
        assert_eq!(of_file, Some(3), "{package}");
    }
    assert_eq!(current("product", AnswerField::Name, None), Some(4));
    assert_eq!(current("nix:unknown", AnswerField::Name, None), None);
}

#[test]
fn an_outdated_upload_is_suggested_without_its_content() {
    let answers = [contents_answer(LOCK_FILE, Some("old"), uploaded("busybox"))];
    let bom = merge_with(&unknown_lock_file("2.4.0", "new"), &answers);
    assert_eq!(suggested(&bom), ["uploaded_sbom"]);
    assert_eq!(bom.questions[0].suggestions[0].found_in, "earlier answer");
}

#[test]
fn an_upload_for_a_skipped_program_ends_when_the_program_changes() {
    let build = |sha512: &str| {
        let file = PackageFile {
            sha512: Some(sha512.into()),
            ..program("bin/gateway")
        };
        input_with(
            complete("gateway", "2.4.0")
                .files([file])
                .change(|facts| facts.skipped_files = vec!["out/bin/gateway".into()]),
        )
    };
    let place = "out/bin/gateway";
    let for_first = [contents_answer(place, Some("first"), uploaded("ring"))];
    assert_eq!(merge_with(&build("first"), &for_first).questions, []);
    let changed = merge_with(&build("second"), &for_first);
    assert_eq!(
        changed.asked(),
        [("nix:gateway@2.4.0", &ProgramWithoutPackageList, Some(place))]
    );

    let without_text = [contents_answer(place, Some(""), uploaded("ring"))];
    assert_eq!(
        merge_with(&build("first"), &without_text).questions.len(),
        1
    );
}

#[test]
fn an_upload_for_a_file_without_checksum_ends_with_the_store_path_of_the_file() {
    let source = store_path("gateway-2.4.0-source");
    let skipped = input_with(
        complete("gateway", "2.4.0")
            .change(|facts| facts.skipped_files = vec!["src/vendor.tar.gz".into()]),
    );
    let without_sha256 = unknown_lock_file("2.4.0", "");
    for (input, place) in [
        (skipped, "src/vendor.tar.gz"),
        (without_sha256, "src/custom.lock"),
    ] {
        for (expected_text, count) in [(source.as_str(), 0), ("", 1), ("2.4.0", 1)] {
            let answers = [contents_answer(
                place,
                Some(expected_text),
                uploaded("ring"),
            )];
            assert_eq!(
                merge_with(&input, &answers).questions.len(),
                count,
                "{place} {expected_text}"
            );
        }
    }
}

#[test]
fn each_kind_of_contents_answer_is_compared_with_its_own_text() {
    let read = LockFileReadResult {
        unread_lines: vec![5],
        ..listed([entry("ring", "0.17.8")])
    };
    let input = input_with(
        complete("gateway", "2.4.0")
            .lock(LOCK_FILE, "sha of the file", Ok(read))
            .unread_text("broken line"),
    );
    let texts = ["2.4.0", "sha of the file", "broken line"];
    for (value, own_text) in [
        (json!("no_other_packages"), "2.4.0"),
        (json!({"packages": [entry("cc", "1.1.0")]}), "2.4.0"),
        (uploaded("cc"), "sha of the file"),
        (json!("unread_lines_are_no_packages"), "broken line"),
    ] {
        for text in texts {
            let answers = [contents_answer(LOCK_FILE, Some(text), value.clone())];
            let bom = merge_with(&input, &answers);
            assert_eq!(bom.closure_known, text == own_text, "{value} {text}");
        }
        let answers = [contents_answer(LOCK_FILE, None, value.clone())];
        assert!(!merge_with(&input, &answers).closure_known, "{value}");
    }
}

#[test]
fn no_other_packages_for_a_damaged_list_in_a_program_ends_with_the_version() {
    let list = "out/bin/gateway!/.dep-v0";
    let build = |version: &str| {
        let gateway = complete("gateway", version).files([compiled("bin/gateway", "rustc 1.99.1")]);
        input_with(gateway.lock(
            list,
            version,
            Err(UnreadLockFileReason::Failed("broken".into())),
        ))
    };
    let old = build("1.0");
    let value = json!("no_other_packages");
    let text = merge(&old)
        .answer_expected_text("nix:gateway@1.0", AnswerField::Contents, Some(list), &value)
        .expect("the answer fits the question");
    let answer = contents_answer(list, text.as_deref(), value);

    let is_asked = |version: &str| {
        let bom = merge_with(&build(version), std::slice::from_ref(&answer));
        let mut questions = bom.questions.iter();
        questions.any(|open| open.question.as_deref() == Some(list))
    };
    assert!(!is_asked("1.0"));
    assert!(is_asked("2.0"));
}

#[test]
fn it_contains_no_other_packages_ends_with_the_version() {
    let build = |version: &str| {
        input_with(complete("gateway", version).files([compiled("bin/gateway", "rustc 1.99.1")]))
    };
    let answers = [contents_answer(
        "out/bin/gateway",
        Some("2.4.0"),
        json!("no_other_packages"),
    )];
    assert_eq!(merge_with(&build("2.4.0"), &answers).questions, []);

    let next = merge_with(&build("2.5.0"), &answers);
    assert_eq!(
        next.asked(),
        [(
            "nix:gateway@2.5.0",
            &ProgramWithoutPackageList,
            Some("out/bin/gateway")
        )]
    );
    assert_eq!(suggested(&next), ["no_other_packages"]);
}

#[test]
fn answers_for_a_package_without_version_end_with_its_store_path() {
    let input = input_with(complete("tool", "").files([compiled("bin/tool", "rustc 1.99.1")]));
    let path = input.derivations[0].store_path.clone();
    for (expected_text, count) in [(path.as_str(), 0), ("", 1)] {
        let answered = PackageFieldOverride {
            answer_key: "nix:tool".into(),
            ..contents_answer(
                "out/bin/tool",
                Some(expected_text),
                json!("no_other_packages"),
            )
        };
        assert_eq!(merge_with(&input, &[answered]).questions.len(), count);
    }
}

#[test]
fn an_answer_counts_for_every_build_that_is_one_entry() {
    let build = |version: &str, number: u8| {
        complete("tool", version)
            .files([compiled("bin/tool", "rustc 1.99.1")])
            .change(|facts| {
                facts.store_path = store_path(&format!("tool-build-{number}"));
                facts.drv_path = Some(format!("{}.drv", facts.store_path));
            })
    };
    let program = Some("out/bin/tool");
    let typed = json!([entry("cc", "1.1.0")]);
    for (version, field, question, value) in [
        (
            "",
            AnswerField::Contents,
            program,
            json!("no_other_packages"),
        ),
        (
            "",
            AnswerField::Contents,
            program,
            json!({"packages": typed.clone()}),
        ),
        ("", AnswerField::Contents, program, uploaded("cc")),
        (
            "",
            AnswerField::AddedPackages,
            Some("inside"),
            typed.clone(),
        ),
        ("", AnswerField::Version, None, json!("3.0")),
        ("2.4.0", AnswerField::Version, None, json!("3.0")),
        ("", AnswerField::Purl, None, json!("pkg:generic/tool@3.0")),
    ] {
        let both = input_of([build(version, 1), build(version, 2)]);
        let bom = merge(&both);
        assert_eq!(bom.asked().len(), 1);
        let entry = &bom.packages[1];
        assert_eq!(entry.answer_key, "nix:tool");
        assert_eq!(entry.store_paths.len(), 2);
        let expected_text = bom
            .answer_expected_text(&entry.id, field, question, &value)
            .expect("the entry takes this answer");
        let answers = [answer(
            "nix:tool",
            field,
            question,
            expected_text.as_deref(),
            value.clone(),
        )];
        let after = merge_with(&both, &answers);
        let left = after.questions.iter().filter(|open| open.field == field);
        assert_eq!(left.count(), 0, "{field:?} {value}");
        let tools = after
            .packages
            .iter()
            .filter(|package| package.answer_key == "nix:tool");
        assert_eq!(tools.count(), 1, "{field:?} {value}");
        let current = after.current_answer_id(&answers, &entry.id, field, question);
        assert_eq!(current, Some(Uuid::nil()), "{field:?} {value}");

        let one_is_new = input_of([build(version, 2), build(version, 3)]);
        let asked_again = merge_with(&one_is_new, &answers);
        let is_tied_to_paths =
            field != AnswerField::Contents || value.get("uploaded_sbom").is_none();
        assert_eq!(
            asked_again.questions.iter().any(|open| open.field == field),
            is_tied_to_paths,
            "{field:?} {value}"
        );
    }
}

#[test]
fn it_lists_no_packages_does_not_answer_a_program() {
    let input =
        input_with(complete("gateway", "2.4.0").files([compiled("bin/gateway", "rustc 1.99.1")]));
    let answers = [contents_answer(
        "out/bin/gateway",
        None,
        json!("lists_no_packages"),
    )];
    assert!(!merge_with(&input, &answers).closure_known);
}

#[test]
fn it_lists_no_packages_is_only_for_a_file_without_read_packages() {
    let with_unread_line = LockFileReadResult {
        unread_lines: vec![5],
        ..listed([])
    };
    let with_missing_package = listed([entry_with_dependencies("rustls", &["ring"])]);
    let value = json!("lists_no_packages");
    let answers = [contents_answer(LOCK_FILE, None, value.clone())];
    for (read, is_accepted) in [
        (Err(NoReader), true),
        (Err(TooLarge), true),
        (Err(Failed("line 3: no name".into())), true),
        (Ok(with_unread_line), false),
        (Ok(with_missing_package), false),
    ] {
        let package = complete("gateway", "2.4.0").lock(LOCK_FILE, "a", read.clone());
        let input = input_with(package);
        let text = merge(&input).answer_expected_text(
            "nix:gateway@2.4.0",
            AnswerField::Contents,
            Some(LOCK_FILE),
            &value,
        );
        let expected = if is_accepted {
            Ok(None)
        } else {
            Err(AnswerKindMismatch)
        };
        assert_eq!(text, expected, "{read:?}");
        let bom = merge_with(&input, &answers);
        assert_eq!(bom.closure_known, is_accepted, "{read:?}");
    }
}

#[test]
fn a_malformed_or_partly_read_upload_leaves_the_question_open() {
    for value in [
        json!({"uploaded_sbom": {"componentz": 1}}),
        json!({"uploaded_sbom": {}}),
        json!({"uploaded_sbom": {"packages": []}}),
        json!({"uploaded_sbom": {"packages": [entry("ring", "1")], "unread_lines": [4]}}),
        json!({"uploaded_sbom": {"packages": [{"version": "1"}]}}),
        json!({"uploaded_sbom": {"packages": [{"name": " "}]}}),
        json!({"packages": []}),
        json!({"packages": [{"title": "ring"}]}),
        json!({"packages": [{"name": ""}]}),
        json!({"package": ""}),
        json!("no such answer"),
        json!(null),
    ] {
        for text in ["2.4.0", "sha"] {
            let answers = [contents_answer(LOCK_FILE, Some(text), value.clone())];
            let bom = merge_with(&unknown_lock_file("2.4.0", "sha"), &answers);
            assert!(!bom.closure_known, "{value}");
            assert_eq!(bom.questions.len(), 1, "{value}");
        }
    }
}

#[test]
fn a_corrected_license_is_asked_again_when_the_license_file_changed() {
    let build = |detected: &str| {
        input_with(
            complete("ffmpeg", "8.0")
                .nixpkgs_license("GPL-3.0-only")
                .license_file("src/LICENSE", detected, 0.97),
        )
    };
    let corrected = answer(
        "nix:ffmpeg",
        AnswerField::License,
        None,
        Some("sha of LGPL-2.1-only"),
        json!("LGPL-2.1-only"),
    );
    let answers = [corrected];
    let same = merge_with(&build("LGPL-2.1-only"), &answers);
    assert_eq!(
        same.license_text("nix:ffmpeg@8.0").as_deref(),
        Some("LGPL-2.1-only")
    );

    let changed = merge_with(&build("MPL-2.0"), &answers);
    assert_eq!(changed.asked(), [("nix:ffmpeg@8.0", &MissingLicense, None)]);
    assert_eq!(changed.packages[0].license, None);
    assert_eq!(
        changed.questions[0].suggestions[..2],
        [
            LicenseOrCreatorSuggestion {
                value: "LGPL-2.1-only".into(),
                found_in: "earlier answer".into(),
                confidence: None
            },
            LicenseOrCreatorSuggestion {
                value: "GPL-3.0-only".into(),
                found_in: "nixpkgs".into(),
                confidence: None
            },
        ]
    );

    let same_value = PackageFieldOverride {
        value: json!("GPL-3.0-only"),
        ..answers[0].clone()
    };
    assert_eq!(merge_with(&build("MPL-2.0"), &[same_value]).questions, []);
}

#[test]
fn an_answer_saved_with_deprecated_license_identifiers_still_applies() {
    let named = |licenses: &[&str]| {
        let gateway = complete("gateway", "1.0");
        input_with(licenses.iter().fold(gateway, |gateway, text| {
            gateway.change(|facts| {
                facts.source_root_manifests.push(ManifestFile {
                    path: format!("src/{}/package.json", facts.source_root_manifests.len()),
                    sha256: "a".into(),
                    package: PackageLicenseAuthorRepository {
                        name: Some("gateway".into()),
                        license: Some((*text).into()),
                        ..Default::default()
                    },
                });
            })
        }))
    };
    let nixpkgs = |text: &str| {
        let json = json!({ "spdxId": text });
        input_with(
            complete("gateway", "1.0")
                .change(|facts| facts.nix_license = LicenseExpression::from_nix_meta(&json)),
        )
    };
    for (input, stored) in [
        (nixpkgs("GPL-2.0"), "GPL-2.0"),
        (nixpkgs("GPL-2.0-only"), "GPL-2.0"),
        (nixpkgs("GPL-2.0"), "GPL-2.0-only"),
        (
            nixpkgs("GPL-2.0-with-classpath-exception"),
            "GPL-2.0-with-classpath-exception",
        ),
        (named(&["LGPL-2.1", "MIT"]), "LGPL-2.1\nMIT"),
    ] {
        let answer = |text: &str| {
            let value = json!("GPL-2.0 OR BSD-2-Clause");
            answer("nix:gateway", AnswerField::License, None, Some(text), value)
        };
        let bom = merge_with(&input, &[answer(stored)]);
        let license = bom.license_text("nix:gateway@1.0");
        assert_eq!(license.as_deref(), Some("BSD-2-Clause OR GPL-2.0-only"));
        assert_eq!(bom.questions, []);

        let other = merge_with(&input, &[answer("GPL-3.0")]);
        assert_ne!(other.license_text("nix:gateway@1.0"), license, "{stored}");
    }
}

#[test]
fn a_corrected_version_is_asked_again_for_another_build() {
    let input = input_with(complete("gateway", "2.4.0"));
    let path = input.derivations[0].store_path.clone();
    let corrected = |value: Value, expected_text: &str| {
        [answer(
            "nix:gateway",
            AnswerField::Version,
            None,
            Some(expected_text),
            value,
        )]
    };
    let same = merge_with(&input, &corrected(json!("2.4.0-p1"), &path));
    assert_eq!(same.version_text("nix:gateway@2.4.0"), Some("2.4.0-p1"));

    let other = merge_with(&input, &corrected(json!("2.4.0-p1"), "/nix/store/other"));
    assert_eq!(
        other.asked(),
        [("nix:gateway@2.4.0", &MissingVersion, None)]
    );
    assert_eq!(suggested(&other), ["2.4.0-p1", "2.4.0"]);
    assert_eq!(other.version_text("nix:gateway@2.4.0"), None);

    for value in [json!("2.4.0"), json!(null)] {
        let unchanged = merge_with(&input, &corrected(value, "/nix/store/other"));
        assert_eq!(unchanged.questions, []);
        assert_eq!(unchanged.version_text("nix:gateway@2.4.0"), Some("2.4.0"));
    }
}

#[test]
fn a_corrected_version_of_a_list_entry_ends_with_the_listed_version() {
    let build = |version: &str| {
        input_with(complete("gateway", "2.4.0").lock(
            LOCK_FILE,
            "a",
            Ok(listed([entry("ring", version)])),
        ))
    };
    let answers = [answer(
        "cargo:ring",
        AnswerField::Version,
        None,
        Some("nix:gateway src/custom.lock 0.17"),
        json!("0.17.8"),
    )];
    let same = merge_with(&build("0.17"), &answers);
    assert_eq!(same.version_text("cargo:ring@0.17"), Some("0.17.8"));
    let next = merge_with(&build("0.18"), &answers);
    assert_eq!(next.asked(), [("cargo:ring@0.18", &MissingVersion, None)]);
    assert_eq!(suggested(&next), ["0.17.8", "0.18"]);
}

#[test]
fn a_corrected_version_counts_for_every_lock_file_with_the_listed_version() {
    let lock = |name, path, sha256, version| {
        complete(name, "2.4.0").lock(path, sha256, Ok(listed([entry("ring", version)])))
    };
    let input = input_of([
        lock("gateway", LOCK_FILE, "a", "0.17"),
        lock("worker", "src/worker.lock", "b", "0.17"),
        lock("helper", "src/helper.lock", "c", "0.16"),
    ]);
    for place in ["nix:gateway src/custom.lock", "nix:worker src/worker.lock"] {
        let answers = [answer(
            "cargo:ring",
            AnswerField::Version,
            None,
            Some(&format!("{place} 0.17")),
            json!("0.17.8"),
        )];
        let bom = merge_with(&input, &answers);
        assert_eq!(bom.version_text("cargo:ring@0.17"), Some("0.17.8"));
        for id in ["nix:gateway@2.4.0", "nix:worker@2.4.0"] {
            assert_eq!(bom.package(id).depends_on, ["cargo:ring@0.17"], "{place}");
        }
        assert_eq!(bom.asked(), [("cargo:ring@0.16", &MissingVersion, None)]);
    }
}

#[test]
fn an_answer_for_a_crate_without_version_counts_for_every_lock_file() {
    let lock = |name, path, sha256| {
        let read = LockFileReadResult {
            has_no_versions: true,
            ..listed([entry("ring", "")])
        };
        complete(name, "2.4.0").lock(path, sha256, Ok(read))
    };
    let input = input_of([
        lock("gateway", LOCK_FILE, "a"),
        lock("worker", "src/worker.lock", "b"),
    ]);
    let inside = answer(
        "cargo:ring",
        AnswerField::AddedPackages,
        Some("inside"),
        Some("nix:gateway src/custom.lock"),
        json!([entry("cc", "1.1.0")]),
    );
    let bom = merge_with(&input, &[inside]);
    assert_eq!(bom.questions, []);
    assert_eq!(bom.package("cargo:ring").depends_on, ["cargo:cc@1.1.0"]);
}

#[test]
fn a_corrected_address_of_an_older_version_is_asked_again_when_it_differs() {
    let build = |version: &str, source: &str| {
        input_with(
            complete("openssl", version)
                .source_url(source)
                .change(|facts| {
                    facts.cpe = Some(format!("cpe:2.3:a:old:openssl:{version}:*:*:*:*:*:*:*"));
                    facts.purls = vec![format!("pkg:generic/old@{version}")];
                }),
        )
    };
    let correct = |field, value: &str, expected_text| {
        answer("nix:openssl", field, None, expected_text, json!(value))
    };
    let answers = [
        correct(
            AnswerField::Purl,
            "pkg:generic/openssl@3.5.9",
            Some("3.5.9"),
        ),
        correct(
            AnswerField::Cpe,
            "cpe:2.3:a:openssl:openssl:3.5.9:*:*:*:*:*:*:*",
            Some("3.5.9"),
        ),
        correct(
            AnswerField::SourceUrl,
            "https://openssl.example/openssl-3.5.9.tar.gz",
            Some("3.5.9"),
        ),
    ];
    let old_source = "https://files.example/openssl.tar.gz";
    let same = merge_with(&build("3.5.9", old_source), &answers);
    assert_eq!(same.questions, []);
    assert_eq!(
        same.packages[0].purl.as_deref(),
        Some("pkg:generic/openssl@3.5.9")
    );

    let next = merge_with(&build("3.6.0", old_source), &answers);
    let asked: Vec<_> = next.questions.iter().map(|open| open.field).collect();
    assert_eq!(
        asked,
        [AnswerField::Purl, AnswerField::Cpe, AnswerField::SourceUrl]
    );
    assert_eq!(suggested(&next)[0], "pkg:generic/openssl@3.5.9");
    assert_eq!(
        next.packages[0].purl.as_deref(),
        Some("pkg:generic/old@3.6.0")
    );
    assert!(next.closure_known);

    let same_address = "https://openssl.example/openssl-3.6.0.tar.gz";
    let moved_along = merge_with(&build("3.6.0", same_address), &answers[2..]);
    assert_eq!(moved_along.questions, []);

    let cpe_of = |version: &str| format!("cpe:2.3:a:old:openssl:{version}:*:*:*:*:*:*:*");
    let with_build_number = [correct(
        AnswerField::Cpe,
        &cpe_of("21.0.13.1\\+2"),
        Some("21.0.13.1+2"),
    )];
    let moved_along = merge_with(&build("21.0.14+7", old_source), &with_build_number);
    assert_eq!(moved_along.questions, []);
    assert_eq!(moved_along.packages[0].cpe, Some(cpe_of("21.0.14\\+7")));

    let without_version = [
        correct(AnswerField::Purl, "pkg:generic/openssl", None),
        correct(
            AnswerField::Cpe,
            "cpe:2.3:a:openssl:openssl:*:*:*:*:*:*:*:*",
            None,
        ),
        correct(AnswerField::SourceUrl, "https://openssl.example", None),
    ];
    let bom = merge_with(&build("3.6.0", old_source), &without_version);
    assert_eq!(bom.questions, []);
    assert_eq!(bom.packages[0].purl.as_deref(), Some("pkg:generic/openssl"));
}

#[test]
fn a_library_answer_needs_the_library_list() {
    let input = input_with(
        complete("gateway", "2.4.0")
            .files([program("bin/gateway")])
            .change(|facts| facts.linked_libraries = vec!["zlib".into()]),
    );
    let place = "static-libraries";
    for (expected_text, value, count) in [
        (Some("zlib"), json!({"libraries": []}), 0),
        (Some("2.4.0"), json!({"libraries": []}), 1),
        (None, json!({"libraries": []}), 1),
        (Some("2.4.0"), json!("no_other_packages"), 1),
        (Some("zlib"), json!("no_other_packages"), 1),
        (Some("zlib"), json!({"libraries": [""]}), 1),
    ] {
        let bom = merge_with(&input, &[contents_answer(place, expected_text, value)]);
        assert_eq!(bom.questions.len(), count, "{expected_text:?}");
        for open in &bom.questions {
            assert!(matches!(open.kind, StaticLibrariesLinked { .. }));
        }
    }
}

#[test]
fn an_answer_only_names_libraries_of_the_current_list() {
    let glibc = "/nix/store/3n58xw4373jp0ljirf06d8077j15pc4j-glibc-2.42";
    let input = input_with(
        complete("gateway", "2.4.0")
            .files([program("bin/gateway")])
            .change(|facts| facts.linked_libraries = vec!["zlib".into(), glibc.into()]),
    );
    let bom = merge(&input);
    let text = |libraries: Value| {
        let value = json!({ "libraries": libraries });
        let id = "nix:gateway@2.4.0";
        bom.answer_expected_text(id, AnswerField::Contents, Some("static-libraries"), &value)
    };
    for libraries in [
        json!([]),
        json!(["zlib"]),
        json!(["glibc-2.42", "zlib"]),
        json!([glibc]),
    ] {
        let stored = "glibc\tglibc-2.42\nzlib\tzlib";
        assert_eq!(text(libraries), Ok(Some(stored.into())));
    }
    for gone in ["openssl", "glibc-2.41", "glibc-2.42\nzlib"] {
        let refused = Err(LibraryNotLinked(gone.into()));
        assert_eq!(text(json!(["zlib", gone])), refused);
    }
}

#[test]
fn an_answer_stored_with_the_text_of_its_question_closes_it() {
    let partly_read = LockFileReadResult {
        unread_lines: vec![5],
        ..listed([entry("ring", "")])
    };
    let image = PackageFile {
        sha512: Some("sha of the image".into()),
        ..archive("gateway.iso")
    };
    let box_image = facts("box", "1.0")
        .files([image])
        .lock("src/other.lock", "sha", Err(NoReader))
        .lock("src/no-checksum.lock", "", Err(NoReader));
    let gateway = facts("gateway", "2.4.0")
        .files([compiled("bin/gateway", "rustc 1.99.1")])
        .change(|facts| {
            facts.linked_libraries = vec!["zlib".into()];
            facts.skipped_files = vec!["src/yarn.lock".into(), "src/vendor.zip".into()];
            facts.unreadable = true;
        })
        .lock(LOCK_FILE, "sha", Ok(partly_read))
        .unread_text("broken line");
    let input = input_of([gateway, box_image]);
    let bom = merge(&input);
    assert!(bom.questions.len() > 10, "{:?}", bom.asked());

    for open in &bom.questions {
        let values = match (&open.kind, open.field) {
            (MissingLicense, _) => vec![json!("MIT")],
            (MissingCreator, _) => vec![json!("info@acme.example")],
            (MissingVersion, _) => vec![json!("1.0"), json!(null)],
            (StaticLibrariesLinked { .. }, _) => vec![json!({"libraries": []})],
            (OpenQuestionKind::FailedLockFile { .. }, _)
                if open.question.as_deref() == Some(LOCK_FILE) =>
            {
                vec![uploaded("cc"), json!("unread_lines_are_no_packages")]
            }
            _ => vec![
                uploaded("cc"),
                json!("no_other_packages"),
                json!({"packages": [entry("cc", "1")]}),
            ],
        };
        for value in values {
            let question = open.question.as_deref();
            let expected_text = bom
                .answer_expected_text(&open.package, open.field, question, &value)
                .expect("the package has this question");
            let saved = PackageFieldOverride {
                answer_id: Uuid::nil(),
                answer_key: bom.package(&open.package).answer_key.clone(),
                field: open.field,
                question: open.question.clone(),
                expected_text,
                value,
                other_package_questions: Vec::new(),
                reason: None,
                user: Some("anna".into()),
            };
            let place =
                |open: &OpenQuestion| (open.package.clone(), open.field, open.question.clone());
            let after = merge_with(&input, std::slice::from_ref(&saved));
            let left: Vec<_> = after.questions.iter().map(place).collect();
            assert!(!left.contains(&place(open)), "{saved:?}");
        }
    }
}

#[test]
fn an_answer_without_a_place_or_a_readable_value_has_no_text() {
    let bom = merge(&unknown_lock_file("2.4.0", "sha"));
    let text = |package: &str, question: &str, value: Value| {
        bom.answer_expected_text(package, AnswerField::Contents, Some(question), &value)
    };
    let id = "nix:gateway@2.4.0";
    assert_eq!(text(id, LOCK_FILE, uploaded("a")), Ok(Some("sha".into())));
    assert_eq!(text(id, LOCK_FILE, json!("lists_no_packages")), Ok(None));
    assert_eq!(
        text("nix:other@1", LOCK_FILE, uploaded("a")),
        Err(PackageNotInBillOfMaterials)
    );
    assert_eq!(
        text(id, "src/other.lock", uploaded("a")),
        Err(PackageHasNoQuestion)
    );
    for value in [
        json!({"uploaded_sbom": {"componentz": 1}}),
        json!({"packages": []}),
    ] {
        assert_eq!(text(id, LOCK_FILE, value), Err(AnswerValueUnreadable));
    }
    for value in [
        json!("unread_lines_are_no_packages"),
        json!({"libraries": ["zlib"]}),
        json!("use_lock_file"),
    ] {
        assert_eq!(text(id, LOCK_FILE, value), Err(AnswerKindMismatch));
    }
    let license = json!("MIT");
    assert_eq!(
        bom.answer_expected_text("product", AnswerField::License, None, &license),
        Ok(None)
    );
}

#[test]
fn an_answer_that_does_not_fit_its_question_is_refused() {
    let partly_read = LockFileReadResult {
        unread_lines: vec![5],
        ..listed([entry("ring", "0.17.8")])
    };
    let gateway = complete("gateway", "2.4.0")
        .files([
            compiled("bin/gateway", "rustc 1.99.1"),
            program("bin/helper"),
        ])
        .change(|facts| {
            facts.linked_libraries = vec!["zlib".into()];
            facts.source_executables = ["helper".into()].into();
        })
        .lock(LOCK_FILE, "a", Ok(partly_read))
        .unread_text("broken line");
    let worker = complete("worker", "2.4.0")
        .files([compiled("bin/worker", "rustc 1.99.1")])
        .change(|facts| facts.skipped_files = vec!["src/yarn.lock".into()]);
    let mut input = input_of([gateway, worker]);
    input.unavailable_paths = [store_path("worker-2.4.0-source")].into();
    let bom = merge(&input);

    let lists_no_packages = json!("lists_no_packages");
    let unread_lines = json!("unread_lines_are_no_packages");
    let use_lock_file = json!("use_lock_file");
    let libraries = json!({"libraries": []});
    for (package, question, refused) in [
        (
            "gateway",
            LOCK_FILE,
            vec![&lists_no_packages, &libraries, &use_lock_file],
        ),
        (
            "gateway",
            "out/bin/helper",
            vec![&lists_no_packages, &unread_lines, &libraries],
        ),
        (
            "gateway",
            "static-libraries",
            vec![&lists_no_packages, &unread_lines, &use_lock_file],
        ),
        (
            "worker",
            "out/bin/worker",
            vec![
                &lists_no_packages,
                &unread_lines,
                &use_lock_file,
                &libraries,
            ],
        ),
        (
            "worker",
            "src/yarn.lock",
            vec![&unread_lines, &use_lock_file, &libraries],
        ),
        (
            "worker",
            "src",
            vec![
                &lists_no_packages,
                &unread_lines,
                &use_lock_file,
                &libraries,
            ],
        ),
    ] {
        for value in [
            &lists_no_packages,
            &unread_lines,
            &use_lock_file,
            &libraries,
        ] {
            let id = format!("nix:{package}@2.4.0");
            let text = bom.answer_expected_text(&id, AnswerField::Contents, Some(question), value);
            let is_refused = refused.contains(&value);
            assert_eq!(
                text == Err(AnswerKindMismatch),
                is_refused,
                "{question} {value} {text:?}"
            );
            let answered = PackageFieldOverride {
                answer_key: format!("nix:{package}"),
                ..contents_answer(question, text.unwrap_or_default().as_deref(), value.clone())
            };
            let after = merge_with(&input, &[answered]);
            let is_open = after
                .questions
                .iter()
                .any(|open| open.question.as_deref() == Some(question));
            assert_eq!(is_open, is_refused, "{question} {value}");
        }
    }
}
