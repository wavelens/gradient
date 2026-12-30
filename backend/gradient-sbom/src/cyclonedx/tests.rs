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

pub(crate) fn cyclonedx(bom: &BillOfMaterials) -> Value {
    let bytes =
        write_cyclonedx_json(bom, &example_document_fields()).expect("the SBOM has a normal size");
    serde_json::from_slice(&bytes).expect("document is JSON")
}

pub(crate) fn component<'a>(document: &'a Value, name: &str) -> &'a Value {
    let components = document["components"].as_array().expect("a list");
    components
        .iter()
        .find(|component| component["name"] == name)
        .unwrap_or_else(|| panic!("no component {name}"))
}

pub(crate) fn property<'a>(element: &'a Value, name: &str) -> &'a str {
    element["properties"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|property| property["name"] == name)
        .and_then(|property| property["value"].as_str())
        .unwrap_or_else(|| panic!("no property {name}"))
}

pub(crate) fn dependencies<'a>(document: &'a Value, component: &Value) -> Option<&'a Value> {
    let entries = document["dependencies"].as_array()?;
    entries
        .iter()
        .find(|entry| entry["ref"] == component["bom-ref"])
}

fn composition<'a>(document: &'a Value, component: &Value) -> Option<&'a str> {
    let entries = document["compositions"].as_array()?;
    let has_component = |entry: &&Value| {
        let ids = entry["dependencies"].as_array();
        ids.is_some_and(|ids| ids.contains(&component["bom-ref"]))
    };
    entries.iter().find(has_component)?["aggregate"].as_str()
}

#[test]
fn only_packages_with_files_say_whether_their_nested_parts_are_complete() {
    let mut doc = cyclonedx(&bom_with_open_questions());
    let with_state = |doc: &Value, aggregate: &str| {
        let entries = doc["compositions"].as_array().unwrap().iter();
        let mut entries = entries.filter(|entry| entry["aggregate"] == aggregate);
        entries
            .next()
            .and_then(|entry| entry.get("assemblies"))
            .cloned()
    };
    assert_eq!(
        with_state(&doc, "incomplete"),
        Some(json!([component(&doc, "openssl")["bom-ref"]]))
    );
    let with_files = ["bash", "deploy.sh", "gateway"];
    let with_files = with_files.map(|name| component(&doc, name)["bom-ref"].clone());
    assert_eq!(with_state(&doc, "complete"), Some(json!(with_files)));
    assert_eq!(with_state(&doc, "unknown"), None);

    let mut bom = gateway();
    find_package(&mut bom, "openssl").dependencies_known = false;
    doc = cyclonedx(&bom);
    let complete = with_state(&doc, "complete").unwrap();
    let openssl = &component(&doc, "openssl")["bom-ref"];
    assert!(complete.as_array().unwrap().contains(openssl));
}

#[test]
fn an_unknown_closure_makes_the_product_incomplete() {
    let doc = cyclonedx(&BillOfMaterials::default());
    let product = &doc["metadata"]["component"];
    assert_eq!(composition(&doc, product), Some("incomplete"));
}

#[test]
fn every_field_of_the_tr_is_in_the_cyclonedx_file() {
    let doc = cyclonedx(&gateway());
    let openssl = component(&doc, "openssl");
    assert_eq!(openssl["name"], "openssl");
    assert_eq!(openssl["version"], "3.5.9");
    assert_eq!(
        openssl["cpe"],
        "cpe:2.3:a:openssl:openssl:3.5.9:*:*:*:*:*:*:*"
    );
    assert_eq!(
        openssl["licenses"],
        json!([{"expression": "Apache-2.0", "acknowledgement": "concluded"}])
    );
    assert_eq!(
        openssl["manufacturer"],
        json!({"name": "openssl", "url": ["https://github.com/openssl"]})
    );
    assert_eq!(
        openssl["externalReferences"],
        json!([{
            "type": "source-distribution",
            "url": "https://github.com/openssl/openssl/releases/download/openssl-3.5.9.tar.gz",
        }])
    );
    assert_eq!(
        property(openssl, "nix:store_path"),
        store_path("openssl-3.5.9")
    );
    let file = &openssl["components"][0];
    assert_eq!(property(file, "bsi:component:filename"), "openssl");
    assert_eq!(property(file, "bsi:component:executable"), "executable");
    assert_eq!(property(file, "bsi:component:archive"), "no archive");
    assert_eq!(property(file, "bsi:component:structured"), "unstructured");
    assert_eq!(file["type"], "file");
    assert_eq!(file["name"], openssl["name"]);
    assert_eq!(file["licenses"], openssl["licenses"]);
    assert_eq!(file["manufacturer"], openssl["manufacturer"]);
    assert_eq!(file["version"], openssl["version"]);
    assert!(dependencies(&doc, file).is_some() && composition(&doc, file).is_some());
    let address = format!("nix-store:{}/bin/openssl", store_path("openssl-3.5.9"));
    assert_eq!(
        file["externalReferences"],
        json!([{
            "type": "distribution",
            "url": address,
            "hashes": [{"alg": "SHA-512", "content": "ab".repeat(64)}],
        }])
    );
}

#[test]
fn the_cyclonedx_document_names_its_creator_time_and_number() {
    let doc = cyclonedx(&gateway());
    assert_eq!(
        doc["metadata"]["manufacturer"],
        json!({"name": "Acme GmbH", "contact": [{"email": "info@acme.example"}]})
    );
    assert_eq!(doc["metadata"]["timestamp"], "2026-12-26T10:11:12Z");
    assert_eq!(
        doc["metadata"]["tools"],
        json!({"components": [{
            "type": "application",
            "name": "Gradient",
            "version": "2.3.0",
        }]})
    );
    assert_eq!(doc["metadata"]["lifecycles"], json!([{"phase": "build"}]));
    assert_eq!(
        doc["serialNumber"],
        "urn:uuid:01940c1e-5b7a-7cc2-9d5e-3f1a2b4c5d6e"
    );
    assert_eq!(doc["version"], 3);
    assert_eq!(property(&doc["metadata"], "gradient:complete"), "true");
}

#[test]
fn the_product_has_its_license_and_creator_in_the_cyclonedx_metadata_component() {
    let doc = cyclonedx(&gateway());
    let product = &doc["metadata"]["component"];
    assert_eq!(product["type"], "application");
    assert_eq!(product["name"], "Gateway");
    assert_eq!(product["version"], "2.4.0");
    assert_eq!(product["manufacturer"], doc["metadata"]["manufacturer"]);
    assert_eq!(
        product["licenses"],
        json!([{"expression": "LicenseRef-acme-eula", "acknowledgement": "concluded"}])
    );
    assert_eq!(composition(&doc, product), Some("complete"));
}

#[test]
fn a_creator_with_a_url_has_no_contact() {
    let mut bom = gateway();
    if let Some(manufacturer) = &mut bom.manufacturer {
        manufacturer.contact = "https://acme.example/contact".into();
    }
    let doc = cyclonedx(&bom);
    assert_eq!(
        doc["metadata"]["manufacturer"],
        json!({"name": "Acme GmbH", "url": ["https://acme.example/contact"]})
    );
    assert_eq!(
        component(&doc, "ring")["manufacturer"],
        json!({"name": "Ann Author", "contact": [{"email": "ann@authors.example"}]})
    );
}

fn file_named<'a>(document: &'a Value, package: &str, filename: &str) -> &'a Value {
    let files = component(document, package)["components"].as_array();
    files
        .into_iter()
        .flatten()
        .find(|file| property(file, "bsi:component:filename") == filename)
        .unwrap_or_else(|| panic!("no file {filename}"))
}

#[test]
fn an_archive_is_structured_or_unstructured() {
    let doc = cyclonedx(&gateway());
    for (filename, structured) in [
        ("plugins.tar.gz", "structured"),
        ("firmware.a", "unstructured"),
    ] {
        let file = file_named(&doc, "gateway", filename);
        assert_eq!(property(file, "bsi:component:executable"), "non-executable");
        assert_eq!(property(file, "bsi:component:archive"), "archive");
        assert_eq!(property(file, "bsi:component:structured"), structured);
        assert_eq!(dependencies(&doc, file).unwrap()["dependsOn"], json!([]));
        assert_eq!(composition(&doc, file), Some("unknown"));
    }
}

#[test]
fn a_compiled_program_depends_only_on_its_package() {
    let doc = cyclonedx(&gateway());
    let gateway = component(&doc, "gateway");
    let needed = &dependencies(&doc, gateway).unwrap()["dependsOn"];
    assert!(
        needed
            .as_array()
            .unwrap()
            .contains(&component(&doc, "openssl")["bom-ref"])
    );
    let program = file_named(&doc, "gateway", "gateway");
    assert_eq!(
        dependencies(&doc, program).unwrap()["dependsOn"],
        json!([gateway["bom-ref"]])
    );
    assert_eq!(composition(&doc, program), Some("complete"));
    assert_eq!(composition(&doc, gateway), Some("complete"));
}

#[test]
fn a_script_depends_on_its_interpreter_with_completeness_unknown() {
    let doc = cyclonedx(&gateway());
    let script = file_named(&doc, "gateway", "start");
    assert_eq!(
        dependencies(&doc, script).unwrap()["dependsOn"],
        json!([component(&doc, "bash")["bom-ref"]])
    );
    assert_eq!(composition(&doc, script), Some("unknown"));
}

#[test]
fn unknown_contents_make_the_aggregate_incomplete_and_gradient_complete_false() {
    let doc = cyclonedx(&bom_with_open_questions());
    assert_eq!(property(&doc["metadata"], "gradient:complete"), "false");
    let openssl = component(&doc, "openssl");
    assert_eq!(composition(&doc, openssl), Some("incomplete"));
    let program = file_named(&doc, "openssl", "openssl");
    assert_eq!(composition(&doc, program), Some("incomplete"));
    assert_eq!(
        composition(&doc, &doc["metadata"]["component"]),
        Some("incomplete")
    );
    assert_eq!(composition(&doc, component(&doc, "bash")), Some("complete"));

    let mut bom = gateway();
    find_package(&mut bom, "openssl").dependencies_known = false;
    let doc = cyclonedx(&bom);
    let openssl = component(&doc, "openssl");
    assert_eq!(composition(&doc, openssl), Some("unknown"));
}

#[test]
fn cyclonedx_ids_are_unique_and_every_reference_points_to_a_component() {
    let mut same_ids = gateway();
    let openssl = find_package(&mut same_ids, "openssl");
    openssl.files.push(program("bin/openssl"));
    openssl.files.push(program("bin/openssl"));
    let mut again = openssl.clone();
    again.depends_on = vec!["nix:does-not-exist".into(), again.id.clone()];
    same_ids.packages.extend([again.clone(), again]);
    for bom in [
        gateway(),
        BillOfMaterials::default(),
        bom_with_open_questions(),
        same_ids,
    ] {
        let doc = cyclonedx(&bom);
        assert_matches_cyclonedx_schema(&doc);
        let mut open = vec![&doc["metadata"]["component"]];
        open.extend(doc["components"].as_array().unwrap());
        let mut ids = HashSet::new();
        while let Some(component) = open.pop() {
            assert!(ids.insert(&component["bom-ref"]), "{component}");
            open.extend(component["components"].as_array().into_iter().flatten());
        }
        let entries = doc["dependencies"].as_array().unwrap();
        assert_eq!(entries.len(), ids.len());
        for entry in entries {
            let needed = entry["dependsOn"].as_array().unwrap();
            assert!(
                needed
                    .iter()
                    .chain([&entry["ref"]])
                    .all(|id| ids.contains(id))
            );
        }
        let compositions = doc["compositions"].as_array().unwrap();
        let listed: Vec<&Value> = compositions
            .iter()
            .filter_map(|entry| entry["dependencies"].as_array())
            .flatten()
            .collect();
        assert_eq!(listed.len(), ids.len());
        assert_eq!(listed.into_iter().collect::<HashSet<_>>(), ids);
    }
}

#[test]
fn every_package_can_be_reached_from_the_product_in_the_cyclonedx_file() {
    let mut bom = gateway();
    let ring = find_package(&mut bom, "ring").id.clone();
    let cc = find_package(&mut bom, "cc").id.clone();
    find_package(&mut bom, "cc").depends_on = vec![ring];
    find_package(&mut bom, "gateway")
        .depends_on
        .retain(|id| !id.starts_with("cargo:"));
    let doc = cyclonedx(&bom);
    let of_product = &dependencies(&doc, &doc["metadata"]["component"]).unwrap()["dependsOn"];
    let of_product = of_product.as_array().unwrap();
    assert!(
        of_product
            .iter()
            .any(|id| { id.as_str().unwrap() == cc || *id == component(&doc, "ring")["bom-ref"] })
    );
    assert_eq!(of_product.len(), 4, "{of_product:?}");
}
