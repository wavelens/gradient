/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;

#[test]
fn composer() {
    let read = read("composer.lock", fixture!("composer/composer.lock"));
    assert_eq!(
        names_and_versions(&read),
        [
            "psr/container@2.0.2",
            "symfony/deprecation-contracts@v3.4.0",
            "symfony/filesystem@v7.0.3",
            "symfony/polyfill-ctype@v1.29.0",
            "symfony/polyfill-mbstring@v1.29.0",
            "symfony/service-contracts@v3.4.1",
        ]
    );
    assert!(read.records_dependencies);
    assert_eq!(
        package(&read, "symfony/filesystem@v7.0.3"),
        &LockFilePackage {
            ecosystem: Some("composer".into()),
            name: "symfony/filesystem".into(),
            version: "v7.0.3".into(),
            license: Some("MIT".into()),
            author: Some(
                "Fabien Potencier <fabien@symfony.com>, Symfony Community <https://symfony.com/contributors>"
                    .into()
            ),
            repository: Some("https://github.com/symfony/filesystem.git".into()),
            source: Some(
                "git+https://github.com/symfony/filesystem.git@2890e3a825bc0c0558526c04499c13f83e1b6b12"
                    .into()
            ),
            dependencies: vec![
                "symfony/polyfill-ctype@v1.29.0".into(),
                "symfony/polyfill-mbstring@v1.29.0".into(),
            ],
            ..Default::default()
        }
    );
}

#[test]
fn composer_finds_the_package_that_provides_a_requirement() {
    let read = read(
        "composer.lock",
        r#"{
  "packages": [
    {
      "name": "acme/app-log",
      "version": "1.0.0",
      "license": ["MIT", "Apache-2.0"],
      "require": { "php": ">=8", "ext-json": "*", "psr/log-implementation": "1.0", "acme/unknown": "*" },
      "dist": { "type": "zip", "url": "https://example.org/app-log.zip", "shasum": "0123456789abcdef0123456789abcdef01234567" }
    },
    { "name": "monolog/monolog", "version": "3.0.0", "provide": { "psr/log-implementation": "3.0.0" } },
    { "version": "3.0.0" }
  ]
}"#,
    );
    assert_eq!(read.packages.len(), 2);
    let log = package(&read, "acme/app-log@1.0.0");
    assert_eq!(log.dependencies, ["monolog/monolog@3.0.0"]);
    assert_eq!(log.license.as_deref(), Some("MIT OR Apache-2.0"));
    assert_eq!(
        log.source.as_deref(),
        Some("https://example.org/app-log.zip")
    );
    assert_eq!(
        log.checksum.as_deref(),
        Some("sha1:0123456789abcdef0123456789abcdef01234567")
    );
    assert_eq!(read.unread_lines, [1]);
}

#[test]
fn gemfile() {
    let read = read("Gemfile.lock", fixture!("gem/Gemfile.lock"));
    assert_eq!(read.packages.len(), 22);
    assert!(read.records_dependencies);
    assert_eq!(read.unread_lines, Vec::<u32>::new());
    assert_eq!(
        package(&read, "anystyle@1.6.0"),
        &LockFilePackage {
            ecosystem: Some("gem".into()),
            name: "anystyle".into(),
            version: "1.6.0".into(),
            source: Some(
                "git+https://github.com/inukshuk/anystyle.git@c6f5fb2fa6e8ce9456ad1e1e88d6bba5f3d7731d"
                    .into()
            ),
            dependencies: vec![
                "anystyle-data@1.3.0".into(),
                "bibtex-ruby@6.1.0".into(),
                "namae@1.2.0".into(),
                "wapiti@2.1.0".into(),
            ],
            ..Default::default()
        }
    );
    assert_eq!(
        package(&read, "psych@5.2.6").dependencies,
        ["date@3.4.1", "stringio@3.1.7"]
    );
}

#[test]
fn a_gem_for_several_platforms_is_one_package() {
    let read = read(
        "Gemfile.lock",
        "GEM\n  remote: https://rubygems.org/\n  specs:\n\
         \x20   nokogiri (1.18.8)\n      mini_portile2 (~> 2.8.2)\n      bundler (>= 1.2)\n\
         \x20   nokogiri (1.18.8-x86_64-linux-gnu)\n      racc (~> 1.4)\n\
         \x20   mini_portile2 (2.8.9)\n    racc (1.8.1)\n    what\n\n\
         NEW SECTION\n  thing\n\n\
         CHECKSUMS\n  nokogiri (1.18.8) sha256=4444444444444444444444444444444444444444444444444444444444444444\n\
         \x20 nokogiri (1.18.8-x86_64-linux-gnu) sha256=5555555555555555555555555555555555555555555555555555555555555555\n",
    );
    assert_eq!(
        names_and_versions(&read),
        ["mini_portile2@2.8.9", "nokogiri@1.18.8", "racc@1.8.1"]
    );
    let nokogiri = package(&read, "nokogiri@1.18.8");
    assert_eq!(nokogiri.dependencies, ["mini_portile2@2.8.9", "racc@1.8.1"]);
    assert_eq!(
        nokogiri.checksum,
        Some(format!("sha256:{}", "4".repeat(64)))
    );
    assert_eq!(read.unread_lines, [11, 13]);
}

#[test]
fn nuget() {
    let read = read("packages.lock.json", fixture!("nuget/packages.lock.json"));
    assert_eq!(read.packages.len(), 3);
    assert!(read.records_dependencies);
    assert_eq!(
        package(&read, "BlackFox.CommandLine@1.0.0"),
        &LockFilePackage {
            ecosystem: Some("nuget".into()),
            name: "BlackFox.CommandLine".into(),
            version: "1.0.0".into(),
            dependencies: vec!["FSharp.Core@8.0.401".into()],
            ..Default::default()
        }
    );
}

#[test]
fn nuget_reads_each_framework_and_leaves_out_own_projects() {
    let read = read(
        "packages.lock.json",
        r#"{
  "version": 1,
  "dependencies": {
    "net8.0": {
      "Acme.Lib": { "type": "Project", "dependencies": { "Serilog": "[3.0.0, )" } },
      "Serilog": { "type": "Transitive", "resolved": "3.0.0" },
      "Serilog.Sinks": { "type": "Direct", "resolved": "1.0.0", "dependencies": { "serilog": "2.0.0" } }
    },
    "net8.0/linux-x64": {
      "Native": { "type": "Transitive", "resolved": "4.0.0", "dependencies": { "Serilog": "2.0.0" } }
    },
    "net9.0": {
      "Serilog": { "type": "Transitive", "resolved": "4.0.0" },
      "Serilog.Sinks": { "type": "Direct", "resolved": "1.0.0", "dependencies": { "Serilog": "2.0.0" } }
    }
  }
}"#,
    );
    assert_eq!(
        names_and_versions(&read),
        [
            "Native@4.0.0",
            "Serilog.Sinks@1.0.0",
            "Serilog@3.0.0",
            "Serilog@4.0.0"
        ]
    );
    assert_eq!(
        package(&read, "Serilog.Sinks@1.0.0").dependencies,
        ["Serilog@3.0.0", "Serilog@4.0.0"]
    );
    assert_eq!(
        package(&read, "Native@4.0.0").dependencies,
        ["Serilog@3.0.0"]
    );
    assert!(try_read("packages.lock.json", r#"{"version": 3}"#).is_err());
}

#[test]
fn a_gemfile_lock_of_bundler_4_has_no_unread_lines() {
    let read = read("Gemfile.lock", fixture!("gem_4/Gemfile.lock"));
    assert_eq!(names_and_versions(&read), ["rubydex@0.4.4"]);
    assert_eq!(
        package(&read, "rubydex@0.4.4").checksum.as_deref(),
        Some("sha256:f506bcc9f4ef4c55ac1312392410f95392ce919a4c0b0c36a18f243969bdd2ba")
    );
    assert_eq!(read.unread_lines, Vec::<u32>::new());
}

#[test]
fn lines_before_the_first_gemfile_section_are_unread() {
    let read = read("Gemfile.lock", "  specs:\n    rake (13.0.0)\n");
    assert_eq!(read.unread_lines, [1, 2]);
}
