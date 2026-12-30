/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;
use crate::example_bom_tests::example_document_fields;
use crate::model::OpenQuestionKind::{self, MissingCreator, MissingLicense};
use crate::{write_cyclonedx_json, write_spdx_3_json_ld};

const PYTHON: &str = "https://www.python.org/ftp/python/3.14.11/Python-3.14.11.tar.xz";

fn downloaded(name: &str, version: &str, address: &str) -> FactsBuilder {
    facts(name, version).change(|facts| {
        let (_, file_name) = address.rsplit_once('/').expect("the address names a file");
        facts.source_attributes = [("src".into(), store_path(file_name))].into();
        facts.derivation_source_urls = vec![address.into()];
    })
}

fn python(address: &str) -> FactsBuilder {
    downloaded("python3", "3.14.11", address)
        .nixpkgs_license("Python-2.0")
        .homepage("https://www.python.org")
}

fn suggestions(
    packages: impl IntoIterator<Item = FactsBuilder>,
    id: &str,
    kind: OpenQuestionKind,
) -> Vec<String> {
    let bom = merge(&input_of(packages));
    let mut questions = bom.questions.iter();
    let question = questions
        .find(|question| question.package == id && question.kind == kind)
        .expect("the value is asked");
    (question.suggestions.iter())
        .map(|found| format!("{} from {}", found.value, found.found_in))
        .collect()
}

#[test]
fn a_package_from_the_same_address_gives_its_nixpkgs_values() {
    let doc = || {
        downloaded("python3-doc", "3.14.11", PYTHON).license_file("src/LICENSE", "Python-2.0", 1.0)
    };
    let of_doc = |others: Vec<FactsBuilder>, kind| {
        let packages = [doc()].into_iter().chain(others);
        suggestions(packages, "nix:python3-doc@3.14.11", kind)
    };
    assert_eq!(
        of_doc(vec![python(PYTHON)], MissingLicense),
        [
            "Python-2.0 from nixpkgs: python3",
            "Python-2.0 from src/LICENSE"
        ]
    );
    assert_eq!(
        of_doc(vec![python(PYTHON)], MissingCreator),
        ["https://www.python.org from nixpkgs: python3"]
    );

    let other_values = python(PYTHON)
        .nixpkgs_license("MIT")
        .homepage("https://docs.python.org")
        .change(|facts| {
            facts.pname = "python3-minimal".into();
            facts.store_path = store_path("python3-minimal-3.14.11");
            facts.drv_path = Some(store_path("python3-minimal-3.14.11.drv"));
        });
    let own_repository = python(PYTHON).change(|facts| facts.source_in_repository = true);
    let copied = python(PYTHON).change(|facts| facts.copied_from_pname = Some("cpython".into()));
    for others in [
        vec![python(PYTHON), other_values],
        vec![own_repository],
        vec![copied],
        vec![python("https://example.org/python/Python-3.14.11.tar.xz")],
    ] {
        assert_eq!(
            of_doc(others.clone(), MissingLicense),
            ["Python-2.0 from src/LICENSE"]
        );
        assert!(of_doc(others, MissingCreator).is_empty());
    }
}

#[test]
fn the_license_of_a_package_from_the_same_address_needs_license_texts_that_state_no_other_one() {
    let address = "https://example.org/mixed-1.0.tar.gz";
    let library = |license: &str| {
        downloaded("mixed-lib", "1.0", address)
            .nixpkgs_license(license)
            .homepage("https://example.org/mixed")
    };
    let tools = || downloaded("mixed-tools", "1.0", address);
    let from_library = |tools: FactsBuilder, library: FactsBuilder| {
        let packages = [tools, library];
        assert_eq!(
            suggestions(packages.clone(), "nix:mixed-tools@1.0", MissingCreator),
            ["https://example.org/mixed from nixpkgs: mixed-lib"]
        );
        let found = suggestions(packages, "nix:mixed-tools@1.0", MissingLicense);
        found
            .iter()
            .any(|text| text.ends_with("from nixpkgs: mixed-lib"))
    };
    let with_texts = |texts: &[&str]| {
        let mut tools = tools();
        for (index, text) in texts.iter().enumerate() {
            tools = tools.license_file(&format!("src/COPYING.{index}"), text, 1.0);
        }
        tools
    };
    for (stated, texts) in [
        ("LGPL-2.1-or-later", &["LGPL-2.1-only"][..]),
        ("MIT OR Apache-2.0", &["MIT", "Apache-2.0"]),
        ("GPL-3.0-or-later WITH GCC-exception-3.1", &["GPL-3.0-only"]),
    ] {
        assert!(from_library(with_texts(texts), library(stated)), "{stated}");
    }
    for texts in [
        &[][..],
        &["GPL-2.0-only"],
        &["LGPL-2.1-only", "GPL-2.0-only"],
    ] {
        assert!(
            !from_library(with_texts(texts), library("LGPL-2.1-or-later")),
            "{texts:?}"
        );
    }
    let unknown_text = with_texts(&["LGPL-2.1-only", "MIT"])
        .change(|facts| facts.license_files[1].detected = None);
    assert!(!from_library(unknown_text, library("LGPL-2.1-or-later")));

    let unknown_source =
        |facts: FactsBuilder| facts.change(|facts| facts.source_attributes.clear());
    assert!(!from_library(
        unknown_source(with_texts(&["MIT"])),
        unknown_source(library("MIT"))
    ));
    let linked = |target: String| tools().change(|facts| facts.only_linked_package = Some(target));
    let mixed = library("MIT");
    assert!(from_library(linked(mixed.path()), mixed.clone()));
    assert!(!from_library(linked(store_path("glibc-2.40")), mixed));
}

#[test]
fn unread_or_subfolder_license_stops_suggestion_from_same_download_address() {
    let address = "https://example.org/mixed-1.0.tar.gz";
    let library = downloaded("mixed-lib", "1.0", address).nixpkgs_license("LGPL-2.1-or-later");
    let in_source = |path: &str, detected: Option<&str>| LicenseFile {
        path: format!("src/{path}"),
        sha256: detected.unwrap_or_default().into(),
        detected: detected.map(|text| (license(text), 1.0)),
    };
    let lesser = |path| in_source(path, Some("LGPL-2.1-only"));
    let gpl = in_source("tools/COPYING", Some("GPL-2.0-only"));
    for (case, files, is_suggested) in [
        ("root", Some(vec![]), true),
        (
            "same license in a subfolder",
            Some(vec![lesser("lib/COPYING")]),
            true,
        ),
        ("other license in a subfolder", Some(vec![gpl]), false),
        (
            "unread text in the root",
            Some(vec![in_source("COPYING.GPL", None)]),
            false,
        ),
        ("source not read completely", None, false),
    ] {
        let tools = downloaded("mixed-tools", "1.0", address)
            .license_file("src/COPYING", "LGPL-2.1-only", 1.0)
            .change(
                |facts| match (&mut facts.source_tree_license_files, files) {
                    (Some(known), Some(files)) => known.extend(files),
                    (known, _) => *known = None,
                },
            );
        let packages = [tools, library.clone()];
        let found = suggestions(packages, "nix:mixed-tools@1.0", MissingLicense);
        let mut found = found.iter();
        let found = found.any(|text| text.ends_with("from nixpkgs: mixed-lib"));
        assert_eq!(found, is_suggested, "{case}");
    }
}

#[test]
fn another_revision_of_the_same_repository_gives_only_the_creator() {
    let repository = "https://git.example.org/one.git";
    let revision = |name: &str, source: &str| {
        let source = store_path(source);
        downloaded(name, "1.0", repository)
            .license_file("src/COPYING", "MIT", 1.0)
            .change(|facts| facts.source_attributes = [("src".into(), source)].into())
    };
    let known = || {
        revision("one", "one-1111111")
            .nixpkgs_license("MIT")
            .homepage("https://example.org/one")
    };
    let id = "nix:one-tools@1.0";
    for (source, is_same) in [("one-1111111", true), ("one-2222222", false)] {
        let packages = || [revision("one-tools", source), known()];
        let licenses = suggestions(packages(), id, MissingLicense);
        let expected = "MIT from nixpkgs: one".to_owned();
        assert_eq!(licenses.contains(&expected), is_same, "{source}");
        assert_eq!(
            suggestions(packages(), id, MissingCreator),
            ["https://example.org/one from nixpkgs: one"]
        );
    }
}

#[test]
fn a_login_in_the_source_address_is_in_no_suggestion_and_no_exported_file() {
    let address = "https://build:s3cret@ftp.gnu.org/gnu/one/one-1.0.tar.gz?token=s3cret";
    let package =
        downloaded("one", "1.0", address).change(|facts| facts.source_urls = vec![address.into()]);
    let bom = merge(&input_of([package]));
    let page = format!("{bom:?}");
    assert!(page.contains("https://www.gnu.org/software/one/"));
    let fields = example_document_fields();
    let files = [
        write_cyclonedx_json(&bom, &fields),
        write_spdx_3_json_ld(&bom, &fields),
    ];
    let files = files.map(|file| file.expect("the SBOM has a normal size"));
    let files = files.map(|file| String::from_utf8(file).expect("the SBOM is text"));
    for text in files.into_iter().chain([page]) {
        assert!(
            text.contains("ftp.gnu.org/gnu/one/one-1.0.tar.gz"),
            "{text}"
        );
        assert!(!text.contains("s3cret"), "{text}");
    }
}

#[test]
fn another_version_of_the_same_download_gives_only_the_creator() {
    let linux = |version: &str, address: &str| {
        downloaded("linux", version, address)
            .nixpkgs_license("GPL-2.0-only")
            .homepage("https://www.kernel.org/")
    };
    let kernel = "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.18.71.tar.xz";
    let headers = || {
        let address = "mirror://kernel/linux/kernel/v7.x/linux-7.3.tar.xz";
        downloaded("linux-headers", "7.3", address)
    };
    let packages = || [headers(), linux("6.18.71", kernel)];
    let id = "nix:linux-headers@7.3";
    assert_eq!(
        suggestions(packages(), id, MissingCreator),
        ["https://www.kernel.org/ from nixpkgs: linux"]
    );
    assert!(suggestions(packages(), id, MissingLicense).is_empty());

    for (version, address, other_version, other_address) in [
        (
            "1",
            "https://a.org/lib1-1.tgz",
            "2",
            "https://a.org/lib2-2.tgz",
        ),
        (
            "1.0",
            "https://a.org/one-1.0.tgz",
            "2.0",
            "https://a.org/two-2.0.tgz",
        ),
        (
            "1.0",
            "https://a.org/x-11.0.tgz",
            "2.0",
            "https://a.org/x-12.0.tgz",
        ),
    ] {
        let packages = [
            downloaded("one", version, address),
            linux(other_version, other_address),
        ];
        let id = format!("nix:one@{version}");
        assert!(suggestions(packages, &id, MissingCreator).is_empty());
    }
}

#[test]
fn the_download_address_names_the_cpan_author_and_the_gnu_project() {
    let creator = |address: &str| {
        suggestions(
            [downloaded("JSON", "4.10", address)],
            "nix:JSON@4.10",
            MissingCreator,
        )
    };
    for (address, expected) in [
        (
            "mirror://cpan/authors/id/I/IS/ISHIGAKI/JSON-4.10.tar.gz",
            "https://metacpan.org/author/ISHIGAKI",
        ),
        (
            "https://cpan.metacpan.org/authors/id/I/IS/ISHIGAKI/JSON-4.10.tar.gz",
            "https://metacpan.org/author/ISHIGAKI",
        ),
        (
            "mirror://gnu/JSON/JSON-4.10.tar.xz",
            "https://www.gnu.org/software/JSON/",
        ),
        (
            "https://ftp.gnu.org/gnu/JSON/JSON-4.10.tar.xz",
            "https://www.gnu.org/software/JSON/",
        ),
    ] {
        let expected = format!("{expected} from download address of the source");
        assert_eq!(creator(address), [expected], "{address}");
    }
    for address in [
        "https://cpan.metacpan.org/modules/by-module/JSON/JSON-4.10.tar.gz",
        "https://ftp.gnu.org/old-gnu/JSON/JSON-4.10.tar.xz",
        "https://ftp.gnu.org/gnu/JSON/dict/en/json5-en-4.10.tar.bz2",
        "https://ftp.gnu.org/gnu/JSON/dict/en/JSON-4.10.tar.bz2",
        "https://ftp.gnu.org/gnu/JSON/JSON-extra-4.10.tar.xz",
        "mirror://gnu/JSON-4.10.tar.xz",
        "mirror://unknown/authors/id/I/IS/ISHIGAKI/JSON-4.10.tar.gz",
        "https://downloads.example.org/gnu/JSON/JSON-4.10.tar.xz",
    ] {
        assert!(creator(address).is_empty(), "{address}");
    }
}

#[test]
fn a_package_of_links_into_one_other_package_gets_the_values_of_that_package() {
    let glibc = || {
        facts("glibc", "2.44-94")
            .nixpkgs_license("LGPL-2.0-or-later")
            .homepage("https://www.gnu.org/software/libc/")
    };
    let getent = |target: Option<String>| {
        facts("getent", "2.44").change(|facts| {
            facts.source_attributes.clear();
            facts.only_linked_package = target;
        })
    };
    let of_getent = |target, kind| suggestions([getent(target), glibc()], "nix:getent@2.44", kind);
    let target = || Some(glibc().path());
    assert_eq!(
        of_getent(target(), MissingLicense),
        ["LGPL-2.0-or-later from nixpkgs: glibc"]
    );
    assert_eq!(
        of_getent(target(), MissingCreator),
        ["https://www.gnu.org/software/libc/ from nixpkgs: glibc"]
    );
    for target in [None, Some(store_path("other-1.0"))] {
        assert!(of_getent(target.clone(), MissingLicense).is_empty());
        assert!(of_getent(target, MissingCreator).is_empty());
    }
}

fn security_wrapper_package(name: &str) -> FactsBuilder {
    let static_program = PackageFile {
        static_binary: true,
        ..program("bin/wrapper")
    };
    facts(&format!("security-wrapper-{name}"), "")
        .files([static_program])
        .change(|facts| {
            facts.source_attributes.clear();
            facts.build_command_hash = Some("a1".into());
            facts.static_packages = vec![store_path("musl-1.2.5")];
        })
}

fn asked_packages(packages: impl IntoIterator<Item = FactsBuilder>) -> Vec<(String, String)> {
    let bom = merge(&input_of(packages));
    let asked = bom.questions.iter().map(|question| {
        let kind = format!("{:?}", question.kind);
        let kind = kind.split([' ', '{']).next().unwrap_or_default().to_owned();
        (
            kind,
            question.asked_package_ids().collect::<Vec<_>>().join(" "),
        )
    });
    asked.collect()
}

fn one_question_each(ids: &str) -> Vec<(String, String)> {
    ["MissingLicense", "MissingCreator", "StaticLibrariesLinked"]
        .map(|kind| (kind.to_owned(), ids.to_owned()))
        .into()
}

#[test]
fn packages_from_the_same_source_share_their_questions() {
    let both = "nix:security-wrapper-mount nix:security-wrapper-sudo";
    let wrappers = || ["mount", "sudo"].map(security_wrapper_package);
    assert_eq!(asked_packages(wrappers()), one_question_each(both));

    let same_download = ["mount", "sudo"].map(|name| {
        let sources = [("src".to_owned(), store_path("wrapper-source"))];
        security_wrapper_package(name).change(|facts| {
            facts.source_attributes = sources.into();
            facts.build_command_hash = Some(name.into());
        })
    });
    assert_eq!(asked_packages(same_download), one_question_each(both));
}

#[test]
fn packages_from_the_same_source_have_own_questions_if_a_fact_differs() {
    type Change = fn(&mut DerivationFacts);
    let changes: [(Change, usize); 5] = [
        (|facts| facts.build_command_hash = Some("b2".into()), 6),
        (|facts| facts.build_command_hash = None, 6),
        (|facts| facts.source_in_repository = true, 6),
        (
            |facts| facts.static_packages.push(store_path("gcc-15.2.0")),
            4,
        ),
        (
            |facts| facts.nix_license = NixMetaLicense::Expression(license("MIT")),
            4,
        ),
    ];
    for (index, (change, count)) in changes.into_iter().enumerate() {
        let changed = security_wrapper_package("sudo").change(change);
        let asked = asked_packages([security_wrapper_package("mount"), changed]);
        assert_eq!(asked.len(), count, "{index}: {asked:?}");
    }
}

#[test]
fn an_answer_for_one_package_from_a_shared_source_leaves_a_question_for_the_other() {
    let input = input_of(["mount", "sudo"].map(security_wrapper_package));
    let key = "nix:security-wrapper-mount";
    let bom = merge(&input);
    let value = json!("MIT");
    let answer = PackageFieldOverride {
        expected_text: bom
            .answer_expected_text(key, AnswerField::License, None, &value)
            .expect("the license is asked"),
        ..value_answer(key, AnswerField::License, value)
    };
    let bom = merge_with(&input, &[answer]);
    let mut licenses = (bom.questions.iter()).filter(|open| open.kind == MissingLicense);
    let question = licenses.next().expect("one license is still asked");
    assert_eq!(question.package, "nix:security-wrapper-sudo");
    assert!(question.other_package_ids.is_empty() && licenses.next().is_none());
}

#[test]
fn go_modules_in_one_folder_share_the_question_for_the_creator() {
    let asked = |modules: [(&str, &str); 2]| {
        let modules = modules.map(|(name, version)| LockFilePackage {
            ecosystem: Some("golang".into()),
            author: None,
            ..entry(name, version)
        });
        let package = complete("gateway", "2.4.0").lock("src/go.sum", "a", Ok(listed(modules)));
        let bom = merge(&input_of([package]));
        let creators = bom.questions.iter();
        let creators = creators.filter(|open| open.kind == MissingCreator);
        let creators = creators.map(|open| {
            let values = open.suggestions.iter().map(|found| found.value.clone());
            (open.other_package_ids.len(), values.collect::<Vec<_>>())
        });
        creators.collect::<Vec<_>>()
    };
    let folder = "https://kernel.org/pub/linux/libs/security/libcap".to_owned();
    let (cap, psx) = (
        "kernel.org/pub/linux/libs/security/libcap/cap",
        "kernel.org/pub/linux/libs/security/libcap/psx",
    );
    assert_eq!(
        asked([(cap, "v1.2.77"), (psx, "v1.2.77")]),
        [(1, vec![folder])]
    );
    assert_eq!(asked([(cap, "v1.2.77"), (psx, "v1.2.76")]).len(), 2);
    let other_owners = [
        ("go.acme.example/a", "v1.0.0"),
        ("go.acme.example/b", "v1.0.0"),
    ];
    assert_eq!(asked(other_owners).len(), 2);
}

#[test]
fn a_part_of_nixos_suggests_its_values_and_claims_none() {
    const HOSTNAME: &str = "https://salsa.debian.org/api/v4/projects/meskes%2Fhostname/repository/archive.tar.gz?sha=refs%2Ftags%2Fdebian%2F3.25";
    const KMOD: &str = "https://launchpad.net/ubuntu/+archive/primary/+files/kmod_31+20240202-2ubuntu7.debian.tar.xz";
    const ALIASES: &str = "https://snapshot.debian.org/archive/debian/20230601T203802Z/pool/main/k/kmod/kmod_30+20230601-2.debian.tar.xz";
    let nixpkgs = "Nixpkgs contributors <https://github.com/NixOS/nixpkgs>";
    for (name, address, license, creator) in [
        ("nixos-version", None, "MIT", nixpkgs),
        ("update-users-groups.pl", None, "MIT", nixpkgs),
        (
            "security-wrapper-sudo-x86_64-unknown-linux-musl",
            None,
            "LGPL-2.1-or-later AND MIT",
            nixpkgs,
        ),
        ("stub-ld-x86_64-unknown-linux-musl", None, "MIT", nixpkgs),
        (
            "nixos-manual-html",
            None,
            "BSD-3-Clause AND MIT AND OFL-1.1",
            nixpkgs,
        ),
        (
            "50-coredump.conf",
            None,
            "LGPL-2.1-or-later",
            "systemd <https://systemd.io>",
        ),
        (
            "hostname-debian",
            Some(HOSTNAME),
            "GPL-2.0-or-later",
            "Michael Meskes <meskes@debian.org>",
        ),
        (
            "kmod-blacklist",
            Some(KMOD),
            "LGPL-2.1-or-later",
            "Ubuntu Developers <ubuntu-devel-discuss@lists.ubuntu.com>",
        ),
        (
            "kmod-debian-aliases.conf",
            Some(ALIASES),
            "LGPL-2.1-or-later",
            "Marco d'Itri <md@linux.it>",
        ),
    ] {
        let part = config_output(name).files([shell_script("bin/part")]);
        let part = address.into_iter().fold(part, FactsBuilder::source_url);
        let bom = merge(&release_input([
            complete("gateway", "2.4.0").uses(&[&part]),
            part,
        ]));
        let id = format!("nix:{name}");
        let package = bom.package(&id);
        assert_eq!(
            (&package.license, &package.creator),
            (&None, &None),
            "{name}"
        );
        for (kind, value) in [(MissingLicense, license), (MissingCreator, creator)] {
            let mut questions = bom.questions.iter();
            let open = questions.find(|open| open.package == id && open.kind == kind);
            let expected = [LicenseOrCreatorSuggestion {
                value: value.into(),
                found_in: "known parts of NixOS".into(),
                confidence: None,
            }];
            assert_eq!(open.expect(name).suggestions, expected, "{name}");
        }
    }
}

#[test]
fn a_package_that_only_shares_the_name_of_a_nixos_part_gets_no_suggestion() {
    let other = "https://acme.example/part.tar.gz";
    for (name, address) in [
        ("nixos-version", Some(other)),
        ("sudoers", Some(other)),
        ("hostname-debian", Some(other)),
        ("hostname-debian", None),
        ("nixos-versions", None),
    ] {
        let part = address
            .into_iter()
            .fold(facts(name, ""), FactsBuilder::source_url);
        for kind in [MissingLicense, MissingCreator] {
            let id = format!("nix:{name}");
            assert_eq!(
                suggestions([part.clone()], &id, kind),
                [""; 0],
                "{name} {address:?}"
            );
        }
    }
    let stated = facts("nixos-version", "").nixpkgs_license("ISC");
    let bom = merge(&input_with(stated));
    assert_eq!(bom.asked(), [("nix:nixos-version", &MissingCreator, None)]);
    assert_eq!(bom.questions[0].suggestions, []);
}

#[test]
fn a_file_from_the_system_configuration_suggests_the_values_of_the_product() {
    let sudoers = facts("sudoers", "").files([plain_file("")]);
    let bom = merge(&release_input([
        complete("gateway", "2.4.0").uses(&[&sudoers]),
        sudoers,
    ]));
    let mut questions = bom.questions.iter();
    let suggested = questions
        .by_ref()
        .map(|open| open.suggestions[0].value.as_str());
    assert_eq!(
        suggested.collect::<Vec<_>>(),
        ["LicenseRef-acme-eula", "Acme GmbH <info@acme.example>"]
    );
}

#[test]
fn the_author_of_a_perl_package_replaces_the_cpan_uploader() {
    const ADDRESS: &str =
        "https://cpan.metacpan.org/authors/id/C/CA/CAPOEIRAB/File-Slurp-9999.32.tar.gz";
    let id = "nix:File-Slurp@9999.32";
    let package = downloaded("File-Slurp", "9999.32", ADDRESS);
    assert_eq!(
        suggestions([package.clone()], id, MissingCreator),
        ["https://metacpan.org/author/CAPOEIRAB from download address of the source"]
    );

    let with_manifest = package.change(|facts| {
        facts.nix_license =
            NixMetaLicense::LicenseList(license("Artistic-1.0 AND GPL-1.0-or-later"));
        facts.source_root_manifests = vec![ManifestFile {
            path: "src!/File-Slurp-9999.32/META.json".into(),
            sha256: "a".into(),
            package: crate::PackageLicenseAuthorRepository {
                name: Some("File-Slurp".into()),
                license: Some("Artistic-1.0-Perl OR GPL-1.0-or-later".into()),
                author: Some("Uri Guttman <uri@stemsystems.com>".into()),
                ..Default::default()
            },
        }];
    });
    let bom = merge(&input_with(with_manifest));
    assert_eq!(bom.questions, []);
    assert_eq!(bom.creator_contact(id), Some("uri@stemsystems.com"));
    assert_eq!(
        bom.license_text(id).as_deref(),
        Some("Artistic-1.0-Perl OR GPL-1.0-or-later")
    );
}
