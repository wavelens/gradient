/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::{Duration, Instant};

use super::*;

const MIT_TEXT: &str = include_str!("../../../fixtures/licenses/mit-acme.txt");

fn entry(ecosystem: &str, name: &str, version: &str) -> LockFilePackage {
    LockFilePackage {
        ecosystem: Some(ecosystem.into()),
        name: name.into(),
        version: version.into(),
        ..Default::default()
    }
}

fn joined<const N: usize>(
    mut packages: [LockFilePackage; N],
    texts: &[(&str, &str)],
) -> [LockFilePackage; N] {
    let texts: Vec<(String, Vec<u8>)> = texts
        .iter()
        .map(|(path, text)| ((*path).to_owned(), text.as_bytes().to_vec()))
        .collect();
    join_vendored_sources_to_packages(&mut packages, &texts);
    packages
}

fn license_paths(package: &LockFilePackage) -> Vec<&str> {
    let files = package.license_files.iter();
    files.map(|file| file.path.as_str()).collect()
}

fn cargo_toml(name: &str, version: &str) -> String {
    format!(
        "[package]\nname = \"{name}\"\nversion = \"{version}\"\nlicense = \"MIT\"\nauthors = [\"A <a@example.org>\"]\nrepository = \"https://github.com/a/{name}\"\n"
    )
}

#[test]
fn ring_gets_license_file_author_and_repository_of_its_folder() {
    let [ring, other] = joined(
        [
            entry("cargo", "ring", "0.17.8"),
            entry("cargo", "ring", "0.16.20"),
        ],
        &[
            (
                "cargoDeps/source-registry-0/ring-0.17.8/Cargo.toml",
                &cargo_toml("ring", "0.17.8"),
            ),
            ("cargoDeps/source-registry-0/ring-0.17.8/LICENSE", MIT_TEXT),
            (
                "cargoDeps/source-registry-0/ring-0.17.8/src/LICENSE-other-bits",
                "other",
            ),
        ],
    );
    assert_eq!(ring.license.as_deref(), Some("MIT"));
    assert_eq!(ring.author.as_deref(), Some("A <a@example.org>"));
    assert_eq!(
        ring.repository.as_deref(),
        Some("https://github.com/a/ring")
    );
    assert_eq!(
        license_paths(&ring),
        [
            "cargoDeps/source-registry-0/ring-0.17.8/LICENSE",
            "cargoDeps/source-registry-0/ring-0.17.8/src/LICENSE-other-bits",
        ]
    );
    assert_eq!(ring.license_files[0].sha256.len(), 64);
    assert_eq!(other, entry("cargo", "ring", "0.16.20"));
}

#[test]
fn an_npm_tarball_in_the_cache_is_joined_by_its_package_json() {
    let folder = "npmDeps/_cacache/content-v2/sha512/ab/cd/ef!/package";
    let mut lodash = entry("npm", "lodash", "4.18.1");
    lodash.license = Some("from the lock file".into());
    let [lodash] = joined(
        [lodash],
        &[
            (
                &format!("{folder}/package.json"),
                r#"{"name": "lodash", "version": "4.18.1", "license": "MIT", "repository": "lodash/lodash"}"#,
            ),
            (&format!("{folder}/LICENSE"), MIT_TEXT),
            (
                &format!("{folder}/test/package.json"),
                r#"{"private": true}"#,
            ),
            (&format!("{folder}/test/LICENSE"), "test"),
        ],
    );
    assert_eq!(lodash.license.as_deref(), Some("from the lock file"));
    assert_eq!(
        lodash.repository.as_deref(),
        Some("https://github.com/lodash/lodash")
    );
    assert_eq!(
        license_paths(&lodash),
        [
            format!("{folder}/LICENSE"),
            format!("{folder}/test/LICENSE")
        ]
    );
}

#[test]
fn a_go_module_is_joined_by_its_folder() {
    let [cobra, lib, yaml] = joined(
        [
            entry("golang", "github.com/spf13/cobra", "v1.9.1"),
            entry("golang", "github.com/acme/lib/v2", "v2.0.0"),
            entry("golang", "gopkg.in/yaml.v3", "v3.0.1"),
        ],
        &[
            ("goModules/github.com/spf13/cobra/LICENSE.txt", MIT_TEXT),
            ("goModules/github.com/spf13/LICENSE", "of nobody"),
            ("src/vendor/github.com/acme/lib/v2/internal/LICENSE", "text"),
            ("src.zip!/gopkg.in/yaml.v3@v3.0.1/LICENSE", MIT_TEXT),
        ],
    );
    assert_eq!(
        license_paths(&cobra),
        ["goModules/github.com/spf13/cobra/LICENSE.txt"]
    );
    assert_eq!(
        license_paths(&lib),
        ["src/vendor/github.com/acme/lib/v2/internal/LICENSE"]
    );
    assert_eq!(
        license_paths(&yaml),
        ["src.zip!/gopkg.in/yaml.v3@v3.0.1/LICENSE"]
    );
}

#[test]
fn a_crate_in_its_own_store_path_is_joined_by_its_cargo_toml() {
    let [ring] = joined(
        [entry("cargo", "ring", "0.17.8")],
        &[
            ("cargoVendorDir/Cargo.toml", &cargo_toml("ring", "0.17.8")),
            ("cargoVendorDir/LICENSE", MIT_TEXT),
        ],
    );
    assert_eq!(ring.license.as_deref(), Some("MIT"));
    assert_eq!(license_paths(&ring), ["cargoVendorDir/LICENSE"]);
}

#[test]
fn the_folder_name_replaces_a_version_from_the_workspace() {
    let [core] = joined(
        [entry("cargo", "app-core", "1.2.0")],
        &[
            (
                "cargoDeps/app-core-1.2.0/Cargo.toml",
                "[package]\nname = \"app-core\"\nversion.workspace = true\nlicense = \"MIT\"\n",
            ),
            ("cargoDeps/app-core-1.2.0/COPYING", "text"),
        ],
    );
    assert_eq!(core.license.as_deref(), Some("MIT"));
    assert_eq!(license_paths(&core), ["cargoDeps/app-core-1.2.0/COPYING"]);
}

#[test]
fn a_manifest_of_another_ecosystem_is_not_joined() {
    let [cargo] = joined(
        [entry("cargo", "ms", "1.0.0")],
        &[(
            "src/node_modules/ms/package.json",
            r#"{"name": "ms", "version": "1.0.0", "license": "MIT"}"#,
        )],
    );
    assert_eq!(cargo, entry("cargo", "ms", "1.0.0"));
}

#[test]
fn many_license_files_are_joined_in_time() {
    let mut packages: Vec<LockFilePackage> = (0..50_000)
        .map(|number| entry("cargo", &format!("p{number}"), "1.0.0"))
        .collect();
    let deep_folder = "a/".repeat(2_000);
    let texts: Vec<(String, Vec<u8>)> = (0..50_000)
        .flat_map(|number| {
            let folder = format!("cargoDeps/p{number}-1.0.0");
            [
                (
                    format!("{folder}/Cargo.toml"),
                    cargo_toml(&format!("p{number}"), "1.0.0").into_bytes(),
                ),
                (format!("{folder}/LICENSE"), MIT_TEXT.as_bytes().to_vec()),
            ]
        })
        .chain((0..2_000).map(|number| (format!("src/{deep_folder}{number}/LICENSE"), Vec::new())))
        .collect();
    let start = Instant::now();
    join_vendored_sources_to_packages(&mut packages, &texts);
    let taken = start.elapsed();
    assert!(taken < Duration::from_secs(40), "{taken:?}");
    assert!(
        packages
            .iter()
            .all(|package| package.license_files.len() == 1)
    );
}

#[test]
fn a_license_file_beside_the_manifest_of_another_package_has_no_owner() {
    let folder = "cargoDeps/ring-0.17.8";
    let [ring] = joined(
        [entry("cargo", "ring", "0.17.8")],
        &[
            (
                &format!("{folder}/Cargo.toml"),
                &cargo_toml("ring", "0.17.8"),
            ),
            (&format!("{folder}/LICENSE"), MIT_TEXT),
            (
                &format!("{folder}/third_party/fiat/Cargo.toml"),
                &cargo_toml("fiat-crypto", "0.2.9"),
            ),
            (&format!("{folder}/third_party/fiat/LICENSE"), "other"),
            (&format!("{folder}/third_party/fiat/src/LICENSE"), "other"),
            (
                &format!("{folder}/fuzz/Cargo.toml"),
                "[package]\nname = \"ring\"\nversion = \"0.0.0\"\n",
            ),
            (&format!("{folder}/fuzz/LICENSE"), "same name"),
        ],
    );
    assert_eq!(
        license_paths(&ring),
        [
            format!("{folder}/LICENSE"),
            format!("{folder}/fuzz/LICENSE")
        ]
    );
}

#[test]
fn a_nested_manifest_of_another_ecosystem_does_not_take_license_files() {
    let folder = "cargoDeps/libgit2-sys-0.18.8";
    let nested_package = "{\"name\": \"libgit2\", \"version\": \"1.9.2\"}";
    let [libgit2_sys] = joined(
        [entry("cargo", "libgit2-sys", "0.18.8")],
        &[
            (
                &format!("{folder}/Cargo.toml"),
                &cargo_toml("libgit2-sys", "0.18.8"),
            ),
            (&format!("{folder}/libgit2/package.json"), nested_package),
            (&format!("{folder}/libgit2/COPYING"), "text of libgit2"),
            (&format!("{folder}/libgit2/deps/zlib/LICENSE"), "zlib"),
            (
                &format!("{folder}/libgit2/fuzz/Cargo.toml"),
                &cargo_toml("libgit2-fuzz", "0.1.0"),
            ),
            (&format!("{folder}/libgit2/fuzz/LICENSE"), "other"),
        ],
    );
    assert_eq!(
        license_paths(&libgit2_sys),
        [
            format!("{folder}/libgit2/COPYING"),
            format!("{folder}/libgit2/deps/zlib/LICENSE"),
        ]
    );
}

#[test]
fn the_manifest_closest_to_the_root_describes_the_package() {
    let copy = "[package]\nname = \"ring\"\nversion = \"0.17.8\"\nauthors = [\"Copy\"]\nlicense = \"ISC\"\n";
    let [ring] = joined(
        [entry("cargo", "ring", "0.17.8")],
        &[
            ("cargoDeps/ring-0.17.8/.test/copy/Cargo.toml", copy),
            (
                "cargoDeps/ring-0.17.8/Cargo.toml",
                &cargo_toml("ring", "0.17.8"),
            ),
        ],
    );
    assert_eq!(ring.license.as_deref(), Some("MIT"));
    assert_eq!(ring.author.as_deref(), Some("A <a@example.org>"));
}

#[test]
fn a_go_module_replaced_by_a_fork_is_joined_by_the_folder_of_the_old_name() {
    let modules = "# github.com/old/lib v1.0.0 => github.com/fork/lib v1.1.0\n\
                   ## explicit\ngithub.com/old/lib\n\
                   # github.com/other/lib v1.0.0\ngithub.com/other/lib\n";
    for folder in ["goModules", "src/vendor"] {
        let [fork, other] = joined(
            [
                entry("golang", "github.com/fork/lib", "v1.1.0"),
                entry("golang", "github.com/other/lib", "v1.0.0"),
            ],
            &[
                (&format!("{folder}/github.com/old/lib/LICENSE"), MIT_TEXT),
                (&format!("{folder}/github.com/other/lib/LICENSE"), MIT_TEXT),
                (&format!("{folder}/modules.txt"), modules),
            ],
        );
        assert_eq!(
            license_paths(&fork),
            [format!("{folder}/github.com/old/lib/LICENSE")]
        );
        assert_eq!(
            license_paths(&other),
            [format!("{folder}/github.com/other/lib/LICENSE")]
        );
    }
}

#[test]
fn code_is_no_license_file_and_the_unlicense_is_one() {
    let folder = "cargoDeps/spdx-0.10.6";
    let files = [
        "UNLICENSE",
        "LICENSE-MIT",
        "license.md",
        "COPYING.LESSER",
        "LICENSE-2.0.txt",
        "LICENSES/GPL-3.0-only.txt",
        "src/license.rs",
        "src/licenses.json",
        "tests/license_test.py",
    ];
    let paths: Vec<String> = files.map(|file| format!("{folder}/{file}")).to_vec();
    let mut packages = [entry("cargo", "spdx", "0.10.6")];
    let mut texts = vec![(
        format!("{folder}/Cargo.toml"),
        cargo_toml("spdx", "0.10.6").into_bytes(),
    )];
    texts.extend(paths.iter().map(|path| (path.clone(), b"text".to_vec())));
    join_vendored_sources_to_packages(&mut packages, &texts);
    assert_eq!(license_paths(&packages[0]), paths[..6]);
}
