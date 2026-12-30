/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use super::*;

fn license_file(name: &str) -> LicenseFile {
    LicenseFile {
        path: "src/LICENSE".into(),
        sha256: name.into(),
        detected: None,
    }
}

fn entry_with_license(name: &str, license: Option<&str>) -> LockFilePackage {
    LockFilePackage {
        license: license.map(Into::into),
        license_files: vec![license_file(name)],
        ..entry(name, "1.0.0")
    }
}

fn package(name: &str, license: NixMetaLicense) -> FactsBuilder {
    facts(name, "1.0").change(|facts| {
        facts.nix_license = license;
        facts.license_files.push(license_file(name));
    })
}

fn input() -> MergeSbomInput {
    let known = || NixMetaLicense::Expression(license("MIT"));
    let entries = listed([
        entry_with_license("ring", Some("ISC")),
        entry_with_license("untar", None),
        entry_with_license("blank", Some(" ")),
        entry_with_license("custom", Some("see the license file")),
        entry_with_license("old-slash", Some("MIT/Apache-2.0")),
        entry_with_license("answered-crate", Some("MIT")),
    ]);
    let mut input = input_of([
        package("gateway", known()).lock("src/Cargo.lock", "sha", Ok(entries)),
        package("unfree", NixMetaLicense::NameOnly("unfree".into())),
        package("missing", NixMetaLicense::Missing),
        package("answered", known()),
    ]);
    input.overrides = vec![
        value_answer("nix:answered", AnswerField::License, json!("ISC")),
        value_answer(
            "cargo:answered-crate",
            AnswerField::License,
            json!("Apache-2.0"),
        ),
        value_answer("nix:gateway", AnswerField::Creator, json!("acme")),
    ];
    input
}

#[test]
fn a_package_keeps_the_paths_of_its_own_license_files() {
    let with_files = |name: &str, files: &[(&str, &str)]| {
        facts(name, "1.0").change(|facts| {
            facts.license_files = files
                .iter()
                .map(|&(path, text)| LicenseFile {
                    path: path.into(),
                    sha256: text.into(),
                    detected: None,
                })
                .collect();
        })
    };
    let bom = merge(&input_of([
        with_files("adler", &[("src/LICENSE", "MIT text")]),
        with_files("brotli", &[("src/LICENSE", "Apache text")]),
        with_files(
            "ring",
            &[
                ("src!/ring/LICENSE-MIT", "MIT text"),
                ("src!/ring/LICENSE-APACHE", "Apache text"),
                ("src!/ring/LICENSE-MIT-copy", "MIT text"),
                ("src!/ring/third_party/fiat/LICENSE", "BSD text"),
            ],
        ),
    ]));
    let files: Vec<_> = bom
        .package("nix:ring@1.0")
        .license_files
        .iter()
        .map(|file| (&*file.path, &*file.sha256))
        .collect();
    assert_eq!(
        files,
        [
            ("src!/ring/LICENSE-APACHE", "Apache text"),
            ("src!/ring/LICENSE-MIT", "MIT text"),
        ]
    );
}

#[test]
fn only_license_files_that_can_become_a_suggestion_are_checked() {
    let input = input();
    let checked: Vec<&str> = input
        .collect_license_file_checksums_for_recheck()
        .into_iter()
        .collect();
    assert_eq!(
        checked,
        [
            "answered",
            "answered-crate",
            "blank",
            "custom",
            "missing",
            "unfree",
            "untar"
        ]
    );
}

#[test]
fn detected_licenses_are_added_to_all_files_with_the_same_text() {
    let mut input = input();
    let detected: HashMap<String, (LicenseExpression, f32)> = ["missing", "untar"]
        .map(|name| (name.to_owned(), (license("Zlib"), 0.95)))
        .into();
    input.apply_detected_licenses(&detected);

    let of_lock_file = input.lock_packages[0].1.as_ref().expect("the list is read");
    let files = input
        .derivations
        .iter()
        .flat_map(|facts| &facts.license_files)
        .chain(
            of_lock_file
                .packages
                .iter()
                .flat_map(|package| &package.license_files),
        );
    let found: Vec<&str> = files
        .filter(|file| file.detected == Some((license("Zlib"), 0.95)))
        .map(|file| file.sha256.as_str())
        .collect();
    assert_eq!(found, ["missing", "untar"]);
}
