/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::example_bom_tests::*;
use crate::merge::tests::{program, store_path};
use crate::*;

const PURPOSE_COMMENT: &str =
    "software_additionalPurpose field is used to indicate the properties of BSI TR-03183-2";
const SBOM_URI: &str = "urn:uuid:01940c1e-5b7a-7cc2-9d5e-3f1a2b4c5d6e#3";

pub(crate) fn spdx(bom: &BillOfMaterials) -> Value {
    let bytes =
        write_spdx_3_json_ld(bom, &example_document_fields()).expect("the SBOM has a normal size");
    serde_json::from_slice(&bytes).expect("document is JSON")
}

fn graph(document: &Value) -> impl Iterator<Item = &Value> {
    document["@graph"].as_array().expect("a list").iter()
}

pub(crate) fn element<'a>(document: &'a Value, id: &Value) -> &'a Value {
    graph(document)
        .find(|element| element["spdxId"] == *id)
        .unwrap_or_else(|| panic!("no element {id}"))
}

pub(crate) fn find_elements_with_type<'a>(document: &'a Value, kind: &str) -> Vec<&'a Value> {
    graph(document)
        .filter(|element| element["type"] == kind)
        .collect()
}

pub(crate) fn find_spdx_package_or_file_by_name<'a>(
    document: &'a Value,
    kind: &str,
    name: &str,
) -> &'a Value {
    find_elements_with_type(document, kind)
        .into_iter()
        .find(|element| element["name"] == name && element.get("software_primaryPurpose").is_none())
        .unwrap_or_else(|| panic!("no {kind} {name}"))
}

pub(crate) fn relationships_of_kind_from<'a>(
    document: &'a Value,
    kind: &str,
    from: &Value,
) -> Vec<&'a Value> {
    find_elements_with_type(document, "Relationship")
        .into_iter()
        .filter(|element| element["relationshipType"] == kind && element["from"] == from["spdxId"])
        .collect()
}

pub(crate) fn source_package<'a>(document: &'a Value, package: &Value) -> &'a Value {
    let generates = find_elements_with_type(document, "Relationship")
        .into_iter()
        .find(|element| {
            element["relationshipType"] == "generates"
                && element["to"] == json!([package["spdxId"]])
                && element["completeness"] == "complete"
        })
        .expect("the package has a source");
    element(document, &generates["from"])
}

fn package<'a>(document: &'a Value, name: &str) -> &'a Value {
    find_spdx_package_or_file_by_name(document, "software_Package", name)
}

fn file<'a>(document: &'a Value, name: &str) -> &'a Value {
    find_spdx_package_or_file_by_name(document, "software_File", name)
}

#[test]
fn the_spdx_document_names_its_sbom() {
    let doc = spdx(&gateway());
    let documents = find_elements_with_type(&doc, "SpdxDocument");
    assert_eq!(documents.len(), 1);
    assert_eq!(documents[0]["rootElement"], json!([SBOM_URI]));
    let sbom = element(&doc, &json!(SBOM_URI));
    assert_eq!(sbom["type"], "software_Sbom");
    assert_eq!(
        sbom["rootElement"],
        json!([package(&doc, "Gateway")["spdxId"]])
    );
    let creation = &doc["@graph"][0];
    assert_eq!(creation["created"], "2026-12-26T10:11:12Z");
    assert_eq!(creation["specVersion"], "3.0.1");
}

#[test]
fn the_same_values_are_in_the_spdx_file() {
    let doc = spdx(&gateway());
    let openssl = package(&doc, "openssl");
    assert_eq!(openssl["software_packageVersion"], "3.5.9");
    let creator = element(&doc, &openssl["originatedBy"][0]);
    assert_eq!(creator["type"], "Organization");
    assert_eq!(creator["name"], "openssl");
    assert_eq!(
        creator["externalIdentifier"],
        json!([{
            "type": "ExternalIdentifier",
            "externalIdentifierType": "other",
            "identifier": "https://github.com/openssl",
        }])
    );
    let concluded = &relationships_of_kind_from(&doc, "hasConcludedLicense", openssl)[0];
    assert_eq!(concluded["completeness"], "complete");
    let license = element(&doc, &concluded["to"][0]);
    assert_eq!(license["type"], "simplelicensing_LicenseExpression");
    assert_eq!(license["simplelicensing_licenseExpression"], "Apache-2.0");

    let artifact = &relationships_of_kind_from(&doc, "hasDistributionArtifact", openssl)[0];
    assert_eq!(artifact["completeness"], "complete");
    let program = element(&doc, &artifact["to"][0]);
    assert_eq!(program["type"], "software_File");
    assert_eq!(program["name"], "openssl");
    assert_eq!(program["originatedBy"], openssl["originatedBy"]);
    assert_eq!(
        relationships_of_kind_from(&doc, "hasConcludedLicense", program)[0]["to"],
        concluded["to"]
    );
    assert_eq!(
        program["verifiedUsing"],
        json!([{"type": "Hash", "algorithm": "sha512", "hashValue": "ab".repeat(64)}])
    );
    let address = format!("nix-store:{}/bin/openssl", store_path("openssl-3.5.9"));
    assert_eq!(
        program["externalRef"],
        json!([{"type": "ExternalRef", "externalRefType": "binaryArtifact", "locator": [address]}])
    );
    assert_eq!(
        program["software_additionalPurpose"],
        json!(["executable", "firmware"])
    );

    let source = source_package(&doc, openssl);
    assert_eq!(source["type"], "software_Package");
    assert_eq!(source["software_primaryPurpose"], "source");
    assert_eq!(
        source["externalRef"],
        json!([{
            "type": "ExternalRef",
            "externalRefType": "sourceArtifact",
            "locator": ["https://github.com/openssl/openssl/releases/download/openssl-3.5.9.tar.gz"],
        }])
    );
}

#[test]
fn a_cpe_names_its_syntax() {
    for (cpe, kind) in [
        ("cpe:2.3:a:openssl:openssl:3.5.9:*:*:*:*:*:*:*", "cpe23"),
        ("cpe:/a:openssl:openssl:3.5.9", "cpe22"),
    ] {
        let mut bom = gateway();
        find_package(&mut bom, "openssl").cpe = Some(cpe.into());
        let doc = spdx(&bom);
        validate_spdx3_document(&doc);
        assert_eq!(
            package(&doc, "openssl")["externalIdentifier"][1],
            json!({
                "type": "ExternalIdentifier",
                "externalIdentifierType": kind,
                "identifier": cpe,
            })
        );
    }
}

#[test]
fn a_structured_archive_has_the_purposes_archive_and_container() {
    let doc = spdx(&gateway());
    for (name, purposes) in [
        ("plugins.tar.gz", json!(["archive", "container"])),
        ("firmware.a", json!(["archive", "firmware"])),
        ("start", json!(["executable", "firmware"])),
    ] {
        assert_eq!(file(&doc, name)["software_additionalPurpose"], purposes);
    }
    let bom = bom_with_package_files(vec![PackageFile {
        structured: true,
        ..program("/nix/store/x-openssl/bin/self-extracting")
    }]);
    let doc = spdx(&bom);
    assert_eq!(
        file(&doc, "self-extracting")["software_additionalPurpose"],
        json!(["executable", "container"])
    );
}

#[test]
fn every_software_file_has_the_comment_of_the_tr_about_additional_purpose() {
    let doc = spdx(&gateway());
    let files = find_elements_with_type(&doc, "software_File");
    assert_eq!(files.len(), 7);
    assert!(files.iter().all(|file| file["comment"] == PURPOSE_COMMENT));
}

#[test]
fn a_compiled_program_depends_only_on_its_package() {
    let doc = spdx(&gateway());
    let of_package = &relationships_of_kind_from(&doc, "dependsOn", package(&doc, "gateway"))[0];
    let of_program = &relationships_of_kind_from(&doc, "dependsOn", file(&doc, "gateway"))[0];
    let needed = of_package["to"].as_array().unwrap();
    assert!(needed.contains(&package(&doc, "openssl")["spdxId"]));
    assert_eq!(
        of_program["to"],
        json!([package(&doc, "gateway")["spdxId"]])
    );
    assert_eq!(of_program["completeness"], "complete");
    assert_eq!(of_package["completeness"], "complete");
}

#[test]
fn a_script_depends_on_its_interpreter_with_completeness_unknown() {
    let doc = spdx(&gateway());
    let needed = &relationships_of_kind_from(&doc, "dependsOn", file(&doc, "start"))[0];
    assert_eq!(needed["to"], json!([package(&doc, "bash")["spdxId"]]));
    assert_eq!(needed["completeness"], "noAssertion");
}

#[test]
fn a_package_without_dependencies_points_to_none_element_with_complete() {
    let doc = spdx(&gateway());
    let needed = &relationships_of_kind_from(&doc, "dependsOn", package(&doc, "openssl"))[0];
    assert_eq!(
        needed["to"],
        json!(["https://spdx.org/rdf/3.0.1/terms/Core/NoneElement"])
    );
    assert_eq!(needed["completeness"], "complete");
}

#[test]
fn a_plain_archive_points_to_no_assertion_element_with_no_assertion() {
    let doc = spdx(&gateway());
    let needed = &relationships_of_kind_from(&doc, "dependsOn", file(&doc, "firmware.a"))[0];
    assert_eq!(
        needed["to"],
        json!(["https://spdx.org/rdf/3.0.1/terms/Core/NoAssertionElement"])
    );
    assert_eq!(needed["completeness"], "noAssertion");
}

#[test]
fn unknown_contents_make_the_spdx_dependencies_incomplete() {
    let doc = spdx(&bom_with_open_questions());
    let openssl = package(&doc, "openssl");
    let needed = &relationships_of_kind_from(&doc, "dependsOn", openssl)[0];
    assert_eq!(
        needed["to"],
        json!(["https://spdx.org/rdf/3.0.1/terms/Core/NoAssertionElement"])
    );
    assert_eq!(needed["completeness"], "incomplete");
    assert_eq!(openssl.get("originatedBy"), None);
    assert_eq!(openssl.get("software_packageVersion"), None);
    assert!(relationships_of_kind_from(&doc, "hasConcludedLicense", openssl).is_empty());
    let product = &relationships_of_kind_from(&doc, "dependsOn", package(&doc, "Gateway"))[0];
    assert_eq!(product["completeness"], "incomplete");
    assert_eq!(
        doc["@graph"][2]["comment"],
        "This SBOM has missing values or packages."
    );
}

#[test]
fn unread_files_make_the_spdx_list_of_files_incomplete() {
    let doc = spdx(&bom_with_unreadable_output());
    let files =
        &relationships_of_kind_from(&doc, "hasDistributionArtifact", package(&doc, "jq"))[0];
    assert_eq!(files["to"], json!([file(&doc, "jq")["spdxId"]]));
    assert_eq!(files["completeness"], "incomplete");
}

#[test]
fn the_product_has_its_license_and_creator_in_the_spdx_root_package() {
    let doc = spdx(&gateway());
    let product = package(&doc, "Gateway");
    assert_eq!(product["software_packageVersion"], "2.4.0");
    let creator = element(&doc, &product["originatedBy"][0]);
    assert_eq!(creator["name"], "Acme GmbH");
    assert_eq!(
        creator["externalIdentifier"][0]["identifier"],
        "info@acme.example"
    );
    let concluded = &relationships_of_kind_from(&doc, "hasConcludedLicense", product)[0];
    assert_eq!(
        element(&doc, &concluded["to"][0])["simplelicensing_licenseExpression"],
        "LicenseRef-acme-eula"
    );
}

#[test]
fn the_sbom_creator_uses_url_scheme_and_a_component_creator_other_for_a_url() {
    for (contact, of_sbom, of_component) in [
        ("https://acme.example/contact", "urlScheme", "other"),
        ("info@acme.example", "email", "email"),
    ] {
        let mut bom = gateway();
        if let Some(manufacturer) = &mut bom.manufacturer {
            manufacturer.contact = contact.into();
        }
        let doc = spdx(&bom);
        validate_spdx3_document(&doc);
        let sbom_creator = element(&doc, &doc["@graph"][0]["createdBy"][0]);
        let creator = element(&doc, &package(&doc, "Gateway")["originatedBy"][0]);
        for (organization, kind) in [(sbom_creator, of_sbom), (creator, of_component)] {
            assert_eq!(organization["type"], "Organization");
            assert_eq!(organization["name"], "Acme GmbH");
            assert_eq!(
                organization["externalIdentifier"],
                json!([{
                    "type": "ExternalIdentifier",
                    "externalIdentifierType": kind,
                    "identifier": contact,
                }])
            );
        }
    }
}

#[test]
fn the_spdx_document_names_the_program_that_made_it_and_the_build_phase() {
    let doc = spdx(&gateway());
    let tool = element(&doc, &doc["@graph"][0]["createdUsing"][0]);
    assert_eq!(tool["type"], "Tool");
    assert_eq!(tool["name"], "Gradient 2.3.0");
    assert_eq!(doc["@graph"][2]["software_sbomType"], json!(["build"]));
}

#[test]
fn spdx_ids_are_unique_and_every_reference_points_to_an_element() {
    let mut same_ids = gateway();
    let openssl = find_package(&mut same_ids, "openssl");
    openssl.files.push(program("bin/openssl"));
    openssl.files.push(program("bin/openssl"));
    let mut again = openssl.clone();
    again.depends_on = vec!["nix:does-not-exist".into(), again.id.clone()];
    same_ids.packages.extend([again.clone(), again]);
    let mut texts = same_ids.custom_licenses.clone();
    texts[0].text = "another text".into();
    same_ids.custom_licenses.extend(texts);
    for bom in [
        gateway(),
        BillOfMaterials::default(),
        bom_with_open_questions(),
        same_ids,
    ] {
        let doc = spdx(&bom);
        validate_spdx3_document(&doc);
        let mut ids: HashSet<&Value> = HashSet::new();
        for element in graph(&doc).skip(1) {
            assert!(ids.insert(&element["spdxId"]), "{element}");
            assert_eq!(element["creationInfo"], doc["@graph"][0]["@id"]);
        }
        let known = ["NoneElement", "NoAssertionElement"]
            .map(|name| json!(format!("https://spdx.org/rdf/3.0.1/terms/Core/{name}")));
        ids.extend(&known);
        for element in graph(&doc) {
            for key in [
                "to",
                "originatedBy",
                "rootElement",
                "createdBy",
                "createdUsing",
                "element",
            ] {
                let targets = element[key].as_array().into_iter().flatten();
                for id in targets {
                    assert!(ids.contains(id), "{key} {id}");
                }
            }
            if element["type"] == "Relationship" {
                assert!(ids.contains(&element["from"]));
            }
        }
        let listed = doc["@graph"][2]["element"].as_array().unwrap();
        assert_eq!(listed.len(), graph(&doc).count() - 3);
    }
}
