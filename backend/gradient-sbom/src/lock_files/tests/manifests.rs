/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;

fn manifest(file_name: &str, text: &str) -> PackageLicenseAuthorRepository {
    license_and_author_from_manifest(file_name, text.as_bytes())
}

#[test]
fn cargo_toml() {
    assert_eq!(
        manifest(
            "ring-0.17.8/Cargo.toml",
            r#"
[package]
name = "ring"
version = "0.17.8"
authors = ["Brian Smith <brian@briansmith.org>", "Second"]
license = "Apache-2.0 AND ISC"
repository = "https://github.com/briansmith/ring"
"#
        ),
        PackageLicenseAuthorRepository {
            name: Some("ring".into()),
            version: Some("0.17.8".into()),
            license: Some("Apache-2.0 AND ISC".into()),
            author: Some("Brian Smith <brian@briansmith.org>, Second".into()),
            repository: Some("https://github.com/briansmith/ring".into()),
        }
    );
}

#[test]
fn a_cargo_toml_value_from_the_workspace_is_unknown() {
    let read = manifest(
        "Cargo.toml",
        "[package]\nname = \"app\"\nversion = { workspace = true }\nlicense.workspace = true\nauthors.workspace = true\n",
    );
    assert_eq!(
        read,
        PackageLicenseAuthorRepository {
            name: Some("app".into()),
            ..Default::default()
        }
    );
    let project = manifest("Cargo.toml", "[project]\nname = \"old\"\n");
    assert_eq!(project.name.as_deref(), Some("old"));
}

#[test]
fn package_json_with_strings() {
    assert_eq!(
        manifest(
            "x!/package/package.json",
            r#"{"name": "ms", "version": "2.1.3", "license": "MIT", "author": "A <a@example.org>", "repository": "vercel/ms"}"#
        ),
        PackageLicenseAuthorRepository {
            name: Some("ms".into()),
            version: Some("2.1.3".into()),
            license: Some("MIT".into()),
            author: Some("A <a@example.org>".into()),
            repository: Some("https://github.com/vercel/ms".into()),
        }
    );
}

#[test]
fn package_json_with_objects() {
    let read = manifest(
        "package.json",
        r#"{
            "licenses": [{"type": "MIT"}, {"type": "Apache-2.0"}],
            "author": {"name": "A", "email": "a@example.org", "url": "https://example.org"},
            "repository": {"type": "git", "url": "git+https://github.com/vercel/ms.git"}
        }"#,
    );
    assert_eq!(read.license.as_deref(), Some("MIT OR Apache-2.0"));
    assert_eq!(read.author.as_deref(), Some("A <a@example.org>"));
    assert_eq!(
        read.repository.as_deref(),
        Some("git+https://github.com/vercel/ms.git")
    );
    let with_url = manifest(
        "package.json",
        r#"{"license": {"type": "ISC", "url": "x"}, "author": {"name": "A", "url": "https://example.org"}, "repository": "gitlab:a/b"}"#,
    );
    assert_eq!(with_url.license.as_deref(), Some("ISC"));
    assert_eq!(with_url.author.as_deref(), Some("A <https://example.org>"));
    assert_eq!(
        with_url.repository.as_deref(),
        Some("https://gitlab.com/a/b")
    );
}

#[test]
fn a_broken_or_unknown_manifest_has_no_values() {
    for (name, text) in [
        ("Cargo.toml", "[package\n"),
        ("package.json", "{"),
        ("package.json", "[]"),
        ("Cargo.toml", ""),
        ("setup.cfg", "name = x"),
    ] {
        assert_eq!(
            manifest(name, text),
            PackageLicenseAuthorRepository::default(),
            "{name}: {text}"
        );
    }
}

#[test]
fn a_cargo_toml_takes_values_from_the_workspace_of_the_same_file() {
    let read = manifest(
        "Cargo.toml",
        r#"
[workspace.package]
version = "0.47.0"
license = "MIT OR Apache-2.0"
authors = ["Ann <ann@authors.example>"]
repository = "https://github.com/acme/app"

[package]
name = "app"
version.workspace = true
license = { workspace = true }
authors.workspace = true
repository.workspace = true
"#,
    );
    assert_eq!(
        read,
        PackageLicenseAuthorRepository {
            name: Some("app".into()),
            version: Some("0.47.0".into()),
            license: Some("MIT OR Apache-2.0".into()),
            author: Some("Ann <ann@authors.example>".into()),
            repository: Some("https://github.com/acme/app".into()),
        }
    );
}

#[test]
fn pyproject_toml() {
    let project = manifest(
        "src/pyproject.toml",
        r#"
[project]
name = "acme-tool"
version = "1.4.0"
license = "BSD-3-Clause"
authors = [{ name = "Ann" }, { name = "Bob", email = "bob@authors.example" }]
urls = { Repository = "https://github.com/acme/tool" }
"#,
    );
    let expected = PackageLicenseAuthorRepository {
        name: Some("acme-tool".into()),
        version: Some("1.4.0".into()),
        license: Some("BSD-3-Clause".into()),
        author: Some("Ann, Bob <bob@authors.example>".into()),
        repository: Some("https://github.com/acme/tool".into()),
    };
    assert_eq!(project, expected);
    let poetry = manifest(
        "pyproject.toml",
        r#"
[tool.poetry]
name = "acme-tool"
version = "1.4.0"
license = "BSD-3-Clause"
authors = ["Ann", "Bob <bob@authors.example>"]
repository = "https://github.com/acme/tool"
"#,
    );
    assert_eq!(poetry, expected);
    let older = manifest(
        "pyproject.toml",
        "[project]\nname = \"a\"\nlicense = { text = \"MIT\" }\n",
    );
    assert_eq!(older.license.as_deref(), Some("MIT"));
    let file = manifest(
        "pyproject.toml",
        "[project]\nname = \"a\"\nlicense = { file = \"LICENSE\" }\n",
    );
    assert_eq!(file.license, None);
}

#[test]
fn cpan_meta_json() {
    assert_eq!(
        manifest(
            "src!/File-Slurp-9999.32/META.json",
            r#"{
                "name": "File-Slurp", "version": "9999.32", "license": ["perl_5"],
                "author": ["Uri Guttman <uri@stemsystems.com>"], "meta-spec": {"version": 2},
                "resources": {"repository": {
                    "type": "git",
                    "url": "https://github.com/perhunter/slurp.git",
                    "web": "https://github.com/perhunter/slurp"
                }}
            }"#
        ),
        PackageLicenseAuthorRepository {
            name: Some("File-Slurp".into()),
            version: Some("9999.32".into()),
            license: Some("Artistic-1.0-Perl OR GPL-1.0-or-later".into()),
            author: Some("Uri Guttman <uri@stemsystems.com>".into()),
            repository: Some("https://github.com/perhunter/slurp".into()),
        }
    );
}

#[test]
fn a_cpan_license_without_one_clear_meaning_is_unknown() {
    let license = |license: &str| {
        let text =
            format!(r#"{{"name": "A", "license": {license}, "meta-spec": {{"version": "2"}}}}"#);
        manifest("META.json", &text).license
    };
    assert_eq!(license(r#"["bsd"]"#).as_deref(), Some("BSD-3-Clause"));
    for unclear in [
        r#"["open_source"]"#,
        r#"["restricted"]"#,
        r#"["unrestricted"]"#,
        r#"["unknown"]"#,
        r#"["gpl_2"]"#,
        r#"["mit", "perl_5"]"#,
        r#""mit""#,
        "[]",
    ] {
        assert_eq!(license(unclear), None, "{unclear}");
    }
    let of_postgres = r#"{"name": "a", "license": ["mit"], "meta-spec": {"version": "1.0.0"}}"#;
    assert_eq!(
        manifest("META.json", of_postgres),
        PackageLicenseAuthorRepository::default()
    );
}
