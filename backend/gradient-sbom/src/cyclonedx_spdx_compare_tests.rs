/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashSet};

use percent_encoding::percent_decode_str;
use serde_json::{Value, json};

use crate::cyclonedx::tests::{cyclonedx, dependencies, property};
use crate::example_bom_tests::*;
use crate::merge::tests::*;
use crate::spdx::tests::{
    element, find_elements_with_type, relationships_of_kind_from, source_package, spdx,
};
use crate::*;

#[derive(Debug, Default, PartialEq)]
struct SbomEntryFacts {
    name: Value,
    version: Value,
    creator: Value,
    concluded_license: Value,
    declared_license: Value,
    purl: Value,
    cpe: Value,
    source: Value,
    delivery: &'static str,
    depends_on: BTreeSet<String>,
    build_only_packages: BTreeSet<String>,
    dependencies_completeness: String,
    files: BTreeSet<String>,
    files_completeness: String,
    filename: Value,
    file_kind: [bool; 3],
    sha512: Value,
    address: Value,
}

type EntryFactsById = BTreeMap<String, SbomEntryFacts>;

fn list<'a>(element: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    element[key].as_array().into_iter().flatten()
}

fn property_or_null(component: &Value, name: &str) -> Value {
    let mut properties = list(component, "properties");
    let found = properties.find(|property| property["name"] == name);
    found.map_or(Value::Null, |property| property["value"].clone())
}

fn aggregate_of(document: &Value, key: &str, id: &Value) -> String {
    let with_id: Vec<&Value> = list(document, "compositions")
        .filter(|entry| list(entry, key).any(|listed| listed == id))
        .collect();
    assert!(with_id.len() < 2, "{id} has two states");
    let state = with_id.first().map(|entry| &entry["aggregate"]);
    state.and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn id_text(id: &Value) -> String {
    id.as_str().expect("an id is text").to_owned()
}

fn read_package_and_file_statements(document: &Value) -> EntryFactsById {
    let main = &document["metadata"]["component"];
    let build_only: BTreeSet<String> = list(document, "components")
        .filter(|component| component["scope"] == "excluded")
        .map(|component| id_text(&component["bom-ref"]))
        .collect();
    let mut open = vec![main];
    open.extend(list(document, "components"));
    let mut facts = EntryFactsById::new();
    while let Some(component) = open.pop() {
        let id = &component["bom-ref"];
        let manufacturer = &component["manufacturer"];
        let license = &component["licenses"][0];
        let declared_license = property_or_null(component, "gradient:declaredLicense");
        let is_concluded = license["acknowledgement"] == "concluded";
        if !is_concluded {
            assert_eq!(license["expression"], declared_license);
        }
        let reference = |kind| {
            let mut references = list(component, "externalReferences");
            let found = references.find(|reference| reference["type"] == kind);
            found.unwrap_or(&Value::Null)
        };
        let (needed_to_build, depends_on): (BTreeSet<String>, BTreeSet<String>) =
            list(dependencies(document, component).unwrap(), "dependsOn")
                .map(id_text)
                .partition(|id| build_only.contains(id));
        let distribution = reference("distribution");
        let is_file = component["type"] == "file";
        let state = |name, expected| is_file && property(component, name) == expected;
        let entry = SbomEntryFacts {
            name: component["name"].clone(),
            version: component["version"].clone(),
            creator: match manufacturer {
                Value::Null => Value::Null,
                _ => json!({
                    "name": manufacturer["name"],
                    "contact": match &manufacturer["url"] {
                        Value::Null => &manufacturer["contact"][0]["email"],
                        url => &url[0],
                    },
                }),
            },
            concluded_license: match is_concluded {
                true => license["expression"].clone(),
                false => Value::Null,
            },
            declared_license,
            purl: component["purl"].clone(),
            cpe: component["cpe"].clone(),
            source: reference("source-distribution")["url"].clone(),
            delivery: match (
                component["scope"].as_str(),
                property_or_null(component, "gradient:delivered") == "false",
            ) {
                (None, false) => "delivered",
                (Some("required"), true) => "needed, not delivered",
                (Some("excluded"), true) => "build only",
                other => panic!("{other:?}"),
            },
            depends_on,
            build_only_packages: match *id == main["bom-ref"] {
                true => build_only.clone(),
                false => needed_to_build,
            },
            dependencies_completeness: aggregate_of(document, "dependencies", id),
            files: list(component, "components")
                .map(|file| id_text(&file["bom-ref"]))
                .collect(),
            files_completeness: aggregate_of(document, "assemblies", id),
            filename: property_or_null(component, "bsi:component:filename"),
            file_kind: [
                state("bsi:component:executable", "executable"),
                state("bsi:component:archive", "archive"),
                state("bsi:component:structured", "structured"),
            ],
            sha512: match distribution {
                Value::Null => component["hashes"][0]["content"].clone(),
                _ => {
                    assert_eq!(component.get("hashes"), None, "{id}");
                    distribution["hashes"][0]["content"].clone()
                }
            },
            address: distribution["url"].clone(),
        };
        facts.insert(id_text(id), entry);
        open.extend(list(component, "components"));
    }
    facts
}

fn read_spdx_statements(document: &Value) -> EntryFactsById {
    let plain_id = |id: &Value| {
        let mut parts = id.as_str().unwrap().rsplit('/');
        let name = percent_decode_str(parts.next().unwrap());
        name.decode_utf8().unwrap().into_owned()
    };
    let state = |relationship: &Value| match relationship["completeness"].as_str() {
        Some("noAssertion") => "unknown".to_owned(),
        other => other.unwrap_or_default().to_owned(),
    };
    let for_build: Vec<&Value> = find_elements_with_type(document, "LifecycleScopedRelationship")
        .into_iter()
        .flat_map(|relationship| list(relationship, "to"))
        .collect();
    let read = |written: &Value, package: &Value| {
        let targets = |kind| {
            let found = relationships_of_kind_from(document, kind, written);
            assert!(found.len() < 2, "{kind} is written twice");
            let state = found.first().map(|found| state(found)).unwrap_or_default();
            let targets: Vec<&Value> = found.iter().flat_map(|found| list(found, "to")).collect();
            (targets, state)
        };
        let license = |kind| match targets(kind).0.as_slice() {
            [] => Value::Null,
            ids => element(document, ids[0])["simplelicensing_licenseExpression"].clone(),
        };
        let identifier = |kinds: &[&str]| {
            let mut identifiers = list(written, "externalIdentifier");
            let found = identifiers.find(|identifier| {
                kinds.contains(&identifier["externalIdentifierType"].as_str().unwrap())
            });
            found.map_or(Value::Null, |found| found["identifier"].clone())
        };
        let purposes: Vec<&Value> = list(written, "software_additionalPurpose").collect();
        let has_source = find_elements_with_type(document, "Relationship")
            .into_iter()
            .any(|link| {
                link["relationshipType"] == "generates" && link["to"][0] == written["spdxId"]
            });
        let (needed, dependencies_completeness) = targets("dependsOn");
        let (files, files_completeness) = targets("hasDistributionArtifact");
        let is_file = written["type"] == "software_File";
        let is_for_build = for_build.contains(&&written["spdxId"]);
        SbomEntryFacts {
            name: package["name"].clone(),
            version: package["software_packageVersion"].clone(),
            creator: match &written["originatedBy"][0] {
                Value::Null => Value::Null,
                id => {
                    let creator = element(document, id);
                    json!({
                        "name": creator["name"],
                        "contact": creator["externalIdentifier"][0]["identifier"],
                    })
                }
            },
            concluded_license: license("hasConcludedLicense"),
            declared_license: license("hasDeclaredLicense"),
            purl: identifier(&["packageUrl"]),
            cpe: identifier(&["cpe22", "cpe23"]),
            source: match has_source {
                true => source_package(document, written)["externalRef"][0]["locator"][0].clone(),
                false => Value::Null,
            },
            delivery: match (written["comment"].as_str(), is_for_build) {
                (Some(text), true) if text.starts_with("Used only to build") => "build only",
                (Some(text), false) if text.starts_with("Needed") => "needed, not delivered",
                (None, false) => "delivered",
                (Some(_), false) if is_file => "delivered",
                other => panic!("{other:?}"),
            },
            depends_on: needed
                .into_iter()
                .filter(|id| !id.as_str().unwrap().starts_with("https://spdx.org/"))
                .map(plain_id)
                .collect(),
            build_only_packages: find_elements_with_type(document, "LifecycleScopedRelationship")
                .into_iter()
                .filter(|relationship| relationship["from"] == written["spdxId"])
                .flat_map(|relationship| list(relationship, "to"))
                .map(plain_id)
                .collect(),
            dependencies_completeness,
            files: files.into_iter().map(plain_id).collect(),
            files_completeness,
            filename: match is_file {
                true => written["name"].clone(),
                false => Value::Null,
            },
            file_kind: ["executable", "archive", "container"]
                .map(|purpose| purposes.contains(&&json!(purpose))),
            sha512: written["verifiedUsing"][0]["hashValue"].clone(),
            address: match is_file {
                true => written["externalRef"][0]["locator"][0].clone(),
                false => Value::Null,
            },
        }
    };

    let mut facts = EntryFactsById::new();
    for package in find_elements_with_type(document, "software_Package") {
        if package["software_primaryPurpose"] == "source" {
            continue;
        }
        facts.insert(plain_id(&package["spdxId"]), read(package, package));
        for files in relationships_of_kind_from(document, "hasDistributionArtifact", package) {
            for id in list(files, "to") {
                facts.insert(plain_id(id), read(element(document, id), package));
            }
        }
    }
    let written_files = find_elements_with_type(document, "software_File").len();
    let read_files = facts.values().filter(|entry| !entry.filename.is_null());
    assert_eq!(read_files.count(), written_files);
    facts
}

fn assert_both_formats_say_the_same(bom: &BillOfMaterials) -> EntryFactsById {
    let [cyclonedx, spdx] = [cyclonedx(bom), spdx(bom)];
    assert_matches_cyclonedx_schema(&cyclonedx);
    validate_spdx3_document(&spdx);
    let main = &cyclonedx["metadata"]["component"];
    let sbom = &spdx["@graph"][2];
    assert_eq!(
        element(&spdx, &sbom["rootElement"][0])["name"],
        main["name"]
    );
    assert_eq!(
        property(&cyclonedx["metadata"], "gradient:complete") == "true",
        sbom.get("comment").is_none()
    );

    let facts = read_package_and_file_statements(&cyclonedx);
    let in_spdx = read_spdx_statements(&spdx);
    assert_eq!(
        facts.keys().collect::<Vec<_>>(),
        in_spdx.keys().collect::<Vec<_>>()
    );
    for (id, entry) in &facts {
        assert_eq!(*entry, in_spdx[id], "{id}");
        let is_delivered = entry.delivery == "delivered";
        assert!(is_delivered || entry.files.is_empty(), "{id}");
        assert_eq!(entry.files.is_empty(), entry.files_completeness.is_empty());
        assert!(!entry.dependencies_completeness.is_empty(), "{id}");
    }
    facts
}

#[test]
fn both_formats_say_the_same_about_every_package() {
    let without_product = |bom: BillOfMaterials| BillOfMaterials {
        product: None,
        release: None,
        ..bom
    };
    let build_tools_of_product = BillOfMaterials {
        product: gateway().product,
        release: gateway().release,
        ..bom_for_jq_with_build_only_gcc()
    };
    for (bom, entries) in [
        (gateway(), 16),
        (without_product(gateway()), 16),
        (bom_for_jq_with_build_only_gcc(), 6),
        (build_tools_of_product, 7),
        (bom_for_glibc_built_with_gcc(), 5),
        (bom_with_open_questions(), 16),
        (bom_with_unreadable_output(), 2),
        (bom_from_supplier_sbom(), 8),
        (without_product(bom_from_supplier_sbom()), 7),
        (BillOfMaterials::default(), 1),
    ] {
        let facts = assert_both_formats_say_the_same(&bom);
        assert_eq!(facts.len(), entries, "{:?}", facts.keys());
    }
}

#[test]
fn compiler_is_only_build_dependency_in_both_formats() {
    let facts = assert_both_formats_say_the_same(&bom_for_glibc_built_with_gcc());
    let glibc = &facts["nix:glibc@2.44"];
    let gcc: BTreeSet<String> = ["nix:gcc@15.2".to_owned()].into();
    assert_eq!(glibc.depends_on, BTreeSet::new());
    assert_eq!(glibc.build_only_packages, gcc);
    for file in &glibc.files {
        let package: BTreeSet<String> = ["nix:glibc@2.44".to_owned()].into();
        assert_eq!(facts[file].depends_on, package);
        assert_eq!(facts[file].build_only_packages, BTreeSet::new());
    }
    assert_eq!(facts["nix:jq@1.8"].build_only_packages, gcc);
}

#[test]
fn the_download_addresses_of_a_supplier_are_in_both_formats() {
    let facts = assert_both_formats_say_the_same(&bom_from_supplier_sbom());
    let files = facts.values().filter(|entry| !entry.filename.is_null());
    let addresses: BTreeMap<&str, &Value> = files
        .map(|entry| (entry.filename.as_str().unwrap(), &entry.address))
        .collect();
    for name in ["busybox", "firmware.bin", "libc.so"] {
        let expected = format!("https://networks.example/downloads/4.2.0/{name}");
        assert_eq!(*addresses[name], json!(expected));
    }
    assert_eq!(addresses.len(), 3);
}

#[test]
fn every_open_question_about_contents_makes_the_files_incomplete_in_both_formats() {
    let bom = bom_with_open_questions();
    let openssl = &bom.questions[0].package;
    for question in &bom.questions {
        let bom = BillOfMaterials {
            questions: vec![question.clone()],
            ..gateway()
        };
        let facts = assert_both_formats_say_the_same(&bom);
        assert_eq!(facts[openssl].files_completeness, "incomplete");
        assert_eq!(facts[openssl].dependencies_completeness, "incomplete");
        for (id, entry) in &facts {
            let is_affected = id.starts_with(openssl) || entry.files.is_empty();
            assert!(
                is_affected || entry.files_completeness == "complete",
                "{id}"
            );
        }
    }
}

#[test]
fn a_shared_question_makes_the_files_of_each_package_incomplete_in_both_formats() {
    let bom = bom_with_shared_open_question();
    assert_eq!(bom.questions.len(), 1);
    let facts = assert_both_formats_say_the_same(&bom);
    for (name, state) in [
        ("gateway", "incomplete"),
        ("worker", "incomplete"),
        ("api", "complete"),
    ] {
        let entry = &facts[&format!("nix:{name}@2.4.0")];
        assert_eq!(entry.files_completeness, state, "{name}");
        assert_eq!(entry.dependencies_completeness, state, "{name}");
    }
}

#[test]
fn an_unreadable_output_makes_the_files_incomplete_in_both_formats() {
    let bom = bom_with_unreadable_output();
    let asked: Vec<_> = bom.questions.iter().map(|open| &open.kind).collect();
    assert_eq!(asked, [&OpenQuestionKind::ChecksumUnavailable]);
    let facts = assert_both_formats_say_the_same(&bom);
    assert_eq!(facts["nix:jq@1.8"].files_completeness, "incomplete");
}

#[test]
fn counted_packages_are_the_ones_with_unknown_dependencies_in_both_formats() {
    let mut incomplete = bom_with_open_questions();
    let mut without_product = gateway();
    without_product.product = None;
    without_product.roots.truncate(1);
    without_product.closure_known = false;
    for bom in [&mut incomplete, &mut without_product] {
        for package in &mut bom.packages {
            package.dependencies_known = false;
        }
        let facts = assert_both_formats_say_the_same(bom);
        let packages = facts.iter().filter(|(_, entry)| entry.filename.is_null());
        let unknown: HashSet<&str> = packages
            .filter(|(_, entry)| entry.dependencies_completeness == "unknown")
            .map(|(id, _)| id.as_str())
            .collect();
        assert_eq!(bom.unknown_dependency_package_ids(), unknown);
        assert!(!unknown.is_empty() && unknown.len() < bom.packages.len());
    }
}

#[test]
fn every_cpe_is_escaped_once_and_an_incomplete_one_is_in_neither_format() {
    let cpe_of = |version: &str| format!("cpe:2.3:a:oracle:openjdk:{version}:*:*:*:*:*:*:*");
    let escaped = Some(cpe_of("21.0.13.1\\+2"));
    let incomplete = Some("cpe:hello".to_owned());
    let set = |cpe: &Option<String>| {
        let version = "21.0.13.1+2";
        cpe.as_ref().map(|cpe| {
            let expected_text = cpe.contains(version).then_some(version);
            answer(
                "nix:openjdk",
                AnswerField::Cpe,
                None,
                expected_text,
                json!(cpe),
            )
        })
    };
    for (found, typed, kept) in [
        (Some(cpe_of("21.0.13.1+2")), None, &escaped),
        (escaped.clone(), None, &escaped),
        (None, Some(cpe_of("21.0.13.1+2")), &escaped),
        (Some(cpe_of("21.0.13.1+2")), incomplete.clone(), &escaped),
        (incomplete.clone(), None, &None),
        (None, incomplete.clone(), &None),
    ] {
        let listed_package = LockFilePackage {
            cpe: found.clone(),
            ..entry("listed", "1.0")
        };
        let openjdk = complete("openjdk", "21.0.13.1+2")
            .change(|facts| {
                facts.cpe = found.clone();
                facts.purls = vec!["pkg:nix/openjdk@21".into()];
            })
            .lock("src/Cargo.lock", "a", Ok(listed([listed_package])));
        let answers: Vec<_> = set(&typed).into_iter().collect();
        let bom = merge_with(&input_with(openjdk), &answers);
        let openjdk = bom
            .packages
            .iter()
            .find(|package| package.name.value == "openjdk")
            .unwrap();
        assert_eq!(&openjdk.cpe, kept, "{found:?} {typed:?}");
        assert_eq!(openjdk.has_cpe_or_registry_or_github_purl(), kept.is_some());
        let facts = assert_both_formats_say_the_same(&bom);
        assert_eq!(facts[&openjdk.id].cpe, json!(kept));
        if typed.is_none() {
            assert_eq!(facts["cargo:listed@1.0"].cpe, json!(kept));
        }
    }
}
