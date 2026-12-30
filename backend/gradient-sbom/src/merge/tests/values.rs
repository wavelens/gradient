/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;
use crate::OpenQuestionKind::{MissingCreator, MissingLicense, MissingVersion};

#[test]
fn a_package_with_all_values_raises_no_question() {
    let bom = merge(&input_with(
        facts("openssl", "3.5.9")
            .nixpkgs_license("Apache-2.0")
            .homepage("https://github.com/openssl/openssl"),
    ));
    assert_eq!(bom.questions, []);
    assert!(bom.closure_known);
    assert_eq!(bom.roots, ["nix:openssl@3.5.9"]);

    let openssl = &bom.packages[0];
    assert_eq!(openssl.id, "nix:openssl@3.5.9");
    assert_eq!(openssl.answer_key, "nix:openssl");
    assert_eq!(openssl.name.value, "openssl");
    assert_eq!(bom.version_text("nix:openssl@3.5.9"), Some("3.5.9"));
    assert_eq!(
        openssl.license,
        Some(ValueWithSource {
            value: license("Apache-2.0"),
            source: ValueSource::Nixpkgs
        })
    );
    assert_eq!(
        openssl.creator,
        Some(ValueWithSource {
            value: CreatorContact {
                name: Some("openssl".into()),
                email_or_url: "https://github.com/openssl".into()
            },
            source: ValueSource::Nixpkgs
        })
    );
    assert_eq!(
        openssl.purl.as_deref(),
        Some("pkg:github/openssl/openssl@3.5.9")
    );
    assert!(openssl.delivered && openssl.dependencies_known);
}

#[test]
fn a_detected_license_is_a_suggestion_and_not_an_answer() {
    let bom = merge(&input_with(facts("ring", "0.17.8").license_file(
        "src/LICENSE",
        "ISC",
        0.97,
    )));
    assert!(bom.packages[0].license.is_none());
    assert_eq!(bom.questions[0].kind, MissingLicense);
    assert_eq!(bom.questions[0].field, AnswerField::License);
    assert_eq!(bom.questions[0].file.as_deref(), Some("src/LICENSE"));
    assert_eq!(
        bom.questions[0].suggestions,
        [LicenseOrCreatorSuggestion {
            value: "ISC".into(),
            found_in: "src/LICENSE".into(),
            confidence: Some(0.97)
        }]
    );
}

#[test]
fn a_license_of_a_subfolder_is_suggested_last_and_with_its_folder() {
    let nested = "src/third_party/fiat/LICENSE";
    let nested_source = format!("license file of a subfolder: {nested}");
    let unfree = NixMetaLicense::NameOnly("unfree".into());
    let cases = [
        (
            None,
            NixMetaLicense::Missing,
            vec![("MIT", &*nested_source)],
        ),
        (
            None,
            unfree.clone(),
            vec![("unfree", "nixpkgs"), ("MIT", &nested_source)],
        ),
        (
            Some("ISC"),
            unfree,
            vec![
                ("unfree", "nixpkgs"),
                ("ISC", "src/LICENSE"),
                ("MIT", &nested_source),
            ],
        ),
        (
            Some("MIT"),
            NixMetaLicense::Missing,
            vec![("MIT", "src/LICENSE")],
        ),
    ];
    for (top_license, nix_license, expected) in cases {
        let input = input_with(facts("ring", "0.17.8").change(|facts| {
            facts.nix_license = nix_license;
            facts.license_files = vec![
                LicenseFile {
                    path: nested.into(),
                    sha256: "sha of MIT".into(),
                    detected: Some((license("MIT"), 0.99)),
                },
                LicenseFile {
                    path: "src/LICENSE".into(),
                    sha256: "sha of the top file".into(),
                    detected: top_license.map(|found| (license(found), 0.97)),
                },
            ];
        }));
        let bom = merge(&input);
        let question = &bom.questions[0];
        assert_eq!(question.file.as_deref(), Some("src/LICENSE"));
        let suggestions = question.suggestions.iter();
        let found: Vec<_> = suggestions
            .map(|suggestion| (&*suggestion.value, &*suggestion.found_in))
            .collect();
        assert_eq!(found, expected);
    }
}

#[test]
fn an_answer_applies_while_the_license_file_is_the_same() {
    let input = input_with(
        facts("ring", "0.17.8")
            .homepage("https://github.com/briansmith/ring")
            .license_file("src/LICENSE", "ISC", 0.97)
            .license_file("src/third_party/LICENSE", "MIT", 0.99),
    );
    let saved = answer(
        "nix:ring",
        AnswerField::License,
        None,
        Some("sha of ISC"),
        json!("ISC AND OpenSSL"),
    );
    let bom = merge_with(&input, &[saved]);
    assert_eq!(
        bom.packages[0].license,
        Some(ValueWithSource {
            value: license("ISC AND OpenSSL"),
            source: anna()
        })
    );
    assert_eq!(bom.questions, []);
}

#[test]
fn an_answer_is_the_first_suggestion_when_the_license_file_changed() {
    let input = input_with(facts("ring", "0.17.8").license_file("src/LICENSE", "ISC", 0.97));
    let old = answer(
        "nix:ring",
        AnswerField::License,
        None,
        Some("sha of another file"),
        json!("OpenSSL"),
    );
    let bom = merge_with(&input, &[old]);
    assert!(bom.packages[0].license.is_none());
    let values: Vec<_> = bom.questions[0]
        .suggestions
        .iter()
        .map(|suggestion| suggestion.value.as_str())
        .collect();
    assert_eq!(values, ["OpenSSL", "ISC"]);
}

#[test]
fn without_license_file_an_answer_applies_while_the_nixpkgs_license_text_is_the_same() {
    let unfree = NixMetaLicense::NameOnly("unfree".into());
    for (nix_license, expected_text) in [(NixMetaLicense::Missing, ""), (unfree, "unfree")] {
        let saved = answer(
            "nix:gateway",
            AnswerField::License,
            None,
            Some(expected_text),
            json!("LicenseRef-acme-eula"),
        );
        for version in ["2.4.0", "2.5.0"] {
            let gateway = facts("gateway", version)
                .homepage("https://acme.example")
                .change(|facts| facts.nix_license = nix_license.clone());
            let bom = merge_with(&input_with(gateway), std::slice::from_ref(&saved));
            assert_eq!(bom.questions, [], "{version}");
        }
        let changed = complete("gateway", "2.6.0").nixpkgs_license("MIT");
        let bom = merge_with(&input_with(changed), &[saved]);
        assert_eq!(bom.asked(), [("nix:gateway@2.6.0", &MissingLicense, None)]);
        let suggested: Vec<_> = bom.questions[0]
            .suggestions
            .iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect();
        assert_eq!(suggested, ["LicenseRef-acme-eula", "MIT"]);
    }
}

#[test]
fn a_corrected_value_keeps_the_declared_license() {
    let input = input_with(complete("ffmpeg", "8.0").nixpkgs_license("GPL-3.0-only"));
    let corrected = answer(
        "nix:ffmpeg",
        AnswerField::License,
        None,
        Some("GPL-3.0-only"),
        json!("LGPL-2.1-only"),
    );
    let bom = merge_with(&input, &[corrected]);
    assert_eq!(
        bom.license_text("nix:ffmpeg@8.0").as_deref(),
        Some("LGPL-2.1-only")
    );
    assert_eq!(
        bom.packages[0].declared_license,
        Some(license("GPL-3.0-only"))
    );
}

#[test]
fn unfree_becomes_a_question_with_the_nixpkgs_name() {
    let bom = merge(&input_with(
        facts("gateway", "2.4.0")
            .homepage("https://acme.example")
            .change(|facts| facts.nix_license = NixMetaLicense::NameOnly("unfree".into())),
    ));
    assert_eq!(bom.asked(), [("nix:gateway@2.4.0", &MissingLicense, None)]);
    assert_eq!(
        bom.questions[0].suggestions,
        [LicenseOrCreatorSuggestion {
            value: "unfree".into(),
            found_in: "nixpkgs".into(),
            confidence: None
        }]
    );
}

#[test]
fn a_common_license_name_is_suggested_as_its_spdx_id() {
    let in_lock_file = |license: &str| {
        let package = LockFilePackage {
            license: Some(license.into()),
            ..entry("tokio", "1.0.0")
        };
        complete("gateway", "2.4.0").lock("src/Cargo.lock", "a", Ok(listed([package])))
    };
    let in_manifest = |license: &str| {
        let manifest = manifest("src/package.json", "gateway", Some(license), None);
        facts("gateway", "2.4.0")
            .homepage("https://acme.example")
            .change(|facts| facts.source_root_manifests = vec![manifest])
    };
    for (package, value, found_in) in [
        (
            in_lock_file("New BSD"),
            "BSD-3-Clause",
            "Cargo.toml: New BSD",
        ),
        (
            in_manifest("Apache License 2.0"),
            "Apache-2.0",
            "src/package.json: Apache License 2.0",
        ),
        (in_manifest("BSD"), "BSD", "src/package.json"),
    ] {
        let bom = merge(&input_with(package));
        assert_eq!(bom.questions.len(), 1, "{value}");
        assert_eq!(bom.questions[0].kind, MissingLicense);
        let [suggestion] = bom.questions[0].suggestions.as_slice() else {
            panic!("one suggestion for {value}");
        };
        assert_eq!(suggestion.value, value);
        assert_eq!(suggestion.found_in, found_in);
    }
}

#[test]
fn packages_with_the_same_license_file_are_named_in_the_question() {
    let with_license =
        |name, detected| facts(name, "1.0").license_file("src/LICENSE", detected, 0.95);
    let bom = merge(&input_of([
        with_license("ring", "ISC"),
        with_license("ring-core", "ISC"),
        with_license("webpki", "MIT"),
        facts("empty", "1.0"),
        facts("bare", "1.0"),
    ]));
    let same = |id: &str| {
        let question = bom
            .questions
            .iter()
            .find(|question| question.package == id && question.kind == MissingLicense)
            .expect("license is asked");
        question.same_license_file.clone()
    };
    assert_eq!(same("nix:ring@1.0"), ["nix:ring-core@1.0"]);
    assert_eq!(same("nix:ring-core@1.0"), ["nix:ring@1.0"]);
    assert!(same("nix:webpki@1.0").is_empty());
    assert!(same("nix:empty@1.0").is_empty());
}

#[test]
fn only_packages_with_the_same_first_suggestion_share_a_license_answer() {
    let text_only = |name| facts(name, "1.0").license_file("src/COPYING", "AGPL-3.0-only", 0.99);
    let suggested = |name, license: &str| {
        text_only(name).change(|facts| {
            facts.nix_license = NixMetaLicense::SuggestedFromPackage {
                license: license.into(),
                pname: name.into(),
            };
        })
    };
    let bom = merge(&input_of([
        text_only("alarm-relay"),
        text_only("alarm-relay-core"),
        suggested("sensor-daemon", "AGPL-3.0-or-later"),
        suggested("sensor-tools", "AGPL-3.0+"),
        suggested("sensor-web", "AGPL-3.0"),
    ]));
    let same = |name: &str| {
        let id = format!("nix:{name}@1.0");
        let mut questions = bom.questions.iter();
        let question = questions
            .find(|question| question.package == id && question.kind == MissingLicense)
            .expect("license is asked");
        question.same_license_file.clone()
    };
    assert_eq!(
        same("alarm-relay"),
        ["nix:alarm-relay-core@1.0", "nix:sensor-web@1.0"]
    );
    assert_eq!(same("sensor-daemon"), ["nix:sensor-tools@1.0"]);
}

#[test]
fn a_package_with_different_suggestions_shares_no_license_answer() {
    let mit = |name| facts(name, "1.0").license_file("src/LICENSE", "MIT", 0.99);
    let with_gpl_text =
        |name| mit(name).license_file("src/third_party/x/COPYING", "GPL-2.0-only", 0.99);
    let bom = merge(&input_of([
        mit("gateway"),
        mit("gateway-core"),
        with_gpl_text("ring"),
        with_gpl_text("ring-core"),
    ]));
    let shared: Vec<_> = bom
        .questions
        .iter()
        .filter(|question| question.kind == MissingLicense)
        .map(|question| (&*question.package, question.same_license_file.join(" ")))
        .collect();
    assert_eq!(
        shared,
        [
            ("nix:gateway-core@1.0", "nix:gateway@1.0".to_owned()),
            ("nix:gateway@1.0", "nix:gateway-core@1.0".to_owned()),
            ("nix:ring-core@1.0", String::new()),
            ("nix:ring@1.0", String::new()),
        ]
    );
}

#[test]
fn a_package_without_version_gets_the_date_it_was_first_stored() {
    let bom = merge(&input_with(complete("deploy.sh", "")));
    assert_eq!(bom.packages[0].id, "nix:deploy.sh");
    assert_eq!(
        bom.packages[0].version,
        Some(ValueWithSource {
            value: "2026-12-01T09:30:00Z".into(),
            source: ValueSource::FirstStoredDate
        })
    );
    assert_eq!(
        bom.packages[0].purl.as_deref(),
        Some("pkg:generic/deploy.sh")
    );
    assert_eq!(bom.questions, []);
}

#[test]
fn a_lock_file_entry_without_version_raises_missing_version() {
    let read = listed([entry("ring", "")]);
    let input =
        input_with(complete("gateway", "2.4.0").lock("src/custom.lock", "a", Ok(read.clone())));
    let bom = merge(&input);
    assert_eq!(bom.asked(), [("cargo:ring", &MissingVersion, None)]);
    assert_eq!(bom.questions[0].field, AnswerField::Version);
    assert_eq!(bom.version_text("cargo:ring"), None);

    for (value, version) in [
        (json!("0.17.8"), "0.17.8"),
        (json!(null), "2026-12-01T09:30:00Z"),
    ] {
        let saved = answer(
            "cargo:ring",
            AnswerField::Version,
            None,
            Some("nix:gateway src/custom.lock"),
            value,
        );
        let bom = merge_with(&input, &[saved]);
        assert_eq!(bom.questions, []);
        assert_eq!(bom.version_text("cargo:ring"), Some(version));
    }
}

#[test]
fn a_lock_file_entry_without_version_raises_nothing_when_the_reader_says_the_file_has_no_versions()
{
    let without_versions = LockFileReadResult {
        has_no_versions: true,
        ..listed([entry("ring", "")])
    };
    let bom = merge(&input_with(complete("gateway", "2.4.0").lock(
        "src/custom.lock",
        "a",
        Ok(without_versions),
    )));
    assert_eq!(bom.questions, []);
    assert_eq!(bom.version_text("cargo:ring"), Some("2026-12-01T09:30:00Z"));
}

#[test]
fn a_version_answer_belongs_to_one_store_path() {
    let input = input_with(complete("deploy.sh", ""));
    let path = input.derivations[0].store_path.clone();
    for (expected_text, version) in [(path.as_str(), Some("7")), ("/nix/store/another", None)] {
        let saved = answer(
            "nix:deploy.sh",
            AnswerField::Version,
            None,
            Some(expected_text),
            json!("7"),
        );
        let bom = merge_with(&input, &[saved]);
        assert_eq!(bom.version_text("nix:deploy.sh"), version);
        let asked = bom.questions.iter().map(|open| &open.kind);
        assert!(asked.eq(version.is_none().then_some(&MissingVersion)));
    }
}

#[test]
fn a_corrected_name_declared_license_cpe_purl_and_source_url_win() {
    let input = input_with(
        complete("openssl", "3.5.9")
            .source_url("https://files.example/openssl.tar.gz")
            .change(|facts| {
                facts.cpe = Some("cpe:2.3:a:old:openssl:3.5.9:*:*:*:*:*:*:*".into());
                facts.purls = vec!["pkg:generic/old@3.5.9".into()];
            }),
    );
    let new_cpe = "cpe:2.3:a:openssl:openssl:3.5.9:*:*:*:*:*:*:*";
    let set = |field, value: &str| {
        let expected_text = value.contains("3.5.9").then_some("3.5.9");
        answer("nix:openssl", field, None, expected_text, json!(value))
    };
    let bom = merge_with(
        &input,
        &[
            set(AnswerField::Name, "OpenSSL"),
            set(AnswerField::DeclaredLicense, "Apache-2.0"),
            set(AnswerField::Cpe, new_cpe),
            set(AnswerField::Purl, "pkg:generic/openssl@3.5.9"),
            set(
                AnswerField::SourceUrl,
                "https://user:pw@openssl.example/source",
            ),
            set(AnswerField::Creator, "OpenSSL <info@openssl.example>"),
        ],
    );
    let openssl = &bom.packages[0];
    assert_eq!(openssl.id, "nix:openssl@3.5.9");
    assert_eq!(
        openssl.name,
        ValueWithSource {
            value: "OpenSSL".into(),
            source: anna()
        }
    );
    assert_eq!(openssl.declared_license, Some(license("Apache-2.0")));
    assert_eq!(openssl.cpe.as_deref(), Some(new_cpe));
    assert_eq!(openssl.purl.as_deref(), Some("pkg:generic/openssl@3.5.9"));
    assert_eq!(
        openssl.source_url.as_deref(),
        Some("https://openssl.example/source")
    );
    assert_eq!(
        openssl.creator.as_ref().map(|creator| &creator.value),
        Some(&CreatorContact {
            name: Some("OpenSSL".into()),
            email_or_url: "info@openssl.example".into()
        })
    );

    let before = merge(&input);
    assert_eq!(
        before.packages[0].purl.as_deref(),
        Some("pkg:generic/old@3.5.9")
    );
}

#[test]
fn unusable_answers_leave_the_question_open() {
    let input = input_with(facts("gateway", "2.4.0"));
    for (field, value) in [
        (AnswerField::License, json!("no such license")),
        (AnswerField::License, json!(7)),
        (AnswerField::Creator, json!("Acme")),
        (AnswerField::Creator, json!("/home/acme")),
        (AnswerField::Creator, json!({"email": "info@acme.example"})),
    ] {
        let bom = merge_with(&input, &[value_answer("nix:gateway", field, value.clone())]);
        assert_eq!(bom.questions.len(), 2, "{field:?} {value}");
    }
}

#[test]
fn a_registry_url_is_no_creator() {
    let ring = LockFilePackage {
        author: None,
        source: Some("registry+https://github.com/rust-lang/crates.io-index".into()),
        ..entry("ring", "0.17.8")
    };
    let bom = merge(&input_with(complete("gateway", "2.4.0").lock(
        "src/Cargo.lock",
        "a",
        Ok(listed([ring])),
    )));
    assert_eq!(bom.asked(), [("cargo:ring@0.17.8", &MissingCreator, None)]);
    assert_eq!(bom.package("cargo:ring@0.17.8").source_url, None);
}

#[test]
fn a_comma_in_quotes_belongs_to_the_name_of_a_creator() {
    for (author, name, contact) in [
        (
            "\"Anchore, Inc\" <https://anchore.example>",
            "Anchore, Inc",
            "https://anchore.example",
        ),
        (
            "The Ring Developers, Brian <brian@ring.example>",
            "Brian",
            "brian@ring.example",
        ),
    ] {
        let package = LockFilePackage {
            ecosystem: Some("cargo".into()),
            author: Some(author.into()),
            ..entry("ring", "1.0.0")
        };
        let bom = merge(&input_with(complete("gateway", "2.4.0").lock(
            "src/a.lock",
            "a",
            Ok(listed([package])),
        )));
        let creator = bom.package("cargo:ring@1.0.0").creator.as_ref().unwrap();
        assert_eq!(creator.value.name.as_deref(), Some(name));
        assert_eq!(creator.value.email_or_url, contact);
    }
}

#[test]
fn a_creator_is_made_from_author_repository_and_source() {
    for (ecosystem, name, author, repository, source, expected) in [
        (
            "cargo",
            "ring",
            Some("Brian <brian@ring.example>"),
            Some("https://github.com/briansmith/ring"),
            None,
            Some("brian@ring.example"),
        ),
        (
            "cargo",
            "ring",
            Some("The Ring Developers"),
            Some("https://github.com/briansmith/ring"),
            None,
            Some("https://github.com/briansmith"),
        ),
        (
            "cargo",
            "ring",
            None,
            Some("https://git.acme.example/lib/ring.git"),
            None,
            None,
        ),
        (
            "cargo",
            "ring",
            None,
            Some("https://git.kernel.org/pub/scm/linux/kernel/git/a/ring.git"),
            Some("https://git.acme.example/ring"),
            None,
        ),
        (
            "cargo",
            "ring",
            None,
            Some("https://gitlab.acme.example/lib/ring.git"),
            None,
            Some("https://gitlab.acme.example/lib"),
        ),
        (
            "cargo",
            "ring",
            None,
            None,
            Some("git+https://user:pw@github.com/acme/ring?rev=1#1f2e"),
            Some("https://github.com/acme"),
        ),
        (
            "cargo",
            "ring",
            None,
            Some("https://crates.io/crates/ring"),
            None,
            None,
        ),
        (
            "npm",
            "ring",
            None,
            None,
            Some("https://registry.npmjs.org/a/-/a-1.0.0.tgz"),
            None,
        ),
        (
            "golang",
            "github.com/spf13/cobra",
            None,
            None,
            None,
            Some("https://github.com/spf13"),
        ),
        (
            "golang",
            "k8s.io/api",
            None,
            None,
            None,
            Some("https://k8s.io/api"),
        ),
        (
            "golang",
            "gitee.com/acme/tool",
            None,
            None,
            None,
            Some("https://gitee.com/acme"),
        ),
        (
            "golang",
            "notabug.org/acme/tool",
            None,
            None,
            None,
            Some("https://notabug.org/acme"),
        ),
        (
            "golang",
            "git.internal.corp/team/lib",
            None,
            None,
            None,
            None,
        ),
        ("golang", "local.module/x", None, None, None, None),
        ("golang", "gopkg.in/yaml.v3", None, None, None, None),
        ("golang", "internal/tools", None, None, None, None),
    ] {
        let package = LockFilePackage {
            ecosystem: Some(ecosystem.into()),
            author: author.map(Into::into),
            repository: repository.map(Into::into),
            source: source.map(Into::into),
            ..entry(name, "1.0.0")
        };
        let bom = merge(&input_with(complete("gateway", "2.4.0").lock(
            "src/a.lock",
            "a",
            Ok(listed([package])),
        )));
        let id = format!("{ecosystem}:{name}@1.0.0");
        assert_eq!(
            bom.creator_contact(&id),
            expected,
            "{author:?} {repository:?}"
        );
    }
}

fn manifest(path: &str, name: &str, license: Option<&str>, author: Option<&str>) -> ManifestFile {
    ManifestFile {
        path: path.into(),
        sha256: path.into(),
        package: PackageLicenseAuthorRepository {
            name: Some(name.into()),
            license: license.map(Into::into),
            author: author.map(Into::into),
            ..Default::default()
        },
    }
}

#[test]
fn a_custom_license_without_its_text_is_asked_for_every_source() {
    let reference = "LicenseRef-Proprietary";
    let of_manifest = facts("gateway", "2.4.0")
        .homepage("https://acme.example")
        .change(|facts| {
            let manifest = manifest("src/Cargo.toml", "gateway", Some(reference), None);
            facts.source_root_manifests = vec![manifest];
        });
    let crate_entry = LockFilePackage {
        license: Some(reference.into()),
        author: Some("Acme <info@acme.example>".into()),
        ..entry("eula", "1.0.0")
    };
    let of_lock_entry =
        complete("gateway", "2.4.0").lock("src/Cargo.lock", "a", Ok(listed([crate_entry])));
    for (case, id, package) in [
        ("manifest", "nix:gateway@2.4.0", of_manifest),
        ("lock file", "cargo:eula@1.0.0", of_lock_entry),
        (
            "nixpkgs",
            "nix:gateway@2.4.0",
            complete("gateway", "2.4.0").nixpkgs_license(reference),
        ),
        (
            "part of an expression",
            "nix:gateway@2.4.0",
            complete("gateway", "2.4.0").nixpkgs_license("MIT AND LicenseRef-Proprietary"),
        ),
    ] {
        let mut input = input_with(package);
        let bom = merge(&input);
        assert_eq!(bom.asked(), [(id, &MissingLicense, None)], "{case}");
        let suggested = &bom.questions[0].suggestions[0].value;
        assert!(suggested.contains(reference), "{case}: {suggested}");
        assert!(bom.package(id).license.is_none(), "{case}");

        input.custom_licenses = vec![CustomLicense {
            license_ref: reference.into(),
            name: "Proprietary".into(),
            text: "All rights reserved.".into(),
        }];
        let bom = merge(&input);
        assert_eq!(bom.questions, [], "{case}");
        assert_eq!(bom.custom_licenses, input.custom_licenses, "{case}");
    }
}

#[test]
fn a_manifest_of_another_scope_changes_no_license() {
    let of = |name: &str, scope: &str| {
        let manifest = manifest("src/package.json", scope, Some("ISC"), None);
        facts(name, "2.4.0")
            .source_url("https://github.com/Acme/gateway/archive/v2.4.0.tar.gz")
            .change(|facts| facts.source_root_manifests = vec![manifest])
    };
    for (name, manifest_name, expected) in [
        ("gateway", "@other/gateway", None),
        ("gateway", "@acme/gateway", Some("ISC")),
        ("other-gateway", "@other/gateway", Some("ISC")),
        ("gateway", "gateway", Some("ISC")),
    ] {
        let bom = merge(&input_with(of(name, manifest_name)));
        assert_eq!(
            bom.license_text(&format!("nix:{name}@2.4.0")).as_deref(),
            expected,
            "{name} {manifest_name}"
        );
    }
}

#[test]
fn different_licenses_in_manifest_and_nixpkgs_ask_with_both() {
    let id = "nix:gateway@2.4.0";
    let build = |nixpkgs: NixMetaLicense, manifests: &[&str]| {
        let manifests = manifests
            .iter()
            .enumerate()
            .map(|(index, license)| {
                manifest(&format!("src/{index}.json"), "gateway", Some(license), None)
            })
            .collect();
        input_with(facts("gateway", "2.4.0").change(|facts| {
            facts.nix_license = nixpkgs;
            facts.source_root_manifests = manifests;
        }))
    };
    let nixpkgs = |text: &str| NixMetaLicense::Expression(license(text));
    let list = |text: &str| NixMetaLicense::LicenseList(license(text));
    let unknown = NixMetaLicense::NameOnly("Unfree".into());
    for (input, expected) in [
        (
            build(list("Apache-2.0 AND MIT"), &["MIT OR ISC"]),
            &["ISC OR MIT", "Apache-2.0 AND MIT"][..],
        ),
        (
            build(list("Apache-2.0 AND MIT"), &["MIT"]),
            &["MIT", "Apache-2.0 AND MIT"],
        ),
        (
            build(nixpkgs("Apache-2.0 AND MIT"), &["MIT OR Apache-2.0"]),
            &["Apache-2.0 OR MIT", "Apache-2.0 AND MIT"],
        ),
        (
            build(
                list("Apache-2.0 AND MIT"),
                &["MIT OR Apache-2.0", "MIT AND Apache-2.0"],
            ),
            &["Apache-2.0 OR MIT", "Apache-2.0 AND MIT"],
        ),
        (
            build(list("Apache-2.0 AND MIT"), &["MIT OR Apache-2.0", "MIT"]),
            &["Apache-2.0 OR MIT", "MIT", "Apache-2.0 AND MIT"],
        ),
        (
            build(nixpkgs("AGPL-3.0-only"), &["ISC"]),
            &["ISC", "AGPL-3.0-only"][..],
        ),
        (build(nixpkgs("MIT"), &["MIT", "ISC"]), &["MIT", "ISC"]),
        (build(unknown, &["MIT"]), &["MIT", "Unfree"]),
    ] {
        let bom = merge(&input);
        assert_eq!(bom.license_text(id), None);
        let mut questions = bom.questions.iter();
        let open = questions
            .find(|open| open.kind == OpenQuestionKind::MissingLicense)
            .expect("the license is asked");
        let suggestions: Vec<_> = open.suggestions.iter().map(|found| &found.value).collect();
        assert_eq!(suggestions, expected);
    }
    for (input, expected) in [
        (
            build(list("Apache-2.0 AND MIT"), &["MIT OR Apache-2.0"]),
            "Apache-2.0 OR MIT",
        ),
        (
            build(list("Apache-2.0 AND MIT"), &["MIT/Apache-2.0"]),
            "Apache-2.0 OR MIT",
        ),
        (build(list("Apache-2.0 AND MIT"), &[]), "Apache-2.0 AND MIT"),
        (build(nixpkgs("GPL-3.0-only"), &["GPL-3.0"]), "GPL-3.0-only"),
        (
            build(nixpkgs("Apache-2.0 OR MIT"), &["MIT/Apache-2.0"]),
            "Apache-2.0 OR MIT",
        ),
    ] {
        assert_eq!(merge(&input).license_text(id).as_deref(), Some(expected));
    }
}

#[test]
fn suggestions_with_different_values_are_reported() {
    let build = |suggestions: &[&str]| {
        let gateway = facts("gateway", "2.4.0");
        let suggestions = suggestions.iter().enumerate();
        input_with(suggestions.fold(gateway, |gateway, (index, license)| {
            gateway.license_file(&format!("src/{index}/LICENSE"), license, 0.97)
        }))
    };
    let differ = |input: &MergeSbomInput, answers: &[PackageFieldOverride]| {
        let bom = merge_with(input, answers);
        let mut questions = bom.questions.iter();
        let open = questions.find(|open| open.kind == MissingLicense);
        open.expect("the license is asked").suggestions_differ()
    };
    for (licenses, expected) in [
        (&[][..], false),
        (&["ISC"], false),
        (&["ISC", "MIT"], true),
        (&["GPL-3.0", "GPL-3.0-only"], false),
        (&["GPL-2.0-only", "GPL-3.0-only"], true),
    ] {
        assert_eq!(differ(&build(licenses), &[]), expected, "{licenses:?}");
    }

    let with_name = facts("gateway", "2.4.0")
        .license_file("src/LICENSE", "ISC", 0.97)
        .change(|facts| facts.nix_license = NixMetaLicense::NameOnly("public domain".into()));
    assert!(differ(&input_with(with_name), &[]));

    for (license, expected) in [("ISC", false), ("MIT", true)] {
        let earlier = answer(
            "nix:gateway",
            AnswerField::License,
            None,
            Some("sha of another file"),
            json!(license),
        );
        assert_eq!(
            differ(&build(&["ISC"]), &[earlier]),
            expected,
            "earlier {license}"
        );
    }
}

#[test]
fn a_gnu_license_text_does_not_contradict_or_later_of_nixpkgs_or_a_manifest() {
    let ask = |copied: &str, texts: &[&str]| {
        let of_other_package = NixMetaLicense::SuggestedFromPackage {
            license: copied.into(),
            pname: "other".into(),
        };
        let gateway =
            facts("gateway", "2.4.0").change(|facts| facts.nix_license = of_other_package);
        let input = input_with(texts.iter().fold(gateway, |gateway, license| {
            gateway.license_file(&format!("src/{license}.txt"), license, 0.97)
        }));
        let mut questions = merge(&input).questions.into_iter();
        questions
            .find(|open| open.kind == MissingLicense)
            .expect("the license is asked")
    };
    for (copied, texts, expected) in [
        ("GPL-3.0-or-later", &["GPL-3.0-only"][..], false),
        ("LGPL-2.1-or-later", &["LGPL-2.1-only"], false),
        ("AGPL-3.0-only", &["AGPL-3.0-or-later"], false),
        ("GPL-2.0-or-later", &["GPL-3.0-only"], true),
        ("GPL-3.0-or-later", &["GPL-3.0-only", "MIT"], true),
        ("GPL-3.0-or-later AND MIT", &["GPL-3.0-only"], true),
        ("GFDL-1.3-or-later", &["GFDL-1.3-only"], true),
    ] {
        let open = ask(copied, texts);
        assert_eq!(open.suggestions[0].value, copied);
        assert_eq!(open.suggestions.len(), texts.len() + 1);
        assert_eq!(open.suggestions_differ(), expected, "{copied} {texts:?}");
    }

    for (found_in, expected) in [
        ("src/Cargo.toml", false),
        ("earlier answer", true),
        ("product license", true),
    ] {
        let mut open = ask("GPL-3.0-or-later", &["GPL-3.0-only"]);
        open.suggestions[0].found_in = found_in.into();
        assert_eq!(open.suggestions_differ(), expected, "{found_in}");
    }

    let mut open = ask("GPL-3.0-or-later", &["GPL-3.0-only"]);
    open.suggestions[1].confidence = None;
    assert!(open.suggestions_differ(), "nixpkgs and a manifest differ");
}

#[test]
fn different_creators_are_compared_as_text() {
    let suggestion = |value: &str| LicenseOrCreatorSuggestion {
        value: value.into(),
        found_in: "nixpkgs".into(),
        confidence: None,
    };
    let bom = merge(&input_with(facts("gateway", "2.4.0")));
    let mut questions = bom.questions.into_iter();
    let mut open = questions
        .find(|open| open.kind == MissingCreator)
        .expect("the creator is asked");
    let acme = "Acme <https://acme.example>";
    for (other, expected) in [(acme, false), ("Acme <info@acme.example>", true)] {
        open.suggestions = vec![suggestion(acme), suggestion(other)];
        assert_eq!(open.suggestions_differ(), expected, "{other}");
    }
}

#[test]
fn an_answer_about_different_licenses_ends_when_one_of_them_changes() {
    let build = |manifest_license: &str| {
        let manifest = manifest("src/package.json", "gateway", Some(manifest_license), None);
        input_with(
            facts("gateway", "2.4.0")
                .nixpkgs_license("AGPL-3.0-only")
                .license_file("src/LICENSE", "AGPL-3.0-only", 0.99)
                .change(|facts| facts.source_root_manifests = vec![manifest]),
        )
    };
    let value = json!("AGPL-3.0-only");
    let text = merge(&build("ISC"))
        .answer_expected_text("nix:gateway@2.4.0", AnswerField::License, None, &value)
        .expect("the answer fits the question");
    let answer = PackageFieldOverride {
        expected_text: text,
        ..value_answer("nix:gateway", AnswerField::License, value)
    };
    let is_known = |license: &str| {
        let bom = merge_with(&build(license), std::slice::from_ref(&answer));
        bom.license_text("nix:gateway@2.4.0").is_some()
    };
    assert!(is_known("ISC"));
    assert!(!is_known("MIT"));
}

#[test]
fn the_first_manifest_with_a_value_gives_the_value() {
    let gateway = facts("gateway", "2.4.0").change(|facts| {
        facts.source_root_manifests = vec![
            manifest("src/package.json", "gateway", None, None),
            manifest(
                "src/Cargo.toml",
                "gateway",
                Some("GPL-3.0-only"),
                Some("Ann <ann@acme.example>"),
            ),
        ];
    });
    let bom = merge(&input_with(gateway));
    let id = "nix:gateway@2.4.0";
    assert_eq!(bom.license_text(id).as_deref(), Some("GPL-3.0-only"));
    assert_eq!(bom.creator_contact(id), Some("ann@acme.example"));
}

#[test]
fn a_go_module_on_an_unknown_host_only_suggests_its_address() {
    let package = LockFilePackage {
        ecosystem: Some("golang".into()),
        author: None,
        ..entry("git.internal.corp/team/lib", "1.0.0")
    };
    let bom = merge(&input_with(complete("gateway", "2.4.0").lock(
        "src/go.sum",
        "a",
        Ok(listed([package])),
    )));
    let mut questions = bom.questions.iter();
    let open = questions
        .find(|open| open.kind == OpenQuestionKind::MissingCreator)
        .expect("the creator is asked");
    let suggestions: Vec<_> = open.suggestions.iter().map(|found| &found.value).collect();
    assert_eq!(suggestions, ["https://git.internal.corp/team/lib"]);
}

#[test]
fn a_go_module_has_the_address_of_its_repository_only_if_its_path_names_it() {
    let git_url = "https://git.internal.corp/fork/cobra";
    for (name, repository, expected) in [
        (
            "github.com/spf13/cobra",
            None,
            Some("https://github.com/spf13/cobra"),
        ),
        (
            "github.com/Azure/azure-sdk-for-go/sdk/azcore/v2",
            None,
            Some("https://github.com/Azure/azure-sdk-for-go"),
        ),
        (
            "bitbucket.org/acme/tool/v3",
            None,
            Some("https://bitbucket.org/acme/tool"),
        ),
        (
            "codeberg.org/acme/tool",
            None,
            Some("https://codeberg.org/acme/tool"),
        ),
        ("github.com/spf13/cobra", Some(git_url), Some(git_url)),
        ("github.com/spf13", None, None),
        ("gitlab.com/acme/group/tool", None, None),
        ("golang.org/x/net", None, None),
        ("gopkg.in/yaml.v3", None, None),
        ("k8s.io/api", None, None),
        ("internal/tools/github.com", None, None),
    ] {
        let package = LockFilePackage {
            ecosystem: Some("golang".into()),
            repository: repository.map(Into::into),
            ..entry(name, "1.0.0")
        };
        let bom = merge(&input_with(complete("gateway", "2.4.0").lock(
            "src/go.sum",
            "a",
            Ok(listed([package])),
        )));
        let package = bom.package(&format!("golang:{name}@1.0.0"));
        assert_eq!(package.source_url.as_deref(), expected, "{name}");
    }
}

#[test]
fn a_go_module_replaced_by_a_local_folder_has_no_source_address() {
    for folder in ["./local", "../local", "/build/source/local"] {
        let package = LockFilePackage {
            ecosystem: Some("golang".into()),
            source: Some(folder.into()),
            ..entry("github.com/a/local", "v1.0.0")
        };
        let bom = merge(&input_with(complete("gateway", "2.4.0").lock(
            "vendor/modules.txt",
            "a",
            Ok(listed([package])),
        )));
        let package = bom.package("golang:github.com/a/local@v1.0.0");
        assert_eq!(package.source_url, None, "{folder}");
    }
}

#[test]
fn a_creator_is_made_from_the_homepage() {
    for (homepage, expected) in [
        (
            "https://www.gnu.org/software/hello/",
            Some("https://www.gnu.org/software/hello/"),
        ),
        (
            "https://gitlab.com/acme/tool",
            Some("https://gitlab.com/acme"),
        ),
        ("https://pypi.org/project/requests/", None),
        ("not an address", None),
    ] {
        let bom = merge(&input_with(facts("hello", "2.12").homepage(homepage)));
        assert_eq!(
            bom.creator_contact("nix:hello@2.12"),
            expected,
            "{homepage}"
        );
    }
}

#[test]
fn lock_file_values_name_where_they_come_from() {
    let ring = LockFilePackage {
        license: Some("MIT/Apache-2.0".into()),
        repository: Some("https://github.com/briansmith/ring".into()),
        ..entry("ring", "0.17.8")
    };
    let bom = merge(&input_with(complete("gateway", "2.4.0").lock(
        "src/Cargo.lock",
        "a",
        Ok(listed([ring])),
    )));
    let ring = bom.package("cargo:ring@0.17.8");
    let manifest = ValueSource::Manifest {
        path: "Cargo.toml".into(),
    };
    assert_eq!(
        ring.license,
        Some(ValueWithSource {
            value: license("Apache-2.0 OR MIT"),
            source: manifest.clone()
        })
    );
    assert_eq!(
        ring.creator.as_ref().map(|creator| &creator.source),
        Some(&manifest)
    );
    assert_eq!(
        ring.version.as_ref().map(|version| &version.source),
        Some(&ValueSource::LockFile {
            path: "src/Cargo.lock".into()
        })
    );
    assert_eq!(ring.purl.as_deref(), Some("pkg:cargo/ring@0.17.8"));
    assert_eq!(
        ring.source_url.as_deref(),
        Some("https://github.com/briansmith/ring")
    );
}

#[test]
fn a_purl_is_made_from_ecosystem_source_or_name() {
    for (ecosystem, name, version, expected) in [
        ("npm", "@scope/x", "1.0", "pkg:npm/%40scope/x@1.0"),
        (
            "golang",
            "github.com/spf13/cobra",
            "v1.8.0",
            "pkg:golang/github.com/spf13/cobra@v1.8.0",
        ),
        (
            "pypi",
            "Typing_Extensions",
            "4.12.2",
            "pkg:pypi/typing-extensions@4.12.2",
        ),
        (
            "composer",
            "symfony/console",
            "7.1.0",
            "pkg:composer/symfony/console@7.1.0",
        ),
        (
            "cargo",
            "zstd-sys",
            "2.0.16+zstd.1.5.7",
            "pkg:cargo/zstd-sys@2.0.16%2Bzstd.1.5.7",
        ),
    ] {
        let package = LockFilePackage {
            ecosystem: Some(ecosystem.into()),
            ..entry(name, version)
        };
        let bom = merge(&input_with(complete("gateway", "2.4.0").lock(
            "src/a.lock",
            "a",
            Ok(listed([package])),
        )));
        let id = format!("{ecosystem}:{name}@{version}");
        assert_eq!(bom.package(&id).purl.as_deref(), Some(expected));
    }

    for source in [
        "https://github.com/jqlang/jq/archive/jq-1.8.1.tar.gz",
        "git+https://github.com/jqlang/jq@4467af7",
        "git+https://github.com/jqlang/jq.git@4467af7",
    ] {
        let bom = merge(&input_with(complete("jq", "1.8.1").source_url(source)));
        assert_eq!(
            bom.packages[0].purl.as_deref(),
            Some("pkg:github/jqlang/jq@1.8.1")
        );
    }
}

#[test]
fn no_login_in_a_nested_or_short_git_address_reaches_the_bill_of_materials() {
    for address in [
        "oauth2:tok@gitlab.example:acme/x.git",
        "https://h.example/a?u=oauth2:tok@host:a/b",
        "https://h.example/a?url=//user:pw@h/x",
        "https://h.example/a;access_token=tok/b",
        "https://h.example/a?OSSAccessKeyId=tok",
        "https://h.example/a?pat=tok",
        "https://a.example,https://user:pw@h/a",
        "https://web.example/https://user:pw@h.example/a",
        "https://a.example/user%3Apw%40h.example",
    ] {
        let listed_package = LockFilePackage {
            ecosystem: Some("npm".into()),
            version: address.into(),
            license: Some(format!("SEE {address}")),
            author: Some(format!("{address} <{address}>")),
            repository: Some(address.into()),
            source: Some(address.into()),
            purl: Some(format!("pkg:npm/x@1?download_url={address}#{address}")),
            cpe: Some(format!("cpe:2.3:a:{address}:x:1:*:*:*:*:*:*:*")),
            declared_license: Some(address.into()),
            files: vec![PackageFile {
                download_url: Some(address.into()),
                ..program(address)
            }],
            ..entry(address, "")
        };
        let uploaded = json!({"uploaded_sbom": {"packages": [{
            "name": address, "ecosystem": address, "purl": format!("pkg:generic/{address}")
        }]}});
        let input = release_input([
            facts("gateway", "2.4.0")
                .homepage(address)
                .source_url(address)
                .change(|facts| {
                    facts.nix_license = NixMetaLicense::NameOnly(address.into());
                    facts.purls = vec![format!("pkg:generic/{address}@1")];
                    facts.cpe = Some(format!("cpe:/a:{address}"));
                })
                .lock("src/package-lock.json", "a", Ok(listed([listed_package])))
                .lock(
                    "src/custom.lock",
                    "b",
                    Err(UnreadLockFileReason::Failed(format!("line 3: {address}"))),
                )
                .lock("src/upload.lock", "c", Err(UnreadLockFileReason::NoReader)),
            facts("tool", "1.0").change(|facts| {
                facts.pname = address.into();
                facts.version = Some(address.into());
            }),
        ]);
        let fields = [
            AnswerField::Name,
            AnswerField::Version,
            AnswerField::License,
            AnswerField::Creator,
            AnswerField::Purl,
            AnswerField::Cpe,
            AnswerField::SourceUrl,
        ];
        let mut answers: Vec<_> = ["", "2.3.0"]
            .iter()
            .flat_map(|expected_text| {
                fields.map(|field| {
                    let expected_text = Some(*expected_text).filter(|text| !text.is_empty());
                    let mut answer =
                        answer("nix:gateway", field, None, expected_text, json!(address));
                    answer.reason = Some(format!("as in {address}"));
                    answer
                })
            })
            .collect();
        answers.push(contents_answer("src/upload.lock", Some("c"), uploaded));
        let text = format!("{:?}", merge_with(&input, &answers));
        for secret in ["tok", "pw", "oauth2", "user%"] {
            assert!(!text.contains(secret), "{secret} of {address} is in {text}");
        }
    }
}

#[test]
fn a_file_path_with_an_at_sign_stays_in_the_bill_of_materials() {
    let paths = [
        "lib/systemd/system/getty@tty1.service",
        "share/node_modules/@types/node/index.d.ts",
    ];
    let systemd = LockFilePackage {
        files: paths.map(plain_file).into(),
        ..entry("systemd", "261")
    };
    let input = input_with(facts("gateway", "2.4.0").files([archive("gateway.iso")]));
    let uploaded = contents_answer(
        "out/gateway.iso",
        Some(&"ab".repeat(64)),
        json!({"uploaded_sbom": listed([systemd])}),
    );
    let bom = merge_with(&input, &[uploaded]);
    let files = &bom.package("cargo:systemd@261").files;
    let kept: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(kept, paths);
}

#[test]
fn a_corrected_address_that_can_not_be_kept_is_refused() {
    let bom = merge(&input_with(complete("gateway", "2.4.0")));
    for (field, value, is_kept) in [
        (AnswerField::SourceUrl, "https://acme.example/gateway", true),
        (AnswerField::SourceUrl, "/home/acme/gateway", false),
        (AnswerField::Purl, "pkg:generic/gateway", true),
        (AnswerField::Purl, "pkg:generic/user:pw@h.example/a", false),
        (AnswerField::Cpe, "cpe:/a:acme:gateway", true),
        (AnswerField::Cpe, "cpe:hello", false),
        (AnswerField::Cpe, "cpe:/a:user:pw@h.example", false),
        (AnswerField::Cpe, "user:pw@h.example", false),
    ] {
        let expected = match is_kept {
            true => Ok(None),
            false => Err(InvalidAnswerError::AnswerValueUnreadable),
        };
        let found = bom.answer_expected_text("nix:gateway@2.4.0", field, None, &json!(value));
        assert_eq!(found, expected, "{value}");
    }
}

#[test]
fn unread_lines_with_a_login_are_not_in_the_bill_of_materials() {
    let read = |lines: &str, sha256: &str| {
        let unread = LockFileReadResult {
            unread_lines: vec![3],
            ..listed([entry("ring", "0.17.8")])
        };
        input_with(
            complete("gateway", "2.4.0")
                .lock("src/custom.lock", sha256, Ok(unread))
                .unread_text(lines),
        )
    };
    let input = read("https://user:pw@h.example/%zz", "a");
    let text = format!("{:?}", merge(&input));
    assert!(!text.contains("pw"), "{text}");

    let no_packages = contents_answer(
        "src/custom.lock",
        Some("a"),
        json!("unread_lines_are_no_packages"),
    );
    let bom = merge_with(&input, std::slice::from_ref(&no_packages));
    assert_eq!(bom.questions, []);
    let other = read("https://user:pw@h.example/%yy", "b");
    assert_eq!(merge_with(&other, &[no_packages]).questions.len(), 1);
}

#[test]
fn no_secret_reaches_the_bill_of_materials() {
    let npm = LockFilePackage {
        ecosystem: Some("npm".into()),
        license: Some("SEE LICENSE IN https://user:pw@npm.example/license".into()),
        author: Some("https://user:pw@npm.example <anna@npm.example>".into()),
        source: Some("https://user:pw@npm.example/x.tgz".into()),
        ..entry("x", "1.0.0")
    };
    let mut input = release_input([
        facts("gateway", "2.4.0")
            .homepage("https://user:pw@github.com/acme/gateway?access_token=tok")
            .change(|facts| {
                facts.purls =
                    vec!["pkg:generic/x@1?download_url=https://user:pw@h.example/a".into()];
            })
            .lock("src/package-lock.json", "a", Ok(listed([npm])))
            .lock(
                "src/custom.lock",
                "b",
                Err(UnreadLockFileReason::Failed(
                    "line 3: https://user:pw@h.example/a is no address".into(),
                )),
            ),
        facts("lib", "1.0").source_url("git+https://oauth2:tok@gitlab.example/lib.git?ref=main"),
        facts("archive", "1.0")
            .source_url("https://user:pw@files.example/a.tar.gz?access_token=tok"),
    ]);
    input.release = Some(ProductRelease {
        version: None,
        commit: None,
        repository: Some("https://user:pw@git.acme.example/gateway".into()),
    });
    let old_license = answer(
        "nix:archive",
        AnswerField::License,
        None,
        Some("another license file"),
        json!("https://user:pw@files.example/license"),
    );
    let bom = merge_with(&input, &[old_license]);

    let text = format!("{bom:?}");
    for secret in ["tok", "pw", "oauth2", "user:"] {
        assert!(!text.contains(secret), "{secret} is in {text}");
    }
    for (id, source_url) in [
        ("nix:lib@1.0", "git+https://gitlab.example/lib.git?ref=main"),
        ("nix:archive@1.0", "https://files.example/a.tar.gz"),
        ("npm:x@1.0.0", "https://npm.example/x.tgz"),
    ] {
        assert_eq!(bom.package(id).source_url.as_deref(), Some(source_url));
    }
}
