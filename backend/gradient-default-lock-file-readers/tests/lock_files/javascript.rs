/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;

#[test]
fn package_lock_v3_reads_the_license_field_and_skips_dev_packages() {
    let read = read("package-lock.json", fixture!("npm/package-lock.json"));
    assert_eq!(
        names_and_versions(&read),
        [
            "async@2.6.4",
            "debug@4.4.3",
            "lodash.groupby@4.6.0",
            "lodash@4.18.1",
            "microee@0.0.6",
            "minilog@3.1.0",
            "ms@2.1.3",
            "simple-git@1.132.0",
            "tabtab@0.0.2",
        ]
    );
    assert!(read.records_dependencies);
    assert_eq!(
        package(&read, "async@2.6.4"),
        &LockFilePackage {
            ecosystem: Some("npm".into()),
            name: "async".into(),
            version: "2.6.4".into(),
            license: Some("MIT".into()),
            source: Some("https://registry.npmjs.org/async/-/async-2.6.4.tgz".into()),
            checksum: Some(
                "sha512:9b3a3975f258c009f6f4f7a2274cefc13a34e338fc1c3263d0c9fc4c3eec9e8eead76a6b75b9dab0a2478649b67352e0ae1949d2d79a79af3ceb4a318b9d6618"
                    .into()
            ),
            dependencies: vec!["lodash@4.18.1".into()],
            ..Default::default()
        }
    );
    assert_eq!(
        package(&read, "tabtab@0.0.2").source.as_deref(),
        Some(
            "git+ssh://git@github.com/mixu/node-tabtab.git@94af2b878b174527b6636aec88acd46979247755"
        )
    );
}

const NESTED_PACKAGE_LOCK: &str = r#"{
  "name": "app",
  "lockfileVersion": 3,
  "packages": {
    "": { "name": "app", "version": "1.0.0", "workspaces": ["packages/*"] },
    "packages/ui": {
      "name": "@app/ui",
      "version": "1.0.0",
      "dependencies": { "ms": "^1.0.0" }
    },
    "packages/ui/node_modules/ms": { "version": "1.0.0", "peerDependencies": { "debug": "*", "react": "*" } },
    "node_modules/@app/ui": { "resolved": "packages/ui", "link": true },
    "node_modules/debug": { "version": "4.4.3", "dependencies": { "ms": "^2.1.3" } },
    "node_modules/ms": { "version": "2.0.0" },
    "node_modules/debug/node_modules/ms": { "version": "2.1.3" },
    "node_modules/debug/node_modules/deep": {
      "version": "3.0.0",
      "dependencies": { "ms": "*", "top": "*", "missing": "*" },
      "optionalDependencies": { "also-missing": "*" }
    },
    "node_modules/top": {
      "name": "@real/top",
      "version": "5.0.0",
      "devOptional": true,
      "license": { "type": "ISC" },
      "dependencies": { "ms": "*", "tool": "*" }
    },
    "node_modules/tool": { "version": "9.0.0", "dev": true },
    "node_modules/": { "version": "1.0.0" }
  }
}"#;

#[test]
fn a_nested_node_modules_entry_resolves_to_the_nearest_version() {
    let read = read("package-lock.json", NESTED_PACKAGE_LOCK);
    assert_eq!(
        names_and_versions(&read),
        [
            "@real/top@5.0.0",
            "debug@4.4.3",
            "deep@3.0.0",
            "ms@1.0.0",
            "ms@2.0.0",
            "ms@2.1.3",
        ]
    );
    assert_eq!(package(&read, "debug@4.4.3").dependencies, ["ms@2.1.3"]);
    let deep = package(&read, "deep@3.0.0");
    assert_eq!(
        deep.dependencies,
        ["@real/top@5.0.0", "missing", "ms@2.1.3"]
    );
    assert_eq!(deep.optional_dependencies, Vec::<String>::new());
    let top = package(&read, "@real/top@5.0.0");
    assert_eq!(top.dependencies, ["ms@2.0.0"]);
    assert_eq!(top.license.as_deref(), Some("ISC"));
    let nested_in_own_package = package(&read, "ms@1.0.0");
    assert_eq!(nested_in_own_package.dependencies, Vec::<String>::new());
    assert_eq!(nested_in_own_package.optional_dependencies, ["debug@4.4.3"]);
    assert_eq!(read.unread_lines, [29]);
}

#[test]
fn package_lock_v1_is_an_error() {
    let error = try_read(
        "package-lock.json",
        r#"{"lockfileVersion": 1, "dependencies": {}}"#,
    )
    .unwrap_err();
    assert!(error.contains('1'), "{error}");
}

#[test]
fn yarn_classic() {
    let read = read("yarn.lock", fixture!("yarn_classic/yarn.lock"));
    assert_eq!(read.packages.len(), 26);
    assert!(read.records_dependencies);
    assert_eq!(read.unread_lines, Vec::<u32>::new());
    assert_eq!(
        package(&read, "bl@4.1.0"),
        &LockFilePackage {
            ecosystem: Some("npm".into()),
            name: "bl".into(),
            version: "4.1.0".into(),
            source: Some("https://registry.yarnpkg.com/bl/-/bl-4.1.0.tgz".into()),
            checksum: Some(
                "sha512:d56d3b70cf604ba0dc2e97ab65f1528fe6d62ed68f1923875a13e21b35e6bd525b44b746f36b07fca9fc12d5b556a595039e0029fda1e64e416e721bc05de1eb"
                    .into()
            ),
            dependencies: vec![
                "buffer@5.7.1".into(),
                "inherits@2.0.4".into(),
                "readable-stream@3.6.2".into(),
            ],
            ..Default::default()
        }
    );
    let string_width: Vec<&String> = package(&read, "@isaacs/cliui@8.0.2")
        .dependencies
        .iter()
        .filter(|name| name.starts_with("string-width"))
        .collect();
    assert_eq!(string_width, ["string-width@4.2.3", "string-width@5.1.2"]);
}

#[test]
fn yarn_classic_reads_git_packages_and_reports_unknown_lines() {
    let read = read(
        "yarn.lock",
        "# yarn lockfile v1\n\n\
         \"a@>=1, <2\", a@^1.2.0:\n  version \"1.2.3\"\n  resolved \"https://codeload.example/a.tgz#0123456789abcdef0123456789abcdef01234567\"\n  strange \"x\"\n\
         \"b@git+https://github.com/acme/b.git\":\n  version \"0.1.0\"\n  resolved \"git+https://github.com/acme/b.git#94af2b878b174527b6636aec88acd46979247755\"\n  dependencies:\n    a \">=1, <2\"\n    gone \"^1.0.0\"\n  optionalDependencies:\n    a \"^1.2.0\"\n    other-gone \"^1.0.0\"\n\
         ???\n\
         \"c@file:./c\":\n  version \"1.0.0\"\n",
    );
    assert_eq!(names_and_versions(&read), ["a@1.2.3", "b@0.1.0"]);
    let a = package(&read, "a@1.2.3");
    assert_eq!(a.source.as_deref(), Some("https://codeload.example/a.tgz"));
    assert_eq!(
        a.checksum.as_deref(),
        Some("sha1:0123456789abcdef0123456789abcdef01234567")
    );
    let b = package(&read, "b@0.1.0");
    assert_eq!(
        b.source.as_deref(),
        Some("git+https://github.com/acme/b.git@94af2b878b174527b6636aec88acd46979247755")
    );
    assert_eq!(b.checksum, None);
    assert_eq!(b.dependencies, ["a@1.2.3", "gone"]);
    assert_eq!(b.optional_dependencies, Vec::<String>::new());
    assert_eq!(read.unread_lines, [6, 16]);
}

#[test]
fn yarn_berry() {
    let read = read("yarn.lock", fixture!("yarn_berry/yarn.lock"));
    assert_eq!(
        names_and_versions(&read),
        [
            "@pdf-lib/standard-fonts@1.0.0",
            "fsevents@2.3.2",
            "fsevents@2.3.3",
            "graceful-fs@4.2.11",
            "jsonfile@6.2.1",
            "pako@0.2.9",
            "pako@1.0.11",
            "pako@2.1.0",
            "rxjs@7.8.2",
            "tslib@1.14.1",
            "tslib@2.8.1",
            "universalify@2.0.1",
        ]
    );
    assert!(read.records_dependencies);
    assert_eq!(read.unread_lines, Vec::<u32>::new());
    assert_eq!(
        package(&read, "jsonfile@6.2.1"),
        &LockFilePackage {
            ecosystem: Some("npm".into()),
            name: "jsonfile".into(),
            version: "6.2.1".into(),
            dependencies: vec!["universalify@2.0.1".into()],
            optional_dependencies: vec!["graceful-fs@4.2.11".into()],
            ..Default::default()
        }
    );
    assert_eq!(
        package(&read, "@pdf-lib/standard-fonts@1.0.0").dependencies,
        ["pako@1.0.11"]
    );
    assert_eq!(package(&read, "fsevents@2.3.3").dependencies, ["node-gyp"]);
}

#[test]
fn yarn_berry_reads_git_packages_and_older_ranges() {
    let read = read(
        "yarn.lock",
        r#"__metadata:
  version: 6

"a@npm:^1.0.0":
  version: 1.2.0
  resolution: "a@npm:1.2.0"
  dependencies:
    b: "acme/b#main"
    c: ^2.0.0
  linkType: hard

"b@acme/b#main":
  version: 0.1.0
  resolution: "b@https://github.com/acme/b.git#commit=94af2b878b174527b6636aec88acd46979247755"
  linkType: hard

"c@npm:^2.0.0":
  version: 2.0.1
  resolution: "c@npm:2.0.1"
  linkType: hard

"d@npm:^1.0.0":
  version: 1.0.0
"#,
    );
    assert_eq!(names_and_versions(&read), ["a@1.2.0", "b@0.1.0", "c@2.0.1"]);
    assert_eq!(
        package(&read, "a@1.2.0").dependencies,
        ["b@0.1.0", "c@2.0.1"]
    );
    assert_eq!(
        package(&read, "b@0.1.0").source.as_deref(),
        Some("git+https://github.com/acme/b.git@94af2b878b174527b6636aec88acd46979247755")
    );
    assert_eq!(read.unread_lines, [22]);
}

#[test]
fn pnpm_v6() {
    let read = read("pnpm-lock.yaml", fixture!("pnpm_v6/pnpm-lock.yaml"));
    assert_eq!(
        names_and_versions(&read),
        [
            "node-addon-api@7.1.1",
            "node-addon-api@8.1.0",
            "node-gyp-build@4.8.2",
            "tree-sitter@0.21.1",
        ]
    );
    assert!(read.records_dependencies);
    assert_eq!(
        package(&read, "tree-sitter@0.21.1"),
        &LockFilePackage {
            ecosystem: Some("npm".into()),
            name: "tree-sitter".into(),
            version: "0.21.1".into(),
            checksum: Some(
                "sha512:eddc6803a918bed816c3cd36eb9332a89964465e326b02233bb4b9322832b6310b917e377d5d96b005f3b0d7ceeec0693cf085e46a74f97cc79340f02c2ab7c5"
                    .into()
            ),
            dependencies: vec!["node-addon-api@8.1.0".into(), "node-gyp-build@4.8.2".into()],
            ..Default::default()
        }
    );
}

#[test]
fn pnpm_v9() {
    let read = read("pnpm-lock.yaml", fixture!("pnpm_v9/pnpm-lock.yaml"));
    assert_eq!(
        names_and_versions(&read),
        [
            "@angular/common@22.2.3",
            "@angular/compiler@22.2.3",
            "@angular/core@22.2.3",
            "d3-array@2.12.1",
            "d3-path@1.0.9",
            "d3-sankey@0.12.3",
            "d3-shape@1.3.7",
            "echarts@6.1.0",
            "internmap@1.0.1",
            "rxjs@7.8.2",
            "tslib@2.3.0",
            "tslib@2.8.1",
            "zrender@6.1.0",
        ]
    );
    assert!(read.records_dependencies);
    assert_eq!(
        package(&read, "@angular/core@22.2.3"),
        &LockFilePackage {
            ecosystem: Some("npm".into()),
            name: "@angular/core".into(),
            version: "22.2.3".into(),
            checksum: Some(
                "sha512:a689daac5ac066c3eeb53fa1b51b773c49a4b76fc807b0f2ac1cb67f8f2cc6c231dd903ac70d3d8b61ce101a3e541a6194de81ff29caf6afa8d381cf85d27e75"
                    .into()
            ),
            dependencies: vec!["rxjs@7.8.2".into(), "tslib@2.8.1".into()],
            optional_dependencies: vec!["@angular/compiler@22.2.3".into()],
            ..Default::default()
        }
    );
    assert_eq!(
        package(&read, "echarts@6.1.0").dependencies,
        ["tslib@2.3.0", "zrender@6.1.0"]
    );
}

#[test]
fn pnpm_reads_aliases_git_packages_and_several_documents() {
    let read = read(
        "pnpm-lock.yaml",
        r#"---
lockfileVersion: '9.0'
importers:
  .:
    packageManagerDependencies:
      pnpm: {specifier: 11.0.0, version: 11.0.0}
packages:
  pnpm@11.0.0:
    resolution: {integrity: broken}
snapshots:
  pnpm@11.0.0: {}
---
lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      width: {specifier: 'npm:string-width@^4.2.0', version: string-width@4.2.3}
      b: {specifier: github:acme/b, version: https://codeload.github.com/acme/b/tar.gz/94af2b8}
      ui: {specifier: workspace:*, version: link:packages/ui}
packages:
  b@https://codeload.github.com/acme/b/tar.gz/94af2b8:
    resolution: {tarball: https://codeload.github.com/acme/b/tar.gz/94af2b8}
    version: 0.1.0
  string-width@4.2.3:
    resolution: {integrity: broken}
  strange:
    resolution: {integrity: broken}
snapshots:
  b@https://codeload.github.com/acme/b/tar.gz/94af2b8:
    dependencies:
      other: string-width@4.2.3
      gone: 1.0.0
  string-width@4.2.3: {}
  strange: {}
"#,
    );
    assert_eq!(names_and_versions(&read), ["b@0.1.0", "string-width@4.2.3"]);
    let b = package(&read, "b@0.1.0");
    assert_eq!(b.dependencies, ["gone", "string-width@4.2.3"]);
    assert_eq!(
        b.source.as_deref(),
        Some("https://codeload.github.com/acme/b/tar.gz/94af2b8")
    );
    assert_eq!(read.unread_lines, [26]);
}

#[test]
fn an_unknown_pnpm_version_is_an_error() {
    for version in ["5.4", "'10.0'"] {
        let error =
            try_read("pnpm-lock.yaml", &format!("lockfileVersion: {version}\n")).unwrap_err();
        assert!(error.contains(version.trim_matches('\'')), "{error}");
    }
}

#[test]
fn optional_names_outside_the_folder_tree_match_no_other_package() {
    let read = read(
        "package-lock.json",
        r#"{
  "lockfileVersion": 3,
  "packages": {
    "": { "workspaces": ["packages/*"] },
    "node_modules/eslint-plugin-prettier": {
      "version": "5.5.5",
      "dependencies": { "synckit": "^0.11.12" },
      "optionalDependencies": { "eslint-config-prettier": "*" },
      "peerDependencies": { "eslint-config-prettier": ">= 7.0.0 <10.0.0 || >=10.1.0", "prettier": ">=3.0.0" },
      "peerDependenciesMeta": { "eslint-config-prettier": { "optional": true } }
    },
    "node_modules/prettier": { "version": "3.0.3" },
    "packages/eslint-plugin": { "name": "@acme/eslint-plugin", "version": "1.0.0" },
    "packages/eslint-plugin/node_modules/eslint-config-prettier": { "version": "8.10.0" }
  }
}"#,
    );
    let plugin = package(&read, "eslint-plugin-prettier@5.5.5");
    assert_eq!(plugin.dependencies, ["synckit"]);
    assert_eq!(plugin.optional_dependencies, ["prettier@3.0.3"]);
}

#[test]
fn package_lock_without_packages_is_an_error() {
    for text in [
        r#"{"lockfileVersion": 2, "dependencies": {"a": {"version": "1.0.0"}}}"#,
        r#"{"lockfileVersion": 3, "packages": []}"#,
    ] {
        let error = try_read("package-lock.json", text).unwrap_err();
        assert!(error.contains("`packages`"), "{error}");
    }
}

#[test]
fn yarn_berry_reads_keys_longer_than_yaml_allows() {
    let text = fixture!("yarn_berry_long_key/yarn.lock");
    let found = read("yarn.lock", text);
    assert_eq!(
        names_and_versions(&found),
        [
            "fs.realpath@1.0.0",
            "glob@7.1.4",
            "inherits@2.0.1",
            "inherits@2.0.4",
            "path-is-absolute@1.0.1",
            "path-parse@1.0.7",
            "resolve@1.22.0",
            "supports-preserve-symlinks-flag@1.0.0",
        ]
    );
    assert_eq!(
        package(&found, "resolve@1.22.0").dependencies,
        [
            "is-core-module",
            "path-parse@1.0.7",
            "supports-preserve-symlinks-flag@1.0.0"
        ]
    );
    assert_eq!(found.unread_lines, Vec::<u32>::new());

    let line_count = u32::try_from(text.lines().count()).unwrap();
    let with_unread_key = format!("{text}\n\"strange@npm:1\":\n  version: 1\n");
    assert_eq!(
        read("yarn.lock", &with_unread_key).unread_lines,
        [line_count + 2]
    );
    let broken = format!("{text}\n\"strange@npm:1\":\n  a: b: c\n");
    let error = try_read("yarn.lock", &broken).unwrap_err();
    let line = format!("line {}: ", line_count + 3);
    assert!(error.starts_with(&line), "{error}");
}

#[test]
fn yarn_berry_finds_ranges_that_look_like_numbers() {
    let found = read("yarn.lock", fixture!("yarn_berry_long_key/yarn.lock"));
    let glob = package(&found, "glob@7.1.4");
    assert!(glob.dependencies.contains(&"inherits@2.0.4".to_owned()));

    let found = read(
        "yarn.lock",
        r#"__metadata:
  version: 6

"a@npm:^1.0.0":
  version: 1.0
  resolution: "a@npm:1.0"
  dependencies:
    b: 2.0
    c: 1.10
  dependenciesMeta:
    c:
      optional: true

"b@npm:2":
  version: 2.9.0
  resolution: "b@npm:2.9.0"

"b@npm:2.0":
  version: 2.0.7
  resolution: "b@npm:2.0.7"

"c@npm:1.1":
  version: 1.1.0
  resolution: "c@npm:1.1.0"

"c@npm:1.10":
  version: 1.10.0
  resolution: "c@npm:1.10.0"
"#,
    );
    let a = package(&found, "a@1.0");
    assert_eq!(a.dependencies, ["b@2.0.7"]);
    assert_eq!(a.optional_dependencies, ["c@1.10.0"]);
}

#[test]
fn yarn_berry_finds_packages_replaced_by_a_resolution() {
    let read = read("yarn.lock", fixture!("yarn_berry_alias/yarn.lock"));
    let needed = &package(&read, "glob@10.4.5").dependencies;
    assert!(
        needed.contains(&"@gitlab/noop@1.0.1".to_owned()),
        "{needed:?}"
    );
    assert!(!needed.contains(&"jackspeak".to_owned()), "{needed:?}");
}

#[test]
fn yarn_classic_guesses_no_version_for_a_range_without_an_entry() {
    let read = read(
        "yarn.lock",
        "a@^1.0.0:\n  version \"1.0.0\"\n\na@^2.0.0:\n  version \"2.0.0\"\n\n\
         b@^1.0.0:\n  version \"1.0.0\"\n  dependencies:\n    a \"^3.0.0\"\n",
    );
    assert_eq!(package(&read, "b@1.0.0").dependencies, ["a"]);
}

#[test]
fn yarn_classic_keeps_archives_from_the_repository() {
    let read = read(
        "yarn.lock",
        "\"foo@file:./vendor/foo-1.0.0.tgz\":\n  version \"1.0.0\"\n  resolved \"file:./vendor/foo-1.0.0.tgz#0123456789abcdef0123456789abcdef01234567\"\n\n\
         \"bar@file:./vendor/bar\":\n  version \"1.0.0\"\n",
    );
    assert_eq!(names_and_versions(&read), ["foo@1.0.0"]);
    let foo = package(&read, "foo@1.0.0");
    assert_eq!(foo.source.as_deref(), Some("file:./vendor/foo-1.0.0.tgz"));
    assert_eq!(
        foo.checksum.as_deref(),
        Some("sha1:0123456789abcdef0123456789abcdef01234567")
    );
}

#[test]
fn yarn_classic_reads_linked_folders_with_an_empty_uid() {
    let read = read(
        "yarn.lock",
        "\"eslint-plugin-react-internal@link:./scripts/eslint-rules\":\n  version \"0.0.0\"\n  uid \"\"\n",
    );
    assert_eq!(names_and_versions(&read), Vec::<String>::new());
    assert_eq!(read.unread_lines, Vec::<u32>::new());
}

#[test]
fn yarn_berry_keeps_archives_from_the_repository() {
    let found = read("yarn.lock", fixture!("yarn_berry_archives/yarn.lock"));
    assert_eq!(
        names_and_versions(&found),
        [
            "fixture-api@1.0.0",
            "fixture-api@2.0.0",
            "fixture-plugin@1.0.0"
        ]
    );
    assert_eq!(
        package(&found, "fixture-api@1.0.0").source.as_deref(),
        Some("file:/private/tmp/rules-js-peers-yksk9c1f/archives/fixture-api-1.0.0.tgz")
    );

    let found = read(
        "yarn.lock",
        r#"__metadata:
  version: 8

"foo@file:./vendor/foo-1.0.0.tar.gz::locator=app%40workspace%3A.":
  version: 1.0.0
  resolution: "foo@file:./vendor/foo-1.0.0.tar.gz#./vendor/foo-1.0.0.tar.gz::hash=a5965a&locator=app%40workspace%3A."
  linkType: hard

"foo@npm:^2.0.0":
  version: 2.0.0
  resolution: "foo@npm:2.0.0"

"bar@file:./vendor/bar::locator=app%40workspace%3A.":
  version: 1.0.0
  resolution: "bar@file:./vendor/bar#./vendor/bar::hash=a5965a&locator=app%40workspace%3A."
  linkType: hard

"user@npm:^1.0.0":
  version: 1.0.0
  resolution: "user@npm:1.0.0"
  dependencies:
    foo: "file:./vendor/foo-1.0.0.tar.gz"
"#,
    );
    assert_eq!(
        names_and_versions(&found),
        ["foo@1.0.0", "foo@2.0.0", "user@1.0.0"]
    );
    assert_eq!(package(&found, "user@1.0.0").dependencies, ["foo@1.0.0"]);
}

#[test]
fn yarn_classic_reads_git_addresses_without_the_git_ending() {
    let found = read("yarn.lock", fixture!("yarn_classic_git/yarn.lock"));
    let assertions = package(&found, "bats-assert@2.0.0");
    assert_eq!(assertions.checksum, None);
    assert_eq!(
        assertions.source.as_deref(),
        Some(
            "git+https://github.com/bats-core/bats-assert@4bdd58d3fbcdce3209033d44d884e87add1d8405"
        )
    );
    let found = read(
        "yarn.lock",
        "a@1:\n  version \"1.0.0\"\n  resolved \"https://github.com/acme/a/archive/v1.tar.gz#0123456789abcdef0123456789abcdef01234567\"\n",
    );
    let archive = package(&found, "a@1.0.0");
    assert_eq!(
        archive.source.as_deref(),
        Some("https://github.com/acme/a/archive/v1.tar.gz")
    );
    assert!(archive.checksum.is_some());
}

#[test]
fn a_yarn_berry_file_without_a_table_is_an_error() {
    for text in ["__metadata foo\n", "- a\n---\n__metadata\n"] {
        assert!(try_read("yarn.lock", text).is_err(), "{text}");
    }
}

#[test]
fn pnpm_13_is_an_error_with_the_version() {
    let read = try_read("pnpm-lock.yaml", fixture!("pnpm_v13/pnpm-lock.yaml"));
    assert_eq!(
        read.unwrap_err(),
        "unsupported version of the lock file format: 13.0"
    );
}

#[test]
fn an_unknown_pnpm_version_is_named_before_the_nesting_limit() {
    let text = format!("lockfileVersion: 5.4\nx:\n{}", "  a: [\n".repeat(2_000));
    assert_eq!(
        try_read("pnpm-lock.yaml", &text).unwrap_err(),
        "unsupported version of the lock file format: 5.4"
    );
}

#[test]
fn a_pnpm_file_without_packages_is_not_silently_empty() {
    let error = try_read(
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\npackage: {a@1.0.0: {}}\n",
    )
    .unwrap_err();
    assert!(error.contains("`packages`"), "{error}");
    let only_own_folders = read(
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\nsettings: {autoInstallPeers: true}\nimporters:\n  .: {}\n",
    );
    assert_eq!(only_own_folders.packages.len(), 0);
    let without_snapshots = read(
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\npackages:\n  a@1.0.0:\n    resolution: {integrity: broken}\n",
    );
    assert_eq!(without_snapshots.unread_lines, [3]);
}
