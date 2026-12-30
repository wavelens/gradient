/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use proptest::prelude::*;
use proptest::sample::{select, subsequence};

use super::*;
use crate::OpenQuestionKind::{
    AddedPackagesNeedReview, FailedLockFile, ProgramWithoutPackageList, SourceUnavailable,
    UnknownLockFile,
};
use crate::UnfixableGaps::{
    NoRootPackage, ProgramLockWithoutFacts, RootPathWithoutFacts, UnneededPath,
};

const GATEWAY: &str = "nix:gateway@2.4.0";
const PROGRAM: &str = "out/bin/gateway";
const LOCK_FILE: &str = "src/custom.lock";

fn gateway() -> FactsBuilder {
    complete("gateway", "2.4.0")
}

fn not_shipped(package: FactsBuilder) -> FactsBuilder {
    package.change(|facts| facts.shipped = false)
}

fn linked_to(package: FactsBuilder, libraries: &[&str]) -> FactsBuilder {
    package.change(|facts| facts.linked_libraries = libraries.iter().map(|l| (*l).into()).collect())
}

fn missing_from_file(names: &str) -> OpenQuestionKind {
    FailedLockFile {
        error: format!("Packages missing from the file: {names}"),
    }
}

fn inside(answer_key: &str, value: Value) -> PackageFieldOverride {
    answer(
        answer_key,
        AnswerField::AddedPackages,
        Some("inside"),
        Some("2.4.0"),
        value,
    )
}

fn only_question(bom: &BillOfMaterials) -> &OpenQuestion {
    let [open] = &bom.questions[..] else {
        panic!("one question is expected: {:?}", bom.questions);
    };
    open
}

#[test]
fn a_lock_file_with_a_missing_dependency_is_asked_with_its_name() {
    let ring = entry_with_dependencies("ring", &["cc", "libc@0.2"]);
    let input = input_with(gateway().lock(LOCK_FILE, "a", Ok(listed([ring.clone()]))));
    let bom = merge(&input);
    let kind = missing_from_file("cc, libc@0.2");
    assert_eq!(bom.asked(), [(GATEWAY, &kind, Some(LOCK_FILE))]);
    let open = only_question(&bom);
    assert_eq!(open.missing_dependency_names, ["cc", "libc@0.2"]);
    assert_eq!(open.field, AnswerField::Contents);
    assert!(bom.ids().contains(&"cargo:ring@1.0.0"));
    assert!(!bom.closure_known);
    assert!(!bom.package("cargo:ring@1.0.0").dependencies_known);

    let cc = entry("cc", "1.1.0");
    let libc = entry("libc", "0.2");
    for (expected_text, value, still_missing) in [
        ("2.4.0", json!("no_other_packages"), &[][..]),
        ("2.4.0", json!({"packages": [cc, libc]}), &[]),
        ("2.4.0", json!({"packages": [cc]}), &["libc@0.2"]),
        (
            "a",
            json!({"uploaded_sbom": listed([ring.clone(), cc.clone(), libc.clone()])}),
            &[],
        ),
        (
            "a",
            json!({"uploaded_sbom": listed([ring, libc.clone()])}),
            &["cc"],
        ),
    ] {
        let answered = contents_answer(LOCK_FILE, Some(expected_text), value.clone());
        let bom = merge_with(&input, &[answered]);
        assert!(bom.ids().contains(&"cargo:ring@1.0.0"), "{value}");
        assert_eq!(bom.closure_known, still_missing.is_empty(), "{value}");
        if still_missing.is_empty() {
            assert_eq!(bom.questions, [], "{value}");
            continue;
        }
        let open = only_question(&bom);
        assert_eq!(open.missing_dependency_names, still_missing, "{value}");
        assert_eq!(open.kind, missing_from_file(&still_missing.join(", ")));
        assert_eq!(open.suggestions.len(), 1, "{value}");
    }
}

#[test]
fn a_lock_file_with_unread_lines_names_its_missing_packages_too() {
    let read = LockFileReadResult {
        unread_lines: vec![5],
        ..listed([entry_with_dependencies("ring", &["cc"])])
    };
    let input = input_with(
        gateway()
            .lock(LOCK_FILE, "a", Ok(read))
            .unread_text("broken line"),
    );
    let bom = merge(&input);
    let FailedLockFile { error } = &only_question(&bom).kind else {
        panic!("unexpected question {:?}", bom.questions);
    };
    assert!(error.contains('5') && error.contains("cc"), "{error}");

    let not_a_package = contents_answer(
        LOCK_FILE,
        Some("broken line"),
        json!("unread_lines_are_no_packages"),
    );
    let bom = merge_with(&input, &[not_a_package]);
    let open = only_question(&bom);
    assert_eq!(open.kind, missing_from_file("cc"));
    assert_eq!(open.missing_dependency_names, ["cc"]);
    assert!(!bom.closure_known);
}

#[test]
fn a_very_long_list_of_missing_packages_is_shortened() {
    let names: Vec<String> = (0..1000).map(|index| format!("crate{index:04}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let ring = entry_with_dependencies("ring", &names);
    let bom = merge(&input_with(gateway().lock(
        LOCK_FILE,
        "a",
        Ok(listed([ring])),
    )));
    let FailedLockFile { error } = &only_question(&bom).kind else {
        panic!("unexpected question {:?}", bom.questions);
    };
    assert!(error.ends_with("crate0019 and 980 more"), "{error}");
}

#[test]
fn the_name_of_a_missing_package_is_shown_without_a_login() {
    let names = [
        "@babel/core",
        "@types/node@22.1.0",
        "github.com/acme/tls@v1.2.0",
        "https://anna:secret@git.example/ring",
    ];
    let ring = entry_with_dependencies("ring", &names);
    let bom = merge(&input_with(gateway().lock(
        LOCK_FILE,
        "a",
        Ok(listed([ring])),
    )));
    assert_eq!(
        only_question(&bom).missing_dependency_names,
        [
            "@babel/core",
            "@types/node@22.1.0",
            "github.com/acme/tls@v1.2.0",
            "https://git.example/ring",
        ]
    );
}

#[test]
fn a_missing_optional_dependency_is_no_gap() {
    let build = |packages: Vec<LockFilePackage>| {
        let read = LockFileReadResult {
            records_dependencies: true,
            ..listed(packages)
        };
        merge(&input_with(gateway().lock(LOCK_FILE, "a", Ok(read))))
    };
    let webpack = LockFilePackage {
        optional_dependencies: vec!["webpack-cli".into()],
        ..entry_with_dependencies("webpack", &[])
    };
    let without_peer = build(vec![webpack.clone()]);
    assert_eq!(without_peer.questions, []);
    assert!(without_peer.closure_known);
    assert!(
        without_peer
            .package("cargo:webpack@1.0.0")
            .dependencies_known
    );

    let with_peer = build(vec![webpack.clone(), entry("webpack-cli", "6.0.1")]);
    assert!(with_peer.closure_known);
    let found = with_peer.package("cargo:webpack@1.0.0");
    assert_eq!(found.depends_on, ["cargo:webpack-cli@6.0.1"]);
    assert_eq!(
        with_peer.package(GATEWAY).depends_on,
        ["cargo:webpack@1.0.0"]
    );

    let two_versions = build(vec![
        webpack,
        entry("webpack-cli", "6.0.1"),
        entry("webpack-cli", "5.0.0"),
    ]);
    assert!(two_versions.closure_known);
    assert!(
        !two_versions
            .package("cargo:webpack@1.0.0")
            .dependencies_known
    );
}

#[test]
fn a_typed_or_uploaded_list_with_a_missing_dependency_keeps_the_question() {
    let program = input_with(gateway().files([compiled("bin/gateway", "rustc 1.99.1")]));
    let unknown_file =
        input_with(gateway().lock(LOCK_FILE, "a", Err(UnreadLockFileReason::NoReader)));
    for (input, question, kind) in [
        (program, PROGRAM, ProgramWithoutPackageList),
        (unknown_file, LOCK_FILE, UnknownLockFile),
    ] {
        let package = merge(&input).package(GATEWAY).current_texts.clone();
        let sha = package.contents[question].text.clone();
        for (is_upload, packages, missing) in [
            (false, vec![entry_with_dependencies("ring", &["cc"])], true),
            (true, vec![entry_with_dependencies("ring", &["cc"])], true),
            (
                false,
                vec![
                    entry_with_dependencies("ring", &["cc"]),
                    entry("cc", "1.1.0"),
                ],
                false,
            ),
        ] {
            let answered = if is_upload {
                let value = json!({ "uploaded_sbom": listed(packages) });
                contents_answer(question, Some(&sha), value)
            } else {
                contents_answer(question, Some("2.4.0"), json!({ "packages": packages }))
            };
            let bom = merge_with(&input, &[answered]);
            assert!(bom.ids().contains(&"cargo:ring@1.0.0"));
            assert_eq!(bom.closure_known, !missing);
            if !missing {
                assert_eq!(bom.questions, []);
                continue;
            }
            assert_eq!(bom.asked(), [(GATEWAY, &kind, Some(question))]);
            let open = only_question(&bom);
            assert_eq!(open.missing_dependency_names, ["cc"]);
            assert_eq!(open.suggestions.len(), 1);
        }
    }
}

#[test]
fn packages_added_inside_with_a_missing_dependency_need_review() {
    let input = release_input([gateway()]);
    let ring = entry_with_dependencies("ring", &["cc"]);
    for (answer_key, package) in [("nix:gateway", GATEWAY), ("product", "product")] {
        let bom = merge_with(&input, &[inside(answer_key, json!([ring]))]);
        let expected = [(package, &AddedPackagesNeedReview, Some("inside"))];
        assert_eq!(bom.asked(), expected);
        let open = only_question(&bom);
        assert_eq!(open.field, AnswerField::AddedPackages);
        assert_eq!(open.missing_dependency_names, ["cc"]);
        assert_eq!(open.suggestions.len(), 1);
        assert!(bom.ids().contains(&"cargo:ring@1.0.0"));
        assert!(!bom.closure_known);

        let complete = inside(answer_key, json!([ring, entry("cc", "1.1.0")]));
        let bom = merge_with(&input, &[complete]);
        assert_eq!(bom.questions, []);
        assert!(bom.closure_known);

        let malformed = inside(answer_key, json!([{"name": ""}]));
        let bom = merge_with(&input, &[malformed]);
        assert_eq!(bom.asked(), expected);
        assert!(!bom.closure_known);

        let not_delivered = PackageFieldOverride {
            question: Some("not-delivered".into()),
            ..inside(answer_key, json!([ring]))
        };
        assert!(merge_with(&input, &[not_delivered]).closure_known);
    }
}

#[test]
fn an_unavailable_path_is_asked_on_the_package_that_needs_it() {
    let openssl = || complete("openssl", "3.5.9");
    let path = store_path("openssl-3.5.9");
    let static_path = store_path("openssl-3.5.9-static");
    let source_path = store_path("openssl-3.5.9-source");
    let library = || linked_to(gateway(), &["openssl"]);
    let paths = [path.as_str(), source_path.as_str()];
    let mut sorted_paths = paths;
    sorted_paths.sort_unstable();
    let bash = PackageFile {
        interpreter: Some(format!("{path}/bin/sh")),
        ..program("bin/start")
    };
    for (name, packages, unavailable, package, question, text) in [
        (
            "an output next to the shipped one",
            vec![openssl(), not_shipped(openssl().output("static"))],
            vec![static_path.as_str()],
            "nix:openssl@3.5.9",
            "openssl-3.5.9-static",
            static_path.clone(),
        ),
        (
            "a linked library of a package without a binary",
            vec![library(), not_shipped(openssl())],
            vec![paths[0]],
            GATEWAY,
            "openssl-3.5.9",
            path.clone(),
        ),
        (
            "a linked library and its source",
            vec![library(), not_shipped(openssl())],
            paths.to_vec(),
            GATEWAY,
            "openssl-3.5.9",
            sorted_paths.join("\n"),
        ),
        (
            "a linked library without facts",
            vec![linked_to(gateway(), &[&path])],
            vec![paths[0]],
            GATEWAY,
            "openssl-3.5.9",
            path.clone(),
        ),
        (
            "a reference without facts",
            vec![gateway().uses(&[&openssl()])],
            vec![],
            GATEWAY,
            "openssl-3.5.9",
            path.clone(),
        ),
        (
            "a reference that is not shipped",
            vec![gateway().uses(&[&openssl()]), not_shipped(openssl())],
            vec![],
            GATEWAY,
            "openssl-3.5.9",
            path.clone(),
        ),
        (
            "an interpreter without facts",
            vec![gateway().files([bash])],
            vec![paths[0]],
            GATEWAY,
            "openssl-3.5.9",
            path.clone(),
        ),
    ] {
        let mut input = input_of(packages);
        input.unavailable_paths = unavailable.into_iter().map(str::to_owned).collect();
        let bom = merge(&input);
        assert_eq!(
            bom.asked(),
            [(package, &SourceUnavailable, Some(question))],
            "{name}"
        );
        assert_eq!(bom.closure_reasons, [], "{name}");
        assert!(!bom.closure_known, "{name}");
        let found = bom.package(package);
        assert!(!found.dependencies_known, "{name}");
        assert_eq!(found.current_texts.contents[question].text, text, "{name}");

        let answered = PackageFieldOverride {
            answer_key: found.answer_key.clone(),
            ..contents_answer(
                question,
                found.current_texts.version.as_deref(),
                json!("no_other_packages"),
            )
        };
        let bom = merge_with(&input, &[answered]);
        assert_eq!(bom.questions, [], "{name}");
        assert!(bom.closure_known, "{name}");
        assert!(bom.package(package).dependencies_known, "{name}");
    }
}

#[test]
fn an_unavailable_path_of_two_packages_is_asked_once() {
    let openssl = complete("openssl", "3.5.9");
    let input = input_of([
        complete("box", "1.0"),
        gateway().uses(&[&openssl]),
        complete("worker", "2.4.0").uses(&[&openssl]),
    ]);
    let excluded =
        |name: &str| value_answer(&format!("nix:{name}"), AnswerField::Included, json!(false));
    assert_eq!(merge(&input).questions.len(), 1);
    for (gone, left) in [("gateway", "worker"), ("worker", "gateway")] {
        let bom = merge_with(&input, &[excluded(gone)]);
        assert_eq!(only_question(&bom).package, format!("nix:{left}@2.4.0"));
        let answered = PackageFieldOverride {
            answer_key: format!("nix:{left}"),
            ..contents_answer("openssl-3.5.9", Some("2.4.0"), json!("no_other_packages"))
        };
        assert_eq!(merge_with(&input, &[answered]).questions, []);
    }
    let bom = merge_with(&input, &["gateway", "worker"].map(excluded));
    assert_eq!(bom.questions, []);
    assert!(bom.closure_known);
}

#[test]
fn a_gap_no_answer_can_close_is_named() {
    let program_path = "/nix/store/unknown.drv";
    let mut unknown_program = input_with(gateway());
    let place = LockFileAndProgram {
        path: "src/yarn.lock".into(),
        sha256: "a".into(),
        program_drv_path: Some(program_path.into()),
        ..Default::default()
    };
    unknown_program
        .lock_packages
        .push((place, Err(UnreadLockFileReason::NoReader)));

    let mut unneeded = input_of([gateway(), not_shipped(complete("zlib", "1.3.1"))]);
    unneeded.unavailable_paths = [store_path("zlib-1.3.1")].into();

    let mut unknown_root = input_with(gateway());
    unknown_root.root_paths.push(store_path("web-1.0"));
    unknown_root.unavailable_paths = [store_path("web-1.0")].into();

    let not_included = value_answer("nix:gateway", AnswerField::Included, json!(false));
    let mut without_root = input_with(gateway());
    without_root.overrides = vec![not_included];

    for (input, reason) in [
        (
            unknown_program,
            ProgramLockWithoutFacts(program_path.into()),
        ),
        (unneeded, UnneededPath(store_path("zlib-1.3.1"))),
        (unknown_root, RootPathWithoutFacts(store_path("web-1.0"))),
        (without_root, NoRootPackage),
        (MergeSbomInput::default(), NoRootPackage),
    ] {
        let bom = merge(&input);
        assert_eq!(bom.closure_reasons, [reason]);
        assert!(!bom.closure_known);
    }
    assert_eq!(merge(&input_with(gateway())).closure_reasons, []);
}

const NAMES: [&str; 5] = ["gateway", "openssl", "zlib", "bash", "etc"];
const QUESTIONS: [&str; 9] = [
    PROGRAM,
    LOCK_FILE,
    "static-libraries",
    "src",
    "out",
    "sources",
    "openssl-1.0",
    "openssl-1.0-static",
    "zlib-1.0",
];

fn any_entries() -> impl Strategy<Value = Vec<LockFilePackage>> {
    let names = ["ring", "cc", "libc"];
    let entry = move |name: &'static str| {
        let dependencies = subsequence(names.to_vec(), 0..=2);
        let optional = subsequence(names.to_vec(), 0..=1);
        (dependencies, optional).prop_map(move |(dependencies, optional)| LockFilePackage {
            optional_dependencies: optional.into_iter().map(Into::into).collect(),
            ..entry_with_dependencies(name, &dependencies)
        })
    };
    subsequence(names.to_vec(), 0..=3)
        .prop_flat_map(move |listed| listed.into_iter().map(entry).collect::<Vec<_>>())
}

fn any_lock_file() -> impl Strategy<Value = Result<LockFileReadResult, UnreadLockFileReason>> {
    prop_oneof![
        3 => (any_entries(), any::<bool>()).prop_map(|(packages, is_unread)| {
            Ok(LockFileReadResult {
                unread_lines: if is_unread { vec![3] } else { vec![] },
                ..listed(packages)
            })
        }),
        1 => Just(Err(UnreadLockFileReason::NoReader)),
    ]
}

fn any_package(name: &'static str) -> impl Strategy<Value = Vec<FactsBuilder>> {
    let others = || subsequence(NAMES.to_vec(), 0..=2);
    let file = prop_oneof![
        Just(program("bin/gateway")),
        Just(compiled("bin/gateway", "rustc 1.99.1")),
        Just(plain_file("readme")),
        Just(archive("gateway.iso")),
    ];
    (
        proptest::collection::vec(any::<bool>(), 6),
        others(),
        others(),
        proptest::option::of(file),
        proptest::option::of(any_lock_file()),
    )
        .prop_map(move |(flags, uses, linked, file, lock)| {
            let base = if name == "etc" {
                config_output("etc-1.0")
            } else {
                complete(name, "1.0")
            };
            let has_static_output = flags[1];
            let mut package = linked_to(base, &linked).files(file).change(|facts| {
                facts.shipped = flags[0] || name == "gateway";
                facts.unreadable = flags[2] && flags[3];
                facts.references = uses
                    .iter()
                    .map(|used| store_path(&format!("{used}-1.0")))
                    .collect();
                if flags[4] && flags[5] {
                    facts.drv_path = None;
                }
            });
            if let Some(read) = lock {
                package = package.lock(LOCK_FILE, name, read);
            }
            let mut outputs = vec![package];
            if has_static_output {
                outputs.push(not_shipped(complete(name, "1.0").output("static")));
            }
            outputs
        })
}

fn any_answer() -> impl Strategy<Value = PackageFieldOverride> {
    let value = prop_oneof![
        Just(json!("no_other_packages")),
        Just(json!("use_lock_file")),
        Just(json!("unread_lines_are_no_packages")),
        any_entries().prop_map(|packages| json!({ "packages": packages })),
        any_entries().prop_map(|packages| json!({ "uploaded_sbom": listed(packages) })),
        subsequence(NAMES.to_vec(), 0..=2).prop_map(|names| json!({ "libraries": names })),
        any_entries().prop_map(|packages| json!(packages)),
        any::<bool>().prop_map(|is_included| json!(is_included)),
    ];
    let texts = ["1.0", "", "gateway", "openssl", "bash\nopenssl"];
    (
        select(NAMES.to_vec()),
        select(QUESTIONS.to_vec()),
        value,
        select(texts.to_vec()),
        any::<bool>(),
    )
        .prop_map(|(name, question, value, text, on_product)| match value {
            Value::Array(_) => {
                let key = format!("nix:{name}");
                let key = if on_product { "product" } else { &key };
                PackageFieldOverride {
                    expected_text: Some("1.0".into()),
                    ..inside(key, value)
                }
            }
            Value::Bool(_) => value_answer(&format!("nix:{name}"), AnswerField::Included, value),
            _ => PackageFieldOverride {
                answer_key: format!("nix:{name}"),
                ..contents_answer(question, Some(text), value)
            },
        })
}

fn any_input() -> impl Strategy<Value = MergeSbomInput> {
    let paths: Vec<String> = NAMES
        .iter()
        .flat_map(|name| {
            ["1.0", "1.0-static", "1.0-source"].map(|end| store_path(&format!("{name}-{end}")))
        })
        .collect();
    let packages: Vec<_> = NAMES.into_iter().map(any_package).collect();
    (
        packages,
        subsequence(NAMES.to_vec(), 1..=NAMES.len()),
        subsequence(paths, 0..=2),
        proptest::collection::vec(any_answer(), 0..4),
        any::<bool>(),
    )
        .prop_map(
            |(packages, present, unavailable, overrides, with_build_dependencies)| MergeSbomInput {
                unavailable_paths: unavailable.into_iter().collect(),
                overrides,
                include_build_dependencies: with_build_dependencies,
                ..input_of(
                    NAMES
                        .into_iter()
                        .zip(packages)
                        .filter(|(name, _)| present.contains(name))
                        .flat_map(|(_, outputs)| outputs),
                )
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4096))]

    #[test]
    fn an_incomplete_package_list_has_a_question_or_a_named_reason(input in any_input()) {
        let bom = merge(&input);
        let asks_for_packages = bom.questions.iter().any(|open| {
            open.field == AnswerField::Contents || open.kind == AddedPackagesNeedReview
        });
        let has_reason = !bom.closure_reasons.is_empty();
        prop_assert!(bom.closure_known || asks_for_packages || has_reason, "{bom:?}");
        let contents_open = bom.questions.iter().any(|open| open.field == AnswerField::Contents);
        prop_assert!(!bom.closure_known || !contents_open && !has_reason, "{bom:?}");
    }

    #[test]
    fn something_missing_makes_the_package_list_incomplete(input in any_input()) {
        let input = MergeSbomInput { overrides: vec![], ..input };
        let shipped: Vec<_> = input.derivations.iter().filter(|facts| facts.shipped).collect();
        let references_are_shipped = shipped
            .iter()
            .flat_map(|facts| &facts.references)
            .all(|path| shipped.iter().any(|facts| facts.store_path == *path));
        let lists_are_complete = input
            .lock_packages
            .iter()
            .filter(|(file, _)| file.program_drv_path.is_some())
            .filter(|(file, _)| shipped.iter().any(|facts| facts.drv_path == file.program_drv_path))
            .all(|(_, read)| read.as_ref().is_ok_and(|read| {
                let names: Vec<_> = read.packages.iter().map(|package| &package.name).collect();
                read.unread_lines.is_empty()
                    && read
                        .packages
                        .iter()
                        .flat_map(|package| &package.dependencies)
                        .all(|dependency| names.contains(&dependency))
            }));
        let nothing_is_missing =
            input.unavailable_paths.is_empty() && references_are_shipped && lists_are_complete;
        let bom = merge(&input);
        prop_assert!(!bom.closure_known || nothing_is_missing, "{bom:?}");
    }
}
