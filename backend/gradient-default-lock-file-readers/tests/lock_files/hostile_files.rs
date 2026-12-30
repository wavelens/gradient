/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use proptest::prelude::*;

use super::common_rules::FILE_NAMES;
use super::*;

const PACKAGE_COUNT: usize = 50_000;
const MAX_FILE_BYTES: usize = 7 * 1024 * 1024;
const NESTED_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_READ_TIME: Duration = Duration::from_secs(40);

fn read_in_time(name: &str, text: &str) -> Result<LockFileReadResult, String> {
    let start = Instant::now();
    let result = try_read(name, text);
    let taken = start.elapsed();
    assert!(taken < MAX_READ_TIME, "{name} took {taken:?}");
    result
}

fn repeat_package(count: usize, mut write_package: impl FnMut(&mut String, usize)) -> String {
    let mut text = String::new();
    for number in 0..count {
        write_package(&mut text, number);
    }
    text
}

fn file_with_many_packages(name: &str) -> String {
    let next = |number: usize| (number + 1) % PACKAGE_COUNT;
    match name {
        "Cargo.lock" => repeat_package(PACKAGE_COUNT, |text, i| {
            let _ = write!(
                text,
                "[[package]]\nname = \"p{i}\"\nversion = \"1.0.0\"\nsource = \"registry+https://example.org\"\ndependencies = [\"p{}\"]\n",
                next(i)
            );
        }),
        ".dep-v0" => {
            let list = repeat_package(PACKAGE_COUNT, |text, i| {
                let _ = write!(
                    text,
                    "{{\"name\":\"p{i}\",\"version\":\"1.0.0\",\"source\":\"crates.io\",\"dependencies\":[{}]}},",
                    next(i)
                );
            });
            format!("{{\"packages\":[{}]}}", list.trim_end_matches(','))
        }
        ".go.buildinfo" => repeat_package(PACKAGE_COUNT, |text, i| {
            let _ = writeln!(text, "dep\texample.org/p{i}\tv1.0.0\th1:a=");
        }),
        "modules.txt" => repeat_package(PACKAGE_COUNT, |text, i| {
            let _ = write!(text, "# example.org/p{i} v1.0.0\nexample.org/p{i}\n");
        }),
        "go.sum" => repeat_package(PACKAGE_COUNT, |text, i| {
            let _ = writeln!(text, "example.org/p{i} v1.0.0 h1:a=");
        }),
        "package-lock.json" | "npm-shrinkwrap.json" => {
            let list = repeat_package(PACKAGE_COUNT, |text, i| {
                let _ = write!(
                    text,
                    ",\"node_modules/p{i}\":{{\"version\":\"1.0.0\",\"dependencies\":{{\"p{}\":\"*\"}}}}",
                    next(i)
                );
            });
            format!("{{\"lockfileVersion\":3,\"packages\":{{\"\":{{}}{list}}}}}")
        }
        "yarn.lock" => repeat_package(PACKAGE_COUNT, |text, i| {
            let _ = write!(
                text,
                "p{i}@^1.0.0:\n  version \"1.0.0\"\n  dependencies:\n    p{} \"^1.0.0\"\n",
                next(i)
            );
        }),
        "pnpm-lock.yaml" => format!(
            "lockfileVersion: '9.0'\npackages:\n{}snapshots:\n{}",
            repeat_package(PACKAGE_COUNT, |text, i| {
                let _ = write!(text, "  p{i}@1.0.0:\n    engines: {{node: '>=4'}}\n");
            }),
            repeat_package(PACKAGE_COUNT, |text, i| {
                let _ = write!(
                    text,
                    "  p{i}@1.0.0:\n    dependencies:\n      p{}: 1.0.0\n",
                    next(i)
                );
            })
        ),
        "poetry.lock" => repeat_package(PACKAGE_COUNT, |text, i| {
            let _ = write!(
                text,
                "[[package]]\nname = \"p{i}\"\nversion = \"1.0.0\"\n[package.dependencies]\np{} = \"*\"\n",
                next(i)
            );
        }),
        "uv.lock" => format!(
            "version = 1\n{}",
            repeat_package(PACKAGE_COUNT, |text, i| {
                let _ = write!(
                    text,
                    "[[package]]\nname = \"p{i}\"\nversion = \"1.0.0\"\ndependencies = [{{ name = \"p{}\" }}]\n",
                    next(i)
                );
            })
        ),
        "requirements.txt" => repeat_package(PACKAGE_COUNT, |text, i| {
            let _ = writeln!(text, "p{i}==1.0.0");
        }),
        "composer.lock" => {
            let list = repeat_package(PACKAGE_COUNT, |text, i| {
                let _ = write!(
                    text,
                    "{{\"name\":\"a/p{i}\",\"version\":\"1.0.0\",\"require\":{{\"a/p{}\":\"*\"}}}},",
                    next(i)
                );
            });
            format!("{{\"packages\":[{}]}}", list.trim_end_matches(','))
        }
        "Gemfile.lock" => format!(
            "GEM\n  specs:\n{}",
            repeat_package(PACKAGE_COUNT, |text, i| {
                let _ = write!(text, "    p{i} (1.0.0)\n      p{}\n", next(i));
            })
        ),
        _ => {
            let list = repeat_package(PACKAGE_COUNT, |text, i| {
                let _ = write!(
                    text,
                    "\"p{i}\":{{\"type\":\"Direct\",\"resolved\":\"1.0.0\",\"dependencies\":{{\"p{}\":\"1.0.0\"}}}},",
                    next(i)
                );
            });
            format!(
                "{{\"version\":1,\"dependencies\":{{\"net8.0\":{{{}}}}}}}",
                list.trim_end_matches(',')
            )
        }
    }
}

#[test]
fn many_packages_are_read_in_time() {
    for name in FILE_NAMES {
        let read = read_in_time(name, &file_with_many_packages(name)).unwrap();
        assert_eq!(read.packages.len(), PACKAGE_COUNT, "{name}");
        assert_eq!(read.unread_lines.len(), 0, "{name}");
        if read.records_dependencies {
            assert!(
                read.packages.iter().all(|p| p.dependencies.len() == 1),
                "{name}"
            );
        }
    }
}

#[test]
fn deep_nesting_is_an_error_and_no_crash() {
    for name in FILE_NAMES {
        for opening in [
            "[",
            "{\"a\":",
            "a:\n ",
            "- ",
            "{a: ",
            "a = [",
            "a = {a=",
            "a.",
            "[\"]\",\n",
            "[']',\n",
            "[a, # ]\n",
            "[x'y, 'z ]', ",
            "{}",
        ] {
            let _ = read_in_time(name, &opening.repeat(NESTED_FILE_BYTES / opening.len()));
        }
        let mut indented = String::from("a:\n");
        for depth in 1..3_000 {
            let _ = writeln!(indented, "{:depth$}a:", "");
        }
        let _ = read_in_time(name, &indented);
    }
}

#[test]
fn a_file_with_too_many_lines_is_an_error() {
    for name in FILE_NAMES {
        assert!(read_in_time(name, &"a\n".repeat(MAX_FILE_BYTES / 2)).is_err());
    }
}

#[test]
fn yaml_aliases_cannot_multiply_the_text() {
    for start in ["lockfileVersion: '9.0'\n", "__metadata:\n  version: 8\n"] {
        let name = if start.starts_with('_') {
            "yarn.lock"
        } else {
            "pnpm-lock.yaml"
        };
        let mut nested = format!("{start}a0: &a0 [x,x,x,x,x,x,x,x,x,x]\n");
        for level in 1..30 {
            let alias = vec![format!("*a{}", level - 1); 10].join(",");
            let _ = writeln!(nested, "a{level}: &a{level} [{alias}]");
        }
        assert!(read_in_time(name, &nested).is_err());

        let long_text = "x".repeat(1024 * 1024);
        let mut repeated = format!("{start}long: &long {long_text}\nlist:\n");
        for _ in 0..100_000 {
            repeated.push_str("  - *long\n");
        }
        assert!(read_in_time(name, &repeated).is_err());

        let mut wide = format!("{start}wide: &wide\n{}list:\n", "  - 1\n".repeat(300_000));
        wide.push_str(&"  - *wide\n".repeat(300_000));
        assert!(read_in_time(name, &wide).is_err());
    }
}

#[test]
fn a_long_version_in_many_dependencies_is_an_error() {
    let version = "1".repeat(1024);
    let dependencies = "\"long\", ".repeat(64 * 1024 / PACKAGE_COUNT + 1);
    let users = repeat_package(PACKAGE_COUNT, |text, i| {
        let _ = write!(
            text,
            "[[package]]\nname = \"p{i}\"\nversion = \"1.0.0\"\nsource = \"s\"\ndependencies = [{dependencies}]\n"
        );
    });
    let text =
        format!("{users}[[package]]\nname = \"long\"\nversion = \"{version}\"\nsource = \"s\"\n");
    assert!(read_in_time("Cargo.lock", &text).is_err());
}

#[test]
fn many_versions_of_one_name_are_read_in_time() {
    let poetry = repeat_package(PACKAGE_COUNT, |text, i| {
        let _ = write!(
            text,
            "[[package]]\nname = \"p\"\nversion = \"{i}\"\n[package.dependencies]\np = \"*\"\n"
        );
    });
    let read = read_in_time("poetry.lock", &poetry).unwrap();
    assert_eq!(read.packages.len(), PACKAGE_COUNT);
    assert_eq!(read.packages[0].dependencies, ["p"]);

    let nested_folders = format!(
        "{{\"lockfileVersion\":3,\"packages\":{{\"{}\":{{\"version\":\"1\"}}}}}}",
        "node_modules/a/".repeat(400_000)
    );
    let read = read_in_time("package-lock.json", &nested_folders).unwrap();
    assert_eq!(read.unread_lines, [1]);
}

#[test]
fn long_poetry_versions_and_ranges_are_read_in_time() {
    let package = |version: &str, range: &str| {
        format!(
            "[[package]]\nname = \"p\"\nversion = \"{version}\"\n[package.dependencies]\np = \"{range}\"\n"
        )
    };
    let long_version = "1.".repeat(1024 * 1024) + "1";
    let long_range = ">0,".repeat(1024 * 1024) + ">0";
    let text = package(&long_version, "*") + &package("2.0", &long_range);
    let read = read_in_time("poetry.lock", &text).unwrap();
    assert_eq!(read.packages.len(), 2);

    let many: String = (1..=8)
        .map(|number| {
            package(
                &number.to_string(),
                if number == 1 { &long_range } else { "*" },
            )
        })
        .collect();
    let read = read_in_time("poetry.lock", &many).unwrap();
    assert_eq!(read.packages.len(), 8);
}

#[test]
fn an_unclosed_requirement_line_is_read_in_time() {
    let _ = read_in_time("requirements.txt", &"a \\\n".repeat(MAX_FILE_BYTES / 4));
    let _ = read_in_time("requirements.txt", &"--hash=".repeat(MAX_FILE_BYTES / 7));
    let _ = read_in_time("yarn.lock", &"\"a@".repeat(MAX_FILE_BYTES / 3));
}

#[test]
fn yaml_directives_are_refused_before_parsing() {
    for (name, start) in [
        ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        ("yarn.lock", "__metadata:\n  version: 8\n"),
    ] {
        for line_break in ["\n", "\r", "\u{85}", "\u{2028}"] {
            let directives = repeat_package(120_000, |text, i| {
                let _ = write!(text, "%TAG !a{i}! tag:example.org,{i}:{line_break}");
            });
            let text = format!("{start}...\n{directives}--- {{}}\n");
            let error = read_in_time(name, &text).unwrap_err();
            let line = start.lines().count() + 2;
            assert_eq!(
                error,
                format!("line {line}: remove lines that start with %"),
                "{name}"
            );
        }
        let percent_in_value = format!("{start}settings: 5%\n  # %TAG\n");
        assert!(try_read(name, &percent_in_value).is_ok(), "{name}");
    }
}

#[test]
fn many_long_yarn_keys_are_read_in_time() {
    let long_key = format!("a@npm:{}", "1".repeat(2_000));
    let text = format!(
        "__metadata:\n  version: 8\n{}",
        repeat_package(3_000, |text, i| {
            let _ = write!(
                text,
                "\"{i}{long_key}\":\n  version: {i}\n  resolution: \"p{i}@npm:{i}\"\n"
            );
        })
    );
    let read = read_in_time("yarn.lock", &text).unwrap();
    assert_eq!(read.packages.len(), 3_000);
}

#[test]
fn a_version_that_is_too_long_for_the_schema_is_not_read() {
    for (length, is_read) in [(1024, true), (1025, false)] {
        let version = "1".repeat(length);
        let text = format!(
            "version = 3\n[[package]]\nname = \"a\"\nversion = \"{version}\"\nsource = \"registry+x\"\n\
             [[package]]\nname = \"b\"\nversion = \"1.0\"\nsource = \"registry+x\"\ndependencies = [\"a\"]\n"
        );
        let read = read("Cargo.lock", &text);
        let label = if is_read {
            format!("a@{version}")
        } else {
            "a".to_owned()
        };
        assert_eq!(package(&read, "b@1.0").dependencies, [label]);
        assert_eq!(read.packages[0].version.is_empty(), !is_read);
    }
}

fn lock_file_fragment() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => prop::sample::select(vec![
            "\n", "\n\n", "  ", "    ", "      ", "\t", " ", ":", "\"", "'", ",", "=", "==", "@",
            "#", "(", ")", "[", "]", "{", "}", "!", "/", "\\\n", ";", "-", "*", "&a ", "*a",
            "[[package]]\n", "name = \"a\"\n", "version = \"1\"\n", "source = \"git+x#1\"\n",
            "dependencies = [\"a\", \"b 1\"]\n", "[metadata]\n", "[package.source]\n",
            "a@^1.0.0:\n", "  version \"1\"\n", "  resolved \"x#y\"\n", "  dependencies:\n",
            "    a \"^1.0.0\"\n", "__metadata:\n", "lockfileVersion: '9.0'\n",
            "lockfileVersion: '6.0'\n", "packages:\n", "snapshots:\n", "importers:\n",
            "  a@1.0.0(b@2)(c@3):\n", "  resolution: \"a@npm:1\"\n", "GEM\n", "GIT\n", "PATH\n",
            "  specs:\n", "    a (1.0)\n", "      b (~> 1)\n", "CHECKSUMS\n",
            "  a (1.0-x) sha256=0\n", "dep\ta\tv1\n", "=>\tb\tv2\n", "=>\t./b\t\n",
            "# a v1 => b v2\n", "# a => b\n", "a==1 \\\n", "--hash=sha256:0", "-e git+x@1#egg=a\n",
            "a @ https://b\n", "{\"packages\":", "{\"\":{}}", "[{\"name\":\"a\",\"version\":\"1\"}]",
            "\"node_modules/a/node_modules/b\":{\"version\":\"1\"}", "\"lockfileVersion\":3,",
            "\"dependencies\":{\"a\":\"*\"}", "\u{e9}", "\u{feff}", "\r\n", "\0",
        ])
        .prop_map(str::to_owned),
        1 => any::<char>().prop_map(String::from),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(600))]

    #[test]
    fn random_text_never_panics(fragments in prop::collection::vec(lock_file_fragment(), 0..60)) {
        let text = fragments.concat();
        for name in FILE_NAMES {
            let _ = try_read(name, &text);
        }
        for name in ["Cargo.toml", "package.json"] {
            let _ = license_and_author_from_manifest(name, text.as_bytes());
        }
        let _ = read_locked_input_sources(text.as_bytes());
    }
}
