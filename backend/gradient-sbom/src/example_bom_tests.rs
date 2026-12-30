/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use jsonschema::{Registry, Validator};
use proptest::prelude::*;
use serde_json::{Value, json};
use uuid::uuid;

use crate::cyclonedx::tests::{component, cyclonedx, dependencies, property};
use crate::merge::tests::*;
use crate::spdx::tests::{
    find_elements_with_type, find_spdx_package_or_file_by_name, relationships_of_kind_from, spdx,
};
use crate::*;

const LICENSE_TEXT: &str = "Acme End User License\n\nUse \"Gateway\" <only> as agreed.\n";

pub(crate) fn gateway_merge_input() -> MergeSbomInput {
    let bash = complete("bash", "5.3")
        .nixpkgs_license("GPL-3.0-or-later")
        .files([program("bin/bash")]);
    let script = |path: &str| PackageFile {
        interpreter: Some(format!("{}/bin/bash", store_path("bash-5.3"))),
        ..program(path)
    };
    let openssl = complete("openssl", "3.5.9")
        .nixpkgs_license("Apache-2.0")
        .source_url("https://github.com/openssl/openssl/releases/download/openssl-3.5.9.tar.gz")
        .files([program("bin/openssl")])
        .change(|facts| {
            facts.cpe = Some("cpe:2.3:a:openssl:openssl:3.5.9:*:*:*:*:*:*:*".into());
            facts.purls = vec!["pkg:github/openssl/openssl@openssl-3.5.9".into()];
        });
    let gateway = complete("gateway", "2.4.0")
        .files([
            program("bin/gateway"),
            script("bin/start"),
            PackageFile {
                structured: true,
                ..archive("share/plugins.tar.gz")
            },
            archive("share/firmware.a"),
        ])
        .uses(&[&openssl, &bash])
        .change(|facts| facts.source_in_repository = true)
        .lock(
            "src/Cargo.lock",
            "a",
            Ok(listed([
                LockFilePackage {
                    dependencies: vec!["cc".into()],
                    ..entry("ring", "0.17.8")
                },
                entry("cc", "1.2.0"),
            ])),
        )
        .lock(
            "src/package-lock.json",
            "b",
            Ok(listed([LockFilePackage {
                ecosystem: Some("npm".into()),
                source: Some("https://registry.npmjs.org/@scope/x/-/x-1.0.tgz".into()),
                ..entry("@scope/x", "1.0")
            }])),
        );
    let deploy = config_output("deploy.sh")
        .files([script("")])
        .uses(&[&bash]);
    let mut input = release_input([gateway, openssl, bash, deploy]);
    input.root_paths.push(store_path("deploy.sh"));
    input.custom_licenses = vec![CustomLicense {
        license_ref: "LicenseRef-acme-eula".into(),
        name: "Acme End User License".into(),
        text: LICENSE_TEXT.into(),
    }];
    input.overrides = vec![
        answer(
            "product",
            AnswerField::AddedPackages,
            Some("not-delivered"),
            None,
            json!([LockFilePackage {
                ecosystem: None,
                ..entry("postgresql", "17")
            }]),
        ),
        answer(
            "nix:openssl",
            AnswerField::DeclaredLicense,
            None,
            None,
            json!("Apache-2.0 OR OpenSSL"),
        ),
    ];
    input
}

pub(crate) fn gateway() -> BillOfMaterials {
    let bom = merge_sbom_inputs(&gateway_merge_input());
    assert_eq!(bom.questions, []);
    assert!(bom.closure_known);
    bom
}

pub(crate) fn example_document_fields() -> DocumentFields {
    DocumentFields {
        serial: uuid!("01940c1e-5b7a-7cc2-9d5e-3f1a2b4c5d6e"),
        document_version: 3,
        created: "2026-12-26T10:11:12.345Z".parse().expect("date is valid"),
        draft: false,
        reason_for_missing: None,
        exchange_reason: None,
        server_version: "2.3.0".into(),
    }
}

pub(crate) fn find_package<'a>(bom: &'a mut BillOfMaterials, name: &str) -> &'a mut PackageOrFile {
    bom.packages
        .iter_mut()
        .find(|package| package.name.value == name)
        .unwrap_or_else(|| panic!("no package {name}"))
}

pub(crate) fn bom_with_package_files(files: Vec<PackageFile>) -> BillOfMaterials {
    let mut bom = gateway();
    find_package(&mut bom, "openssl").files = files;
    bom
}

fn bom_for_one_build(input: MergeSbomInput) -> BillOfMaterials {
    merge_sbom_inputs(&MergeSbomInput {
        product: None,
        release: None,
        manufacturer: None,
        overrides: vec![],
        ..input
    })
}

pub(crate) fn bom_for_jq_with_build_only_gcc() -> BillOfMaterials {
    let glibc = complete("glibc", "2.44").files([program("lib/libc.so.6")]);
    let not_shipped = |name| complete(name, "15.2").change(|facts| facts.shipped = false);
    let binutils = not_shipped("binutils");
    let gcc = not_shipped("gcc").uses(&[&glibc, &binutils]);
    let jq = complete("jq", "1.8").files([program("bin/jq")]);
    bom_for_one_build(MergeSbomInput {
        include_build_dependencies: true,
        ..release_input([jq, glibc, gcc, binutils])
    })
}

pub(crate) fn bom_for_glibc_built_with_gcc() -> BillOfMaterials {
    let gcc = complete("gcc", "15.2").change(|facts| facts.shipped = false);
    let glibc = complete("glibc", "2.44")
        .files([program("lib/libc.so.6")])
        .add_build_inputs(&[&gcc]);
    let jq = complete("jq", "1.8")
        .files([program("bin/jq")])
        .uses(&[&glibc]);
    bom_for_one_build(MergeSbomInput {
        include_build_dependencies: true,
        ..release_input([jq, glibc, gcc])
    })
}

pub(crate) fn bom_with_unreadable_output() -> BillOfMaterials {
    let jq = || complete("jq", "1.8");
    let library = jq().change(|facts| facts.store_path = store_path("jq-1.8-lib"));
    let mut input = release_input([jq().files([program("bin/jq")]), library]);
    input.unavailable_paths = [store_path("jq-1.8-lib")].into();
    bom_for_one_build(input)
}

pub(crate) fn bom_with_shared_open_question() -> BillOfMaterials {
    let package = |name: &str| complete(name, "2.4.0").files([program(&format!("bin/{name}"))]);
    let with_lock_file = |name| {
        let without_reader = Err(UnreadLockFileReason::NoReader);
        package(name).lock("src/custom.lock", "a", without_reader)
    };
    merge_sbom_inputs(&release_input([
        with_lock_file("gateway"),
        with_lock_file("worker"),
        package("api"),
    ]))
}

pub(crate) fn bom_from_supplier_sbom() -> BillOfMaterials {
    merge_sbom_inputs(&input_with_uploaded_sbom(&supplier_sbom(
        "supplier-tr-03183.cdx.json",
    )))
}

fn supplier_sbom(name: &str) -> Vec<u8> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/uploaded");
    std::fs::read(folder.join(name)).expect("fixture is readable")
}

fn input_with_uploaded_sbom(bytes: &[u8]) -> MergeSbomInput {
    let read = read_uploaded_sbom("supplier.json", bytes).expect("file is an SBOM");
    let read = read.contents;
    assert_eq!(read.unread_lines, [] as [u32; 0]);
    let without_reader = Err(UnreadLockFileReason::NoReader);
    let appliance = complete("appliance", "1.0").lock("own.lock", "a", without_reader);
    let mut input = release_input([appliance]);
    input.overrides.push(answer(
        "nix:appliance",
        AnswerField::Contents,
        Some("own.lock"),
        Some("a"),
        json!({"uploaded_sbom": read}),
    ));
    input
}

pub(crate) fn bom_with_open_questions() -> BillOfMaterials {
    let kinds = [
        OpenQuestionKind::Manufacturer,
        OpenQuestionKind::MissingLicense,
        OpenQuestionKind::MissingCreator,
        OpenQuestionKind::UnknownLockFile,
        OpenQuestionKind::FailedLockFile {
            error: "line 3".into(),
        },
        OpenQuestionKind::LockFileTooLarge,
        OpenQuestionKind::ProgramWithoutPackageList,
        OpenQuestionKind::StaticLibrariesLinked {
            unreadable_libraries: vec![],
            libraries: vec!["zlib".into()],
        },
        OpenQuestionKind::SourceUnavailable,
        OpenQuestionKind::ChecksumUnavailable,
        OpenQuestionKind::RequiredSoftwareNotDelivered,
        OpenQuestionKind::MissingVersion,
        OpenQuestionKind::CorrectedSourceDiffers,
        OpenQuestionKind::AddedPackagesNeedReview,
    ];
    let mut bom = gateway();
    bom.manufacturer = None;
    bom.closure_known = false;
    bom.closure_reasons = vec![UnfixableGaps::NoRootPackage];
    let openssl = find_package(&mut bom, "openssl");
    openssl.version = None;
    openssl.creator = None;
    openssl.license = None;
    openssl.dependencies_known = false;
    openssl.files[0].sha512 = None;
    let id = openssl.id.clone();
    bom.questions = kinds
        .into_iter()
        .map(|kind| OpenQuestion {
            package: id.clone(),
            kind,
            field: AnswerField::Contents,
            question: Some("bin/openssl".into()),
            file: None,
            suggestions: vec![],
            same_license_file: vec![],
            other_package_ids: vec![],
            package_question_names: vec![],
            missing_dependency_names: vec![],
        })
        .collect();
    bom
}

fn schema(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/schemas");
    let text = std::fs::read_to_string(path.join(name)).expect("schema is readable");
    serde_json::from_str(&text).expect("schema is JSON")
}

fn assert_valid(validator: &Validator, document: &Value) {
    let errors: Vec<String> = validator
        .iter_errors(document)
        .map(|error| format!("{}: {error}", error.instance_path()))
        .collect();
    assert_eq!(errors, [] as [String; 0]);
}

pub(crate) fn assert_matches_cyclonedx_schema(document: &Value) {
    static CYCLONEDX: LazyLock<Validator> = LazyLock::new(|| {
        let mut registry = Registry::new();
        for name in ["spdx.schema.json", "jsf-0.82.schema.json"] {
            registry = registry
                .add(format!("http://cyclonedx.org/schema/{name}"), schema(name))
                .expect("address is valid");
        }
        let registry = registry.prepare().expect("schemas are valid");
        jsonschema::options()
            .with_registry(&registry)
            .should_validate_formats(true)
            .build(&schema("bom-1.6.schema.json"))
            .expect("schema is valid")
    });
    assert_valid(&CYCLONEDX, document);
}

pub(crate) fn validate_spdx3_document(document: &Value) {
    static SPDX: LazyLock<Validator> = LazyLock::new(|| {
        jsonschema::options()
            .should_validate_formats(true)
            .build(&schema("spdx-3.0.1.schema.json"))
            .expect("schema is valid")
    });
    assert_valid(&SPDX, document);
}

fn both_formats(bom: &BillOfMaterials, fields: &DocumentFields) -> [Value; 2] {
    [
        write_cyclonedx_json(bom, fields),
        write_spdx_3_json_ld(bom, fields),
    ]
    .map(|bytes| bytes.expect("the SBOM has a normal size"))
    .map(|bytes| serde_json::from_slice(&bytes).expect("document is JSON"))
}

#[test]
fn both_formats_match_their_schema() {
    for bom in [
        gateway(),
        BillOfMaterials::default(),
        bom_with_open_questions(),
    ] {
        let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
        assert_matches_cyclonedx_schema(&cyclonedx);
        validate_spdx3_document(&spdx);
    }
}

#[test]
fn deprecated_license_identifiers_of_every_source_are_replaced_in_both_formats() {
    let uploaded = json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "components": [
            {
                "type": "library",
                "name": "by-id",
                "version": "1",
                "licenses": [{"license": {"id": "LGPL-2.1+"}}],
            },
            {
                "type": "library",
                "name": "by-expression",
                "version": "1",
                "licenses": [{"expression": "MIT OR GPL-2.0-with-classpath-exception"}],
            },
        ],
    });
    let mut input = input_with_uploaded_sbom(uploaded.to_string().as_bytes());
    let from_nixpkgs = json!({ "spdxId": "AGPL-3.0" });
    let nixpkgs = complete("nixpkgs-meta", "1")
        .change(|facts| facts.nix_license = LicenseExpression::from_nix_meta(&from_nixpkgs));
    let answered = answer(
        "nix:answered",
        AnswerField::License,
        None,
        Some("MIT"),
        json!("GFDL-1.3+ OR GPL-3.0-with-GCC-exception"),
    );
    let with_others = release_input([nixpkgs, complete("answered", "1")]);
    input.derivations.extend(with_others.derivations);
    input.root_paths.extend(with_others.root_paths);
    input.overrides.push(answered);

    let bom = merge_sbom_inputs(&input);
    let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
    assert_matches_cyclonedx_schema(&cyclonedx);
    validate_spdx3_document(&spdx);
    for (name, current) in [
        ("by-id", "LGPL-2.1-or-later"),
        (
            "by-expression",
            "MIT OR GPL-2.0-only WITH Classpath-exception-2.0",
        ),
        ("nixpkgs-meta", "AGPL-3.0-only"),
        (
            "answered",
            "GFDL-1.3-or-later OR GPL-3.0-only WITH GCC-exception-3.1",
        ),
    ] {
        let license = &component(&cyclonedx, name)["licenses"][0];
        let id = &license["license"]["id"];
        assert_eq!(license.get("expression").unwrap_or(id), current, "{name}");
        assert!(spdx.to_string().contains(&format!("\"{current}\"")));
    }
}

#[test]
#[should_panic(expected = "/metadata/component/licenses")]
fn the_cyclonedx_schema_refuses_an_unknown_license_acknowledgement() {
    let mut document = cyclonedx(&gateway());
    document["metadata"]["component"]["licenses"][0]["acknowledgement"] = "guessed".into();
    assert_matches_cyclonedx_schema(&document);
}

fn expected_example_files() -> [(PathBuf, Value); 2] {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/expected");
    let [cyclonedx, spdx] = both_formats(&gateway(), &example_document_fields());
    [
        (folder.join("gateway.cdx.json"), cyclonedx),
        (folder.join("gateway.spdx.json"), spdx),
    ]
}

#[test]
fn both_formats_equal_the_expected_files() {
    for (path, document) in expected_example_files() {
        let expected = std::fs::read(&path).expect("expected file is readable");
        let expected: Value = serde_json::from_slice(&expected).expect("expected file is JSON");
        assert_eq!(document, expected);
    }
}

#[test]
#[ignore = "writes the expected files again after a wanted change"]
fn write_the_expected_files() {
    for (path, document) in expected_example_files() {
        let text = serde_json::to_string_pretty(&document).expect("document is JSON");
        std::fs::write(path, format!("{text}\n")).expect("file is writable");
    }
}

#[test]
fn a_known_declared_license_is_kept_in_both() {
    let declared = "Apache-2.0 OR OpenSSL";
    let [cyclonedx, spdx] = both_formats(&gateway(), &example_document_fields());
    let openssl = component(&cyclonedx, "openssl");
    for written in [openssl, &openssl["components"][0]] {
        assert_eq!(property(written, "gradient:declaredLicense"), declared);
        assert_eq!(written["licenses"][0]["expression"], "Apache-2.0");
    }

    let openssl = find_spdx_package_or_file_by_name(&spdx, "software_Package", "openssl");
    let relationship = &relationships_of_kind_from(&spdx, "hasDeclaredLicense", openssl)[0];
    let license = crate::spdx::tests::element(&spdx, &relationship["to"][0]);
    assert_eq!(license["simplelicensing_licenseExpression"], declared);
}

#[test]
fn a_package_with_only_a_declared_license_does_not_claim_a_concluded_one() {
    let mut bom = gateway();
    find_package(&mut bom, "openssl").license = None;
    let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
    assert_matches_cyclonedx_schema(&cyclonedx);
    assert_eq!(
        component(&cyclonedx, "openssl")["licenses"],
        json!([{"expression": "Apache-2.0 OR OpenSSL", "acknowledgement": "declared"}])
    );
    let openssl = find_spdx_package_or_file_by_name(&spdx, "software_Package", "openssl");
    assert!(relationships_of_kind_from(&spdx, "hasConcludedLicense", openssl).is_empty());
}

#[test]
fn a_package_that_is_not_delivered_has_scope_required_gradient_delivered_false_and_no_file() {
    let mut bom = gateway();
    find_package(&mut bom, "postgresql").files = vec![program("bin/postgres")];
    let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
    let postgresql = component(&cyclonedx, "postgresql");
    assert_eq!(postgresql["scope"], "required");
    assert_eq!(property(postgresql, "gradient:delivered"), "false");
    assert_eq!(postgresql.get("components"), None);
    assert_eq!(postgresql.get("externalReferences"), None);
    let of_product = dependencies(&cyclonedx, &cyclonedx["metadata"]["component"]).unwrap();
    let of_product = of_product["dependsOn"].as_array().unwrap();
    assert!(of_product.contains(&postgresql["bom-ref"]));

    let postgresql = find_spdx_package_or_file_by_name(&spdx, "software_Package", "postgresql");
    assert_eq!(
        postgresql["comment"],
        "Needed by the product, but not delivered with it."
    );
    assert!(relationships_of_kind_from(&spdx, "hasDistributionArtifact", postgresql).is_empty());
    let product = find_spdx_package_or_file_by_name(&spdx, "software_Package", "Gateway");
    let of_product = &relationships_of_kind_from(&spdx, "dependsOn", product)[0];
    assert!(
        of_product["to"]
            .as_array()
            .unwrap()
            .contains(&postgresql["spdxId"])
    );
}

#[test]
fn a_build_tool_is_not_needed_at_runtime() {
    let bom = bom_for_jq_with_build_only_gcc();
    let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
    assert_matches_cyclonedx_schema(&cyclonedx);
    validate_spdx3_document(&spdx);

    let glibc = component(&cyclonedx, "glibc");
    assert_eq!(glibc.get("scope"), None);
    for name in ["gcc", "binutils"] {
        let tool = component(&cyclonedx, name);
        assert_eq!(tool["scope"], "excluded");
        assert_eq!(property(tool, "gradient:delivered"), "false");
    }
    let jq = &cyclonedx["metadata"]["component"];
    for (written, needed) in [(jq, glibc), (&jq["components"][0], jq)] {
        assert_eq!(
            dependencies(&cyclonedx, written).unwrap()["dependsOn"],
            json!([needed["bom-ref"]])
        );
    }

    let package = |name| find_spdx_package_or_file_by_name(&spdx, "software_Package", name);
    let program = find_spdx_package_or_file_by_name(&spdx, "software_File", "jq");
    for (written, needed) in [(package("jq"), "glibc"), (program, "jq")] {
        let relationship = &relationships_of_kind_from(&spdx, "dependsOn", written)[0];
        assert_eq!(relationship["to"], json!([package(needed)["spdxId"]]));
    }
    let of_build = find_elements_with_type(&spdx, "LifecycleScopedRelationship");
    let tools = ["binutils", "gcc"].map(package);
    let tools_of = |name| {
        let from = &package(name)["spdxId"];
        let written = of_build.iter().find(|written| written["from"] == *from);
        written.expect(name)["to"].clone()
    };
    assert_eq!(of_build.len(), 2);
    assert_eq!(tools_of("jq"), json!(tools.map(|tool| &tool["spdxId"])));
    assert_eq!(tools_of("gcc"), json!([tools[0]["spdxId"]]));
    for written in &of_build {
        assert_eq!(written["relationshipType"], "dependsOn");
        assert_eq!(written["scope"], "build");
        assert_eq!(written["completeness"], "noAssertion");
    }
    for tool in tools {
        assert_eq!(
            tool["comment"],
            "Used only to build the product, not needed at runtime and not delivered with it."
        );
    }
    assert!(
        find_elements_with_type(&self::spdx(&gateway()), "LifecycleScopedRelationship").is_empty()
    );
}

#[test]
fn a_custom_license_is_written_with_its_text() {
    let [cyclonedx, spdx] = both_formats(&gateway(), &example_document_fields());
    assert_eq!(
        property(
            &cyclonedx["metadata"],
            "gradient:licenseText:LicenseRef-acme-eula"
        ),
        LICENSE_TEXT
    );

    let elements = find_elements_with_type(&spdx, "simplelicensing_SimpleLicensingText");
    assert_eq!(elements.len(), 1);
    assert_eq!(elements[0]["simplelicensing_licenseText"], LICENSE_TEXT);
    let product = find_spdx_package_or_file_by_name(&spdx, "software_Package", "Gateway");
    let relationship = &relationships_of_kind_from(&spdx, "hasConcludedLicense", product)[0];
    assert_eq!(
        crate::spdx::tests::element(&spdx, &relationship["to"][0])["simplelicensing_customIdToUri"],
        json!([{
            "type": "DictionaryEntry",
            "key": "LicenseRef-acme-eula",
            "value": elements[0]["spdxId"],
        }])
    );
}

#[test]
fn a_draft_says_so() {
    let fields = DocumentFields {
        draft: true,
        ..example_document_fields()
    };
    let [cyclonedx, spdx] = both_formats(&gateway(), &fields);
    assert_eq!(property(&cyclonedx["metadata"], "gradient:draft"), "true");
    assert_eq!(spdx["@graph"][2]["comment"], "This SBOM is a draft.");

    let [cyclonedx, spdx] = both_formats(&gateway(), &example_document_fields());
    assert_eq!(
        cyclonedx["metadata"]["properties"][0],
        json!({"name": "gradient:complete", "value": "true"})
    );
    assert!(!cyclonedx.to_string().contains("gradient:draft"));
    assert_eq!(spdx["@graph"][2].get("comment"), None);
}

#[test]
fn the_reason_for_missing_values_and_the_reason_for_another_build_are_in_both_files() {
    let fields = DocumentFields {
        reason_for_missing: Some("The vendor of zlib does not answer.".into()),
        exchange_reason: Some("The first build had a bug.".into()),
        ..example_document_fields()
    };
    let [cyclonedx, spdx] = both_formats(&bom_with_open_questions(), &fields);
    let metadata = &cyclonedx["metadata"];
    assert_eq!(
        property(metadata, "gradient:reasonForMissing"),
        "The vendor of zlib does not answer."
    );
    assert_eq!(
        property(metadata, "gradient:exchangeReason"),
        "The first build had a bug."
    );
    assert_eq!(
        spdx["@graph"][2]["comment"],
        "This SBOM has missing values or packages.\n\
         Reason for missing values: The vendor of zlib does not answer.\n\
         Reason for the exchanged build: The first build had a bug."
    );
}

#[test]
fn the_product_has_its_source_uri_in_both_files() {
    let source = "git+https://github.com/acme/gateway@3f9c1aa";
    let [cyclonedx, spdx] = both_formats(&gateway(), &example_document_fields());
    assert_eq!(
        cyclonedx["metadata"]["component"]["externalReferences"],
        json!([{"type": "source-distribution", "url": source}])
    );
    let product = find_spdx_package_or_file_by_name(&spdx, "software_Package", "Gateway");
    let source_package = crate::spdx::tests::source_package(&spdx, product);
    assert_eq!(
        source_package["externalRef"],
        json!([{"type": "ExternalRef", "externalRefType": "sourceArtifact", "locator": [source]}])
    );
}

#[test]
fn quotes_newlines_and_html_in_names_stay_text() {
    let name = "x\"y\n<script>alert('ä')</script>\\";
    let mut bom = gateway();
    if let Some(product) = &mut bom.product {
        product.name = name.into();
    }
    find_package(&mut bom, "openssl").name.value = name.into();
    let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
    assert_matches_cyclonedx_schema(&cyclonedx);
    validate_spdx3_document(&spdx);
    assert_eq!(cyclonedx["metadata"]["component"]["name"], name);
    assert_eq!(component(&cyclonedx, name)["version"], "3.5.9");
    find_spdx_package_or_file_by_name(&spdx, "software_Package", name);
}

#[test]
fn no_vulnerability_field_exists() {
    for document in both_formats(&bom_with_open_questions(), &example_document_fields()) {
        let text = document.to_string().to_lowercase();
        for word in ["vulnerab", "\"vex", "cve-", "security_"] {
            assert!(!text.contains(word), "{word}");
        }
    }
}

#[test]
fn a_path_with_space_quote_percent_hash_and_newline_is_encoded_in_the_uri_and_not_in_the_filename()
{
    let folder = store_path("openssl-3.5.9");
    let path = format!("{folder}/bin/a b\"c%d#e\nf");
    let bom = bom_with_package_files(vec![program(&path)]);
    let address = format!("nix-store:{folder}/bin/a%20b%22c%25d%23e%0Af");
    let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
    assert_matches_cyclonedx_schema(&cyclonedx);
    validate_spdx3_document(&spdx);
    let file = &component(&cyclonedx, "openssl")["components"][0];
    assert_eq!(property(file, "bsi:component:filename"), "a b\"c%d#e\nf");
    assert_eq!(file["externalReferences"][0]["url"], address.as_str());
    let file = find_spdx_package_or_file_by_name(&spdx, "software_File", "a b\"c%d#e\nf");
    assert_eq!(file["externalRef"][0]["locator"], json!([address]));
}

#[test]
fn a_store_path_that_is_one_file_is_named_deploy_sh_and_its_uri_has_no_trailing_slash() {
    let mut bom = gateway();
    let deploy = find_package(&mut bom, "deploy.sh");
    let path = store_path("deploy.sh");
    assert_eq!(deploy.files[0].path, path);
    for written_path in [path.clone(), format!("{path}/")] {
        find_package(&mut bom, "deploy.sh").files[0].path = written_path;
        let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
        let file = &component(&cyclonedx, "deploy.sh")["components"][0];
        assert_eq!(property(file, "bsi:component:filename"), "deploy.sh");
        let address = format!("nix-store:{path}");
        assert_eq!(file["externalReferences"][0]["url"], address.as_str());
        let file = find_spdx_package_or_file_by_name(&spdx, "software_File", "deploy.sh");
        assert_eq!(file["externalRef"][0]["locator"], json!([address]));
    }
}

fn files_with_address_and_checksum(bom: &BillOfMaterials) -> Vec<(&str, &str, &str)> {
    let files = bom.packages.iter().flat_map(|package| &package.files);
    let mut files: Vec<_> = files
        .map(|file| {
            let address = file.download_url.as_deref().unwrap_or_default();
            let checksum = file.sha512.as_deref().unwrap_or_default();
            (&*file.path, address, &checksum[..2])
        })
        .collect();
    files.sort_unstable();
    files
}

#[test]
fn the_download_address_of_a_supplier_file_survives_two_uploads() {
    let expected = [
        (
            "busybox",
            "https://networks.example/downloads/4.2.0/busybox",
            "b2",
        ),
        (
            "firmware.bin",
            "https://networks.example/downloads/4.2.0/firmware.bin",
            "a1",
        ),
        (
            "libc.so",
            "https://networks.example/downloads/4.2.0/libc.so",
            "c3",
        ),
    ];
    for name in ["supplier-tr-03183.cdx.json", "supplier-tr-03183.spdx.json"] {
        let bom = merge_sbom_inputs(&input_with_uploaded_sbom(&supplier_sbom(name)));
        assert_eq!(files_with_address_and_checksum(&bom), expected, "{name}");
        for written in [
            write_cyclonedx_json(&bom, &example_document_fields()),
            write_spdx_3_json_ld(&bom, &example_document_fields()),
        ] {
            let again = merge_sbom_inputs(&input_with_uploaded_sbom(&written.unwrap()));
            assert_eq!(files_with_address_and_checksum(&again), expected, "{name}");
        }
    }
}

#[test]
fn a_file_with_a_download_address_has_its_checksum_beside_the_address() {
    let address = "https://networks.example/downloads/4.2.0/busybox";
    let checksum = "b2".repeat(64);
    let [cyclonedx, spdx] = both_formats(&bom_from_supplier_sbom(), &example_document_fields());
    assert_matches_cyclonedx_schema(&cyclonedx);
    validate_spdx3_document(&spdx);
    let file = &component(&cyclonedx, "busybox")["components"][0];
    assert_eq!(file.get("hashes"), None);
    assert_eq!(
        file["externalReferences"],
        json!([{
            "type": "distribution",
            "url": address,
            "hashes": [{"alg": "SHA-512", "content": checksum}],
        }])
    );
    let file = find_spdx_package_or_file_by_name(&spdx, "software_File", "busybox");
    assert_eq!(
        file["externalRef"],
        json!([{"type": "ExternalRef", "externalRefType": "binaryArtifact", "locator": [address]}])
    );
    assert_eq!(file["verifiedUsing"][0]["hashValue"], checksum);
}

#[test]
fn only_a_public_web_address_of_an_uploaded_file_is_written() {
    for (address, expected) in [
        (
            "https://user:pw@h.example/a b?access_token=tok",
            Value::Null,
        ),
        (
            "https://user:pw@h.example/a?access_token=tok",
            json!("https://h.example/a"),
        ),
        (
            "http://münchen.example/ä[1]",
            json!("http://xn--mnchen-3ya.example/%C3%A4%5B1%5D"),
        ),
        ("ftp://h.example/a", json!("ftp://h.example/a")),
        ("git+https://h.example/a.git@1.0", Value::Null),
        ("ssh://git@h.example/a", Value::Null),
        ("nix-store:/nix/store/x-a/bin/a", Value::Null),
        ("file:///home/anna/a", Value::Null),
        ("javascript:alert(1)", Value::Null),
        ("a.bin", Value::Null),
    ] {
        let file = PackageFile {
            download_url: Some(address.into()),
            ..program("a.bin")
        };
        let own = LockFilePackage {
            files: vec![file],
            ..entry("own", "1.0")
        };
        let gateway = complete("gateway", "2.4.0").lock("own.lock", "a", Ok(listed([own])));
        let bom = merge_sbom_inputs(&release_input([gateway]));
        let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
        assert_matches_cyclonedx_schema(&cyclonedx);
        validate_spdx3_document(&spdx);
        let file = &component(&cyclonedx, "own")["components"][0];
        let has_no_address = expected.is_null();
        assert_eq!(file["externalReferences"][0]["url"], expected, "{address}");
        assert_eq!(file.get("hashes").is_some(), has_no_address, "{address}");
        let file = find_spdx_package_or_file_by_name(&spdx, "software_File", "a.bin");
        assert_eq!(file["externalRef"][0]["locator"][0], expected, "{address}");
    }
}

#[test]
fn a_file_without_an_address_has_its_checksum_in_hashes() {
    let bom = bom_with_package_files(vec![program("lib/a:b c.so")]);
    let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
    assert_matches_cyclonedx_schema(&cyclonedx);
    let file = &component(&cyclonedx, "openssl")["components"][0];
    assert_eq!(property(file, "bsi:component:filename"), "a:b c.so");
    assert_eq!(file.get("externalReferences"), None);
    assert_eq!(
        file["hashes"],
        json!([{"alg": "SHA-512", "content": "ab".repeat(64)}])
    );
    let file = find_spdx_package_or_file_by_name(&spdx, "software_File", "a:b c.so");
    assert_eq!(file.get("externalRef"), None);
    assert_eq!(file["verifiedUsing"][0]["hashValue"], "ab".repeat(64));
}

#[test]
fn addresses_are_valid_uris_in_both_files() {
    for (address, expected) in [
        (
            "https://münchen.example/ä b",
            "https://xn--mnchen-3ya.example/%C3%A4%20b",
        ),
        (
            "https://h.example/a%20b%zz[1]|2#a#b",
            "https://h.example/a%20b%25zz%5B1%5D%7C2#a%23b",
        ),
        ("https://[::1]/x", "https://[::1]/x"),
        ("https://openssl.example", "https://openssl.example"),
        ("https://a@b@h.example/@c", "https://a%40b@h.example/@c"),
        ("https://h.example:port/a", "https%3A//h.example%3Aport/a"),
        ("git@h.example:a/b", "git@h.example%3Aa/b"),
        ("not an address", "not%20an%20address"),
        (":", "%3A"),
    ] {
        let mut bom = gateway();
        let openssl = find_package(&mut bom, "openssl");
        openssl.source_url = Some(address.into());
        openssl.creator.as_mut().unwrap().value.email_or_url = address.into();
        let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
        assert_matches_cyclonedx_schema(&cyclonedx);
        validate_spdx3_document(&spdx);
        let openssl = component(&cyclonedx, "openssl");
        assert_eq!(openssl["manufacturer"]["url"], json!([expected]));
        assert_eq!(openssl["externalReferences"][0]["url"], expected);
        let openssl = find_spdx_package_or_file_by_name(&spdx, "software_Package", "openssl");
        let creator = crate::spdx::tests::element(&spdx, &openssl["originatedBy"][0]);
        assert_eq!(creator["externalIdentifier"][0]["identifier"], expected);
        let source = crate::spdx::tests::source_package(&spdx, openssl);
        assert_eq!(source["externalRef"][0]["locator"], json!([expected]));
    }
}

#[test]
fn package_urls_name_the_ecosystem_the_repository_or_the_package() {
    let mut input = gateway_merge_input();
    input.derivations.extend(
        [complete("jq", "1.8").source_url("https://github.com/jqlang/jq/archive/jq-1.8.tar.gz")]
            .map(|facts| input_with(facts).derivations)
            .concat(),
    );
    input.root_paths.push(store_path("jq-1.8"));
    let bom = merge_sbom_inputs(&input);
    let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
    for (name, purl) in [
        ("openssl", "pkg:github/openssl/openssl@openssl-3.5.9"),
        ("ring", "pkg:cargo/ring@0.17.8"),
        ("@scope/x", "pkg:npm/%40scope/x@1.0"),
        ("jq", "pkg:github/jqlang/jq@1.8"),
        ("bash", "pkg:generic/bash@5.3"),
    ] {
        assert_eq!(component(&cyclonedx, name)["purl"], purl);
        let package = find_spdx_package_or_file_by_name(&spdx, "software_Package", name);
        assert_eq!(
            package["externalIdentifier"][0],
            json!({
                "type": "ExternalIdentifier",
                "externalIdentifierType": "packageUrl",
                "identifier": purl,
            })
        );
    }
    assert!(!cyclonedx.to_string().contains("pkg:nix"));
    assert!(!spdx.to_string().contains("pkg:nix"));
}

#[test]
fn a_single_build_without_a_product_is_described_by_its_package() {
    let packages = || [complete("jq", "1.8").files([program("bin/jq")])];
    let mut input = release_input(packages());
    input.product = None;
    input.release = None;
    input.manufacturer = None;
    input.overrides.clear();
    let bom = merge_sbom_inputs(&input);
    let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
    assert_matches_cyclonedx_schema(&cyclonedx);
    validate_spdx3_document(&spdx);
    let main = &cyclonedx["metadata"]["component"];
    assert_eq!(
        (&main["name"], &main["version"]),
        (&json!("jq"), &json!("1.8"))
    );
    assert_eq!(
        property(&main["components"][0], "bsi:component:filename"),
        "jq"
    );
    assert_eq!(cyclonedx["components"], json!([]));
    assert_eq!(cyclonedx["metadata"].get("manufacturer"), None);
    let creator = crate::spdx::tests::element(&spdx, &spdx["@graph"][0]["createdBy"][0]);
    assert_eq!(creator["type"], "SoftwareAgent");

    let mut two = gateway();
    two.product = None;
    two.release = None;
    let [cyclonedx, spdx] = both_formats(&two, &example_document_fields());
    assert_eq!(
        cyclonedx["metadata"]["component"]["name"],
        "deploy.sh, gateway"
    );
    find_spdx_package_or_file_by_name(&spdx, "software_Package", "deploy.sh, gateway");
}

#[test]
fn a_security_txt_address_of_the_manufacturer_is_in_both_files() {
    let address = "https://acme.example/.well-known/security.txt";
    for (contact, is_written) in [
        (address, true),
        ("security@acme.example", false),
        ("https://acme.example/security", false),
    ] {
        let mut bom = gateway();
        if let Some(manufacturer) = &mut bom.manufacturer {
            manufacturer.security_contact = Some(contact.into());
        }
        let [cyclonedx, spdx] = both_formats(&bom, &example_document_fields());
        let reference = &cyclonedx["metadata"]["component"]["externalReferences"][1];
        let product = find_spdx_package_or_file_by_name(&spdx, "software_Package", "Gateway");
        if is_written {
            assert_eq!(*reference, json!({"type": "rfc-9116", "url": address}));
            assert_eq!(
                product["externalRef"],
                json!([{
                    "type": "ExternalRef", "externalRefType": "securityOther", "locator": [address],
                }])
            );
        } else {
            assert_eq!(
                (reference, product.get("externalRef")),
                (&Value::Null, None)
            );
        }
    }
}

fn values_by_purl(document: &Value) -> Vec<Value> {
    let components = document["components"].as_array().unwrap();
    let purl_of = |id: &Value| {
        let needed = components.iter().find(|other| other["bom-ref"] == *id);
        needed.map(|needed| needed["purl"].clone())
    };
    let mut values: Vec<Value> = components
        .iter()
        .map(|component| {
            let mut needed: Vec<String> = dependencies(document, component).unwrap()["dependsOn"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(purl_of)
                .map(|purl| purl.to_string())
                .collect();
            needed.sort();
            let files = component["components"].as_array().into_iter().flatten();
            let files = files.map(|file| {
                json!({
                    "properties": &file["properties"].as_array().unwrap()[..4],
                    "hashes": file.get("hashes").unwrap_or(&file["externalReferences"][0]["hashes"]),
                    "values": [file["name"], file["version"], file["manufacturer"], file["licenses"]],
                })
            });
            let mut files: Vec<Value> = files.collect();
            files.sort_by_key(Value::to_string);
            json!({
                "purl": component["purl"],
                "name": component["name"],
                "version": component["version"],
                "manufacturer": component["manufacturer"],
                "licenses": component["licenses"],
                "cpe": component["cpe"],
                "source": component["externalReferences"][0]["url"],
                "needed": needed,
                "files": files,
            })
        })
        .collect();
    values.sort_by_key(Value::to_string);
    values
}

#[test]
fn a_written_file_can_be_uploaded_and_written_again_without_losing_a_value() {
    let first = cyclonedx(&gateway());
    let files = [
        write_cyclonedx_json(&gateway(), &example_document_fields()),
        write_spdx_3_json_ld(&gateway(), &example_document_fields()),
    ]
    .map(|bytes| bytes.expect("the SBOM has a normal size"));
    for (name, bytes) in ["gateway.cdx.json", "gateway.spdx.json"].iter().zip(files) {
        let mut input = MergeSbomInput {
            product: None,
            release: None,
            manufacturer: None,
            ..input_with_uploaded_sbom(&bytes)
        };
        let questions = merge_sbom_inputs(&input).questions;
        assert_eq!(
            questions
                .iter()
                .map(|asked| &*asked.package)
                .collect::<Vec<_>>(),
            ["generic:Gateway@2.4.0", "generic:deploy.sh@2.4.0"],
            "{name}"
        );
        for question in questions {
            assert_eq!(question.kind, OpenQuestionKind::MissingLicense, "{name}");
            let (key, _) = question.package.rsplit_once('@').unwrap();
            let own_license = json!("LicenseRef-acme-eula");
            let known_text = Some(&*question.suggestions[0].value);
            let answer = answer(key, AnswerField::License, None, known_text, own_license);
            input.overrides.push(answer);
        }
        let bom = merge_sbom_inputs(&input);
        assert_eq!(bom.questions, [], "{name}");
        assert!(bom.closure_known, "{name}");

        let second = cyclonedx(&bom);
        let written_again = values_by_purl(&second);
        for package in values_by_purl(&first) {
            assert!(
                written_again.contains(&package),
                "{name}: {package:#}\n{written_again:#?}"
            );
        }
        assert_eq!(
            property(component(&second, "openssl"), "gradient:declaredLicense"),
            "Apache-2.0 OR OpenSSL"
        );
        assert_matches_cyclonedx_schema(&second);
        validate_spdx3_document(&spdx(&bom));
    }
}

#[test]
fn a_written_program_that_needs_its_package_is_read_back_as_a_file_of_the_package() {
    let sorted = |mut names: Vec<String>| {
        names.sort_unstable();
        names
    };
    let packages = gateway().packages.into_iter();
    let packages = packages.map(|package| package.name.value);
    let written = sorted(packages.chain(["Gateway".into()]).collect());
    for format in [write_cyclonedx_json, write_spdx_3_json_ld] {
        let bytes = format(&gateway(), &example_document_fields()).unwrap();
        let read = read_uploaded_sbom("supplier.json", &bytes).expect("file is an SBOM");
        let read = read.contents;
        for package in &read.packages {
            assert!(
                !package
                    .dependencies
                    .iter()
                    .any(|needed| needed.starts_with(&package.name)),
                "{package:?}"
            );
        }
        let gateway = read.packages.iter().find(|package| {
            let mut files = package.files.iter();
            files.any(|file| file.path == "gateway")
        });
        let gateway = gateway.expect("the package of the program");
        let mut needed = gateway.dependencies.clone();
        needed.sort_unstable();
        assert_eq!(
            needed,
            ["@scope/x@1.0", "bash@5.3", "openssl@3.5.9", "ring@0.17.8"]
        );
        let names = read.packages.iter().map(|package| package.name.clone());
        assert_eq!(sorted(names.collect()), written);

        let glibc = complete("glibc", "2.44").files([program("lib/libc.so.6")]);
        let jq = complete("jq", "1.8").files([program("bin/jq")]);
        let bom = bom_for_one_build(release_input([jq.uses(&[&glibc]), glibc]));
        let bytes = format(&bom, &example_document_fields()).unwrap();
        let read = read_uploaded_sbom("jq.json", &bytes).expect("file is an SBOM");
        let read = read.contents;
        assert!(read.records_dependencies);
        let jq = read.packages.iter().find(|package| package.name == "jq");
        assert_eq!(jq.expect("jq is read").dependencies, ["glibc@2.44"]);
    }
}

fn cargo_lock(names: &[&str], records_dependencies: bool) -> LockFileReadResult {
    LockFileReadResult {
        records_dependencies,
        ..listed(names.iter().map(|name| entry(name, "1.0.0")))
    }
}

fn names_with_unknown_dependencies(bom: &BillOfMaterials) -> Vec<&str> {
    let ids = bom.unknown_dependency_package_ids();
    let packages = bom.packages.iter();
    let unknown = packages.filter(|package| ids.contains(package.id.as_str()));
    let mut names: Vec<&str> = unknown.map(|package| package.name.value.as_str()).collect();
    names.sort_unstable();
    names
}

#[test]
fn an_uploaded_sbom_adds_only_the_unknown_dependencies_that_it_names() {
    let release = |name: &str, known: &[&str], unknown: &[&str], files: Vec<PackageFile>| {
        let package = complete(name, "2.4.0").files(files).lock(
            "src/Cargo.lock",
            "a",
            Ok(cargo_lock(known, true)),
        );
        input_with(match unknown {
            [] => package,
            _ => package.lock("src/custom.lock", "b", Ok(cargo_lock(unknown, false))),
        })
    };
    let image = PackageFile {
        sha512: Some("first".into()),
        ..archive("gateway.iso")
    };
    let bom_with_upload = |file: &[u8]| {
        let read = read_uploaded_sbom("supplier.json", file).expect("file is an SBOM");
        let uploaded = answer(
            "nix:gateway",
            AnswerField::Contents,
            Some("out/gateway.iso"),
            Some("first"),
            json!({"uploaded_sbom": read.contents}),
        );
        let files = vec![compiled("bin/gateway", "rustc 1.99.1"), image.clone()];
        let own = release("gateway", &["serde", "anyhow"], &[], files);
        merge_with(&own, &[uploaded])
    };
    let formats = [write_cyclonedx_json, write_spdx_3_json_ld];
    for (unknown_in_file, unknown_in_release) in [
        (&["legacy"][..], &["legacy", "rust-std"][..]),
        (&["anyhow", "legacy"], &["legacy", "rust-std"]),
        (&[], &["rust-std"]),
    ] {
        let known_in_file: &[&str] = match unknown_in_file.contains(&"anyhow") {
            true => &["tokio"],
            false => &["tokio", "anyhow"],
        };
        let files = vec![compiled("bin/file-service", "rustc 1.99.1")];
        let supplier = release("file-service", known_in_file, unknown_in_file, files);
        let supplier = merge_sbom_inputs(&supplier);
        let expected = [unknown_in_file, &["rust-std"]].concat();
        assert_eq!(names_with_unknown_dependencies(&supplier), expected);

        for format in formats {
            let bom = bom_with_upload(&format(&supplier, &example_document_fields()).unwrap());
            assert_eq!(bom.questions, []);
            let mut names: Vec<&str> = bom.packages.iter().map(|p| &*p.name.value).collect();
            names.dedup();
            assert_eq!(names.len(), bom.packages.len(), "{names:?}");
            assert!(names.contains(&"file-service"));
            assert_eq!(names_with_unknown_dependencies(&bom), unknown_in_release);
        }
    }

    let with_build_tools = bom_for_glibc_built_with_gcc();
    for format in formats {
        let file = format(&with_build_tools, &example_document_fields()).unwrap();
        let bom = bom_with_upload(&file);
        assert_eq!(names_with_unknown_dependencies(&bom), ["gcc", "rust-std"]);
        let mut packages = bom.packages.iter();
        let glibc = packages.find(|package| package.name.value == "glibc");
        let needed = &glibc.expect("glibc is in the release").depends_on;
        assert!(needed.iter().any(|id| id.contains("gcc")), "{needed:?}");
    }
}

#[test]
fn an_sbom_above_the_size_limit_is_refused_before_it_is_written() {
    let files = vec![program("bin/tool"); MAX_SBOM_PACKAGE_FILE_LINK_COUNT];
    let bom = bom_with_package_files(files);
    for format in [write_cyclonedx_json, write_spdx_3_json_ld] {
        let error = format(&bom, &example_document_fields()).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("too large"), "{message}");
        assert!(
            message.contains(&MAX_SBOM_PACKAGE_FILE_LINK_COUNT.to_string()),
            "{message}"
        );
        assert!(message.contains("split it"), "{message}");
    }
}

#[test]
fn an_sbom_with_too_much_text_is_refused_before_it_is_written() {
    let mut long_creator = bom_with_package_files(vec![program("bin/tool"); 10_001]);
    let creator = CreatorContact {
        name: Some("x".repeat(10_000)),
        email_or_url: "info@example.com".to_owned(),
    };
    find_package(&mut long_creator, "openssl").creator = Some(ValueWithSource {
        value: creator,
        source: ValueSource::Nixpkgs,
    });
    let mut long_license = gateway();
    long_license.custom_licenses.push(CustomLicense {
        license_ref: "LicenseRef-long".to_owned(),
        name: "Long".to_owned(),
        text: "x".repeat(MAX_SBOM_FILE_TEXT_BYTE_COUNT),
    });
    for bom in [long_creator, long_license] {
        for format in [write_cyclonedx_json, write_spdx_3_json_ld] {
            let error = format(&bom, &example_document_fields()).unwrap_err();
            let message = error.to_string();
            assert!(message.contains("maximum 100 MB"), "{message}");
        }
    }
}

fn hostile_text() -> impl Strategy<Value = String> {
    "[a-z0-9 \"'<>&%#?/\\\\:@\\[\\]{}|^\\n\\tä😀.-]{0,12}"
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn the_same_input_gives_the_same_bytes(
        texts in prop::collection::vec(hostile_text(), 9),
        draft: bool,
    ) {
        let mut bom = gateway();
        let starts = ["", "https://", "git+ssh://a@", "https://h.example:", "x:"];
        for ((package, text), start) in
            bom.packages.iter_mut().zip(&texts).zip(starts.iter().cycle())
        {
            package.name.value.clone_from(text);
            package.source_url = Some(format!("{start}{text}"));
            if let Some(creator) = &mut package.creator {
                creator.value.email_or_url = format!("{start}{text}");
            }
            for file in &mut package.files {
                file.path = format!("{}/{text}", store_path("x"));
            }
        }
        let fields = DocumentFields {
            draft,
            reason_for_missing: texts.first().cloned(),
            ..example_document_fields()
        };
        let equal = bom.clone();
        prop_assert_eq!(write_cyclonedx_json(&bom, &fields), write_cyclonedx_json(&equal, &fields));
        prop_assert_eq!(write_spdx_3_json_ld(&bom, &fields), write_spdx_3_json_ld(&equal, &fields));
        let [cyclonedx, spdx] = both_formats(&bom, &fields);
        assert_matches_cyclonedx_schema(&cyclonedx);
        validate_spdx3_document(&spdx);
    }
}

fn bom_with_5000_packages_10_files() -> BillOfMaterials {
    let mut packages = Vec::new();
    for index in 0..5000 {
        let previous: Vec<_> = packages.iter().rev().take(20).collect();
        let package = complete(&format!("package{index}"), "1.0")
            .files((0..10).map(|file| program(&format!("bin/{file}"))))
            .uses(&previous);
        packages.push(package);
    }
    merge_sbom_inputs(&release_input(packages))
}

#[test]
#[cfg_attr(debug_assertions, ignore = "the time limit is for a release build")]
fn five_thousand_packages_with_fifty_thousand_files_are_written_below_10_s() {
    let bom = bom_with_5000_packages_10_files();
    assert_eq!(bom.packages.len(), 5000);
    let started = Instant::now();
    let cyclonedx = write_cyclonedx_json(&bom, &example_document_fields()).unwrap();
    let spdx = write_spdx_3_json_ld(&bom, &example_document_fields()).unwrap();
    let elapsed = started.elapsed();
    println!(
        "{} and {} bytes in {elapsed:?}",
        cyclonedx.len(),
        spdx.len()
    );
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
}
