/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::answer_expiry::save_answer;
use super::*;
use crate::OpenQuestionKind::{
    AddedPackagesNeedReview, ChecksumUnavailable, MissingCreator, MissingLicense,
    ProgramWithoutPackageList, StaticLibrariesLinked,
};
use crate::UnreadLockFileReason::{NoReader, TooLarge};

const GATEWAY: &str = "nix:gateway@2.4.0";
const PROGRAM: &str = "out/bin/gateway";

fn gateway() -> FactsBuilder {
    complete("gateway", "2.4.0")
}

fn rust_gateway() -> FactsBuilder {
    gateway().files([compiled("bin/gateway", "rustc 1.99.1")])
}

fn cargo_lock() -> Result<LockFileReadResult, UnreadLockFileReason> {
    Ok(listed([entry("ring", "0.17.8")]))
}

fn repository_lock_file(mut input: MergeSbomInput, path: &str) -> MergeSbomInput {
    let place = LockFileAndProgram {
        path: path.into(),
        sha256: "a".into(),
        ..Default::default()
    };
    input.lock_packages.push((place, cargo_lock()));
    input
}

fn ticked_libraries(linked: &[&str], ticked: &[&str]) -> PackageFieldOverride {
    contents_answer(
        "static-libraries",
        Some(&linked.join("\n")),
        json!({"libraries": ticked}),
    )
}

fn linked_gateway(linked: &[&str]) -> FactsBuilder {
    gateway()
        .files([program("bin/gateway")])
        .change(|facts| facts.linked_libraries = linked.iter().map(|name| (*name).into()).collect())
}

fn library(name: &str, version: &str) -> FactsBuilder {
    complete(name, version).change(|facts| facts.shipped = false)
}

fn places(bom: &BillOfMaterials) -> Vec<&str> {
    bom.questions
        .iter()
        .filter_map(|open| open.question.as_deref())
        .collect()
}

#[test]
fn a_repository_lock_file_does_not_list_the_content_of_an_image() {
    let image = input_with(
        gateway()
            .files([archive("gateway.iso")])
            .change(|facts| facts.source_in_repository = true),
    );
    let bom = merge(&repository_lock_file(image, "Cargo.lock"));
    assert_eq!(
        bom.asked(),
        [(GATEWAY, &ProgramWithoutPackageList, Some("out/gateway.iso"))]
    );
    assert!(!bom.closure_known);
    assert!(!bom.package(GATEWAY).dependencies_known);
}

#[test]
fn each_image_of_an_output_is_asked() {
    let openssl = complete("openssl", "3.5.9");
    for (name, files, uses_openssl, expected) in [
        (
            "two archives",
            vec![archive("root.squashfs"), archive("initrd.img")],
            false,
            &["out/initrd.img", "out/root.squashfs"][..],
        ),
        (
            "an image next to a program",
            vec![archive("disk.qcow2"), program("bin/run")],
            true,
            &["out/disk.qcow2"],
        ),
        (
            "two container images",
            vec![archive("web.tar.gz"), archive("worker.tar.gz")],
            true,
            &["out/web.tar.gz", "out/worker.tar.gz"],
        ),
        (
            "manual pages",
            vec![archive("share/man/man1/a.gz"), archive("share/info/b.gz")],
            false,
            &[],
        ),
        (
            "one manual page",
            vec![archive("share/man/man1/a.1.gz")],
            false,
            &[],
        ),
        (
            "compressed drivers",
            vec![archive("lib/a.ko.xz"), archive("lib/b.ko.xz")],
            false,
            &[],
        ),
        (
            "an archive next to a program",
            vec![archive("share/fonts.zip"), program("bin/gateway")],
            false,
            &[],
        ),
    ] {
        let mut package = gateway().files(files);
        if uses_openssl {
            package = package.uses(&[&openssl]);
        }
        let bom = merge(&input_of([package, complete("openssl", "3.5.9")]));
        assert_eq!(places(&bom), expected, "{name}");
        assert_eq!(bom.closure_known, expected.is_empty(), "{name}");
    }
}

#[test]
fn a_ticked_library_depends_on_its_references() {
    let zlib = library("zlib", "1.3.1");
    let openssl = library("openssl", "3.5.9").uses(&[&zlib]);
    let linked = ["openssl", "zlib"];
    let input = input_of([linked_gateway(&linked), openssl, zlib]);

    let both = merge_with(&input, &[ticked_libraries(&linked, &linked)]);
    let openssl = both.package("nix:openssl@3.5.9");
    assert_eq!(openssl.depends_on, ["nix:zlib@1.3.1"]);
    assert!(openssl.dependencies_known);

    let one = merge_with(&input, &[ticked_libraries(&linked, &["openssl"])]);
    let openssl = one.package("nix:openssl@3.5.9");
    assert!(openssl.depends_on.is_empty());
    assert!(!openssl.dependencies_known);
}

#[test]
fn an_unread_part_of_a_ticked_library_is_asked() {
    type Change = fn(&mut DerivationFacts);
    let id = "nix:zlib@1.3.1";
    let answers = [ticked_libraries(&["zlib"], &["zlib"])];
    let build = |change: Change| {
        input_of([
            linked_gateway(&["zlib"]),
            library("zlib", "1.3.1").change(change),
        ])
    };
    let read = build(|_| {});
    assert_eq!(merge_with(&read, &answers).questions, []);
    assert!(merge_with(&read, &answers).closure_known);

    let unreadable = build(|facts| facts.unreadable = true);
    let cut_off = build(|facts| facts.read_stopped_at_size_limit = true);
    let skipped = build(|facts| facts.skipped_files = vec!["src/yarn.lock".into()]);
    let mut without_source = read.clone();
    without_source.unavailable_paths = [store_path("zlib-1.3.1-source")].into();
    let with_lock_file = |read| {
        input_of([
            linked_gateway(&["zlib"]),
            library("zlib", "1.3.1").lock("src/yarn.lock", "a", read),
        ])
    };
    for (input, place) in [
        (unreadable, "sources"),
        (cut_off, "out"),
        (skipped, "src/yarn.lock"),
        (without_source, "src"),
        (with_lock_file(Err(NoReader)), "src/yarn.lock"),
    ] {
        let bom = merge_with(&input, &answers);
        let asked: Vec<_> = bom.questions.iter().map(|open| &open.package).collect();
        assert_eq!(asked, [id], "{place}");
        assert_eq!(places(&bom), [place]);
        assert!(!bom.closure_known, "{place}");
        assert!(!bom.package(id).dependencies_known, "{place}");
    }

    let listed = merge_with(&with_lock_file(cargo_lock()), &answers);
    assert_eq!(listed.package(id).depends_on, ["cargo:ring@0.17.8"]);
}

#[test]
fn a_ticked_library_no_cache_has_needs_no_checksum() {
    let mut input = input_of([linked_gateway(&["zlib"]), library("zlib", "1.3.1")]);
    input.unavailable_paths = [store_path("zlib-1.3.1")].into();
    let bom = merge_with(&input, &[ticked_libraries(&["zlib"], &["zlib"])]);
    assert_eq!(bom.questions, []);
    assert!(bom.closure_known);
    assert!(!bom.package("nix:zlib@1.3.1").dependencies_known);
    assert!(bom.package(GATEWAY).dependencies_known);
}

#[test]
fn packages_known_only_by_name_have_unknown_dependencies() {
    let linked = input_with(linked_gateway(&["zlib-1.3.1"]));
    let bom = merge_with(
        &linked,
        &[ticked_libraries(&["zlib-1.3.1"], &["zlib-1.3.1"])],
    );
    assert!(!bom.package("nix:zlib@1.3.1").dependencies_known);
    assert!(bom.package(GATEWAY).dependencies_known);

    let typed = contents_answer(
        PROGRAM,
        Some("2.4.0"),
        json!({"packages": [entry("ring", "0.17.8")]}),
    );
    let bom = merge_with(&input_with(rust_gateway()), &[typed]);
    assert!(!bom.package("cargo:ring@0.17.8").dependencies_known);
    assert!(!bom.package("generic:rust-std@1.99.1").dependencies_known);
    assert!(bom.closure_known);
}

#[test]
fn only_a_format_with_dependencies_makes_them_known() {
    for records_dependencies in [false, true] {
        let read = LockFileReadResult {
            records_dependencies,
            ..listed([entry("ring", "0.17.8")])
        };
        let bom = merge(&input_with(gateway().lock("src/go.sum", "a", Ok(read))));
        assert_eq!(
            bom.package("cargo:ring@0.17.8").dependencies_known,
            records_dependencies
        );
        assert!(bom.closure_known);
    }
    let from_json: LockFileReadResult =
        serde_json::from_value(json!({"packages": []})).expect("result of a reader is valid");
    assert!(!from_json.records_dependencies);
}

#[test]
fn a_list_that_names_an_unlisted_package_is_not_complete() {
    let build = |packages: Vec<LockFilePackage>| {
        let read = LockFileReadResult {
            records_dependencies: true,
            ..listed(packages)
        };
        merge(&input_with(gateway().lock(
            "src/custom.lock",
            "a",
            Ok(read),
        )))
    };
    let bom = build(vec![entry_with_dependencies("rustls", &["ring"])]);
    assert!(!bom.closure_known);
    assert!(!bom.package("cargo:rustls@1.0.0").dependencies_known);

    let two_versions = build(vec![
        entry_with_dependencies("rustls", &["ring"]),
        entry("ring", "0.16.0"),
        entry("ring", "0.17.8"),
    ]);
    assert!(two_versions.closure_known);
    let rustls = two_versions.package("cargo:rustls@1.0.0");
    assert!(!rustls.dependencies_known);
    assert!(rustls.depends_on.is_empty());
}

#[test]
fn a_foreign_package_that_was_not_read_has_no_values_of_the_product() {
    type Change = fn(&mut DerivationFacts);
    let changes: [Change; 7] = [
        |facts| facts.unreadable = true,
        |facts| facts.has_own_pname = true,
        |facts| {
            facts.drv_path = None;
            facts.unreadable = true;
        },
        |facts| {
            facts.source_attributes = [("src".into(), store_path("glibc-source"))].into();
        },
        |facts| {
            facts.drv_path = None;
            facts.source_urls = vec!["https://github.com/gnu/glibc".into()];
        },
        |facts| facts.cpe = Some("cpe:2.3:a:gnu:glibc:2.42:*:*:*:*:*:*:*".into()),
        |facts| facts.purls = vec!["pkg:generic/glibc@2.42".into()],
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let glibc = config_output("glibc")
            .files([program("lib/libc.so")])
            .change(change);
        let version = glibc.derivation.version.clone();
        let id = version.map_or("nix:glibc".into(), |version| format!("nix:glibc@{version}"));
        let bom = merge(&release_input([gateway().uses(&[&glibc]), glibc]));
        let glibc = bom.package(&id);
        assert_eq!(glibc.license, None, "{index}");
        let asked = bom.asked();
        assert!(asked.contains(&(&*id, &MissingLicense, None)));
        let creator = glibc.creator.as_ref().map(|creator| &creator.source);
        assert_ne!(creator, Some(&ValueSource::CompanyConfigBuild), "{index}");
        let creator_asked = asked.contains(&(&*id, &MissingCreator, None));
        assert_eq!(creator_asked, creator.is_none(), "{index}");
    }
}

#[test]
fn a_file_of_the_repository_without_a_derivation_is_own_configuration() {
    let script = PackageFile {
        interpreter: Some("/usr/bin/env".into()),
        ..program("")
    };
    let deploy = config_output("deploy.sh")
        .files([script])
        .change(|facts| facts.drv_path = None);
    let service = config_output("unit-gateway").uses(&[&deploy]);
    let bom = merge(&release_input([
        gateway().uses(&[&service]),
        service,
        deploy,
    ]));
    assert_eq!(bom.questions, []);
    let deploy = bom.package("nix:deploy.sh");
    assert_eq!(
        bom.license_text("nix:deploy.sh").as_deref(),
        Some("LicenseRef-acme-eula")
    );
    assert_eq!(
        bom.creator_contact("nix:deploy.sh"),
        Some("info@acme.example")
    );
    assert_eq!(bom.version_text("nix:deploy.sh"), Some("2.4.0"));
    assert!(deploy.delivered);
    assert!(bom.closure_known);
}

#[test]
fn a_repository_lock_file_adds_nothing_to_a_package_from_elsewhere() {
    let hello = complete("hello", "2.12").files([program("bin/hello")]);
    let own = rust_gateway().change(|facts| facts.source_in_repository = true);
    let mut input = repository_lock_file(input_of([hello, own]), "Cargo.lock");
    let gateway_path = input.derivations[1].store_path.clone();
    let roots = [input.root_paths[0].clone(), gateway_path];
    for root_paths in [roots[..1].to_vec(), roots.to_vec()] {
        input.root_paths = root_paths;
        let bom = merge(&input);
        assert!(bom.package("nix:hello@2.12").depends_on.is_empty());
        assert_eq!(
            bom.package(GATEWAY).depends_on,
            ["cargo:ring@0.17.8", "generic:rust-std@1.99.1"]
        );
        assert_eq!(bom.questions, []);
    }
}

#[test]
fn a_repository_lock_file_belongs_to_the_own_packages_of_its_language() {
    let own = |name: &str, files: Vec<PackageFile>| {
        complete(name, "2.4.0")
            .files(files)
            .change(|facts| facts.source_in_repository = true)
    };
    let gateway = || own("gateway", vec![compiled("bin/gateway", "rustc 1.99.1")]);
    let docs = || own("docs", vec![program("bin/docs")]);
    let cli = || own("cli", vec![compiled("bin/cli", "go 1.25.3")]);
    let of = |ecosystem: &str| {
        Ok(listed([LockFilePackage {
            ecosystem: Some(ecosystem.into()),
            ..entry("ring", "0.17.8")
        }]))
    };
    let all = || vec![gateway(), docs(), cli()];
    for (packages, path, read, owners) in [
        (all(), "Cargo.lock", of("cargo"), &["gateway"][..]),
        (all(), "custom.lock", of("cargo"), &["gateway"]),
        (all(), "go.sum", of("golang"), &["cli"]),
        (all(), "Cargo.lock", Err(TooLarge), &["gateway"]),
        (all(), "package-lock.json", of("npm"), &["docs"]),
        (
            all(),
            "custom.lock",
            Err(NoReader),
            &["gateway", "docs", "cli"],
        ),
        (
            vec![gateway()],
            "package-lock.json",
            of("npm"),
            &["gateway"],
        ),
        (vec![docs()], "Cargo.lock", of("cargo"), &["docs"]),
    ] {
        let mut input = repository_lock_file(input_of(packages), path);
        input.root_paths = input
            .derivations
            .iter()
            .map(|facts| facts.store_path.clone())
            .collect();
        input.lock_packages[0].1 = read.clone();
        let bom = merge(&input);
        let found: Vec<_> = ["gateway", "docs", "cli"]
            .into_iter()
            .filter(|name| {
                let id = format!("nix:{name}@2.4.0");
                bom.packages
                    .iter()
                    .filter(|package| package.id == id)
                    .any(|package| {
                        let is_asked = package.current_texts.contents.contains_key(path);
                        let listed = |id: &String| id.ends_with(":ring@0.17.8");
                        is_asked || package.depends_on.iter().any(listed)
                    })
            })
            .collect();
        assert_eq!(found, owners, "{path} {read:?}");
        let is_listed = bom.ids().iter().any(|id| id.ends_with(":ring@0.17.8"));
        assert_eq!(is_listed, read.is_ok(), "{path}");
    }
}

#[test]
fn only_a_read_lock_file_of_its_language_stands_for_the_list_of_a_program() {
    let npm = LockFilePackage {
        ecosystem: Some("npm".into()),
        ..entry("left-pad", "1.3.0")
    };
    for (name, path, read, is_own_question) in [
        ("an unknown file", "src/custom.lock", Err(NoReader), true),
        (
            "a file that is too large",
            "src/Cargo.lock",
            Err(TooLarge),
            true,
        ),
        ("an empty file", "src/custom.lock", Ok(listed([])), false),
        (
            "another language",
            "src/custom.lock",
            Ok(listed([npm])),
            false,
        ),
    ] {
        let bom = merge(&input_with(rust_gateway().lock(path, "a", read)));
        let mut expected = vec![PROGRAM];
        if is_own_question {
            expected.push(path);
        }
        let mut asked = places(&bom);
        asked.sort_unstable();
        assert_eq!(asked, expected, "{name}");
        assert!(!bom.closure_known, "{name}");
    }
}

#[test]
fn a_repository_lock_file_stands_only_for_programs_built_from_the_repository() {
    for source_in_repository in [false, true] {
        let input = input_with(
            rust_gateway().change(|facts| facts.source_in_repository = source_in_repository),
        );
        let bom = merge(&repository_lock_file(input, "Cargo.lock"));
        assert_eq!(bom.closure_known, source_in_repository);
        let expected: &[&str] = if source_in_repository {
            &[]
        } else {
            &[PROGRAM]
        };
        assert_eq!(places(&bom), expected);
    }
}

#[test]
fn an_empty_lock_file_next_to_a_program_is_no_answer() {
    let use_lock_file = [contents_answer(PROGRAM, None, json!("use_lock_file"))];
    let empty = input_with(rust_gateway().lock("src/custom.lock", "a", Ok(listed([]))));
    assert_eq!(places(&merge_with(&empty, &use_lock_file)), [PROGRAM]);

    let unknown = input_with(rust_gateway().lock("src/custom.lock", "a", Err(NoReader)));
    let bom = merge_with(&unknown, &use_lock_file);
    assert_eq!(places(&bom), ["src/custom.lock"]);
    assert!(!bom.closure_known);
}

#[test]
fn an_unread_list_in_a_program_does_not_hide_its_lock_file() {
    let bom = merge(&input_with(
        rust_gateway()
            .lock("src/Cargo.lock", "a", cargo_lock())
            .lock("out/bin/gateway!/.dep-v0", "b", Err(NoReader)),
    ));
    assert!(bom.ids().contains(&"cargo:ring@0.17.8"));
    assert_eq!(places(&bom), ["out/bin/gateway!/.dep-v0"]);
}

#[test]
fn an_unavailable_output_that_is_not_delivered_leaves_the_closure_unknown() {
    let mut input = input_of([gateway(), library("zlib", "1.3.1")]);
    assert!(merge(&input).closure_known);
    input.unavailable_paths = [store_path("zlib-1.3.1")].into();
    assert!(!merge(&input).closure_known);
}

#[test]
fn an_unread_library_that_is_not_linked_is_no_part_of_the_product() {
    let mut input = input_of([linked_gateway(&["zlib"]), library("zlib", "1.3.1")]);
    input.unavailable_paths = [store_path("zlib-1.3.1"), store_path("zlib-1.3.1-source")].into();
    assert!(!merge(&input).closure_known);
    let not_linked = ticked_libraries(&["zlib"], &[]);
    assert!(merge_with(&input, &[not_linked]).closure_known);
}

#[test]
fn a_lock_file_of_an_unknown_program_leaves_the_closure_unknown() {
    for (path, is_known) in [("src/yarn.lock", false), ("src/flake.lock", true)] {
        for read in [Err(NoReader), cargo_lock()] {
            let mut input = input_with(gateway());
            let place = LockFileAndProgram {
                path: path.into(),
                sha256: "a".into(),
                program_drv_path: Some("/nix/store/unknown.drv".into()),
                ..Default::default()
            };
            input.lock_packages.push((place, read));
            assert_eq!(merge(&input).closure_known, is_known, "{path}");
        }
    }
}

#[test]
fn nothing_delivered_is_not_a_known_closure() {
    assert!(!merge(&MergeSbomInput::default()).closure_known);

    let mut not_shipped = input_with(library("zlib", "1.3.1"));
    for include_build_dependencies in [false, true] {
        not_shipped.include_build_dependencies = include_build_dependencies;
        assert!(!merge(&not_shipped).closure_known);
    }
}

#[test]
fn an_unresolved_interpreter_leaves_the_dependencies_unknown() {
    for (interpreter, is_known) in [
        (
            "/nix/store/0123456789abcdef0123456789abcdef-bash/bin/bash",
            false,
        ),
        ("/usr/bin/env", true),
    ] {
        let script = PackageFile {
            interpreter: Some(interpreter.into()),
            ..program("bin/start")
        };
        let bom = merge(&input_with(gateway().files([script])));
        assert_eq!(bom.package(GATEWAY).dependencies_known, is_known);
        assert!(bom.closure_known);
    }
}

#[test]
fn an_open_contents_question_leaves_the_dependencies_of_every_place_unknown() {
    let lock = |name| complete(name, "2.4.0").lock("src/custom.lock", "a", Err(NoReader));
    let input = input_of([lock("gateway"), lock("worker")]);
    let bom = merge(&input);
    assert_eq!(bom.questions.len(), 1);
    for id in [GATEWAY, "nix:worker@2.4.0"] {
        assert!(!bom.package(id).dependencies_known, "{id}");
    }
    let mut answers = Vec::new();
    let none = json!("lists_no_packages");
    save_answer(&bom, &mut answers, &bom.questions[0], &none);
    let bom = merge_with(&input, &answers);
    for id in [GATEWAY, "nix:worker@2.4.0"] {
        assert!(bom.package(id).dependencies_known, "{id}");
    }
}

#[test]
fn a_shared_question_names_every_package_it_belongs_to() {
    let lock = |name| complete(name, "2.4.0").lock("src/custom.lock", "a", Err(NoReader));
    let second_output = lock("api").change(|facts| facts.store_path = store_path("api-2.4.0-lib"));
    let bom = merge(&input_of([
        lock("worker"),
        lock("gateway"),
        lock("api"),
        second_output,
    ]));
    assert_eq!(bom.questions.len(), 1);
    assert_eq!(bom.questions[0].package, "nix:worker@2.4.0");
    assert_eq!(
        bom.questions[0].other_package_ids,
        ["nix:api@2.4.0", GATEWAY]
    );
}

#[test]
fn equal_questions_about_different_lists_of_one_lock_file_keep_all_packages() {
    let lock = |package: FactsBuilder, listed_name| {
        let read = LockFileReadResult {
            unread_lines: vec![3],
            ..listed([entry(listed_name, "1.0")])
        };
        package.lock("src/Cargo.lock", "a", Ok(read))
    };
    let own_path = |facts: &mut DerivationFacts| {
        facts.store_path = store_path("gateway-2.4.0-lib");
        facts.drv_path = Some(format!("{}.drv", facts.store_path));
    };
    let bom = merge(&input_of([
        lock(gateway().change(own_path), "ring"),
        lock(complete("worker", "2.4.0"), "ring"),
        lock(gateway(), "zlib"),
        lock(complete("api", "2.4.0"), "zlib"),
    ]));
    assert_eq!(bom.questions.len(), 1, "{:?}", bom.questions);
    assert_eq!(bom.questions[0].package, GATEWAY);
    assert_eq!(
        bom.questions[0].other_package_ids,
        ["nix:api@2.4.0", "nix:worker@2.4.0"]
    );
}

#[test]
fn a_shipped_package_with_a_reference_to_an_undelivered_one_leaves_the_closure_unknown() {
    let compiler = library("rustc", "1.99.1");
    let mut input = input_of([gateway().uses(&[&compiler]), compiler]);
    for include_build_dependencies in [false, true] {
        input.include_build_dependencies = include_build_dependencies;
        assert!(!merge(&input).closure_known);
    }
}

#[test]
fn a_static_program_without_known_libraries_is_asked() {
    let static_program = |compiler: Option<&str>| PackageFile {
        static_binary: true,
        compiler: compiler.map(Into::into),
        ..program("bin/gateway")
    };
    for compiler in [None, Some("GCC 16.2.0")] {
        let build = || gateway().files([static_program(compiler)]);
        let bom = merge(&input_with(build()));
        assert_eq!(places(&bom), [PROGRAM]);
        assert!(!bom.closure_known);

        let with_libraries = build().change(|facts| facts.static_packages = vec!["musl".into()]);
        assert_eq!(
            places(&merge(&input_with(with_libraries))),
            ["static-libraries"]
        );
    }
}

#[test]
fn a_build_dependency_has_unknown_dependencies() {
    let mut input = input_of([gateway(), library("rustc", "1.99.1")]);
    input.include_build_dependencies = true;
    let bom = merge(&input);
    assert!(!bom.package("nix:rustc@1.99.1").dependencies_known);
    assert!(bom.closure_known);
}

#[test]
fn a_program_without_a_derivation_is_asked_for_its_content() {
    let script = PackageFile {
        interpreted: true,
        ..program("bin/script")
    };
    for (file, asked) in [
        (program("bin/helper"), true),
        (plain_file("readme"), false),
        (script, false),
    ] {
        let bom = merge(&input_with(
            gateway()
                .files([file])
                .change(|facts| facts.drv_path = None),
        ));
        let expected: &[&str] = if asked { &["out/bin/helper"] } else { &[] };
        assert_eq!(places(&bom), expected);
        assert_eq!(bom.closure_known, !asked);
    }
}

#[test]
fn a_skipped_program_or_archive_named_like_a_license_is_asked() {
    for (skipped, question) in [
        ("out/bin/license-server", ProgramWithoutPackageList),
        ("src/notice.zip", ProgramWithoutPackageList),
        (
            "src/license.lock",
            OpenQuestionKind::FailedLockFile {
                error: "The file remained unread.".into(),
            },
        ),
    ] {
        let bom = merge(&input_with(
            gateway()
                .files([program("bin/license-server")])
                .change(|facts| facts.skipped_files = vec![skipped.into()]),
        ));
        assert_eq!(bom.asked(), [(GATEWAY, &question, Some(skipped))]);
    }
}

#[test]
fn a_skipped_program_can_use_the_lock_file_next_to_it() {
    let input = input_with(
        gateway()
            .files([program("bin/gateway")])
            .change(|facts| facts.skipped_files = vec![PROGRAM.into()])
            .lock("src/custom.lock", "a", cargo_lock()),
    );
    assert_eq!(places(&merge(&input)), [PROGRAM]);
    let use_lock_file = [contents_answer(PROGRAM, None, json!("use_lock_file"))];
    assert_eq!(merge_with(&input, &use_lock_file).questions, []);
}

#[test]
fn an_image_does_not_contain_only_itself() {
    let mut input = input_of([
        gateway().files([archive("gateway.iso")]),
        complete("box", "1.0"),
        library("zlib", "1.3.1"),
    ]);
    input.include_build_dependencies = true;
    let path = |index: usize| input.derivations[index].store_path.clone();
    input.named_package_outputs = [
        ("gateway".into(), vec![path(0)]),
        ("both".into(), vec![path(0), path(1)]),
        ("zlib".into(), vec![path(2)]),
        ("missing".into(), vec![store_path("missing")]),
        ("nothing".into(), vec![]),
    ]
    .into();
    for (name, closes) in [
        ("gateway", false),
        ("both", true),
        ("zlib", false),
        ("missing", false),
        ("nothing", false),
        ("unknown", false),
    ] {
        let value = json!({ "package": name });
        let bom = merge_with(&input, &[contents_answer("out/gateway.iso", None, value)]);
        assert_eq!(bom.closure_known, closes, "{name}");
        let suggested = bom.questions.iter().flat_map(|open| &open.suggestions);
        assert_eq!(suggested.count(), usize::from(!closes), "{name}");
    }
}

#[test]
fn libraries_that_the_server_still_reads_raise_no_question() {
    let reading =
        linked_gateway(&["zlib-1.3.1"]).change(|facts| facts.server_reads_static_libs = true);
    let mut input = input_with(reading);
    input.unavailable_paths = [store_path("zlib-1.3.1")].into();
    let bom = merge(&input);
    assert_eq!(bom.asked(), []);
    assert!(!bom.closure_known);
    assert!(!bom.package(GATEWAY).dependencies_known);
}

#[test]
fn a_static_program_with_a_library_that_is_still_read_needs_no_package_list() {
    let file = PackageFile {
        static_binary: true,
        ..program("bin/gateway")
    };
    let reading = gateway()
        .files([file])
        .change(|facts| facts.server_reads_static_libs = true);
    assert_eq!(merge(&input_with(reading)).asked(), []);
}

#[test]
fn a_library_that_could_not_be_read_is_named_in_the_question() {
    let paths = ["openssl-3.5.1", "zlib-1.3.1"]
        .map(|name| format!("/nix/store/0123456789abcdef0123456789abcdef-{name}"));
    let unread = linked_gateway(&[&paths[0], &paths[1]])
        .change(|facts| facts.unread_static_library_paths = vec![paths[1].clone()]);
    let bom = merge(&input_with(unread));
    assert_eq!(
        bom.questions[0].kind,
        StaticLibrariesLinked {
            libraries: vec!["openssl-3.5.1".into(), "zlib-1.3.1".into()],
            unreadable_libraries: vec!["zlib-1.3.1".into()],
        }
    );
    assert_eq!(bom.questions[0].suggestions, []);
}

#[test]
fn a_library_has_the_same_name_in_every_build() {
    for hash in [
        "0123456789abcdef0123456789abcdef",
        "fedcba9876543210fedcba9876543210",
    ] {
        let path = format!("/nix/store/{hash}-zlib-1.3.1");
        let input = input_with(linked_gateway(&[&path]));
        let bom = merge(&input);
        assert_eq!(
            bom.questions[0].kind,
            StaticLibrariesLinked {
                unreadable_libraries: vec![],
                libraries: vec!["zlib-1.3.1".into()]
            }
        );
        let ticked = ticked_libraries(&["zlib-1.3.1"], &["zlib-1.3.1"]);
        let bom = merge_with(&input, &[ticked]);
        assert_eq!(bom.package("nix:zlib@1.3.1").answer_key, "nix:zlib");
    }
}

#[test]
fn two_builds_of_one_library_are_both_added() {
    let zlib = |hash: &str, license: &str| {
        library("zlib", "1.3.1")
            .nixpkgs_license(license)
            .change(|facts| {
                facts.store_path = format!("/nix/store/{hash}-zlib-1.3.1");
                facts.drv_path = Some(format!("{}.drv", facts.store_path));
            })
    };
    let first = zlib("0123456789abcdef0123456789abcdef", "MIT");
    let second = zlib("fedcba9876543210fedcba9876543210", "Zlib");
    let paths = [first.path(), second.path()];
    let gateway = linked_gateway(&[&paths[0], &paths[1]]);
    let ticked = ticked_libraries(&["zlib-1.3.1"], &["zlib-1.3.1"]);
    let bom = merge_with(&input_of([gateway, first, second]), &[ticked]);
    assert_eq!(bom.package(GATEWAY).depends_on.len(), 2);
}

#[test]
fn a_malformed_list_of_added_packages_is_asked_again() {
    for value in [json!({"name": "ring"}), json!([{"name": ""}])] {
        let added = answer(
            "nix:gateway",
            AnswerField::AddedPackages,
            Some("inside"),
            Some("2.4.0"),
            value.clone(),
        );
        let bom = merge_with(&input_with(gateway()), &[added]);
        assert_eq!(
            bom.asked(),
            [(GATEWAY, &AddedPackagesNeedReview, Some("inside"))]
        );
        assert!(!bom.closure_known);

        let on_product = answer(
            "product",
            AnswerField::AddedPackages,
            Some("inside"),
            None,
            value,
        );
        let bom = merge_with(&input_with(gateway()), &[on_product]);
        assert!(!bom.closure_known);
    }
}

#[test]
fn an_unavailable_output_of_a_package_has_unknown_dependencies() {
    let mut input = input_with(gateway());
    input.unavailable_paths = [store_path("gateway-2.4.0")].into();
    let bom = merge(&input);
    assert_eq!(bom.asked(), [(GATEWAY, &ChecksumUnavailable, Some("out"))]);
    assert!(!bom.package(GATEWAY).dependencies_known);
}
