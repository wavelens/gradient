/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use proptest::prelude::*;

use super::*;
use crate::lock_files::LockColumn::{
    Checksum, Creator, Ignore, License, Name, NameAndVersion, Source, Version,
};

const CUSTOM: &str = "# acme lock v2\nring | 0.17.8 | ISC | https://crates.example/ring\n  -> cc\ncc | 1.1.0 | MIT |\nbroken line\n";
const REPEATED_TEXT_BYTES: usize = 1024 * 1024;
const DPKG_LIST: &str = "\
Desired=Unknown/Install/Remove/Purge/Hold
| Status=Not/Inst/Conf-files/Unpacked/halF-conf/Half-inst/trig-aWait/Trig-pend
|/ Err?=(none)/Reinst-required (Status,Err: uppercase=bad)
||/ Name           Version         Architecture Description
+++-==============-===============-============-=================
ii  adduser        3.134           all          add and remove users
ii  bash           5.2.15-2+b2     amd64        GNU Bourne Again SHell
";
const CONDA_LIST: &str = "\
# packages in environment at /opt/conda:
#
# Name                    Version                   Build  Channel
_libgcc_mutex             0.1                 conda_forge    conda-forge
ca-certificates           2024.2.2             hbcca054_0    conda-forge
";
const CARGO_TREE: &str = "\
app v0.1.0 (/home/a/app)
├── ring v0.17.8
│   └── cc v1.1.0
├── serde v1.0.200
└── toml v0.8.12
";
const NUGET_LIST: &str = "\
Project 'App' has the following package references
   [net8.0]:
   Top-level Package      Requested   Resolved
   > Newtonsoft.Json      13.0.3      13.0.3
   > Serilog              3.1.1       3.1.1
";
const LICENSE_CHECKER: &str = "\
\"module name\",\"license\",\"repository\"
\"lodash@4.17.21\",\"MIT\",\"https://github.com/lodash/lodash\"
\"@babel/core@7.24.0\",\"MIT\",\"https://github.com/babel/babel\"
";
const MARKDOWN_TABLE: &str = "\
# Third party software

| Package | Version | License |
|---------|---------|---------|
| ring    | 0.17.8  | ISC     |
| cc      | 1.1.0   | MIT     |
";
const RPM_LIST: &str = "\
bash-5.2.26-1.fc40.x86_64
less-643-4.fc40.x86_64
java-17-openjdk-headless-17.0.11.0.9-1.fc40.x86_64
tzdata-2024a-5.fc40.noarch
";

fn text_separator(separator: &str) -> ColumnSeparator {
    ColumnSeparator::Text(separator.to_owned())
}

fn settings(separator: ColumnSeparator, columns: &[LockColumn]) -> TextLockFile {
    TextLockFile {
        separator,
        columns: columns.to_vec(),
        comment_prefixes: vec!["#".to_owned()],
        dependency_line_prefix: Some("->".to_owned()),
        ecosystem: None,
        without_versions: false,
    }
}

fn joined(separator: &str) -> LockColumn {
    NameAndVersion {
        separator: separator.to_owned(),
    }
}

fn read_with(settings: &TextLockFile, text: &str) -> LockFileReadResult {
    settings.parse("custom.lock", text.as_bytes()).unwrap()
}

fn guess_and_read(text: &str) -> (TextLockFile, LockFileReadResult) {
    let guess = guess_text_lock_file(text.as_bytes());
    let read = guess
        .parse("custom.lock", text.as_bytes())
        .unwrap_or_else(|error| panic!("{error} {guess:?}"));
    (guess, read)
}

#[test]
fn columns_are_read() {
    let settings = settings(text_separator("|"), &[Name, Version, License, Source]);
    let read = read_with(&settings, CUSTOM);
    assert_eq!(names_and_versions(&read), ["cc@1.1.0", "ring@0.17.8"]);
    let ring = package(&read, "ring@0.17.8");
    assert_eq!(ring.dependencies, ["cc"]);
    assert_eq!(ring.license.as_deref(), Some("ISC"));
    assert_eq!(ring.source.as_deref(), Some("https://crates.example/ring"));
    let cc = package(&read, "cc@1.1.0");
    assert_eq!(cc.source, None);
    assert_eq!(cc.license.as_deref(), Some("MIT"));
    assert_eq!(read.unread_lines, [5]);
    assert!(!read.records_dependencies);
    assert!(!read.has_no_versions);
}

#[test]
fn every_kind_of_column_is_read() {
    let mut settings = settings(
        text_separator(";"),
        &[Ignore, joined("@"), Creator, Checksum, License],
    );
    settings.ecosystem = Some("cargo".to_owned());
    let digest = "ab".repeat(32);
    let text = format!(
        "1; ring@0.17.8; Brian Smith <brian@example.org>; sha256:{digest}; \"Apache-2.0; ISC\"\n2;cc@1;-;{};MIT\n",
        digest.to_uppercase()
    );
    let read = read_with(&settings, &text);
    assert_eq!(read.unread_lines.len(), 0);
    let ring = package(&read, "ring@0.17.8");
    assert_eq!(
        ring.author.as_deref(),
        Some("Brian Smith <brian@example.org>")
    );
    assert_eq!(ring.checksum, Some(format!("sha256:{digest}")));
    assert_eq!(ring.license.as_deref(), Some("Apache-2.0; ISC"));
    assert_eq!(ring.ecosystem.as_deref(), Some("cargo"));
    let cc = package(&read, "cc@1");
    assert_eq!(cc.author, None);
    assert_eq!(cc.checksum, Some(format!("sha256:{digest}")));
}

#[test]
fn a_file_without_name_column_is_an_error() {
    for columns in [&[][..], &[Version], &[Ignore, Ignore]] {
        let settings = settings(ColumnSeparator::Whitespace, columns);
        assert_eq!(
            settings
                .parse("custom.lock", b"ring 1\n")
                .unwrap_err()
                .to_string(),
            "Choose which column is the name."
        );
    }
}

#[test]
fn without_version_column() {
    let mut settings = settings(ColumnSeparator::Whitespace, &[Name]);
    let text = b"ring\nopenssl\n";
    assert_eq!(
        settings.parse("custom.lock", text).unwrap_err().to_string(),
        "Choose which column is the version."
    );
    settings.without_versions = true;
    let read = settings.parse("custom.lock", text).unwrap();
    assert_eq!(names_and_versions(&read), ["openssl@", "ring@"]);
    assert!(read.has_no_versions);
    assert_eq!(read.unread_lines.len(), 0);
}

#[test]
fn empty_separators_and_too_many_columns_are_errors() {
    let empty = settings(text_separator(""), &[Name, Version]);
    assert!(empty.parse("a", b"a 1").is_err());
    let empty = settings(ColumnSeparator::Whitespace, &[joined("")]);
    assert!(empty.parse("a", b"a 1").is_err());
    let many = settings(ColumnSeparator::Whitespace, &vec![Name; 200]);
    assert!(many.parse("a", b"a 1").is_err());
}

#[test]
fn name_and_version_in_one_column() {
    let settings = settings(ColumnSeparator::Whitespace, &[joined("@")]);
    let read = read_with(&settings, "ring@0.17.8\n@scope/x@1.0\n@scope/y\nring\n");
    assert_eq!(names_and_versions(&read), ["@scope/x@1.0", "ring@0.17.8"]);
    assert_eq!(read.unread_lines, [3, 4]);
}

#[test]
fn windows_line_ends_and_a_byte_order_mark_are_ignored() {
    let settings = settings(text_separator("|"), &[Name, Version, License, Source]);
    let windows = format!("\u{feff}{}", CUSTOM.replace('\n', "\r\n"));
    assert_eq!(read_with(&settings, &windows), read_with(&settings, CUSTOM));
    assert_eq!(
        guess_text_lock_file(windows.as_bytes()),
        guess_text_lock_file(CUSTOM.as_bytes())
    );
}

#[test]
fn a_file_that_is_no_text_names_the_line() {
    let settings = settings(ColumnSeparator::Whitespace, &[Name, Version]);
    assert_eq!(
        settings
            .parse("a", b"ring 1\ncc \xff\n")
            .unwrap_err()
            .to_string(),
        "line 2: the text is not valid UTF-8"
    );
}

#[test]
fn an_empty_version_cell_stays_and_a_missing_cell_does_not() {
    let settings = settings(text_separator(","), &[Name, Version, License]);
    let read = read_with(&settings, "ring,,ISC\ncc\n,1.0\nlibc,1.0,MIT,extra words\n");
    assert_eq!(names_and_versions(&read), ["libc@1.0", "ring@"]);
    assert_eq!(read.unread_lines, [2, 3]);
}

#[test]
fn more_cells_than_columns_are_unread() {
    let settings = settings(ColumnSeparator::Whitespace, &[Name, Version]);
    let read = read_with(&settings, "ring 0.17.8 ISC\ncc 1.1.0 # a comment\n");
    assert_eq!(names_and_versions(&read), ["cc@1.1.0"]);
    assert_eq!(read.unread_lines, [1]);
}

#[test]
fn dependency_lines_name_packages_with_and_without_version() {
    let settings = settings(ColumnSeparator::Whitespace, &[Name, Version]);
    let text = "app 1.0\n -> cc 1.1.0, libc (>= 0.2)\n -> old@1.0 7zip missing\ncc 1.1.0\nlibc 0.2\nold 1.0\nold 2.0\n7zip 24.1\n";
    let read = read_with(&settings, text);
    let app = package(&read, "app@1.0");
    assert_eq!(
        app.dependencies,
        ["7zip", "cc", "libc", "missing", "old@1.0"]
    );
    assert!(read.records_dependencies);
    assert_eq!(read.unread_lines.len(), 0);
}

#[test]
fn a_dependency_with_a_space_in_its_name_is_found() {
    let settings = settings(text_separator("|"), &[Name, Version]);
    let read = read_with(&settings, "app|1\n-> My Library | cc\nMy Library|2\ncc|3\n");
    assert_eq!(package(&read, "app@1").dependencies, ["My Library", "cc"]);
}

#[test]
fn a_dependency_line_without_a_package_above_is_unread() {
    let settings = settings(ColumnSeparator::Whitespace, &[Name, Version]);
    let read = read_with(&settings, "-> cc\nring 1 2 3\n-> cc\ncc 1\n");
    assert_eq!(read.unread_lines, [1, 2, 3]);
    assert_eq!(package(&read, "cc@1").dependencies.len(), 0);
}

#[test]
fn indented_lines_can_be_dependencies() {
    let mut settings = settings(text_separator("="), &[Name, Version]);
    settings.dependency_line_prefix = Some("  ".to_owned());
    let read = read_with(&settings, "ring = 0.17.8\n    cc\n cc = 1.1.0\n");
    assert_eq!(package(&read, "ring@0.17.8").dependencies, ["cc"]);
    assert_eq!(package(&read, "cc@1.1.0").dependencies.len(), 0);
}

#[test]
fn a_header_row_is_no_package() {
    let columns = [Name, Version, License];
    for text in [
        "Package | Version | License\n--------|---------|--------\nring | 1.0 | ISC\n",
        "name|version|\nring|1.0|ISC\n",
    ] {
        let read = read_with(&settings(text_separator("|"), &columns), text);
        assert_eq!(names_and_versions(&read), ["ring@1.0"], "{text}");
        assert_eq!(read.unread_lines.len(), 0, "{text}");
    }
    let package_called_name = read_with(&settings(text_separator("|"), &columns), "name|1.0\n");
    assert_eq!(names_and_versions(&package_called_name), ["name@1.0"]);
}

#[test]
fn settings_are_stored_as_json() {
    let mut settings = settings(text_separator("|"), &[joined("@"), License]);
    settings.ecosystem = Some("cargo".to_owned());
    let json = serde_json::to_value(&settings).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "separator": {"text": "|"},
            "columns": [{"name_and_version": {"separator": "@"}}, "license"],
            "comment_prefixes": ["#"],
            "dependency_line_prefix": "->",
            "ecosystem": "cargo",
            "without_versions": false,
        })
    );
    assert_eq!(
        serde_json::from_value::<TextLockFile>(json).unwrap(),
        settings
    );
    let short = serde_json::json!({"separator": "whitespace", "columns": ["name", "version"]});
    let short: TextLockFile = serde_json::from_value(short).unwrap();
    assert_eq!(short.separator, ColumnSeparator::Whitespace);
    assert_eq!(short.dependency_line_prefix, None);
}

#[test]
fn the_guess_finds_separator_comment_and_name_and_version() {
    let guess = guess_text_lock_file(CUSTOM.as_bytes());
    assert_eq!(
        guess,
        settings(text_separator("|"), &[Name, Version, License, Source])
    );
}

#[test]
fn the_guess_reads_ordinary_files() {
    let digest = "0".repeat(64);
    let with_checksum = format!("ring 0.17.8 {digest}\ncc 1.1.0 {digest}\n");
    for (text, separator, columns) in [
        (
            "ring 0.17.8\ncc    1.1.0\n",
            ColumnSeparator::Whitespace,
            vec![Name, Version],
        ),
        (
            "ring\t0.17.8\ncc\t1.1.0\n",
            text_separator("\t"),
            vec![Name, Version],
        ),
        (
            "ring\t\t0.17.8\nlong-name\t1.1.0\n",
            ColumnSeparator::Whitespace,
            vec![Name, Version],
        ),
        (
            "ring,0.17.8,ISC\ncc,1.1.0,MIT\n",
            text_separator(","),
            vec![Name, Version, License],
        ),
        (
            "ring;0.17.8\ncc;1.1.0\n",
            text_separator(";"),
            vec![Name, Version],
        ),
        (
            "ring==0.17.8\ncc==1.1.0\n",
            text_separator("=="),
            vec![Name, Version],
        ),
        (
            "ring = \"0.17.8\"\ncc = \"v1.1.0\"\n",
            text_separator("="),
            vec![Name, Version],
        ),
        (
            "ring: 0.17.8\ncc: 1.1.0\n",
            text_separator(":"),
            vec![Name, Version],
        ),
        (
            "ring@0.17.8\n@scope/x@1.0\n",
            ColumnSeparator::Whitespace,
            vec![joined("@")],
        ),
        (
            "com.google:guava:31.0=classpath\norg.example:a:1.0=classpath\n",
            text_separator("="),
            vec![joined(":"), Ignore],
        ),
        (
            "0.17.8 ring\n1.1.0 cc\n",
            ColumnSeparator::Whitespace,
            vec![Version, Name],
        ),
        (
            &with_checksum,
            ColumnSeparator::Whitespace,
            vec![Name, Version, Checksum],
        ),
        (
            "ring 0.17.8 Apache-2.0 AND ISC\ncc 1.1.0 MIT\nlibc 1 MIT\n",
            ColumnSeparator::Whitespace,
            vec![Name, Version, License],
        ),
        (
            "ring 0.17.8 fast crypto\ncc 1.1.0 calls a compiler\n",
            ColumnSeparator::Whitespace,
            vec![Name, Version, Ignore],
        ),
        (
            "- ring 0.17.8\n- cc 1.1.0\n",
            ColumnSeparator::Whitespace,
            vec![Ignore, Name, Version],
        ),
        (
            "| ring | 0.17.8 |\n| cc | 1.1.0 |\n",
            text_separator("|"),
            vec![Ignore, Name, Version],
        ),
    ] {
        let (guess, read) = guess_and_read(text);
        assert_eq!(guess.separator, separator, "{text}");
        assert_eq!(guess.columns, columns, "{text}");
        assert_eq!(read.unread_lines.len(), 0, "{text}");
        assert_eq!(read.packages.len(), text.lines().count(), "{text}");
        assert!(!guess.without_versions, "{text}");
    }
}

#[test]
fn the_guess_uses_a_header_row() {
    for text in [
        "Version;Package;Supplier;Hash;Notes\nmain;ring;Acme;x;y\n1.1.0;cc;Acme;x;y\n",
        "// version;name;creator;checksum;notes\nmain;ring;Acme;x;y\n1.1.0;cc;Acme;x;y\n",
    ] {
        let (guess, read) = guess_and_read(text);
        assert_eq!(
            guess.columns,
            [Version, Name, Creator, Checksum, Ignore],
            "{text}"
        );
        assert_eq!(guess.separator, text_separator(";"));
        assert_eq!(names_and_versions(&read), ["cc@1.1.0", "ring@main"]);
    }
    let (_, read) = guess_and_read("Name Version\n---- -------\nring 0.17.8\n");
    assert_eq!(names_and_versions(&read), ["ring@0.17.8"]);
}

#[test]
fn the_guess_finds_comments_and_dependency_lines() {
    let (guess, read) = guess_and_read("// lock\nring 1.0\n  - cc\n  - libc\ncc 1.1\nlibc 0.2\n");
    assert_eq!(guess.comment_prefixes, ["//"]);
    assert_eq!(guess.dependency_line_prefix.as_deref(), Some("-"));
    assert_eq!(package(&read, "ring@1.0").dependencies, ["cc", "libc"]);

    let (guess, read) = guess_and_read("ring 1.0\n    cc\ncc 1.1\n");
    assert_eq!(guess.dependency_line_prefix.as_deref(), Some("    "));
    assert_eq!(package(&read, "ring@1.0").dependencies, ["cc"]);

    let guess = guess_text_lock_file(b"ring 1.0\ncc 1.1\n");
    assert_eq!(guess.comment_prefixes, ["#"]);
    assert_eq!(guess.dependency_line_prefix, None);
}

#[test]
fn the_guess_for_a_list_of_names_has_no_versions() {
    for text in ["ring\ncc\nopenssl\n", "Package\nring\ncc\nopenssl\n"] {
        let (guess, read) = guess_and_read(text);
        assert!(guess.without_versions);
        assert_eq!(names_and_versions(&read), ["cc@", "openssl@", "ring@"]);
        assert!(read.has_no_versions);
    }
}

#[test]
fn a_guess_that_finds_nothing_asks_for_the_name_column() {
    for text in [
        "",
        "# only a comment\n",
        "some words that say little\nand more\n",
    ] {
        let guess = guess_text_lock_file(text.as_bytes());
        assert_eq!(
            guess
                .parse("custom.lock", text.as_bytes())
                .unwrap_err()
                .to_string(),
            "Choose which column is the name.",
            "{text}"
        );
    }
}

#[test]
fn the_guess_reads_no_wrong_packages_from_lists_of_people_and_tools() {
    let ignored = vec![Ignore];
    let cases = [
        (
            "ring-0.17.8\nopenssl-sys-0.9.102\nfoo-1.0-rc1\n",
            vec![joined("-")],
            "foo@1.0-rc1 openssl-sys@0.9.102 ring@0.17.8",
            vec![],
        ),
        (
            "zlib/1.2.13\nopenssl/3.2.1\n",
            vec![joined("/")],
            "openssl@3.2.1 zlib@1.2.13",
            vec![],
        ),
        (
            RPM_LIST,
            vec![joined("-")],
            "bash@5.2.26-1.fc40.x86_64 java-17-openjdk-headless@17.0.11.0.9-1.fc40.x86_64 less@643-4.fc40.x86_64 tzdata@2024a-5.fc40.noarch",
            vec![],
        ),
        (
            "musl-1.2.4-r2\nca-certificates-bundle-20230506-r0\nlibcrypto3-3.1.4-r5\n",
            vec![joined("-")],
            "ca-certificates-bundle@20230506-r0 libcrypto3@3.1.4-r5 musl@1.2.4-r2",
            vec![],
        ),
        (
            "app-arch/bzip2-1.0.8-r4\nsys-libs/zlib-1.3.1\n",
            vec![joined("-")],
            "app-arch/bzip2@1.0.8-r4 sys-libs/zlib@1.3.1",
            vec![],
        ),
        (
            "bash,gnu,5.2.15\nlibacme.so,acme,1.0.2\ncurl,haxx,8.5.0\n",
            vec![Ignore, Ignore, Version],
            "",
            vec![],
        ),
        (
            "npm,react,18.2.0,MIT\nnpm,lodash,4.17.21,MIT\n",
            vec![Ignore, Name, Version, License],
            "lodash@4.17.21 react@18.2.0",
            vec![],
        ),
        (
            "acme ring 0.17.8\nacme cc 1.1.0\n",
            vec![Ignore, Name, Version],
            "cc@1.1.0 ring@0.17.8",
            vec![],
        ),
        (
            DPKG_LIST,
            vec![Ignore, Name, Version, Ignore],
            "adduser@3.134 bash@5.2.15-2+b2",
            vec![1, 2, 3],
        ),
        (
            "ii  adduser 3.134 all add and remove users\nii  bash 5.2.15-2+b2 amd64 GNU Bourne Again SHell\n",
            vec![Ignore, Name, Version, Ignore],
            "adduser@3.134 bash@5.2.15-2+b2",
            vec![],
        ),
        (
            "adduser\t3.134\nbash\t5.2.15-2+b2\n",
            vec![Name, Version],
            "adduser@3.134 bash@5.2.15-2+b2",
            vec![],
        ),
        (
            "Library,Current,License\nring,0.17.8,ISC\ncc,1.1.0,MIT\n",
            vec![Name, Version, License],
            "cc@1.1.0 ring@0.17.8",
            vec![],
        ),
        (
            "Library,Newest seen,License\nring,0.17.8,ISC\ncc,1.1.0,MIT\n",
            vec![Name, Version, License],
            "cc@1.1.0 ring@0.17.8",
            vec![],
        ),
        (
            "Nom;Édition;Droits\nring;0.17.8;ISC\ncc;1.1.0;MIT\n",
            vec![Name, Version, License],
            "cc@1.1.0 ring@0.17.8",
            vec![1],
        ),
        (
            "Paket;Version;Lizenz\nring;main;ISC\ncc;1.1.0;MIT\n",
            vec![Name, Version, License],
            "cc@1.1.0 ring@main",
            vec![],
        ),
        (
            "name: ring\nversion: 0.17.8\n\nname: cc\nversion: 1.1.0\n",
            ignored.clone(),
            "",
            vec![],
        ),
        (
            "- name: ring\n  version: 0.17.8\n- name: cc\n  version: 1.1.0\n",
            ignored.clone(),
            "",
            vec![],
        ),
        (
            "[[package]]\nname = \"ring\"\nversion = \"0.17.8\"\n",
            ignored.clone(),
            "",
            vec![],
        ),
        (
            "Package: bash\nStatus: install ok installed\nArchitecture: amd64\nVersion: 5.2.15-2+b2\n",
            ignored.clone(),
            "",
            vec![],
        ),
        (
            "Used software\n- ring 0.17.8\n- cc 1.1.0\n",
            vec![Ignore, Name, Version],
            "cc@1.1.0 ring@0.17.8",
            vec![1],
        ),
        (
            "Our used software\n* ring 0.17.8\n* cc 1.1.0\n",
            vec![Ignore, Name, Version],
            "cc@1.1.0 ring@0.17.8",
            vec![1],
        ),
        (
            "Appliance 2.4.0\n\n- ring 0.17.8\n- cc 1.1.0\n",
            vec![Ignore, Name, Version],
            "cc@1.1.0 ring@0.17.8",
            vec![1],
        ),
        (
            "Packages:\n    ring 0.17.8\n    cc 1.1.0\n",
            vec![Name, Version],
            "cc@1.1.0 ring@0.17.8",
            vec![1],
        ),
        (
            "Packages:\n  - ring@0.17.8\n  - cc@1.1.0\n",
            vec![Ignore, joined("@")],
            "cc@1.1.0 ring@0.17.8",
            vec![1],
        ),
        (
            "ring 0.17.8\n  License: ISC\n  Homepage: https://ring.example\ncc 1.1.0\n  License: MIT\n",
            vec![Name, Version],
            "cc@1.1.0 ring@0.17.8",
            vec![2, 3, 5],
        ),
        (
            "Package    Version\n---------- --------\ncertifi    2024.2.2\nurllib3    2.2.1\n",
            vec![Name, Version],
            "certifi@2024.2.2 urllib3@2.2.1",
            vec![],
        ),
        (
            "certifi==2024.2.2\n-e git+https://example.org/app.git#egg=app\nurllib3==2.2.1\n",
            vec![Name, Version],
            "certifi@2024.2.2 urllib3@2.2.1",
            vec![2],
        ),
        (
            CONDA_LIST,
            vec![Name, Version, Ignore],
            "_libgcc_mutex@0.1 ca-certificates@2024.2.2",
            vec![],
        ),
        (
            "app@1.0.0 /home/a/app\n├── lodash@4.17.21\n└── @babel/core@7.24.0\n",
            vec![Ignore, joined("@")],
            "@babel/core@7.24.0 lodash@4.17.21",
            vec![1],
        ),
        (
            CARGO_TREE,
            vec![Ignore, Name, Version, Ignore],
            "ring@v0.17.8 serde@v1.0.200 toml@v0.8.12",
            vec![1, 3],
        ),
        (
            "Package  Current  Wanted   Latest   Location\nlodash   4.17.20  4.17.21  4.17.21  app\n",
            vec![Name, Version, Ignore],
            "lodash@4.17.20",
            vec![],
        ),
        (
            MARKDOWN_TABLE,
            vec![Ignore, Name, Version, License],
            "cc@1.1.0 ring@0.17.8",
            vec![],
        ),
        (
            "example.org/app\ngithub.com/a/b v1.2.3\ngolang.org/x/net v0.24.0\n",
            vec![Name, Version],
            "github.com/a/b@v1.2.3 golang.org/x/net@v0.24.0",
            vec![1],
        ),
        (
            "monolog/monolog 2.9.1 Sends your logs to files\npsr/log 3.0.0 Common interface for logging\n",
            vec![Name, Version, Ignore],
            "monolog/monolog@2.9.1 psr/log@3.0.0",
            vec![],
        ),
        (
            NUGET_LIST,
            vec![Ignore, Name, Ignore, Version],
            "Newtonsoft.Json@13.0.3 Serilog@3.1.1",
            vec![1, 2],
        ),
        (
            LICENSE_CHECKER,
            vec![joined("@"), License, Source],
            "@babel/core@7.24.0 lodash@4.17.21",
            vec![],
        ),
        (
            "+--- org.slf4j:slf4j-api:2.0.9\n\\--- com.google.guava:guava:33.1.0\n",
            vec![Ignore, joined(":")],
            "com.google.guava:guava@33.1.0 org.slf4j:slf4j-api@2.0.9",
            vec![],
        ),
        (
            "serde = { version = \"1.0\", features = [\"derive\"] }\nring = \"0.17.8\"\ncc = \"1.1.0\"\n",
            vec![Name, Version, Ignore],
            "cc@1.1.0 ring@0.17.8",
            vec![1],
        ),
        (
            "{\n  \"ring\": \"0.17.8\",\n  \"cc\": \"1.1.0\"\n}\n",
            vec![Name, Version],
            "cc@1.1.0",
            vec![1, 2, 4],
        ),
        (
            "openssl@3 3.3.0\nzlib 1.3.1\nnode 22.1.0 20.2.0\n",
            vec![Name, Version, Ignore],
            "node@22.1.0 openssl@3@3.3.0 zlib@1.3.1",
            vec![],
        ),
        (
            "1. ring 0.17.8\n2. cc 1.1.0\n",
            vec![Ignore, Name, Version],
            "cc@1.1.0 ring@0.17.8",
            vec![],
        ),
        (
            "ring 0.17.8 - fast crypto\ncc 1.1.0 - calls a compiler\n",
            vec![Name, Version, Ignore],
            "cc@1.1.0 ring@0.17.8",
            vec![],
        ),
        (
            "ring,ISC,0.17.8\ncc,MIT,1.1.0\nserde,MIT,1.0.200\n",
            vec![Name, License, Version],
            "cc@1.1.0 ring@0.17.8 serde@1.0.200",
            vec![],
        ),
        (
            "Name    Version   Rev    Tracking       Publisher   Notes\ncore22  20240408  1380   latest/stable  canonical   base\n",
            vec![Name, Version, Ignore, Ignore, Creator, Ignore],
            "core22@20240408",
            vec![],
        ),
        (
            "zlib:x64-linux      1.3.1       A compression library\nfmt:x64-linux       10.2.1      Formatting library\n",
            vec![Name, Version, Ignore],
            "fmt:x64-linux@10.2.1 zlib:x64-linux@1.3.1",
            vec![],
        ),
        (
            "busybox core2-64 1.36.1-r0\nzlib core2-64 1.3.1-r0\n",
            vec![Name, Ignore, Version],
            "busybox@1.36.1-r0 zlib@1.3.1-r0",
            vec![],
        ),
        (
            "busybox - 1.36.1-r5\nzlib - 1.3.1-r0\n",
            vec![Name, Ignore, Version],
            "busybox@1.36.1-r5 zlib@1.3.1-r0",
            vec![],
        ),
        (
            "PACKAGE NAME: busybox\nPACKAGE VERSION: 1.36.1\nRECIPE NAME: busybox\nLICENSE: GPL-2.0-only\n",
            vec![Ignore],
            "",
            vec![],
        ),
        (
            "Name        : bash\nVersion     : 5.2.26\nRelease     : 1.fc40\n",
            vec![Ignore],
            "",
            vec![],
        ),
        ("name ring\nversion 0.17.8\n", vec![Ignore], "", vec![]),
        (
            "Release 2.4\n\n| Name | Version |\n|---|---|\n| ring | 0.17.8 |\n",
            vec![Ignore, Name, Version],
            "ring@0.17.8",
            vec![1],
        ),
        (
            "We use the library ring in version 0.17.8.\nThe compiler is cc.\n",
            vec![Ignore],
            "",
            vec![],
        ),
        (
            "ring-0.17.8.tar.gz\nopenssl-3.2.1.tar.xz\n",
            ignored.clone(),
            "",
            vec![],
        ),
        (
            "Listing...\nbash/stable,now 5.2.15-2+b2 amd64 [installed]\nadduser/stable,now 3.134 all [installed]\n",
            ignored.clone(),
            "",
            vec![],
        ),
        (
            "[INFO]    org.apache.commons:commons-lang3:jar:3.12.0:compile\n[INFO]    org.slf4j:slf4j-api:jar:2.0.9:compile\n",
            ignored.clone(),
            "",
            vec![],
        ),
        (
            "MIT,react,18.2.0\nISC,semver,7.6.0\n",
            vec![License, Name, Version],
            "react@18.2.0 semver@7.6.0",
            vec![],
        ),
        (
            "MIT OR Apache-2.0;serde;1.0.200\nISC;semver;7.6.0\n",
            vec![License, Name, Version],
            "semver@7.6.0 serde@1.0.200",
            vec![],
        ),
        (
            "react,MIT,18.2.0\nreact,ISC,17.0.2\n",
            vec![Name, License, Version],
            "react@17.0.2 react@18.2.0",
            vec![],
        ),
        (
            "MIT react 18.2.0 used by the website\nISC semver 7.6.0\n",
            vec![License, Name, Version, Ignore],
            "react@18.2.0 semver@7.6.0",
            vec![],
        ),
        (
            "OpenSSL;3.2.1;TLS\ncurl;8.5.0;downloads\n",
            vec![Name, Version, Ignore],
            "OpenSSL@3.2.1 curl@8.5.0",
            vec![],
        ),
        (
            "libssl.so.3 main 3.2.1\nlibz.so.1 main 1.3.1\n",
            vec![Name, Ignore, Version],
            "libssl.so.3@3.2.1 libz.so.1@1.3.1",
            vec![],
        ),
        (
            "react MIT 18.2.0\nfoo Proprietary 1.2.0\n",
            vec![Name, Ignore, Version],
            "foo@1.2.0 react@18.2.0",
            vec![],
        ),
        (
            "react prod 18.2.0\njest dev 29.7.0\nlodash prod 4.17.21\n",
            vec![Name, Ignore, Version],
            "jest@29.7.0 lodash@4.17.21 react@18.2.0",
            vec![],
        ),
        (
            "core bash 5.2.26-1 [installed]\nextra zstd 1.5.5-1\ncore zlib 1:1.3-2\n",
            vec![Ignore, Name, Version, Ignore],
            "bash@5.2.26-1 zlib@1:1.3-2 zstd@1.5.5-1",
            vec![],
        ),
        (
            "ImageMagick,acme,7.1.1\nFreeImage,acme,3.18.0\n",
            vec![Name, Ignore, Version],
            "FreeImage@3.18.0 ImageMagick@7.1.1",
            vec![],
        ),
        (
            "python 3.12.1\nruby 3.3.0\n",
            vec![Name, Version],
            "python@3.12.1 ruby@3.3.0",
            vec![],
        ),
        (
            "libssl.so.3,3.2.1\nlibz.so.1,1.3.1\n",
            vec![Name, Version],
            "libssl.so.3@3.2.1 libz.so.1@1.3.1",
            vec![],
        ),
        (
            "libssl.so.3;3.2.1;TLS library\nlibz.so.1;1.3.1;data compression\n",
            vec![Name, Version, Ignore],
            "libssl.so.3@3.2.1 libz.so.1@1.3.1",
            vec![],
        ),
        (
            "git 1:2.39.2-1.1\nvim 2:9.0.1378-2\nbash 5.2.15-2\n",
            vec![Name, Version],
            "bash@5.2.15-2 git@1:2.39.2-1.1 vim@2:9.0.1378-2",
            vec![],
        ),
        (
            "git=1:2.39.2-1.1\nbash=5.2.15-2\n",
            vec![Name, Version],
            "bash@5.2.15-2 git@1:2.39.2-1.1",
            vec![],
        ),
        ("lodash@^4.17.21\nreact@~18.2.0\n", vec![Ignore], "", vec![]),
        (
            "boost/1.84.0@conan/stable\nzlib/1.3.1@conan/stable\n",
            vec![Ignore],
            "",
            vec![],
        ),
        ("requests>=2.31.0\nurllib3~=2.2\n", vec![Ignore], "", vec![]),
        (
            "Qt Framework 6.6.2\nGNU Bash 5.2.15\n",
            vec![Ignore, Ignore, Version],
            "",
            vec![],
        ),
        (
            "busybox core2-64 1.36.1\nzlib core2-64 1.3.1\nQt Framework 6.6.2\n",
            vec![Ignore, Ignore, Version],
            "",
            vec![],
        ),
        (
            "acme ring 0.17.8\nacme cc 1.1.0\nQt Framework 6.6.2\n",
            vec![Ignore, Ignore, Version],
            "",
            vec![],
        ),
        (
            "6.6.2 Qt Framework\n1.1.0 cc\n",
            vec![Version, Ignore, Ignore],
            "",
            vec![],
        ),
        (
            "Qt Framework@6.6.2\nGNU Bash@5.2.15\n",
            vec![Ignore, Ignore],
            "",
            vec![],
        ),
        (
            "ii  bash 5.2.15-2 amd64 shell\nrc  vim 2:9.0.1378-2 amd64 editor\nhi  git 1:2.39.2-1.1 amd64 versions\n",
            vec![Ignore, Name, Version, Ignore],
            "bash@5.2.15-2 git@1:2.39.2-1.1 vim@2:9.0.1378-2",
            vec![],
        ),
        (
            "base-files qemux86_64 3.0.14\nbusybox core2-64 1.36.1\nzlib core2-64 1.3.1\n",
            vec![Name, Ignore, Version],
            "base-files@3.0.14 busybox@1.36.1 zlib@1.3.1",
            vec![],
        ),
        (
            "Visual C++ (x64);14.38.33130;Microsoft\nOpenSSL (static);3.2.1;Acme\n",
            vec![Name, Version, Ignore],
            "OpenSSL (static)@3.2.1 Visual C++ (x64)@14.38.33130",
            vec![],
        ),
        (
            "MIT OR Apache-2.0 serde 1.0.200\nISC semver 7.6.0\n",
            vec![Ignore],
            "",
            vec![],
        ),
    ];
    let mut failed = 0;
    for (text, columns, packages, unread_lines) in cases {
        let guess = guess_text_lock_file(text.as_bytes());
        let read = guess.parse("custom.lock", text.as_bytes());
        let (found, unread) = read.as_ref().map_or_else(
            |_| (String::new(), Vec::new()),
            |read| {
                (
                    names_and_versions(read).join(" "),
                    read.unread_lines.clone(),
                )
            },
        );
        let is_expected = guess.columns == columns
            && found == packages
            && unread == unread_lines
            && read.is_err() == packages.is_empty()
            && !guess.without_versions;
        if !is_expected {
            failed += 1;
            println!("{text}{guess:?}\n{found:?}, unread {unread:?}\n");
        }
    }
    assert_eq!(failed, 0);
}

#[test]
fn lists_with_two_possible_name_columns_are_right_or_not_guessed() {
    let mut failed = Vec::new();
    for (text, packages) in [
        ("ring-0.17.8\nzlib-1.3.1\n", "ring@0.17.8 zlib@1.3.1"),
        ("ring/0.17.8\nzlib/1.2.13\n", "ring@0.17.8 zlib@1.2.13"),
        ("npm lodash 4.17.21\n", "lodash@4.17.21"),
        ("npm,react,18.2.0,MIT\n", "react@18.2.0"),
        (
            "npm;react;18.2.0\nnpm;lodash;4.17.21\n",
            "lodash@4.17.21 react@18.2.0",
        ),
        (
            "ii  bash 5.2.15-2 amd64 shell\nii  vim 9.0.1378-2 amd64 editor\n",
            "bash@5.2.15-2 vim@9.0.1378-2",
        ),
        ("Library,Current,License\nring,0.17.8,ISC\n", "ring@0.17.8"),
        ("name: ring\nversion: 0.17.8\n", ""),
        (
            "Packages:\n  ring 0.17.8\n  cc 1.1.0\n",
            "cc@1.1.0 ring@0.17.8",
        ),
        (
            "MIT,react,18.2.0\nISC,semver,7.6.0\n",
            "react@18.2.0 semver@7.6.0",
        ),
        (
            "libssl.so.3,openssl,3.2.1\nlibz.so.1,zlib,1.3.1\n",
            "openssl@3.2.1 zlib@1.3.1",
        ),
        (
            "git 1:2.39.2-1.1\nvim 2:9.0.1378-2\n",
            "git@1:2.39.2-1.1 vim@2:9.0.1378-2",
        ),
        ("lodash@^4.17.21\nreact@^18.2.0\n", ""),
        ("boost/1.84.0@conan/stable\nzlib/1.3.1@conan/stable\n", ""),
        (
            "busybox core2-64 1.36.1\nzlib core2-64 1.3.1\nQt Framework 6.6.2\n",
            "",
        ),
        ("Qt Framework 6.6.2\nQt Framework 5.15.2\n", ""),
        ("6.6.2 Qt Framework\n5.2.15 GNU Bash\n", ""),
        ("Qt Framework@6.6.2\nQt Framework@5.15.2\n", ""),
        (
            "bash,gnu,5.2.15\nlibacme.so,acme,1.0.2\ncurl,haxx,8.5.0\n",
            "bash@5.2.15 curl@8.5.0 libacme.so@1.0.2",
        ),
        (
            "node.exe,openjs,20.1.0\nreact,meta,18.2.0\nlodash,openjs,4.17.21\n",
            "lodash@4.17.21 node.exe@20.1.0 react@18.2.0",
        ),
        (
            "libssl.so.3 main 3.2.1\nlibz.so.1 main 1.3.1\n",
            "libssl.so.3@3.2.1 libz.so.1@1.3.1",
        ),
        (
            "vcruntime140.dll;Microsoft;14.38.33130\nlibcrypto.dll;OpenSSL;3.2.1\n",
            "libcrypto.dll@3.2.1 vcruntime140.dll@14.38.33130",
        ),
        (
            "react MIT 18.2.0\nfoo Proprietary 1.2.0\n",
            "foo@1.2.0 react@18.2.0",
        ),
        (
            "react prod 18.2.0\njest dev 29.7.0\nlodash prod 4.17.21\n",
            "jest@29.7.0 lodash@4.17.21 react@18.2.0",
        ),
        (
            "core bash 5.2.26-1 [installed]\nextra zstd 1.5.5-1\ncore zlib 1:1.3-2\n",
            "bash@5.2.26-1 zlib@1:1.3-2 zstd@1.5.5-1",
        ),
        ("5.2.15 bash shell\n", "bash@5.2.15"),
        (
            "ImageMagick,acme,7.1.1\nFreeImage,acme,3.18.0\n",
            "FreeImage@3.18.0 ImageMagick@7.1.1",
        ),
        (
            "ImageMagick;studio;7.1.1\nOpenSSL;foundation;3.2.1\n",
            "ImageMagick@7.1.1 OpenSSL@3.2.1",
        ),
        (
            "python,psf,3.12.1\nruby,matz,3.3.0\n",
            "python@3.12.1 ruby@3.3.0",
        ),
        (
            "gnu;5.2.15;bash\ngnu;9.4;coreutils\nhaxx;8.5.0;curl\n",
            "bash@5.2.15 coreutils@9.4 curl@8.5.0",
        ),
        (
            "glib-2.0;gnome;2.78.0\ngtk-4.0;gtk;4.12.0\n",
            "glib-2.0@2.78.0 gtk-4.0@4.12.0",
        ),
        (
            "\"acme lib, inc\",acme,1.2.0\nreact,,18.2.0\n",
            "acme lib, inc@1.2.0 react@18.2.0",
        ),
        (
            "Qt6Core.dll;qtbase;6.6.2\nlibcrypto.dylib;openssl;3.2.1\n",
            "openssl@3.2.1 qtbase@6.6.2",
        ),
        (
            "libssl.so openssl@3.2.1\nlibz.so zlib@1.3.1\n",
            "openssl@3.2.1 zlib@1.3.1",
        ),
    ] {
        let guess = guess_text_lock_file(text.as_bytes());
        if let Ok(read) = guess.parse("custom.lock", text.as_bytes()) {
            let found = names_and_versions(&read).join(" ");
            if found != packages {
                failed.push(format!("{text}{found}\n"));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn a_list_of_names_may_hold_some_names_that_end_in_a_number() {
    let text = "glib-2.0\ngtk4\nzlib\nopenssl\nlibpng\n";
    let (guess, read) = guess_and_read(text);
    assert_eq!(guess.columns, [Name]);
    assert!(read.has_no_versions);
    assert_eq!(read.packages.len(), 5);
}

#[test]
fn lists_without_columns_of_names_are_not_guessed() {
    for text in [
        "pkg:npm/lodash@4.17.21\npkg:cargo/ring@0.17.8\n",
        "bundler (2.4.10)\njson (2.6.3)\n",
        "/nix/store/0c5h-ring-0.17.8\n/nix/store/1d6j-cc-1.1.0\n",
    ] {
        let guess = guess_text_lock_file(text.as_bytes());
        let read = guess.parse("custom.lock", text.as_bytes());
        assert_eq!(
            read.unwrap_err().to_string(),
            "Choose which column is the name.",
            "{text}"
        );
    }
}

#[test]
fn a_header_row_further_down_is_no_package() {
    let columns = settings(text_separator(";"), &[Name, Version]);
    let read = read_with(&columns, "Used;software\n\nName;Version\nring;0.17.8\n");
    assert_eq!(names_and_versions(&read), ["ring@0.17.8"]);
    assert_eq!(read.unread_lines, [1]);
}

#[test]
fn lines_that_cannot_be_a_package_are_unread() {
    let columns = settings(ColumnSeparator::Whitespace, &[Name, Version]);
    let read = read_with(
        &columns,
        "ring 0.17.8\nused software\n├── cc\nname: 1.0\n2.4.0 3\nfoo {1}\ncc -\n",
    );
    assert_eq!(names_and_versions(&read), ["cc@", "ring@0.17.8"]);
    assert_eq!(read.unread_lines, [2, 3, 4, 5, 6]);
}

fn read_in_time(
    settings: &TextLockFile,
    text: &str,
) -> Result<LockFileReadResult, LockFileReadError> {
    let start = Instant::now();
    let _ = guess_text_lock_file(text.as_bytes());
    let result = settings.parse("custom.lock", text.as_bytes());
    let taken = start.elapsed();
    assert!(taken < Duration::from_secs(40), "took {taken:?}");
    result
}

#[test]
fn large_files_are_read_in_time() {
    let columns = settings(ColumnSeparator::Whitespace, &[Name, Version, License]);
    let mut text = String::new();
    for number in 0..200_000 {
        let _ = writeln!(text, "p{number} 1.0 MIT\n-> p{}", number / 2);
    }
    let read = read_in_time(&columns, &text).unwrap();
    assert_eq!(read.packages.len(), 200_000);

    for unit in ["a ", "\"", "\"a ", "\" \"", "# ", "->", ",", "|", "-> a\n"] {
        let text = format!("p 1.0\n{}", unit.repeat(REPEATED_TEXT_BYTES / unit.len()));
        let _ = read_in_time(&columns, &text);
        let pipes = settings(text_separator("|"), &[Name, Version, License]);
        let _ = read_in_time(&pipes, &text);
        let _ = read_in_time(&columns, &format!("p 1.0\n-> {}", text.replace('\n', " ")));
    }
    assert!(read_in_time(&columns, &"a\n".repeat(REPEATED_TEXT_BYTES)).is_err());
}

proptest! {
    #[test]
    fn no_text_makes_the_reader_panic(text in "([a-z@|,;=\"' .0-9#>-]{0,12}\n?){0,20}", bytes in any::<Vec<u8>>()) {
        let guess = guess_text_lock_file(text.as_bytes());
        let _ = guess.parse("a", text.as_bytes());
        let _ = guess_text_lock_file(&bytes).parse("a", &bytes);
        for separator in [ColumnSeparator::Whitespace, text_separator("|"), text_separator("é")] {
            let settings = settings(separator, &[Name, joined("@"), Version, License]);
            if let Ok(read) = settings.parse("a", text.as_bytes()) {
                prop_assert!(read.packages.iter().all(|package| !package.name.is_empty()));
            }
        }
    }
}
