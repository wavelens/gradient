/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;

#[test]
fn poetry_2_0() {
    let read = read("poetry.lock", fixture!("poetry_2_0/poetry.lock"));
    assert_eq!(read.packages.len(), 5);
    assert!(read.records_dependencies);
    assert_eq!(
        package(&read, "importlib-metadata@4.8.3"),
        &LockFilePackage {
            ecosystem: Some("pypi".into()),
            name: "importlib-metadata".into(),
            version: "4.8.3".into(),
            checksum: Some(
                "sha256:766abffff765960fcc18003801f7044eb6755ffae4521c8e8ce8e83b9c9b0668".into()
            ),
            dependencies: vec!["zipp@3.6.0".into()],
            optional_dependencies: vec!["typing-extensions@4.1.1".into()],
            ..Default::default()
        }
    );
}

#[test]
fn poetry_2_1_leaves_out_groups_for_development() {
    let read = read("poetry.lock", fixture!("poetry_2_1/poetry.lock"));
    assert_eq!(
        names_and_versions(&read),
        [
            "colorama@0.4.6",
            "markdown-it-py@3.0.0",
            "mdurl@0.1.2",
            "pygments@2.19.2",
            "typing-extensions@4.13.2",
        ]
    );
    assert_eq!(
        package(&read, "markdown-it-py@3.0.0").dependencies,
        ["mdurl@0.1.2"]
    );
}

#[test]
fn poetry_1_keeps_hashes_and_development_packages_apart() {
    let read = read(
        "poetry.lock",
        r#"
[[package]]
name = "Flask_Login"
version = "0.6.3"
category = "main"
optional = false

[package.source]
type = "git"
url = "https://github.com/maxcountryman/flask-login.git"
reference = "main"
resolved_reference = "94af2b878b174527b6636aec88acd46979247755"

[package.dependencies]
Flask = [
    {version = ">=1.0", markers = "python_version < \"3.8\""},
    {version = ">=2.0", markers = "python_version >= \"3.8\""},
]

[[package]]
name = "flask"
version = "2.3.0"
category = "main"

[[package]]
name = "pytest"
version = "7.2.0"
category = "dev"

[[package]]
name = "local"
version = "1.0.0"

[package.source]
type = "directory"
url = "../local"

[metadata]
lock-version = "1.1"

[metadata.files]
flask = [
    {file = "Flask-2.3.0.tar.gz", hash = "sha256:1111111111111111111111111111111111111111111111111111111111111111"},
]
"#,
    );
    assert_eq!(
        names_and_versions(&read),
        ["Flask_Login@0.6.3", "flask@2.3.0"]
    );
    let login = package(&read, "Flask_Login@0.6.3");
    assert_eq!(login.optional_dependencies, ["flask@2.3.0"]);
    assert_eq!(
        login.source.as_deref(),
        Some(
            "git+https://github.com/maxcountryman/flask-login.git@94af2b878b174527b6636aec88acd46979247755"
        )
    );
    assert_eq!(
        package(&read, "flask@2.3.0").checksum,
        Some(format!("sha256:{}", "1".repeat(64)))
    );
}

#[test]
fn uv() {
    let read = read("uv.lock", fixture!("uv/uv.lock"));
    assert_eq!(read.packages.len(), 5);
    assert!(read.records_dependencies);
    assert_eq!(
        package(&read, "hatchling@1.27.0"),
        &LockFilePackage {
            ecosystem: Some("pypi".into()),
            name: "hatchling".into(),
            version: "1.27.0".into(),
            source: Some(
                "git+https://github.com/pypa/hatch.git@cbf6598e5cbce3ba9097023c5bf783001ebbcbcb"
                    .into()
            ),
            dependencies: vec![
                "packaging@24.2".into(),
                "pathspec@0.12.1".into(),
                "pluggy@1.5.0".into(),
                "trove-classifiers@2025.1.15.22".into(),
            ],
            ..Default::default()
        }
    );
    let packaging = package(&read, "packaging@24.2");
    assert_eq!(
        packaging.source.as_deref(),
        Some(
            "https://files.pythonhosted.org/packages/d0/63/68dbb6eb2de9cb10ee4c9c14a0148804425e13c4fb20d61cce69f53106da/packaging-24.2.tar.gz"
        )
    );
    assert_eq!(
        packaging.checksum.as_deref(),
        Some("sha256:c228a6dc5e932d346bc5739379109d49e8853dd8223571c7c5b55260edc0b97f")
    );
}

#[test]
fn uv_leaves_out_packages_only_reached_by_development_groups() {
    let read = read(
        "uv.lock",
        r#"
version = 1

[[package]]
name = "app"
version = "0.1.0"
source = { virtual = "." }
dependencies = [{ name = "numpy", version = "1.26.4", source = { registry = "https://pypi.org/simple" }, marker = "python_full_version < '3.10'" }]

[package.optional-dependencies]
web = [{ name = "flask", extra = ["async"] }]

[package.dev-dependencies]
dev = [{ name = "pytest" }]

[[package]]
name = "flask"
version = "2.3.0"
source = { registry = "https://pypi.org/simple" }
dependencies = [{ name = "numpy", version = "2.0.0" }, { name = "colorama", marker = "sys_platform == 'win32'" }]

[package.optional-dependencies]
async = [{ name = "asgiref" }]

[[package]]
name = "asgiref"
version = "3.8.1"
source = { registry = "https://pypi.org/simple" }
wheels = [{ url = "https://files.pythonhosted.org/asgiref.whl", hash = "sha256:2222222222222222222222222222222222222222222222222222222222222222" }]

[[package]]
name = "colorama"
version = "0.4.6"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "numpy"
version = "1.26.4"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "numpy"
version = "2.0.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "pytest"
version = "7.2.0"
source = { registry = "https://pypi.org/simple" }
"#,
    );
    assert_eq!(
        names_and_versions(&read),
        [
            "asgiref@3.8.1",
            "colorama@0.4.6",
            "flask@2.3.0",
            "numpy@1.26.4",
            "numpy@2.0.0",
        ]
    );
    let flask = package(&read, "flask@2.3.0");
    assert_eq!(flask.dependencies, ["numpy@2.0.0"]);
    assert_eq!(
        flask.optional_dependencies,
        ["asgiref@3.8.1", "colorama@0.4.6"]
    );
    assert_eq!(flask.source.as_deref(), Some("https://pypi.org/simple"));
    assert_eq!(
        package(&read, "asgiref@3.8.1").checksum,
        Some(format!("sha256:{}", "2".repeat(64)))
    );
}

#[test]
fn requirements_with_hashes() {
    let read = read(
        "requirements.txt",
        fixture!("requirements/requirements.txt"),
    );
    assert_eq!(
        names_and_versions(&read),
        [
            "attrs@22.1.0",
            "iniconfig@1.1.1",
            "packaging@24.0",
            "pluggy@1.0.0",
            "pytest@7.2.0",
            "six@1.16.0",
            "tomli@2.0.1",
        ]
    );
    assert!(!read.records_dependencies);
    assert_eq!(read.unread_lines, Vec::<u32>::new());
    assert_eq!(
        package(&read, "six@1.16.0"),
        &LockFilePackage {
            ecosystem: Some("pypi".into()),
            name: "six".into(),
            version: "1.16.0".into(),
            ..Default::default()
        }
    );
}

#[test]
fn requirements_without_a_fixed_version_and_unknown_lines() {
    let read = read(
        "requirements-web.txt",
        "--index-url https://pypi.org/simple\n\
         -c constraints.txt\n\
         Flask[async] == 2.3.0 ; python_version > \"3.8\"  # web\n\
         requests>=2.31,<3\n\
         numpy==1.*\n\
         one===1.0 \\\n    --hash=sha256:3333333333333333333333333333333333333333333333333333333333333333\n\
         tool @ https://example.org/tool-1.0.tar.gz\n\
         -e git+https://github.com/acme/lib.git@94af2b878b174527b6636aec88acd46979247755#egg=lib\n\
         -e .\n\
         -r other.txt\n\
         ./local.whl\n\
         --unknown-option 1\n\
         == 3\n",
    );
    assert_eq!(
        names_and_versions(&read),
        [
            "Flask@2.3.0",
            "lib@",
            "numpy@",
            "one@1.0",
            "requests@",
            "tool@"
        ]
    );
    assert_eq!(
        package(&read, "one@1.0").checksum,
        Some(format!("sha256:{}", "3".repeat(64)))
    );
    assert_eq!(
        package(&read, "tool@").source.as_deref(),
        Some("https://example.org/tool-1.0.tar.gz")
    );
    assert_eq!(
        package(&read, "lib@").source.as_deref(),
        Some("git+https://github.com/acme/lib.git@94af2b878b174527b6636aec88acd46979247755")
    );
    assert_eq!(read.unread_lines, [11, 12, 13, 14]);
}

#[test]
fn poetry_keeps_archives_from_the_repository() {
    let read = read("poetry.lock", fixture!("poetry_archive/poetry.lock"));
    assert_eq!(
        names_and_versions(&read),
        ["nlm-utils@0.1.4", "numpy@1.24.4"]
    );
    assert_eq!(
        package(&read, "nlm-utils@0.1.4"),
        &LockFilePackage {
            ecosystem: Some("pypi".into()),
            name: "nlm-utils".into(),
            version: "0.1.4".into(),
            checksum: Some(
                "sha256:77e9ccf509b7b61af9e291471da7af379257d2f0bc9d819867b64fba1135d7d7".into()
            ),
            source: Some("file:whl/nlm_utils-0.1.4-py3-none-any.whl".into()),
            dependencies: vec!["numpy@1.24.4".into()],
            ..Default::default()
        }
    );
}

#[test]
fn poetry_lists_each_locked_version_that_fits_the_range() {
    let numpy = |version: &str| {
        format!("[[package]]\nname = \"numpy\"\nversion = \"{version}\"\ngroups = [\"main\"]\n\n")
    };
    let versions = ["1.24.4", "1.26.0", "2.0.0"].map(numpy).concat();
    for (range, expected) in [
        ("\"*\"", &["1.24.4", "1.26.0", "2.0.0"][..]),
        ("\">=1.26,<2\"", &["1.26.0"]),
        ("\"!=1.26\"", &["1.24.4", "2.0.0"]),
        ("\"==1.*\"", &["1.24.4", "1.26.0"]),
        ("\"1.24.4\"", &["1.24.4"]),
        (
            "{version = \">1.24.4\", extras = [\"a\"]}",
            &["1.26.0", "2.0.0"],
        ),
        (
            "[{version = \">=2\", markers = \"b\"}, {version = \"<1.25\", markers = \"c\"}]",
            &["1.24.4", "2.0.0"],
        ),
        ("\">=3\"", &[]),
        ("\"~=1.24\"", &[]),
    ] {
        let read = read(
            "poetry.lock",
            &format!(
                "{versions}[[package]]\nname = \"pandas\"\nversion = \"2.2.3\"\n\n[package.dependencies]\nnumpy = {range}\n"
            ),
        );
        let pandas = package(&read, "pandas@2.2.3");
        let found = if range.starts_with('[') {
            &pandas.optional_dependencies
        } else {
            &pandas.dependencies
        };
        let expected: Vec<String> = match expected {
            [] => vec!["numpy".to_owned()],
            versions => versions.iter().map(|v| format!("numpy@{v}")).collect(),
        };
        assert_eq!(found, &expected, "{range}");
    }
}
