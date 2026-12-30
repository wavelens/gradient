/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;
use crate::OpenQuestionKind::{
    Manufacturer as MissingManufacturer, MissingCreator, MissingLicense,
    RequiredSoftwareNotDelivered,
};

const GATEWAY: &str = "nix:gateway@2.4.0";
const SOURCE: &str = "git+https://github.com/acme/gateway@3f9c1aa";

#[test]
fn a_service_script_of_the_system_takes_creator_license_and_version_of_the_product() {
    let script = config_output("unit-script-gateway-start").files([shell_script("bin/start")]);
    let system = complete("gateway", "2.4.0").uses(&[&script]);
    let bom = merge(&release_input([system, script]));
    assert_eq!(bom.questions, []);

    let script = bom.package("nix:unit-script-gateway-start");
    let source = ValueSource::CompanyConfigBuild;
    assert_eq!(
        script.creator,
        Some(ValueWithSource {
            value: CreatorContact {
                name: Some("Acme GmbH".into()),
                email_or_url: "info@acme.example".into()
            },
            source: source.clone()
        })
    );
    assert_eq!(
        script.license,
        Some(ValueWithSource {
            value: license("LicenseRef-acme-eula"),
            source: source.clone()
        })
    );
    assert_eq!(
        script.version,
        Some(ValueWithSource {
            value: "2.4.0".into(),
            source
        })
    );
}

#[test]
fn a_config_output_with_foreign_contents_asks_with_the_values_of_the_product() {
    let of = |file: PackageFile| config_output("site-assets").files([file]);
    let script = || of(shell_script("bin/start"));
    for (name, output) in [
        (
            "program of a supplier in an environment",
            of(program("bin/agent")).change(|facts| facts.has_links_to_other_packages = true),
        ),
        ("container image", of(archive("image.tar.gz"))),
        ("WebAssembly", of(plain_file("share/filter.wasm"))),
        (
            "unread file",
            script().change(|facts| facts.skipped_files.push("out/big".into())),
        ),
        (
            "cut read",
            script().change(|facts| facts.read_stopped_at_size_limit = true),
        ),
    ] {
        let system = complete("gateway", "2.4.0").uses(&[&output]);
        let bom = merge(&release_input([system, output]));
        let id = "nix:site-assets";
        let assets = bom.package(id);
        assert_eq!((&assets.license, &assets.creator), (&None, &None), "{name}");
        assert_eq!(bom.version_text(id), Some("2026-12-01T09:30:00Z"), "{name}");
        for (kind, value) in [
            (MissingLicense, "LicenseRef-acme-eula"),
            (MissingCreator, "Acme GmbH <info@acme.example>"),
        ] {
            let mut questions = bom.questions.iter();
            let open = questions.find(|open| open.package == id && open.kind == kind);
            let suggestions = &open.expect(name).suggestions;
            assert_eq!(suggestions[0].value, value, "{name}");
        }
    }
}

#[test]
fn a_compiled_program_without_an_own_source_gets_no_value_of_the_product() {
    let suggested = |name, has_links| {
        let output = config_output(name)
            .files([compiled("init", "GCC 15.2.0")])
            .change(|facts| facts.has_links_to_other_packages = has_links);
        let bom = merge(&release_input([output]));
        let suggestions = bom.questions.into_iter().flat_map(|open| open.suggestions);
        suggestions
            .map(|suggestion| suggestion.value)
            .collect::<Vec<_>>()
    };
    assert_eq!(suggested("stub-ld", false), [""; 0]);
    let of_the_product = ["LicenseRef-acme-eula", "Acme GmbH <info@acme.example>"];
    assert_eq!(suggested("nixos-system-box", true), of_the_product);
}

#[test]
fn a_config_file_with_a_number_in_its_name_belongs_to_the_product() {
    for (name, version) in [
        ("etc-sysctl.d", "60-nixos.conf"),
        ("unit-getty", "@.service"),
    ] {
        let config = config_output(name).change(|facts| facts.version = Some(version.into()));
        let system = complete("gateway", "2.4.0").uses(&[&config]);
        let bom = merge(&release_input([system, config]));
        assert_eq!(bom.questions, []);
        assert_eq!(bom.ids(), [GATEWAY]);
    }
}

#[test]
fn a_package_with_a_name_of_its_own_never_belongs_to_the_product() {
    type Change = fn(&mut DerivationFacts);
    let changes: [Change; 4] = [
        |_| (),
        |facts| facts.version = Some("1.0.Final".into()),
        |facts| facts.version = Some("2.4.rc".into()),
        |facts| facts.files.clear(),
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let agent = config_output("vendor-agent")
            .files([compiled("bin/agent", "GCC 15.2.0")])
            .change(|facts| facts.has_own_pname = true)
            .change(change);
        let system = complete("gateway", "2.4.0").uses(&[&agent]);
        let bom = merge(&release_input([system, agent]));
        let asked = bom.asked();
        for kind in [&MissingLicense, &MissingCreator] {
            let is_asked = |(id, asked, _): &(&str, _, _)| {
                id.starts_with("nix:vendor-agent") && *asked == kind
            };
            assert!(asked.iter().any(is_asked), "{index} {kind:?}");
        }
    }
}

#[test]
fn a_library_that_is_only_linked_never_belongs_to_the_product() {
    let library = config_output("libvendor").change(|facts| facts.shipped = false);
    let gateway = complete("gateway", "2.4.0")
        .files([program("bin/gateway")])
        .change(|facts| facts.linked_libraries = vec!["libvendor".into()]);
    let mut input = release_input([gateway, library]);
    let path = input.derivations[1].store_path.clone();
    input.derivations[0].linked_libraries = vec![path];
    input.overrides.push(contents_answer(
        "static-libraries",
        Some("libvendor"),
        json!({"libraries": ["libvendor"]}),
    ));
    let bom = merge(&input);
    let library = "nix:libvendor";
    assert!(bom.ids().contains(&library));
    let asked = bom.asked();
    assert!(asked.contains(&(library, &MissingLicense, None)));
    assert!(asked.contains(&(library, &MissingCreator, None)));
}

#[test]
fn a_service_script_without_a_product_is_asked() {
    let script = config_output("unit-script-gateway-start").files([shell_script("bin/start")]);
    let bom = merge(&input_with(script));
    let id = "nix:unit-script-gateway-start";
    assert_eq!(
        bom.asked(),
        [(id, &MissingLicense, None), (id, &MissingCreator, None)]
    );
    assert_eq!(bom.version_text(id), Some("2026-12-01T09:30:00Z"));
}

#[test]
fn a_product_without_license_raises_a_question_with_the_package_license_as_suggestion() {
    let ask = |packages: Vec<FactsBuilder>| {
        let mut input = release_input(packages);
        input.root_paths = input
            .derivations
            .iter()
            .map(|facts| facts.store_path.clone())
            .collect();
        input.product = Some(CompanyProduct {
            name: "Gateway".into(),
            license: None,
        });
        input
    };
    let one = ask(vec![complete("gateway", "2.4.0")]);
    let bom = merge(&one);
    assert_eq!(bom.asked(), [("product", &MissingLicense, None)]);
    assert_eq!(
        bom.questions[0].suggestions,
        [LicenseOrCreatorSuggestion {
            value: "MIT".into(),
            found_in: GATEWAY.into(),
            confidence: None
        }]
    );

    let two = ask(vec![complete("gateway", "2.4.0"), complete("cli", "2.4.0")]);
    assert_eq!(merge(&two).questions[0].suggestions, []);

    let answered = value_answer("product", AnswerField::License, json!("MIT"));
    let bom = merge_with(&one, &[answered]);
    assert_eq!(bom.questions, []);
    assert_eq!(
        bom.product.and_then(|product| product.license),
        Some(license("MIT"))
    );
}

#[test]
fn software_that_is_not_delivered_is_no_root_of_the_product() {
    let mut input = release_input([complete("gateway", "2.4.0")]);
    input.product = Some(CompanyProduct {
        name: "Gateway".into(),
        license: None,
    });
    let needed = PackageFieldOverride {
        value: json!([entry("postgresql", "17")]),
        ..no_software_needed()
    };
    let bom = merge_with(&input, &[needed]);
    assert_eq!(bom.roots, [GATEWAY]);
    assert!(!bom.package("cargo:postgresql@17").delivered);
    assert_eq!(bom.asked(), [("product", &MissingLicense, None)]);
    assert_eq!(bom.questions[0].suggestions[0].value, "MIT");
    assert!(bom.closure_known);
}

#[test]
fn a_product_is_asked_once_for_software_it_needs() {
    let packages = || [complete("gateway", "2.4.0"), complete("cli", "2.4.0")];
    let mut input = release_input(packages());
    input.overrides.clear();
    let bom = merge(&input);
    assert_eq!(
        bom.asked(),
        [(
            "product",
            &RequiredSoftwareNotDelivered,
            Some("not-delivered")
        )]
    );
    assert_eq!(bom.questions[0].field, AnswerField::AddedPackages);

    assert_eq!(merge_with(&input, &[no_software_needed()]).questions, []);
    assert_eq!(merge(&input_of(packages())).questions, []);
}

#[test]
fn a_package_added_inside_the_product_leaves_required_software_open() {
    let mut input = release_input([complete("gateway", "2.4.0")]);
    input.overrides = vec![answer(
        "product",
        AnswerField::AddedPackages,
        Some("inside"),
        None,
        json!([entry("ring", "0.17.8")]),
    )];
    let bom = merge(&input);
    assert_eq!(
        bom.asked(),
        [(
            "product",
            &RequiredSoftwareNotDelivered,
            Some("not-delivered")
        )]
    );
    assert_eq!(bom.roots, ["cargo:ring@0.17.8", GATEWAY]);

    let bom = merge_with(&input, &[no_software_needed()]);
    assert_eq!(bom.questions, []);
    assert_eq!(bom.roots, ["cargo:ring@0.17.8", GATEWAY]);
}

#[test]
fn product_and_own_packages_have_the_repository_and_commit_as_source() {
    let own = complete("gateway", "2.4.0").change(|facts| facts.source_in_repository = true);
    let lib = complete("lib", "1.0").source_url("git+https://gitlab.example/lib.git?ref=main");
    let other = complete("other", "1.0");
    let input = release_input([own, lib, other]);
    let bom = merge(&input);
    for (id, source_url) in [
        (GATEWAY, Some(SOURCE)),
        (
            "nix:lib@1.0",
            Some("git+https://gitlab.example/lib.git?ref=main"),
        ),
        ("nix:other@1.0", None),
    ] {
        assert_eq!(bom.package(id).source_url.as_deref(), source_url);
    }
    let release = bom.release.expect("release is kept");
    assert_eq!(
        source_address(
            &release.repository.unwrap_or_default(),
            &release.commit.unwrap_or_default()
        )
        .as_deref(),
        Some(SOURCE)
    );

    let corrected = value_answer(
        "nix:gateway",
        AnswerField::SourceUrl,
        json!("https://acme.example/source"),
    );
    let bom = merge_with(&input, &[corrected]);
    assert_eq!(
        bom.package(GATEWAY).source_url.as_deref(),
        Some("https://acme.example/source")
    );
}

#[test]
fn a_package_of_the_own_source_suggests_the_manufacturer_as_creator() {
    let own = |in_repository| {
        let gateway = facts("gateway", "2.4.0")
            .nixpkgs_license("MIT")
            .change(|facts| facts.source_in_repository = in_repository);
        merge(&release_input([gateway]))
    };
    let bom = own(true);
    assert_eq!(bom.asked(), [(GATEWAY, &MissingCreator, None)]);
    assert_eq!(
        bom.questions[0].suggestions,
        [LicenseOrCreatorSuggestion {
            value: "Acme GmbH <info@acme.example>".into(),
            found_in: "manufacturer".into(),
            confidence: None
        }]
    );
    assert_eq!(own(false).questions[0].suggestions, []);
}

#[test]
fn a_package_of_the_own_source_suggests_the_product_license() {
    let own = |in_repository| {
        let gateway =
            facts("gateway", "2.4.0").change(|facts| facts.source_in_repository = in_repository);
        merge(&release_input([gateway]))
    };
    let license_suggestions = |bom: &BillOfMaterials| {
        let mut questions = bom.questions.iter();
        let license = questions.find(|question| question.field == AnswerField::License);
        license.expect("the license is asked").suggestions.clone()
    };
    assert_eq!(
        license_suggestions(&own(true)),
        [LicenseOrCreatorSuggestion {
            value: "LicenseRef-acme-eula".into(),
            found_in: "product license".into(),
            confidence: None
        }]
    );
    assert_eq!(license_suggestions(&own(false)), []);
}

#[test]
fn packages_with_another_license_than_the_product_share_no_license_answer() {
    let own = |name| {
        facts(name, "2.4.0")
            .license_file("src/LICENSE", "MIT", 0.99)
            .change(|facts| facts.source_in_repository = true)
    };
    let bom = merge(&release_input([own("gateway"), own("gateway-core")]));
    let licenses = bom
        .questions
        .iter()
        .filter(|open| open.kind == MissingLicense);
    let shared: Vec<_> = licenses
        .map(|open| (open.suggestions.len(), &open.same_license_file[..]))
        .collect();
    assert_eq!(shared, [(2, &[][..]), (2, &[][..])]);
}

#[test]
fn no_manufacturer_is_the_first_question() {
    let mut input = release_input([facts("gateway", "2.4.0")]);
    input.manufacturer = None;
    input.product = Some(CompanyProduct {
        name: "Gateway".into(),
        license: None,
    });
    input.overrides.clear();
    let bom = merge(&input);
    assert_eq!(
        bom.asked(),
        [
            ("product", &MissingManufacturer, None),
            ("product", &MissingLicense, None),
            (GATEWAY, &MissingLicense, None),
            (GATEWAY, &MissingCreator, None),
            (
                "product",
                &RequiredSoftwareNotDelivered,
                Some("not-delivered")
            ),
        ]
    );
}

#[test]
fn only_custom_licenses_in_use_are_listed() {
    let custom = |license_ref: &str| CustomLicense {
        license_ref: license_ref.into(),
        name: license_ref.into(),
        text: "All rights reserved.".into(),
    };
    let used = custom("LicenseRef-acme-eula");
    let mut input = release_input([
        complete("gateway", "2.4.0").nixpkgs_license("MIT AND LicenseRef-acme-tools")
    ]);
    let tools = custom("LicenseRef-acme-tools");
    input.custom_licenses = vec![tools.clone(), custom("LicenseRef-acme-old"), used.clone()];
    assert_eq!(merge(&input).custom_licenses, [used, tools]);
}
