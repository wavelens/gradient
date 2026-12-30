/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::answer_expiry::save_answer;
use super::*;
use crate::OpenQuestionKind::{
    ChecksumUnavailable, FailedLockFile, LockFileTooLarge, ProgramWithoutPackageList,
    SourceUnavailable, StaticLibrariesLinked, UnknownLockFile,
};
use crate::UnreadLockFileReason::{Failed, NoReader, TooLarge};

const GATEWAY: &str = "nix:gateway@2.4.0";

fn gateway() -> FactsBuilder {
    complete("gateway", "2.4.0")
}

fn with_static_libraries(package: FactsBuilder, libraries: &[&str]) -> FactsBuilder {
    package
        .files([program("bin/gateway")])
        .change(|facts| facts.linked_libraries = libraries.iter().map(|l| (*l).into()).collect())
}

fn five_unknown_contents(version: &str) -> MergeSbomInput {
    let helpers = complete("helpers", "1.0");
    let named = [("packages.helpers".into(), vec![helpers.path()])].into();
    let gateway = with_static_libraries(complete("gateway", version), &["zlib"])
        .files([program("bin/a"), program("bin/b")])
        .change(|facts| facts.source_executables = ["a".into(), "vendor/b".into()].into())
        .lock("src/custom.lock", "sha of custom", Err(NoReader))
        .lock("src/other.lock", "sha of other", Err(NoReader));
    MergeSbomInput {
        named_package_outputs: named,
        ..input_of([gateway, helpers])
    }
}

#[test]
fn an_unknown_lock_file_raises_one_question_per_file_hash() {
    let bom = merge(&input_of([
        complete("gateway", "2.4.0")
            .lock("src/custom.lock", "a", Err(NoReader))
            .lock("srcs.1/custom.lock", "b", Err(NoReader)),
        complete("worker", "2.4.0").lock("src/custom.lock", "a", Err(NoReader)),
    ]));
    assert_eq!(bom.questions.len(), 2);
    assert!(
        bom.questions
            .iter()
            .all(|open| open.kind == UnknownLockFile && open.field == AnswerField::Contents)
    );
    assert!(!bom.closure_known);
}

#[test]
fn an_answer_for_a_file_counts_only_for_the_packages_that_its_question_listed() {
    let with_file = |name, version, path| complete(name, version).lock(path, "a", Err(NoReader));
    let listed = |worker_version| {
        [
            with_file("gateway", "2.4.0", "src/custom.lock"),
            with_file("worker", worker_version, "src/worker.lock"),
        ]
    };
    let bom = merge(&input_of(listed("1.1")));
    let mut answers = Vec::new();
    let typed = json!({"packages": [entry("ring", "0.17.8")]});
    save_answer(&bom, &mut answers, &bom.questions[0], &typed);
    let bom = merge_with(&input_of(listed("1.1")), &answers);
    assert_eq!(bom.questions, []);
    for id in [GATEWAY, "nix:worker@1.1"] {
        assert_eq!(bom.package(id).depends_on, ["cargo:ring@0.17.8"]);
    }

    let api = with_file("api", "3.0", "src/custom.lock");
    let later = input_of(listed("1.1").into_iter().chain([api]));
    let bom = merge_with(&later, &answers);
    let asked = [("nix:api@3.0", &UnknownLockFile, Some("src/custom.lock"))];
    assert_eq!(bom.asked(), asked);
    assert_eq!(bom.questions[0].suggestions, []);
    assert_eq!(bom.package("nix:api@3.0").depends_on, [""; 0]);
    assert_eq!(bom.package(GATEWAY).depends_on, ["cargo:ring@0.17.8"]);

    let bom = merge_with(&input_of(listed("1.2")), &answers);
    let asked = [("nix:worker@1.2", &UnknownLockFile, Some("src/worker.lock"))];
    assert_eq!(bom.asked(), asked, "typed packages count for one version");
}

#[test]
fn a_changed_answer_counts_again_for_every_package_of_the_group() {
    let with_file = |name| complete(name, "2.4.0").lock("src/custom.lock", "a", Err(NoReader));
    let input = input_of([with_file("gateway"), with_file("worker")]);
    let open = merge(&input).questions.remove(0);
    let mut answers = Vec::new();
    for name in ["ring", "zlib"] {
        let bom = merge_with(&input, &answers);
        let of_other_package = OpenQuestion {
            package: open.other_package_ids[0].clone(),
            ..open.clone()
        };
        let asked = if name == "ring" {
            &open
        } else {
            &of_other_package
        };
        let typed = json!({"packages": [entry(name, "1.0")]});
        save_answer(&bom, &mut answers, asked, &typed);
        assert_eq!(answers.len(), 1);
        let bom = merge_with(&input, &answers);
        for id in [GATEWAY, "nix:worker@2.4.0"] {
            assert_eq!(bom.package(id).depends_on, [format!("cargo:{name}@1.0")]);
        }
    }
}

#[test]
fn each_question_of_one_package_has_its_own_answer() {
    let input = five_unknown_contents("2.4.0");
    let bom = merge(&input);
    let places: Vec<_> = bom
        .questions
        .iter()
        .filter_map(|open| open.question.as_deref())
        .collect();
    let expected = [
        "src/custom.lock",
        "src/other.lock",
        "out/bin/a",
        "out/bin/b",
        "static-libraries",
    ];
    assert_eq!(places, expected);

    let answers = expected.map(|place| {
        let (expected_text, value) = match place {
            "static-libraries" => (Some("zlib"), json!({"libraries": []})),
            "src/custom.lock" | "src/other.lock" => (None, json!("lists_no_packages")),
            _ => (None, json!({"package": "packages.helpers"})),
        };
        contents_answer(place, expected_text, value)
    });
    for answered in &answers {
        let bom = merge_with(&input, std::slice::from_ref(answered));
        assert_eq!(bom.questions.len(), 4);
        assert!(
            bom.questions
                .iter()
                .all(|open| open.question != answered.question)
        );
    }

    let next = merge_with(&five_unknown_contents("2.5.0"), &answers);
    assert_eq!(next.questions, []);
    assert!(next.closure_known);
}

#[test]
fn a_program_that_was_already_in_the_source_raises_program_without_package_list() {
    let input = input_with(
        gateway()
            .files([program("bin/helper")])
            .change(|facts| facts.source_executables = ["tools/helper".into()].into()),
    );
    let bom = merge(&input);
    assert_eq!(
        bom.asked(),
        [(GATEWAY, &ProgramWithoutPackageList, Some("out/bin/helper"))]
    );
    assert!(!bom.closure_known);
}

#[test]
fn a_program_with_packaged_python_raises_program_without_package_list() {
    let packaged = |file: PackageFile| PackageFile {
        python_packaged: true,
        ..file
    };
    let packages_of = |ecosystem: &str| {
        Ok(listed([LockFilePackage {
            ecosystem: Some(ecosystem.into()),
            ..entry("requests", "2.32.0")
        }]))
    };
    let app = || gateway().files([packaged(program("bin/app"))]);
    let rust = || gateway().files([packaged(compiled("bin/app", "rustc 1.99.1"))]);
    let list_in_program = "out/bin/app!/.dep-v0";
    for (name, package, asked) in [
        ("a packaged program", app(), true),
        (
            "a packaged archive",
            gateway().files([PackageFile {
                archive: true,
                structured: true,
                ..packaged(program("bin/app"))
            }]),
            true,
        ),
        (
            "a packaged program with a lock file for python",
            app().lock("src/poetry.lock", "a", packages_of("pypi")),
            false,
        ),
        (
            "a packaged program with a lock file for rust",
            app().lock("src/Cargo.lock", "a", packages_of("cargo")),
            true,
        ),
        (
            "a packaged rust program with its rust packages",
            rust().lock(list_in_program, "a", packages_of("cargo")),
            true,
        ),
    ] {
        let bom = merge(&input_with(package));
        let expected = match asked {
            true => vec![(GATEWAY, &ProgramWithoutPackageList, Some("out/bin/app"))],
            false => Vec::new(),
        };
        let questions: Vec<_> = (bom.asked().into_iter())
            .filter(|(_, kind, _)| **kind == ProgramWithoutPackageList)
            .collect();
        assert_eq!(questions, expected, "{name}");
    }
}

#[test]
fn a_program_without_package_list_is_asked_by_its_compiler() {
    let cargo_lock = || Ok(listed([entry("ring", "0.17.8")]));
    let ring = || Ok(listed([entry("ring", "0.17.8")]));
    for (name, package, asked) in [
        (
            "a rust program",
            gateway().files([compiled("bin/gateway", "rustc 1.99.1")]),
            true,
        ),
        (
            "a go program",
            gateway().files([compiled("bin/gateway", "go 1.25.3")]),
            true,
        ),
        (
            "a c program",
            gateway().files([compiled("bin/gateway", "GCC 16.2.0")]),
            false,
        ),
        (
            "a rust program with a lock file",
            gateway()
                .files([compiled("bin/gateway", "rustc 1.99.1")])
                .lock("src/Cargo.lock", "a", cargo_lock()),
            false,
        ),
        (
            "a rust program with an own lock file",
            gateway()
                .files([compiled("bin/gateway", "rustc 1.99.1")])
                .lock("src/custom.lock", "a", cargo_lock()),
            false,
        ),
        (
            "a rust program next to a web page",
            gateway()
                .files([compiled("bin/gateway", "rustc 1.99.1")])
                .lock("src/package-lock.json", "a", cargo_lock()),
            true,
        ),
        (
            "a rust program with a list inside",
            gateway()
                .files([compiled("bin/gateway", "rustc 1.99.1")])
                .lock("out/bin/gateway!/.dep-v0", "a", ring()),
            false,
        ),
    ] {
        let bom = merge(&input_with(package));
        let expected = if asked {
            vec![(GATEWAY, &ProgramWithoutPackageList, Some("out/bin/gateway"))]
        } else {
            vec![]
        };
        assert_eq!(bom.asked(), expected, "{name}");
    }
}

#[test]
fn the_list_in_the_program_wins_over_the_lock_file() {
    let package = || {
        gateway()
            .files([compiled("bin/gateway", "rustc 1.99.1")])
            .lock(
                "src/Cargo.lock",
                "a",
                Ok(listed([
                    entry("ring", "0.17.8"),
                    entry("proptest", "1.12.0"),
                ])),
            )
            .lock(
                "out/bin/gateway!/.dep-v0",
                "b",
                Ok(listed([entry("ring", "0.17.8")])),
            )
    };
    let bom = merge(&input_with(package()));
    assert_eq!(
        bom.ids(),
        ["cargo:ring@0.17.8", "generic:rust-std@1.99.1", GATEWAY]
    );

    let with_second_program = package().files([compiled("bin/helper", "rustc 1.99.1")]);
    let bom = merge(&input_with(with_second_program));
    assert!(bom.ids().contains(&"cargo:proptest@1.12.0"));
}

#[test]
fn static_libraries_raise_one_question_per_package_until_answered() {
    let input = input_with(with_static_libraries(gateway(), &["zlib", "openssl"]));
    let bom = merge(&input);
    let libraries = StaticLibrariesLinked {
        unreadable_libraries: vec![],
        libraries: vec!["openssl".into(), "zlib".into()],
    };
    assert_eq!(
        bom.asked(),
        [(GATEWAY, &libraries, Some("static-libraries"))]
    );
    assert!(!bom.closure_known);

    let ticked = contents_answer(
        "static-libraries",
        Some("openssl\nzlib"),
        json!({"libraries": ["zlib"]}),
    );
    let bom = merge_with(&input, &[ticked]);
    assert!(bom.closure_known);
    assert_eq!(bom.package(GATEWAY).depends_on, ["nix:zlib"]);
}

#[test]
fn an_answered_question_can_be_shown_again_with_all_its_choices() {
    let zlib = json!({"packages": [{"name": "zlib", "version": "1.3.1"}]});
    let partly_read = LockFileReadResult {
        unread_lines: vec![5],
        ..listed([entry("ring", "0.17.8")])
    };
    let cases = [
        (
            with_static_libraries(gateway(), &["zlib", "openssl"]),
            contents_answer(
                "static-libraries",
                Some("openssl\nzlib"),
                json!({"libraries": ["zlib"]}),
            ),
        ),
        (
            gateway().files([compiled("bin/gateway", "rustc 1.99.1")]),
            contents_answer("out/bin/gateway", Some("2.4.0"), zlib),
        ),
        (
            gateway()
                .lock("src/custom.lock", "a", Ok(partly_read))
                .unread_text("broken line"),
            contents_answer(
                "src/custom.lock",
                Some("broken line"),
                json!("unread_lines_are_no_packages"),
            ),
        ),
        (
            gateway()
                .files([program("bin/gateway")])
                .lock(
                    "src/tools/custom.lock",
                    "a",
                    Ok(listed([entry("ring", "0.17.8")])),
                )
                .in_subfolder(),
            contents_answer(
                "use-lock-file:src/tools/custom.lock",
                Some("a"),
                json!("lists_no_packages"),
            ),
        ),
    ];
    for (package, answer) in cases {
        let input = input_with(package);
        let open = merge(&input);
        let asked = open
            .questions
            .iter()
            .find(|open| open.question == answer.question);
        let asked = asked.expect("the question is open before the answer");

        let bom = merge_with(&input, std::slice::from_ref(&answer));
        let mut open = bom.questions.iter();
        let same = open.find(|open| open.question == answer.question);
        assert_eq!(same, None);
        let shown = bom.question_for_answer(bom.package(GATEWAY), &answer);
        assert_eq!(shown.as_ref(), Some(asked));
        assert_eq!(answer.full_typed_value(), Some(answer.value));
    }
}

#[test]
fn the_value_of_a_saved_answer_shows_no_login_and_no_uploaded_file() {
    let typed = |value| contents_answer("out/bin/gateway", None, value);
    let source = "https://jane:secret@example.com/zlib.tar.gz";
    let packages = typed(json!({"packages": [{"name": "zlib", "source": source}]}));
    let shown = packages.full_typed_value().expect("typed packages");
    assert_eq!(shown["packages"][0]["name"], "zlib");
    assert!(!shown.to_string().contains("secret"), "{shown}");

    let uploaded = typed(json!({"uploaded_sbom": {"packages": [{"name": "zlib"}]}}));
    assert_eq!(uploaded.full_typed_value(), None);
}

#[test]
fn a_ticked_library_has_the_values_of_its_derivation() {
    let zlib = complete("zlib", "1.3.1")
        .files([plain_file("lib/libz.a")])
        .change(|facts| facts.shipped = false);
    let input = input_of([with_static_libraries(gateway(), &["zlib"]), zlib]);
    assert_eq!(merge(&input).ids(), [GATEWAY]);

    let ticked = contents_answer(
        "static-libraries",
        Some("zlib"),
        json!({"libraries": ["zlib"]}),
    );
    let bom = merge_with(&input, &[ticked]);
    assert_eq!(bom.questions, []);
    assert_eq!(bom.package(GATEWAY).depends_on, ["nix:zlib@1.3.1"]);
    assert_eq!(bom.license_text("nix:zlib@1.3.1").as_deref(), Some("MIT"));
    assert_eq!(bom.package("nix:zlib@1.3.1").files, []);
}

#[test]
fn a_static_program_adds_the_c_library_and_the_compiler_to_that_question() {
    let both = ["gcc", "musl"];
    let go_module = LockFilePackage {
        ecosystem: Some("golang".into()),
        ..entry("golang.org/x/net", "0.44.0")
    };
    let all = ["gcc", "musl", "zlib"];
    for (is_static, compiler, linked, expected) in [
        (true, None, &[][..], &both[..]),
        (true, None, &["zlib"], &all),
        (true, Some("rustc 1.99.1"), &[], &both),
        (false, None, &[], &[]),
        (false, None, &["zlib"], &["zlib"]),
        (false, Some("go 1.25.3"), &[], &[]),
    ] {
        let gateway_file = PackageFile {
            static_binary: is_static,
            compiler: compiler.map(Into::into),
            ..program("bin/gateway")
        };
        let bom = merge(&input_with(
            gateway()
                .files([gateway_file])
                .lock(
                    "src/custom.lock",
                    "a",
                    Ok(listed([entry("ring", "0.17.8"), go_module.clone()])),
                )
                .change(|facts| {
                    facts.static_packages = vec!["musl".into(), "gcc".into()];
                    facts.linked_libraries = linked.iter().map(|l| (*l).into()).collect();
                }),
        ));
        let libraries: Vec<_> = bom
            .questions
            .iter()
            .flat_map(|open| match &open.kind {
                StaticLibrariesLinked { libraries, .. } => libraries.clone(),
                other => panic!("unexpected question {other:?}"),
            })
            .collect();
        assert_eq!(libraries, expected, "{is_static} {compiler:?} {linked:?}");
    }
}

#[test]
fn the_libraries_answer_applies_to_a_new_build_with_the_same_libraries() {
    let answered = contents_answer(
        "static-libraries",
        Some("openssl\nzlib"),
        json!({"libraries": []}),
    );
    let next = |libraries: &[&str]| {
        merge_with(
            &input_with(with_static_libraries(
                complete("gateway", "2.5.0"),
                libraries,
            )),
            std::slice::from_ref(&answered),
        )
    };
    assert_eq!(next(&["zlib", "openssl"]).questions, []);

    let more = next(&["zlib", "openssl", "curl"]);
    assert_eq!(more.questions.len(), 1);
    assert_eq!(more.questions[0].suggestions[0].found_in, "earlier answer");
}

type NameAndVersion = (&'static str, &'static str);

fn program_with_libraries(version: &str, libraries: &[NameAndVersion]) -> MergeSbomInput {
    let built = |&(pname, version): &NameAndVersion| {
        complete(pname, version).change(|facts| facts.shipped = false)
    };
    let libraries: Vec<_> = libraries.iter().map(built).collect();
    let paths: Vec<String> = libraries.iter().map(FactsBuilder::path).collect();
    let gateway = complete("gateway", version)
        .files([program("bin/gateway")])
        .change(|facts| facts.linked_libraries = paths);
    input_of(std::iter::once(gateway).chain(libraries))
}

fn library_answer(input: &MergeSbomInput, ticked: &[&str]) -> PackageFieldOverride {
    let value = json!({ "libraries": ticked });
    let field = AnswerField::Contents;
    let text = merge(input)
        .answer_expected_text(GATEWAY, field, Some("static-libraries"), &value)
        .expect("the libraries are in the list");
    contents_answer("static-libraries", text.as_deref(), value)
}

#[test]
fn a_libraries_answer_applies_to_new_versions_of_the_same_libraries() {
    const GCC: &str = "x86_64-unknown-linux-musl-gcc";
    let old = [
        ("musl", "1.2.4"),
        (GCC, "15.2.0"),
        ("stage0-glibc", "minimal"),
    ];
    let new = [
        ("musl", "1.2.5"),
        (GCC, "16.2.0"),
        ("stage0-glibc", "unstable"),
    ];
    let old = program_with_libraries("2.4.0", &old);
    let next = program_with_libraries("2.5.0", &new);
    let answered = library_answer(&old, &["musl-1.2.4", "stage0-glibc-minimal"]);
    let bom = merge_with(&next, std::slice::from_ref(&answered));
    assert_eq!(bom.questions, []);
    let gateway = bom.package("nix:gateway@2.5.0");
    assert_eq!(
        gateway.depends_on,
        ["nix:musl@1.2.5", "nix:stage0-glibc@unstable"]
    );
    assert_eq!(
        gateway.current_texts.current_package_answer(&answered),
        Some(json!({"libraries": ["musl-1.2.5", "stage0-glibc-unstable"]}))
    );
    let first = merge_with(&old, std::slice::from_ref(&answered));
    assert_eq!(first.package(GATEWAY).depends_on.len(), 2);
}

#[test]
fn a_libraries_answer_is_asked_again_when_a_library_is_added_removed_or_unclear() {
    let versions = |library, versions: &[&'static str]| -> Vec<NameAndVersion> {
        versions.iter().map(|version| (library, *version)).collect()
    };
    let musl = |all: &[&'static str]| versions("musl", all);
    let two = || musl(&["1.1.0", "1.2.4"]);
    let next_two = || musl(&["1.1.1", "1.2.5"]);
    let with_zlib = |mut list: Vec<NameAndVersion>| {
        list.push(("zlib", "1.3"));
        list
    };
    for (old, new, ticked, is_asked) in [
        (with_zlib(musl(&["1.2.4"])), musl(&["1.2.5"]), &[][..], true),
        (musl(&["1.2.4"]), with_zlib(musl(&["1.2.5"])), &[], true),
        (
            musl(&["1.2.4"]),
            versions("mimalloc", &["1.2.4"]),
            &[],
            true,
        ),
        (musl(&["1.2.4"]), next_two(), &[], true),
        (two(), musl(&["1.2.5"]), &[], true),
        (two(), next_two(), &["musl-1.2.4"], true),
        (two(), next_two(), &[], false),
        (two(), next_two(), &["musl-1.1.0", "musl-1.2.4"], false),
        (
            with_zlib(two()),
            with_zlib(next_two()),
            &["zlib-1.3"],
            false,
        ),
        (with_zlib(two()), with_zlib(two()), &["musl-1.2.4"], false),
    ] {
        let answered = library_answer(&program_with_libraries("2.4.0", &old), ticked);
        let next = program_with_libraries("2.5.0", &new);
        let bom = merge_with(&next, std::slice::from_ref(&answered));
        let case = format!("{old:?} {new:?} {ticked:?}");
        assert_eq!(bom.questions.len(), usize::from(is_asked), "{case}");
        if is_asked {
            assert_eq!(bom.questions[0].suggestions[0].found_in, "earlier answer");
        } else {
            let contained = &bom.package("nix:gateway@2.5.0").depends_on;
            assert_eq!(contained.len(), ticked.len(), "{case}");
        }
    }
}

#[test]
fn a_libraries_answer_with_names_only_applies_to_the_same_versions() {
    let answered = contents_answer(
        "static-libraries",
        Some("musl-1.2.4"),
        json!({"libraries": ["musl-1.2.4"]}),
    );
    for (version, questions) in [("1.2.4", 0), ("1.2.5", 1)] {
        let input = program_with_libraries("2.4.0", &[("musl", version)]);
        let bom = merge_with(&input, std::slice::from_ref(&answered));
        assert_eq!(bom.questions.len(), questions, "{version}");
    }
}

#[test]
fn a_rust_and_a_go_program_contain_their_standard_library() {
    for (compiler, id, purl) in [
        (
            "rustc 1.99.1",
            "generic:rust-std@1.99.1",
            "pkg:generic/rust-std@1.99.1",
        ),
        (
            "go 1.25.3",
            "golang:stdlib@1.25.3",
            "pkg:golang/stdlib@1.25.3",
        ),
    ] {
        let programs = [
            compiled("bin/gateway", compiler),
            compiled("bin/other", compiler),
        ];
        let bom = merge(&input_with(gateway().files(programs)));
        assert_eq!(bom.package(GATEWAY).depends_on, [id]);
        assert!(bom.questions.iter().all(|open| open.package == GATEWAY));

        let library = bom.package(id);
        assert_eq!(library.purl.as_deref(), Some(purl));
        assert_eq!(
            library.license.as_ref().map(|license| &license.source),
            Some(&ValueSource::GradientKnowledge)
        );
        assert_eq!(
            library.version.as_ref().map(|version| &version.source),
            Some(&ValueSource::Derivation)
        );
    }
}

#[test]
fn unread_lines_raise_failed_lock_file_and_the_read_packages_stay() {
    let read = |unread_lines: &[u32]| LockFileReadResult {
        unread_lines: unread_lines.into(),
        ..listed([entry("ring", "0.17.8")])
    };
    let build = |version, unread_lines: &[u32], text: &str| {
        input_with(
            complete("gateway", version)
                .lock("src/custom.lock", version, Ok(read(unread_lines)))
                .unread_text(text),
        )
    };
    let bom = merge(&build("2.4.0", &[5, 12], "broken line\nend"));
    let [open] = &bom.questions[..] else {
        panic!("one question is expected: {:?}", bom.questions);
    };
    let FailedLockFile { error } = &open.kind else {
        panic!("unexpected question {:?}", open.kind);
    };
    assert!(error.contains("5, 12"), "{error}");
    assert_eq!(open.file.as_deref(), Some("src/custom.lock"));
    assert!(bom.ids().contains(&"cargo:ring@0.17.8"));
    assert!(!bom.closure_known);

    let answered = contents_answer(
        "src/custom.lock",
        Some("broken line\nend"),
        json!("unread_lines_are_no_packages"),
    );
    let answers = [answered];
    let same_lines = merge_with(&build("2.5.0", &[7, 19], "broken line\nend"), &answers);
    assert_eq!(same_lines.questions, []);
    assert!(same_lines.closure_known);
    let other_lines = merge_with(&build("2.5.0", &[5, 12], "ring | 0.18"), &answers);
    assert_eq!(other_lines.questions.len(), 1);
}

#[test]
fn a_skipped_lock_file_raises_failed_lock_file() {
    for (skipped, asked) in [
        ("src/Cargo.lock", true),
        ("src/acme.packages", true),
        ("src/LICENSE", false),
        ("src/app.tar!/app-1.0/COPYING.txt", false),
        ("src/vendor/package.json", false),
        ("src/UNLICENSE", false),
        ("src/license.rs", true),
        ("src/flake.lock", false),
    ] {
        let bom = merge(&input_with(
            gateway().change(|facts| facts.skipped_files = vec![skipped.into()]),
        ));
        assert_eq!(bom.closure_known, !asked, "{skipped}");
        assert_eq!(bom.questions.len(), usize::from(asked), "{skipped}");
        for open in &bom.questions {
            assert!(matches!(open.kind, FailedLockFile { .. }), "{skipped}");
            assert_eq!(open.question.as_deref(), Some(skipped));
        }
    }
}

#[test]
fn a_skipped_program_or_archive_raises_program_without_package_list() {
    let bom = merge(&input_with(
        gateway().files([program("bin/gateway")]).change(|facts| {
            facts.skipped_files = vec!["out/bin/gateway".into(), "src/vendor.tar.gz".into()];
        }),
    ));
    assert_eq!(
        bom.asked(),
        [
            (GATEWAY, &ProgramWithoutPackageList, Some("out/bin/gateway")),
            (
                GATEWAY,
                &ProgramWithoutPackageList,
                Some("src/vendor.tar.gz")
            ),
        ]
    );
}

#[test]
fn an_output_cut_off_at_the_limit_raises_program_without_package_list() {
    let bom = merge(&input_with(
        gateway().change(|facts| facts.read_stopped_at_size_limit = true),
    ));
    assert_eq!(
        bom.asked(),
        [(GATEWAY, &ProgramWithoutPackageList, Some("out"))]
    );
    assert!(!bom.closure_known);
}

#[test]
fn an_answer_about_other_packages_applies_to_a_new_build() {
    let image = |version: &str, sha512: &str| {
        let file = PackageFile {
            sha512: Some(sha512.into()),
            ..archive("gateway.iso")
        };
        let boxed = complete("box", "1.0");
        let mut input = input_of([complete("gateway", version).files([file]), boxed]);
        input.named_package_outputs = [(
            "nixosConfigurations.box".into(),
            vec![input.derivations[1].store_path.clone()],
        )]
        .into();
        input
    };
    let the_box = contents_answer(
        "out/gateway.iso",
        None,
        json!({"package": "nixosConfigurations.box"}),
    );
    let answers = [the_box];
    for (version, sha512) in [("2.4.0", "first"), ("2.5.0", "second")] {
        let bom = merge_with(&image(version, sha512), &answers);
        assert_eq!(bom.questions, []);
        assert_eq!(
            bom.package(&format!("nix:gateway@{version}")).depends_on,
            ["nix:box@1.0"]
        );
    }

    let uploaded = contents_answer(
        "out/gateway.iso",
        Some("first"),
        json!({"uploaded_sbom": listed([entry("busybox", "1.37")])}),
    );
    let answers = [uploaded];
    let first = merge_with(&image("2.4.0", "first"), &answers);
    assert_eq!(first.questions, []);
    assert_eq!(
        first
            .package("cargo:busybox@1.37")
            .license
            .as_ref()
            .map(|license| &license.source),
        Some(&ValueSource::UploadedSbom)
    );
    let second = merge_with(&image("2.5.0", "second"), &answers);
    assert_eq!(second.questions.len(), 1);
}

#[test]
fn typed_packages_apply_while_the_version_is_the_same() {
    let build = |version: &str| {
        input_with(complete("gateway", version).files([compiled("bin/gateway", "rustc 1.99.1")]))
    };
    let typed = contents_answer(
        "out/bin/gateway",
        Some("2.4.0"),
        json!({"packages": [{"name": "zlib", "version": "1.3.1", "license": "Zlib"}]}),
    );
    let answers = [typed];
    let bom = merge_with(&build("2.4.0"), &answers);
    assert!(bom.closure_known);
    assert_eq!(
        bom.package("generic:zlib@1.3.1")
            .license
            .as_ref()
            .map(|license| &license.source),
        Some(&anna())
    );
    assert_eq!(
        bom.asked(),
        [(
            "generic:zlib@1.3.1",
            &OpenQuestionKind::MissingCreator,
            None
        )]
    );
    assert!(!merge_with(&build("2.5.0"), &answers).closure_known);
}

#[test]
fn use_the_lock_file_applies_to_a_new_build() {
    let build = |version: &str| {
        complete("gateway", version)
            .files([
                program("bin/helper"),
                compiled("bin/gateway", "rustc 1.99.1"),
            ])
            .change(|facts| facts.source_executables = ["helper".into()].into())
            .lock("out/bin/gateway!/.dep-v0", version, Ok(listed([])))
    };
    let answers = [contents_answer(
        "out/bin/helper",
        None,
        json!("use_lock_file"),
    )];
    for version in ["2.4.0", "2.5.0"] {
        let without_lock_file = input_with(build(version));
        assert_eq!(merge_with(&without_lock_file, &answers).questions.len(), 1);

        let with_lock_file = input_with(build(version).lock(
            "src/Cargo.lock",
            "a",
            Ok(listed([entry("ring", "0.17.8")])),
        ));
        assert!(!merge(&with_lock_file).ids().contains(&"cargo:ring@0.17.8"));
        let bom = merge_with(&with_lock_file, &answers);
        assert_eq!(bom.questions, []);
        assert!(bom.ids().contains(&"cargo:ring@0.17.8"));
    }
}

#[test]
fn an_image_without_a_package_list_raises_program_without_package_list() {
    let openssl = complete("openssl", "3.5.9");
    let image = || gateway().files([archive("gateway.iso"), plain_file("nix-support/products")]);
    for (package, asked) in [
        (image(), true),
        (image().uses(&[&openssl]), false),
        (gateway().files([archive("lib/libgateway.a")]), false),
        (gateway().files([program("bin/gateway")]), false),
    ] {
        let bom = merge(&input_of([package, complete("openssl", "3.5.9")]));
        let expected = if asked {
            vec![(GATEWAY, &ProgramWithoutPackageList, Some("out/gateway.iso"))]
        } else {
            vec![]
        };
        assert_eq!(bom.asked(), expected);
    }
}

#[test]
fn a_flake_lock_raises_no_question() {
    let bom = merge(&input_with(gateway().lock(
        "src/flake.lock",
        "a",
        Err(NoReader),
    )));
    assert_eq!(bom.questions, []);
    assert!(bom.closure_known);
}

#[test]
fn a_lock_file_over_7_mib_raises_lock_file_too_large() {
    let bom = merge(&input_with(
        gateway()
            .change(|facts| facts.skipped_files = vec!["src/yarn.lock".into()])
            .lock("src/yarn.lock", "a", Err(TooLarge)),
    ));
    assert_eq!(
        bom.asked(),
        [(GATEWAY, &LockFileTooLarge, Some("src/yarn.lock"))]
    );
    assert!(!bom.closure_known);
}

#[test]
fn a_failed_reader_names_its_error() {
    let bom = merge(&input_with(gateway().lock(
        "src/custom.lock",
        "a",
        Err(Failed("line 3: no name".into())),
    )));
    let failed = FailedLockFile {
        error: "line 3: no name".into(),
    };
    assert_eq!(bom.asked(), [(GATEWAY, &failed, Some("src/custom.lock"))]);
}

#[test]
fn a_source_that_cannot_be_read_raises_source_unavailable() {
    let mut without_source = input_with(gateway());
    without_source.unavailable_paths = without_source.derivations[0]
        .source_attributes
        .values()
        .cloned()
        .collect();
    let without_drv = input_with(gateway().change(|facts| facts.unreadable = true));
    let source = store_path("gateway-2.4.0-source");
    let drv_path = format!("{}.drv", store_path("gateway-2.4.0"));

    for (input, question, path) in [
        (without_source, "src", source.as_str()),
        (without_drv, "sources", &drv_path),
    ] {
        let bom = merge(&input);
        assert_eq!(bom.asked(), [(GATEWAY, &SourceUnavailable, Some(question))]);
        assert!(!bom.closure_known);
        for (expected_text, value) in [
            ("2.4.0", json!("no_other_packages")),
            ("2.4.0", json!({"packages": [entry("ring", "0.17.8")]})),
            (
                path,
                json!({"uploaded_sbom": listed([entry("ring", "0.17.8")])}),
            ),
        ] {
            let answers = [contents_answer(question, Some(expected_text), value)];
            let bom = merge_with(&input, &answers);
            assert_eq!(bom.questions, []);
            assert!(bom.closure_known);
        }
    }
}

#[test]
fn a_shipped_output_no_cache_has_raises_checksum_unavailable() {
    let library = gateway().output("lib");
    let path = library.path();
    let mut input = input_of([gateway(), library]);
    input.unavailable_paths = [path].into();
    let ignored = contents_answer("lib", None, json!("no_other_packages"));
    for bom in [merge(&input), merge_with(&input, &[ignored])] {
        assert_eq!(bom.asked(), [(GATEWAY, &ChecksumUnavailable, Some("lib"))]);
        assert!(!bom.closure_known);
    }
}

#[test]
fn a_shipped_program_without_sha512_raises_checksum_unavailable() {
    for (file, asked) in [
        (program("bin/gateway"), true),
        (archive("share/fonts.zip"), true),
        (plain_file("share/readme"), false),
    ] {
        let without_checksum = PackageFile {
            sha512: None,
            ..file
        };
        let bom = merge(&input_with(
            gateway().files([without_checksum, program("bin/other")]),
        ));
        assert_eq!(bom.questions.len(), usize::from(asked));
        assert_eq!(bom.closure_known, !asked);
    }
}

#[test]
fn a_path_without_facts_leaves_the_closure_unknown() {
    let unknown = complete("openssl", "3.5.9");
    let referenced = input_with(gateway().uses(&[&unknown]));
    let mut unavailable = input_with(gateway());
    unavailable.unavailable_paths = [unknown.path()].into();
    for input in [referenced, unavailable] {
        assert!(!merge(&input).closure_known);
    }
}

fn merge_with_uploaded_packages(
    packages: &Value,
    answers: &[PackageFieldOverride],
) -> BillOfMaterials {
    let document = json!({
        "spdxVersion": "SPDX-2.3",
        "packages": packages,
        "hasExtractedLicensingInfos": [
            { "licenseId": "LicenseRef-1", "name": "Acme EULA", "extractedText": "Ask Acme." },
        ],
    });
    let read = read_uploaded_sbom("supplier.spdx.json", document.to_string().as_bytes());
    let uploaded = json!({"uploaded_sbom": read.expect("file is readable").contents});
    let lock_file = "src/custom.lock";
    let input = input_with(gateway().lock(lock_file, "a", Err(NoReader)));
    let mut answers = answers.to_vec();
    answers.push(contents_answer(lock_file, Some("a"), uploaded));
    merge_with(&input, &answers)
}

#[test]
fn a_license_that_only_the_supplier_knows_is_a_question() {
    let bom = merge_with_uploaded_packages(
        &json!([
            { "SPDXID": "a", "name": "a", "versionInfo": "1.0", "licenseConcluded": "LicenseRef-1",
              "licenseDeclared": "LicenseRef-1", "homepage": "https://a.example" },
            { "SPDXID": "b", "name": "b", "versionInfo": "1.0", "licenseConcluded": "LicenseRef-2",
              "homepage": "https://b.example" },
            { "SPDXID": "c", "name": "c", "versionInfo": "1.0", "homepage": "https://c.example",
              "licenseConcluded": "MIT WITH AdditionRef-1" },
            { "SPDXID": "d", "name": "d", "versionInfo": "1.0", "homepage": "https://d.example",
              "licenseConcluded": "MIT OR LicenseRef-scancode-issl-2018" },
        ]),
        &[],
    );
    let missing = &OpenQuestionKind::MissingLicense;
    assert_eq!(
        bom.asked(),
        [
            ("generic:a@1.0", missing, None),
            ("generic:b@1.0", missing, None),
            ("generic:c@1.0", missing, None),
        ]
    );
    let suggested = bom
        .questions
        .iter()
        .map(|question| &*question.suggestions[0].value);
    assert_eq!(
        suggested.collect::<Vec<_>>(),
        [
            "LicenseRef-1\n\nLicenseRef-1: Acme EULA\nAsk Acme.",
            "LicenseRef-2",
            "MIT WITH AdditionRef-1",
        ]
    );
    assert_eq!(bom.package("generic:a@1.0").declared_license, None);
    assert!(bom.package("generic:d@1.0").license.is_some());
}

#[test]
fn a_declared_license_that_only_the_supplier_knows_is_a_question() {
    let packages = json!([
        { "SPDXID": "a", "name": "a", "versionInfo": "1.0", "licenseConcluded": "MIT",
          "licenseDeclared": "LicenseRef-1", "homepage": "https://a.example" },
        { "SPDXID": "b", "name": "b", "versionInfo": "1.0", "licenseConcluded": "LicenseRef-2",
          "licenseDeclared": "LicenseRef-1", "homepage": "https://b.example" },
    ]);
    let bom = merge_with_uploaded_packages(&packages, &[]);
    let asked: Vec<_> = bom
        .questions
        .iter()
        .map(|question| {
            let suggestion = &question.suggestions[0];
            (&*question.package, question.field, &*suggestion.value)
        })
        .collect();
    let with_text = "LicenseRef-1\n\nLicenseRef-1: Acme EULA\nAsk Acme.";
    assert_eq!(
        asked,
        [
            ("generic:a@1.0", AnswerField::DeclaredLicense, with_text),
            ("generic:b@1.0", AnswerField::License, "LicenseRef-2"),
            ("generic:b@1.0", AnswerField::DeclaredLicense, with_text),
        ]
    );
    let a = bom.package("generic:a@1.0");
    assert_eq!(a.license.as_ref().unwrap().value, license("MIT"));
    assert_eq!(a.declared_license, None);

    let declared = answer(
        "generic:a",
        AnswerField::DeclaredLicense,
        None,
        None,
        json!("LicenseRef-acme-eula"),
    );
    let bom = merge_with_uploaded_packages(&packages, &[declared]);
    let is_asked = |open: &OpenQuestion| open.package == "generic:a@1.0";
    assert!(!bom.questions.iter().any(is_asked));
    assert_eq!(
        bom.package("generic:a@1.0").declared_license,
        Some(license("LicenseRef-acme-eula"))
    );
}

#[test]
fn an_upload_without_declared_license_gets_none() {
    let bom = merge_with_uploaded_packages(
        &json!([
            { "SPDXID": "a", "name": "a", "versionInfo": "1.0", "licenseConcluded": "MIT" },
            { "SPDXID": "b", "name": "b", "versionInfo": "1.0", "licenseConcluded": "MIT",
              "licenseDeclared": "MIT OR ISC" },
        ]),
        &[],
    );
    assert_eq!(
        bom.package("generic:a@1.0").license.as_ref().unwrap().value,
        license("MIT")
    );
    assert_eq!(bom.package("generic:a@1.0").declared_license, None);
    assert_eq!(
        bom.package("generic:b@1.0").declared_license,
        Some(license("ISC OR MIT"))
    );
}

#[test]
fn two_uploads_that_disagree_about_the_same_package_leave_it_unknown() {
    let without_reader = || Err(UnreadLockFileReason::NoReader);
    let input = release_input([complete("gateway", "2.4.0")
        .lock("src/first.lock", "a", without_reader())
        .lock("src/second.lock", "b", without_reader())]);
    let upload = |dependencies_incomplete| {
        let ring = LockFilePackage {
            dependencies_incomplete,
            ..entry("ring", "0.17.8")
        };
        let read = LockFileReadResult {
            records_dependencies: true,
            ..listed([ring])
        };
        json!({ "uploaded_sbom": read })
    };
    for (first, second, is_known) in [
        (false, false, true),
        (false, true, false),
        (true, false, false),
    ] {
        let answers = [
            contents_answer("src/first.lock", Some("a"), upload(first)),
            contents_answer("src/second.lock", Some("b"), upload(second)),
        ];
        let bom = merge_with(&input, &answers);
        let ring = bom.package("cargo:ring@0.17.8");
        assert_eq!(ring.dependencies_known, is_known, "{first} {second}");
    }
}

#[test]
fn an_incomplete_main_component_of_an_upload_marks_the_package_with_the_answer() {
    let gateway = gateway().lock("src/custom.lock", "a", Err(NoReader));
    let input = input_of([gateway, complete("helpers", "1.0")]);
    for main_dependencies_incomplete in [false, true] {
        let read = LockFileReadResult {
            records_dependencies: true,
            main_dependencies_incomplete,
            ..listed([entry("aho", "1.0"), entry("ring", "0.17.8")])
        };
        let uploaded = json!({ "uploaded_sbom": read });
        let bom = merge_with(
            &input,
            &[contents_answer("src/custom.lock", Some("a"), uploaded)],
        );
        let unknown = bom.packages.iter().filter(|p| !p.dependencies_known);
        let unknown: Vec<&str> = unknown.map(|package| &*package.id).collect();
        let expected: &[&str] = match main_dependencies_incomplete {
            true => &[GATEWAY],
            false => &[],
        };
        assert_eq!(unknown, expected);
        let marked = bom.package(GATEWAY).uploaded_dependencies_incomplete;
        assert_eq!(marked, main_dependencies_incomplete);
    }
}
