/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;

const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

#[test]
fn cargo_lock_v4() {
    let read = read("Cargo.lock", fixture!("cargo/Cargo.lock"));
    assert_eq!(read.packages.len(), 48);
    assert!(read.records_dependencies);
    assert_eq!(read.unread_lines, Vec::<u32>::new());
    assert_eq!(
        package(&read, "ring@0.17.14"),
        &LockFilePackage {
            ecosystem: Some("cargo".into()),
            name: "ring".into(),
            version: "0.17.14".into(),
            source: Some(CRATES_IO.into()),
            checksum: Some(
                "sha256:a4689e6c2294d81e88dc6261c768b63bc4fcdb852be6d1352498b114f61383b7".into()
            ),
            dependencies: vec![
                "cc@1.12.0".into(),
                "cfg-if@1.0.5".into(),
                "getrandom@0.2.17".into(),
                "libc@0.2.191".into(),
                "untrusted@0.9.0".into(),
                "windows-sys@0.52.0".into(),
            ],
            ..Default::default()
        }
    );
}

#[test]
fn cargo_lock_v1_keeps_checksums_and_sources_apart_from_the_packages() {
    let read = read(
        "Cargo.lock",
        r#"
[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "ring 0.17.8 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "cc"
version = "1.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "ring"
version = "0.17.8"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = [
 "cc 1.1.0 (registry+https://github.com/rust-lang/crates.io-index)",
 "patched 0.3.0 (git+https://github.com/acme/patched?rev=3f9c1aa)",
]

[[package]]
name = "patched"
version = "0.3.0"
source = "git+https://github.com/acme/patched?rev=3f9c1aa#3f9c1aa7d1e2b3c4d5e6f708192a3b4c5d6e7f80"

[metadata]
"checksum cc 1.1.0 (registry+https://github.com/rust-lang/crates.io-index)" = "1111111111111111111111111111111111111111111111111111111111111111"
"checksum patched 0.3.0 (git+https://github.com/acme/patched?rev=3f9c1aa)" = "<none>"
"#,
    );
    assert_eq!(
        names_and_versions(&read),
        ["cc@1.1.0", "patched@0.3.0", "ring@0.17.8"]
    );
    assert_eq!(
        package(&read, "ring@0.17.8").dependencies,
        ["cc@1.1.0", "patched@0.3.0"]
    );
    assert_eq!(
        package(&read, "cc@1.1.0").checksum,
        Some(format!("sha256:{}", "1".repeat(64)))
    );
    let patched = package(&read, "patched@0.3.0");
    assert_eq!(patched.checksum, None);
    assert_eq!(
        patched.source.as_deref(),
        Some("git+https://github.com/acme/patched@3f9c1aa7d1e2b3c4d5e6f708192a3b4c5d6e7f80")
    );
}

#[test]
fn a_path_crate_that_replaces_a_registry_crate_stays_in_the_list() {
    let read = read(
        "Cargo.lock",
        r#"
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["ring"]

[[package]]
name = "ring"
version = "0.17.8"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = ["patched"]

[[package]]
name = "patched"
version = "0.3.0"
dependencies = ["patched-core"]

[[package]]
name = "patched-core"
version = "0.3.0"
"#,
    );
    assert_eq!(
        names_and_versions(&read),
        ["patched-core@0.3.0", "patched@0.3.0", "ring@0.17.8"]
    );
    assert_eq!(package(&read, "patched@0.3.0").source, None);
}

#[test]
fn an_unknown_cargo_lock_version_is_an_error() {
    let error = try_read("Cargo.lock", "version = 9\n").unwrap_err();
    assert!(error.contains('9'), "{error}");
}

#[test]
fn cargo_auditable_json() {
    let read = read("rg!/.dep-v0", fixture!("cargo_auditable/ripgrep.json"));
    assert_eq!(read.packages.len(), 37);
    assert!(read.records_dependencies);
    assert_eq!(
        package(&read, "bstr@1.14.0"),
        &LockFilePackage {
            ecosystem: Some("cargo".into()),
            name: "bstr".into(),
            version: "1.14.0".into(),
            source: Some(CRATES_IO.into()),
            dependencies: vec![
                "memchr@2.8.3".into(),
                "regex-automata@0.4.19".into(),
                "serde_core@1.0.229".into(),
            ],
            ..Default::default()
        }
    );
    let names = names_and_versions(&read);
    assert!(
        !names.iter().any(|name| name.starts_with("grep")),
        "{names:?}"
    );
}

#[test]
fn a_dependency_outside_the_auditable_list_is_an_error() {
    let list =
        r#"{"packages":[{"name":"a","version":"1.0.0","source":"crates.io","dependencies":[7]}]}"#;
    assert!(try_read(".dep-v0", list).unwrap_err().contains('7'));
}

#[test]
fn go_build_info_text() {
    let read = read("loki!/.go.buildinfo", fixture!("go/loki-canary.buildinfo"));
    assert_eq!(read.unread_lines, Vec::<u32>::new());
    assert!(!read.records_dependencies);
    assert_eq!(
        names_and_versions(&read),
        [
            "github.com/grafana/jsonparser@v0.0.0-20250909130937-5f438463be34",
            "github.com/grafana/loki/pkg/push@v0.0.0-20250630054201-94c0ba7b0952",
            "github.com/grafana/memberlist@v0.3.1-0.20260921102813-8c522db348af",
            "github.com/grafana/pyroscope-go/godeltaprof@v0.1.12",
            "github.com/grafana/regexp@v0.0.0-20250905093917-f7b3be9d1853",
            "github.com/hashicorp/golang-lru/v2@v2.0.7",
        ]
    );
}

#[test]
fn go_build_info_keeps_the_checksum_and_reports_unknown_lines() {
    let read = read(
        ".go.buildinfo",
        "path\tacme.example/app\nmod\tacme.example/app\t(devel)\t\ndep\tgithub.com/spf13/cobra\tv1.9.1\th1:ABC=\nnew\tthing\ndep\tacme.example/lib\t(devel)\t\ndep\tbroken\n",
    );
    assert_eq!(
        read.packages,
        [LockFilePackage {
            ecosystem: Some("golang".into()),
            name: "github.com/spf13/cobra".into(),
            version: "v1.9.1".into(),
            checksum: Some("h1:ABC=".into()),
            ..Default::default()
        }]
    );
    assert_eq!(read.unread_lines, [4, 6]);
}

#[test]
fn go_build_info_names_the_local_folder_that_replaced_a_module() {
    let read = read(
        ".go.buildinfo",
        "dep\tgithub.com/a/local\tv1.0.0\th1:ABC=\n=>\t./local\t(devel)\t\n\
         dep\tgithub.com/a/old\tv1.0.0\n=>\tgithub.com/b/new\tv1.1.0\th1:DEF=\n",
    );
    assert_eq!(
        names_and_versions(&read),
        ["github.com/a/local@v1.0.0", "github.com/b/new@v1.1.0"]
    );
    let local = &read.packages[0];
    assert_eq!(local.source.as_deref(), Some("./local"));
    assert_eq!(local.checksum, None);
    assert_eq!(read.packages[1].source, None);
}

#[test]
fn modules_txt() {
    let read = read("vendor/modules.txt", fixture!("go/modules.txt"));
    assert_eq!(read.packages.len(), 7);
    assert_eq!(read.unread_lines, Vec::<u32>::new());
    assert!(!read.records_dependencies);
    assert_eq!(
        package(&read, "github.com/avast/retry-go@v2.4.2+incompatible"),
        &LockFilePackage {
            ecosystem: Some("golang".into()),
            name: "github.com/avast/retry-go".into(),
            version: "v2.4.2+incompatible".into(),
            ..Default::default()
        }
    );
}

#[test]
fn modules_txt_uses_the_replacement_of_a_module() {
    let read = read(
        "modules.txt",
        "# github.com/a/old v1.0.0 => github.com/b/new v1.1.0\n## explicit; go 1.20\ngithub.com/a/old\n\
         # github.com/a/local v1.0.0 => ./local\ngithub.com/a/local\n\
         # github.com/a/unused v1.0.0\n## explicit\n\
         # github.com/a/old => github.com/b/new v1.1.0\n\
         ## workspace\n= what\n",
    );
    assert_eq!(
        names_and_versions(&read),
        ["github.com/a/local@v1.0.0", "github.com/b/new@v1.1.0"]
    );
    assert_eq!(read.packages[0].source.as_deref(), Some("./local"));
    assert_eq!(read.packages[1].source, None);
    assert_eq!(read.unread_lines, [10]);
}

#[test]
fn go_sum_lists_only_modules_whose_files_were_downloaded() {
    let read = read(
        "go.sum",
        "github.com/spf13/cobra v1.9.1 h1:ABC=\ngithub.com/spf13/cobra v1.9.1/go.mod h1:DEF=\n\
         github.com/spf13/pflag v1.0.6/go.mod h1:GHI=\nbroken\n",
    );
    assert_eq!(names_and_versions(&read), ["github.com/spf13/cobra@v1.9.1"]);
    assert_eq!(read.packages[0].checksum.as_deref(), Some("h1:ABC="));
    assert_eq!(read.unread_lines, [4]);
}

#[test]
fn go_build_info_reads_the_indented_lines_of_go_version() {
    let read = read(
        ".go.buildinfo",
        "\tpath\tacme.example/app\n\tdep\tgithub.com/old/lib\tv1.0.0\n\t=>\tgithub.com/fork/lib\tv1.1.0\th1:ABC=\n\t\tdep\tgithub.com/a/b\tv1.0.0\n\n",
    );
    assert_eq!(names_and_versions(&read), ["github.com/fork/lib@v1.1.0"]);
    assert_eq!(read.unread_lines, [4]);
}
