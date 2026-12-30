/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;
use crate::OpenQuestionKind::{AddedPackagesNeedReview, MissingCreator, MissingLicense};

const GATEWAY: &str = "nix:gateway@2.4.0";

fn excluded(answer_key: &str) -> PackageFieldOverride {
    value_answer(answer_key, AnswerField::Included, json!(false))
}

#[test]
fn lock_file_packages_hang_below_the_program_that_ships_them() {
    let packages = [
        entry_with_dependencies("rustls", &["ring@1.0.0"]),
        entry_with_dependencies("ring", &["cc"]),
        entry_with_dependencies("cc", &[]),
        entry_with_dependencies("a", &["b"]),
        entry_with_dependencies("b", &["a", "cc"]),
    ];
    let read = LockFileReadResult {
        records_dependencies: true,
        ..listed(packages)
    };
    let bom = merge(&input_with(complete("gateway", "2.4.0").lock(
        "src/custom.lock",
        "a",
        Ok(read),
    )));
    for (id, depends_on) in [
        (GATEWAY, &["cargo:a@1.0.0", "cargo:rustls@1.0.0"][..]),
        ("cargo:rustls@1.0.0", &["cargo:ring@1.0.0"]),
        ("cargo:ring@1.0.0", &["cargo:cc@1.0.0"]),
        ("cargo:cc@1.0.0", &[]),
        ("cargo:a@1.0.0", &["cargo:b@1.0.0"]),
        ("cargo:b@1.0.0", &["cargo:a@1.0.0", "cargo:cc@1.0.0"]),
    ] {
        assert_eq!(bom.package(id).depends_on, depends_on, "{id}");
        assert!(bom.package(id).dependencies_known);
    }
    assert_eq!(bom.roots, [GATEWAY]);
}

#[test]
fn an_entry_that_names_an_unlisted_package_has_unknown_dependencies() {
    let bom = merge(&input_with(complete("gateway", "2.4.0").lock(
        "src/custom.lock",
        "a",
        Ok(listed([entry_with_dependencies("ring", &["cc"])])),
    )));
    assert!(!bom.package("cargo:ring@1.0.0").dependencies_known);
}

#[test]
fn the_same_crate_in_two_programs_is_one_package_with_two_parents() {
    let bom = merge(&input_of([
        complete("gateway", "2.4.0").lock(
            "src/custom.lock",
            "a",
            Ok(listed([entry("ring", "0.17.8")])),
        ),
        complete("worker", "2.4.0").lock(
            "src/custom.lock",
            "b",
            Ok(listed([entry("ring", "0.17.8"), entry("cc", "1.1.0")])),
        ),
    ]));
    assert_eq!(
        bom.ids(),
        [
            "cargo:cc@1.1.0",
            "cargo:ring@0.17.8",
            GATEWAY,
            "nix:worker@2.4.0"
        ]
    );
    assert_eq!(bom.package(GATEWAY).depends_on, ["cargo:ring@0.17.8"]);
    assert_eq!(
        bom.package("nix:worker@2.4.0").depends_on,
        ["cargo:cc@1.1.0", "cargo:ring@0.17.8"]
    );
}

#[test]
fn a_package_marked_as_not_included_is_gone_with_its_children_without_other_parent() {
    let glibc = complete("glibc", "2.42");
    let zlib = complete("zlib", "1.3.1").uses(&[&glibc]);
    let perl = complete("perl", "5.42").uses(&[&zlib, &glibc]);
    let gateway = complete("gateway", "2.4.0").uses(&[&perl, &glibc]);
    let input = input_of([gateway, perl, zlib, glibc]);

    let bom = merge_with(&input, &[excluded("nix:perl")]);
    assert_eq!(bom.ids(), [GATEWAY, "nix:glibc@2.42"]);
    assert_eq!(bom.package(GATEWAY).depends_on, ["nix:glibc@2.42"]);

    let kept = value_answer("nix:perl", AnswerField::Included, json!(true));
    assert_eq!(merge_with(&input, &[kept]).packages.len(), 4);
}

#[test]
fn a_question_moves_to_the_next_package_when_its_package_is_not_included() {
    let unknown = |name| {
        complete(name, "2.4.0").lock("src/custom.lock", "a", Err(UnreadLockFileReason::NoReader))
    };
    let input = input_of([
        complete("app", "1.0"),
        unknown("gateway"),
        unknown("worker"),
    ]);
    for (gone, left) in [("gateway", "worker"), ("worker", "gateway")] {
        let bom = merge_with(&input, &[excluded(&format!("nix:{gone}"))]);
        let [open] = &bom.questions[..] else {
            panic!("one question is expected: {:?}", bom.questions);
        };
        assert_eq!(open.package, format!("nix:{left}@2.4.0"));
    }
    let both = ["nix:gateway", "nix:worker"].map(excluded);
    let bom = merge_with(&input, &both);
    assert_eq!(bom.questions, []);
    assert!(bom.closure_known);
}

#[test]
fn an_output_without_executables_metadata_and_source_is_no_component() {
    let openssl = complete("openssl", "3.5.9");
    let unit = config_output("unit-gateway.service").uses(&[&openssl]);
    let etc = config_output("etc").uses(&[&unit]);
    let gateway = complete("gateway", "2.4.0").uses(&[&etc]);
    let bom = merge(&input_of([gateway, etc, unit, openssl]));
    assert_eq!(bom.ids(), [GATEWAY, "nix:openssl@3.5.9"]);
    assert_eq!(bom.package(GATEWAY).depends_on, ["nix:openssl@3.5.9"]);
    assert!(bom.closure_known);
}

#[test]
fn a_root_without_files_stays() {
    let openssl = complete("openssl", "3.5.9");
    let system = config_output("nixos-system-box").uses(&[&openssl]);
    let bom = merge(&release_input([system, openssl]));
    assert_eq!(bom.roots, ["nix:nixos-system-box"]);
    assert_eq!(bom.questions, []);
}

#[test]
fn a_script_depends_on_the_package_of_its_interpreter() {
    let bash = complete("bash", "5.3");
    let script = PackageFile {
        interpreter: Some(format!("{}/bin/bash", bash.path())),
        ..program("bin/start")
    };
    let bom = merge(&input_of([
        complete("gateway", "2.4.0").files([script]),
        bash,
    ]));
    assert_eq!(bom.package(GATEWAY).depends_on, ["nix:bash@5.3"]);
}

#[test]
fn two_instances_with_different_license_or_source_stay_two_packages() {
    let openssl = |hash_name: &str, license: &str, source: &str| {
        complete("openssl", "3.5.9")
            .nixpkgs_license(license)
            .source_url(source)
            .change(|facts| {
                facts.store_path = store_path(hash_name).replace(hash_name, "openssl-3.5.9");
                facts.drv_path = Some(format!("{}.drv", facts.store_path));
            })
    };
    let source = "https://files.example/openssl.tar.gz";
    for (license, second_source, count) in [
        ("MIT", source, 1),
        ("Apache-2.0", source, 2),
        ("MIT", "https://fork.example/openssl.tar.gz", 2),
    ] {
        let first = openssl("first", "MIT", source);
        let second = openssl("second", license, second_source);
        let later = first.path().max(second.path());
        let gateway = complete("gateway", "2.4.0").uses(&[&first, &second]);
        let bom = merge(&input_of([gateway, first, second]));
        let mut ids = vec!["nix:openssl@3.5.9".to_owned()];
        if count == 2 {
            ids.push(format!("nix:openssl@3.5.9#{}", &later[11..19]));
        }
        assert_eq!(bom.package(GATEWAY).depends_on, ids);
        let store_paths: usize = ids.iter().map(|id| bom.package(id).store_paths.len()).sum();
        assert_eq!(store_paths, 2);
    }
}

#[test]
fn two_outputs_of_one_derivation_are_one_package() {
    let out = complete("openssl", "3.5.9").files([program("bin/openssl")]);
    let lib = complete("openssl", "3.5.9")
        .output("lib")
        .files([program("lib/libssl.so")]);
    let paths = [out.path(), lib.path()];
    let bom = merge(&input_of([out.uses(&[&lib]), lib]));
    assert_eq!(bom.ids(), ["nix:openssl@3.5.9"]);
    let openssl = &bom.packages[0];
    assert!(openssl.depends_on.is_empty());

    let mut store_paths = paths.to_vec();
    store_paths.sort();
    assert_eq!(openssl.store_paths, store_paths);
    let mut files = vec![
        format!("{}/bin/openssl", paths[0]),
        format!("{}/lib/libssl.so", paths[1]),
    ];
    files.sort();
    let found: Vec<_> = openssl.files.iter().map(|file| file.path.clone()).collect();
    assert_eq!(found, files);
}

#[test]
fn a_store_path_that_is_one_file_has_no_slash_at_the_end() {
    let script = complete("deploy.sh", "").files([program("")]);
    let path = script.path();
    let bom = merge(&input_with(script));
    assert_eq!(bom.packages[0].files[0].path, path);
}

#[test]
fn a_project_pattern_changes_what_a_file_is() {
    let pattern = |file_pattern: &str, executable, archive| ProjectFilePattern {
        file_pattern: file_pattern.into(),
        executable,
        archive,
    };
    let mut input = input_with(complete("gateway", "2.4.0").files([
        plain_file("share/Install.XYZ"),
        program("share/app_de.ts"),
        program("share/main.ts"),
        plain_file("share/readme"),
    ]));
    let names = |bom: &BillOfMaterials| -> Vec<(String, bool, bool)> {
        bom.packages[0]
            .files
            .iter()
            .map(|file| {
                let name = file.path.rsplit('/').next().unwrap_or_default();
                (name.to_owned(), file.executable, file.archive)
            })
            .collect()
    };
    assert_eq!(
        names(&merge(&input)),
        [
            ("app_de.ts".to_owned(), true, false),
            ("main.ts".to_owned(), true, false)
        ]
    );

    input.file_patterns = vec![
        pattern("*.xyz", true, false),
        pattern("*.ts", false, true),
        pattern("*_de.ts", false, false),
    ];
    let bom = merge(&input);
    assert_eq!(
        names(&bom),
        [
            ("Install.XYZ".to_owned(), true, false),
            ("main.ts".to_owned(), false, true)
        ]
    );
    assert_eq!(bom.packages[0].files[0].sha512, Some("ab".repeat(64)));
    assert_eq!(bom.questions, []);
}

#[test]
fn added_packages_need_review_after_the_version_of_their_package_changed() {
    let inside = answer(
        "nix:gateway",
        AnswerField::AddedPackages,
        Some("inside"),
        Some("2.4.0"),
        json!([entry("ring", "0.17.8")]),
    );
    let not_delivered = PackageFieldOverride {
        question: Some("not-delivered".into()),
        value: json!([entry("postgresql", "17")]),
        ..inside.clone()
    };
    let ids = ["cargo:postgresql@17", "cargo:ring@0.17.8"];
    for (version, asked) in [("2.4.0", false), ("2.5.0", true)] {
        let input = input_with(complete("gateway", version));
        let bom = merge_with(&input, &[inside.clone(), not_delivered.clone()]);
        let id = format!("nix:gateway@{version}");
        assert_eq!(bom.package(&id).depends_on, ids);
        let expected = if asked {
            vec![(id.as_str(), &AddedPackagesNeedReview, Some("inside"))]
        } else {
            vec![]
        };
        assert_eq!(bom.asked(), expected);
        assert!(bom.closure_known);
    }
}

#[test]
fn an_added_package_is_asked_for_license_and_creator() {
    let added = |question| {
        answer(
            "nix:gateway",
            AnswerField::AddedPackages,
            Some(question),
            Some("2.4.0"),
            json!([{"name": "postgresql", "version": "17"}]),
        )
    };
    let id = "generic:postgresql@17";
    let input = input_with(complete("gateway", "2.4.0"));

    for (question, is_delivered) in [("not-delivered", false), ("inside", true)] {
        let bom = merge_with(&input, &[added(question)]);
        assert_eq!(
            bom.asked(),
            [(id, &MissingLicense, None), (id, &MissingCreator, None)]
        );
        assert_eq!(bom.package(id).delivered, is_delivered);

        let typed = [
            (AnswerField::License, json!("PostgreSQL")),
            (
                AnswerField::Creator,
                json!("PostgreSQL <https://www.postgresql.org>"),
            ),
        ];
        let mut answers = vec![added(question)];
        for (field, value) in typed {
            let text = bom.answer_expected_text(id, field, None, &value);
            let text = text.expect("the package has this question");
            let key = "generic:postgresql";
            answers.push(answer(key, field, None, text.as_deref(), value));
        }
        let bom = merge_with(&input, &answers);
        assert_eq!(bom.questions, []);
        assert_eq!(bom.license_text(id).as_deref(), Some("PostgreSQL"));
    }
}

#[test]
fn packages_added_inside_each_other_end() {
    let add = |answer_key, name| {
        answer(
            answer_key,
            AnswerField::AddedPackages,
            Some("inside"),
            None,
            json!([entry(name, "1.0")]),
        )
    };
    let bom = merge_with(
        &input_with(complete("gateway", "2.4.0")),
        &[
            add("nix:gateway", "a"),
            add("cargo:a", "b"),
            add("cargo:b", "a"),
        ],
    );
    assert_eq!(bom.ids(), ["cargo:a@1.0", "cargo:b@1.0", GATEWAY]);
    assert_eq!(bom.package("cargo:b@1.0").depends_on, ["cargo:a@1.0"]);
}

#[test]
fn build_dependencies_are_listed_only_on_request() {
    let compiler = facts("rustc", "1.99.1").change(|facts| facts.shipped = false);
    let mut input = input_of([complete("gateway", "2.4.0"), compiler]);
    assert_eq!(merge(&input).ids(), [GATEWAY]);

    input.include_build_dependencies = true;
    let bom = merge(&input);
    assert_eq!(bom.ids(), [GATEWAY, "nix:rustc@1.99.1"]);
    assert!(!bom.package("nix:rustc@1.99.1").delivered);
    assert_eq!(bom.questions, []);
}

fn build_only_package_ids(input: &MergeSbomInput) -> Vec<String> {
    let packages = merge(input).packages.into_iter();
    let packages = packages.filter(|package| package.build_only);
    packages.map(|package| package.id).collect()
}

fn build_tool(name: &str) -> FactsBuilder {
    complete(name, "1.0").change(|facts| facts.shipped = false)
}

#[test]
fn only_a_package_that_nothing_delivered_needs_is_build_only() {
    let linker = build_tool("linker");
    let compiler = build_tool("compiler").add_build_inputs(&[&linker]);
    let shell = build_tool("shell");
    let start = build_tool("start").uses(&[&shell]);
    let gateway = complete("gateway", "2.4.0")
        .uses(&[&start])
        .add_build_inputs(&[&compiler]);
    let mut input = input_of([gateway, compiler, linker, start, shell]);
    input.include_build_dependencies = true;
    let expected = ["nix:compiler@1.0", "nix:linker@1.0", "nix:shell@1.0"];
    assert_eq!(build_only_package_ids(&input), expected);
    input.root_paths.push(store_path("compiler-1.0"));
    assert_eq!(
        build_only_package_ids(&input),
        ["nix:linker@1.0", "nix:shell@1.0"]
    );
}

#[test]
fn build_inputs_of_a_shipped_package_stay_build_only() {
    let compiler = build_tool("compiler");
    let libc = complete("libc", "2.42").add_build_inputs(&[&compiler]);
    let gateway = complete("gateway", "2.4.0").uses(&[&libc]);
    let mut input = input_of([gateway, libc, compiler]);
    input.include_build_dependencies = true;
    let bom = merge(&input);
    assert_eq!(bom.package(GATEWAY).depends_on, ["nix:libc@2.42"]);
    assert_eq!(
        bom.package("nix:libc@2.42").depends_on,
        ["nix:compiler@1.0"]
    );
    assert_eq!(build_only_package_ids(&input), ["nix:compiler@1.0"]);
    assert!(bom.package("nix:libc@2.42").dependencies_known);

    input.derivations[1].build_inputs = vec![store_path("unknown-1.0")];
    assert!(merge(&input).package("nix:libc@2.42").dependencies_known);
    assert!(merge(&input).closure_known);
}

#[test]
fn build_inputs_of_a_statically_linked_library_stay_build_only() {
    let compiler = build_tool("compiler");
    let zlib = build_tool("zlib").add_build_inputs(&[&compiler]);
    let headers = build_tool("zlib")
        .output("dev")
        .change(|facts| facts.drv_path = zlib.derivation.drv_path.clone());
    let gateway = complete("gateway", "2.4.0")
        .files([program("bin/gateway")])
        .change(|facts| facts.linked_libraries = vec!["zlib".into()]);
    let mut input = input_of([gateway, headers, zlib, compiler]);
    input.include_build_dependencies = true;
    input.overrides = vec![contents_answer(
        "static-libraries",
        Some("zlib"),
        json!({"libraries": ["zlib"]}),
    )];
    assert_eq!(merge(&input).questions, []);
    assert_eq!(build_only_package_ids(&input), ["nix:compiler@1.0"]);
}

#[test]
fn build_inputs_survive_an_own_output_without_content() {
    let compiler = build_tool("compiler");
    let settings = config_output("settings").add_build_inputs(&[&compiler]);
    let gateway = complete("gateway", "2.4.0").uses(&[&settings]);
    let mut input = input_of([gateway, settings, compiler]);
    input.include_build_dependencies = true;
    let bom = merge(&input);
    assert_eq!(bom.ids(), ["nix:compiler@1.0", GATEWAY]);
    assert_eq!(bom.package(GATEWAY).depends_on, ["nix:compiler@1.0"]);
    assert_eq!(build_only_package_ids(&input), ["nix:compiler@1.0"]);
}
