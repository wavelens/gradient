/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::{Duration, Instant};

use proptest::prelude::*;

use super::*;

const MAX_UPLOAD_BYTES: usize = 7 * 1024 * 1024;

fn xml(content: &str) -> String {
    format!(r#"<bom xmlns="http://cyclonedx.org/schema/bom/1.6">{content}</bom>"#)
}

#[test]
fn an_xml_entity_bomb_is_refused() {
    let bomb = r#"<?xml version="1.0"?>
<!DOCTYPE bom [<!ENTITY a "aaaaaaaaaa"><!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;">]>
<bom xmlns="http://cyclonedx.org/schema/bom/1.6"><components><component><name>&b;</name></component></components></bom>"#;
    let error = try_read(bomb).unwrap_err();
    assert!(
        error.starts_with("line 2: DOCTYPE and custom entities are not allowed. "),
        "{error}"
    );
    let own_entity = xml("\n<components><component><name>&b;</name></component></components>");
    let error = try_read(&own_entity).unwrap_err();
    assert!(
        error.starts_with("line 2: DOCTYPE and custom entities are not allowed. "),
        "{error}"
    );
    assert!(try_read(&xml("<serialNumber a=\"&b;\"/>")).is_err());
}

#[test]
fn a_deeply_nested_file_is_refused() {
    let depth = 200_000;
    let deep_json = format!(
        r#"{{"bomFormat":"CycloneDX","specVersion":"1.6","components":{}{}}}"#,
        r#"[{"name":"a","components":"#.repeat(depth),
        "}]".repeat(depth)
    );
    assert!(try_read(&deep_json).is_err());
    let element = "<components><component><name>a</name>";
    let deep_xml = xml(&element.repeat(depth));
    let error = try_read(&deep_xml).unwrap_err();
    assert!(
        error.starts_with("line 1: the file has too many elements inside each other. "),
        "{error}"
    );
    assert!(try_read(&xml(&"<x:a>".repeat(depth))).is_err());
}

#[test]
fn a_broken_xml_file_is_refused() {
    let component = "<components><component><name>a</name></component></components>";
    assert_eq!(names(&read(&xml(component))), ["a"]);
    let whole = xml(component);
    for length in 1..whole.len() {
        assert!(try_read(&whole[..length]).is_err(), "{}", &whole[..length]);
    }
    assert!(try_read(&format!("{whole}{whole}")).is_err());
    assert!(try_read(&whole.replace("</name>", "</nome>")).is_err());
}

#[test]
fn circular_dependencies_end() {
    let packages = json!([
        { "SPDXID": "a", "name": "a" }, { "SPDXID": "b", "name": "b" },
        { "SPDXID": "f", "name": "f", "primaryPackagePurpose": "FILE" },
        { "SPDXID": "g", "name": "g", "primaryPackagePurpose": "FILE" },
    ]);
    let relationships = [
        ("a", "DEPENDS_ON", "a"),
        ("a", "DEPENDS_ON", "b"),
        ("b", "DEPENDS_ON", "a"),
        ("a", "CONTAINS", "f"),
        ("f", "CONTAINS", "g"),
        ("g", "CONTAINS", "f"),
        ("g", "DEPENDS_ON", "a"),
    ];
    let read = read(&spdx2(&packages, &json!([]), &relationships).to_string());
    assert_eq!(names(&read), ["a", "b"]);
    assert_eq!(package(&read, "a").dependencies, ["b"]);
    assert_eq!(package(&read, "b").dependencies, ["a"]);
}

#[test]
fn a_long_file_address_in_many_packages_is_refused() {
    let read_with_address = |address: &str| {
        let ids: Vec<String> = (0..5_000).map(|index| format!("p{index}")).collect();
        let mut elements: Vec<Value> = ids.iter().map(|id| spdx3_package(id)).collect();
        elements.push(json!({
            "type": "software_File", "spdxId": "f", "name": "f",
            "externalRef": [{ "externalRefType": "binaryArtifact", "locator": [address] }],
        }));
        elements.extend(ids.iter().map(|id| {
            json!({ "type": "Relationship", "from": id, "relationshipType": "contains", "to": ["f"] })
        }));
        try_read(&spdx3(&elements))
    };
    assert!(read_with_address("https://a.example/f").is_ok());
    let long = format!("https://a.example/{}", "f".repeat(16_000));
    let error = read_with_address(&long).unwrap_err();
    assert!(error.contains("too long texts"), "{error}");
}

fn repeated_to_size(mut write: impl FnMut(usize) -> String) -> String {
    let mut text = String::with_capacity(MAX_UPLOAD_BYTES);
    let mut count = 0;
    while text.len() < MAX_UPLOAD_BYTES - 4096 {
        if count > 0 {
            text.push(',');
        }
        text.push_str(&write(count));
        count += 1;
    }
    text
}

fn large_files() -> Vec<(&'static str, String)> {
    let bom = |components: &str, dependencies: &str| {
        format!(
            r#"{{"bomFormat":"CycloneDX","specVersion":"1.6","components":[{components}],"dependencies":[{dependencies}]}}"#
        )
    };
    let spdx2 = |packages: &str, files: &str, relationships: &str| {
        format!(
            r#"{{"spdxVersion":"SPDX-2.3","packages":[{packages}],"files":[{files}],"relationships":[{relationships}]}}"#
        )
    };
    let relationship = |from: &str, kind: &str, to: &str| {
        format!(
            r#"{{"spdxElementId":"{from}","relationshipType":"{kind}","relatedSpdxElement":"{to}"}}"#
        )
    };
    let long_name = "n".repeat(MAX_UPLOAD_BYTES / 2);
    let long_id = "i".repeat(MAX_UPLOAD_BYTES / 4);
    let many_times = |item: &str| vec![item; 400_000].join(",");
    let half = |text: String| {
        let end = text[..MAX_UPLOAD_BYTES / 2].rfind("},{").unwrap() + 1;
        text[..end].to_owned()
    };
    let packages_with_file = |index: usize| format!(r#"{{"SPDXID":"p{index}","name":"p{index}"}}"#);
    vec![
        (
            "many packages",
            bom(&repeated_to_size(|_| r#"{"name":"a"}"#.to_owned()), ""),
        ),
        (
            "equal ids",
            bom(
                &repeated_to_size(|n| format!(r#"{{"bom-ref":"a","name":"a{n}"}}"#)),
                "",
            ),
        ),
        (
            "equal packages with own dependencies",
            bom(
                &half(repeated_to_size(|n| format!(r#"{{"bom-ref":"{n}","name":"a"}}"#))),
                &half(repeated_to_size(|n| {
                    format!(r#"{{"ref":"{}","dependsOn":["x{n}"]}}"#, n % 50_000)
                })),
            ),
        ),
        (
            "missing references",
            bom(
                r#"{"bom-ref":"a","name":"a"}"#,
                &repeated_to_size(|n| format!(r#"{{"ref":"a","dependsOn":["{n}"]}}"#)),
            ),
        ),
        (
            "long name that many packages need",
            bom(
                &format!(r#"{{"bom-ref":"a","name":"{long_name}"}},{{"bom-ref":"b","name":"b"}}"#),
                &half(repeated_to_size(|_| {
                    r#"{"ref":"b","dependsOn":["a"]}"#.to_owned()
                })),
            ),
        ),
        (
            "chain of files below many packages",
            spdx2(
                &(0..20_000).map(packages_with_file).collect::<Vec<_>>().join(","),
                &(0..20_000)
                    .map(|n| format!(r#"{{"SPDXID":"f{n}","fileName":"f{n}"}}"#))
                    .collect::<Vec<_>>()
                    .join(","),
                &(0..20_000)
                    .map(|n| {
                        let contains = relationship(&format!("p{n}"), "CONTAINS", "f0");
                        let next = format!("f{}", n + 1);
                        let depends = relationship(&format!("f{n}"), "CONTAINS", &next);
                        format!("{contains},{depends}")
                    })
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        ),
        (
            "circle of all packages",
            bom(
                &half(repeated_to_size(|n| {
                    format!(r#"{{"bom-ref":"{n}","name":"p{n}"}}"#)
                })),
                &half(repeated_to_size(|n| {
                    format!(r#"{{"ref":"{n}","dependsOn":["{}"]}}"#, n + 1)
                })),
            ),
        ),
        (
            "long creator of many packages",
            spdx3(
                &std::iter::once(json!({
                    "type": "Organization", "spdxId": "o", "name": long_name,
                }))
                .chain((0..20_000).map(|n| {
                    json!({ "type": "software_Package", "spdxId": format!("{n}"), "name": "a", "originatedBy": ["o"] })
                }))
                .collect::<Vec<_>>(),
            ),
        ),
        (
            "xml elements",
            xml(&format!(
                "<components>{}</components>",
                "<component><name>a</name></component>".repeat(MAX_UPLOAD_BYTES / 40)
            )),
        ),
        ("xml text", xml(&"<a/>&amp;x".repeat(MAX_UPLOAD_BYTES / 10))),
        (
            "xml attributes",
            xml(&format!("<a {}/>", "b='' ".repeat(MAX_UPLOAD_BYTES / 5))),
        ),
        (
            "long known id that needs many packages",
            bom(
                &format!(r#"{{"bom-ref":"{long_id}","name":"b"}},{{"bom-ref":"a","name":"a"}}"#),
                &format!(r#"{{"ref":"{long_id}","dependsOn":[{}]}}"#, many_times(r#""a""#)),
            ),
        ),
        (
            "long id of the main component that needs many packages",
            format!(
                r#"{{"bomFormat":"CycloneDX","specVersion":"1.6","metadata":{{"component":{{"bom-ref":"{long_id}","name":"b"}}}},"dependencies":[{{"ref":"{long_id}","dependsOn":[{}]}}]}}"#,
                many_times(r#""a""#)
            ),
        ),
        (
            "long license that one package has many times",
            spdx3(&[
                spdx3_package("a"),
                json!({
                    "type": "simplelicensing_LicenseExpression", "spdxId": "l",
                    "simplelicensing_licenseExpression": long_id,
                }),
                json!({
                    "type": "Relationship", "spdxId": "r", "from": "a",
                    "relationshipType": "hasDeclaredLicense", "to": vec!["l"; 400_000],
                }),
            ]),
        ),
        (
            "long unknown id that needs many packages",
            bom(
                r#"{"bom-ref":"a","name":"a"}"#,
                &format!(r#"{{"ref":"{long_id}","dependsOn":[{}]}}"#, many_times(r#""a""#)),
            ),
        ),
        (
            "long source address of many packages",
            spdx3(
                &std::iter::once(json!({
                    "type": "software_Package", "spdxId": "s", "name": "s",
                    "software_primaryPurpose": "source", "software_downloadLocation": long_id,
                }))
                .chain((0..8_000).map(|n| spdx3_package(&n.to_string())))
                .chain(std::iter::once(json!({
                    "type": "Relationship", "spdxId": "r", "from": "s", "relationshipType": "generates",
                    "to": (0..8_000).map(|n| n.to_string()).collect::<Vec<_>>(),
                })))
                .collect::<Vec<_>>(),
            ),
        ),
    ]
}

fn spdx3_files_with_long_license_lists() -> Vec<(&'static str, String)> {
    let expression = |id: usize, text: &str, references: &[String]| {
        let references = references.iter().map(|reference| {
            let target = reference.replace("LicenseRef-", "t");
            json!({ "key": reference, "value": target })
        });
        json!({
            "type": "simplelicensing_LicenseExpression", "spdxId": format!("l{id}"),
            "simplelicensing_licenseExpression": text,
            "simplelicensing_customIdToUri": references.collect::<Vec<_>>(),
        })
    };
    let references = |start: usize, count: usize| -> Vec<String> {
        let numbers = start..start + count;
        numbers.map(|n| format!("LicenseRef-{n}")).collect()
    };
    let equal_expressions = (0..200).map(|id| {
        expression(
            id,
            &format!("{}{}", "l".repeat(16_000), " ".repeat(id)),
            &[],
        )
    });
    let equal_names = (0..200).map(|id| {
        json!({
            "type": "simplelicensing_SimpleLicensingText", "spdxId": format!("l{id}"),
            "name": "n".repeat(16_000),
        })
    });
    let unknown_references = (0..100).map(|id| {
        let references = references(0, 300);
        expression(id, &references.join(" "), &references)
    });
    let known_references = (0..100).map(|id| {
        let references = references(0, 180);
        expression(id, &references.join(" "), &references)
    });
    let license_texts = (0..180).map(|n| {
        json!({
            "type": "expandedlicensing_CustomLicense", "spdxId": format!("t{n}"),
            "simplelicensing_licenseText": "t",
        })
    });
    let cases: [(&str, usize, Vec<Value>); 4] = [
        ("equal expressions", 200, equal_expressions.collect()),
        ("equal license names", 200, equal_names.collect()),
        ("unknown references", 100, unknown_references.collect()),
        (
            "known references",
            100,
            known_references.chain(license_texts).collect(),
        ),
    ];
    let files = cases.map(|(name, licenses, elements)| {
        let elements: Vec<String> = elements.iter().map(Value::to_string).collect();
        let elements = elements.join(",");
        let packages = items_in_rest_of_upload(elements.len(), 190_000, |index| {
            let id = format!("p{}", index / 2);
            if index % 2 == 0 {
                return json!({ "type": "software_Package", "spdxId": id, "name": id });
            }
            let left_out = index / 2 / licenses;
            let used = (0..licenses).filter(|position| *position != left_out);
            let used = used.map(|position| format!("l{}", (index / 2 + position) % licenses));
            json!({
                "type": "Relationship", "from": id, "relationshipType": "hasConcludedLicense",
                "to": used.collect::<Vec<_>>(),
            })
        });
        let graph = format!(
            r#"{{"@context":"https://spdx.org/rdf/3.0.1/x","@graph":[{elements},{packages}]}}"#
        );
        (name, graph)
    });
    files.into()
}

#[test]
#[ignore = "measures time, only useful in a release build"]
fn large_uploads_are_read_or_refused_quickly() {
    let mut slow = Vec::new();
    let files = large_files().into_iter();
    for (name, text) in files.chain(spdx3_files_with_long_license_lists()) {
        let start = Instant::now();
        let result = try_read(&text);
        let elapsed = start.elapsed();
        let outcome = result.map(|read| read.packages.len());
        println!("{name}: {} bytes, {elapsed:?}, {outcome:?}", text.len());
        if elapsed > Duration::from_secs(2) {
            slow.push((name, elapsed));
        }
    }
    assert_eq!(slow, []);
}

fn items_in_rest_of_upload(
    used_bytes: usize,
    max_items: usize,
    write: impl Fn(usize) -> Value,
) -> String {
    let mut text = String::new();
    for index in 0..max_items {
        let item = write(index).to_string();
        if used_bytes + text.len() + item.len() > MAX_UPLOAD_BYTES - 4096 {
            break;
        }
        if index > 0 {
            text.push(',');
        }
        text.push_str(&item);
    }
    text
}

fn cyclonedx_files_with_shared_text(shared_bytes: usize) -> Vec<(String, String)> {
    let long = |character: &str| character.repeat(shared_bytes);
    let address = format!("https://{}", long("u"));
    let fields = [
        ("name", json!(long("n"))),
        ("group", json!(long("g"))),
        ("version", json!(long("1"))),
        ("purl", json!(format!("pkg:npm/{}", long("p")))),
        ("cpe", json!(long("c"))),
        ("publisher", json!(long("<"))),
        ("licenses", json!([{ "license": { "name": long("l") } }])),
        (
            "externalReferences",
            json!([{ "type": "vcs", "url": address }]),
        ),
    ];
    let files = fields.into_iter().map(|(field, value)| {
        let mut container =
            json!({ "bom-ref": "c", "name": "c", "version": "1", "purl": "pkg:npm/c" });
        container[field] = value;
        let container = container.to_string();
        let parts = items_in_rest_of_upload(container.len(), 95_000, |index| {
            json!({ "name": format!("p{index}") })
        });
        let container = container.trim_end_matches('}');
        let text = format!(
            r#"{{"bomFormat":"CycloneDX","specVersion":"1.6","components":[{container},"components":[{parts}]}}]}}"#
        );
        (format!("CycloneDX {field} of a container"), text)
    });
    files.collect()
}

fn spdx2_files_with_shared_text(shared_bytes: usize) -> Vec<(String, String)> {
    let long = |character: &str| character.repeat(shared_bytes);
    let document = |licenses: &str, files: &str, packages: &str, relationships: &str| {
        format!(
            r#"{{"spdxVersion":"SPDX-2.3","hasExtractedLicensingInfos":[{licenses}],"files":[{files}],"packages":[{packages}],"relationships":[{relationships}]}}"#
        )
    };
    let short = "a".to_owned();
    let licenses = [
        ("name", long("n"), short.clone()),
        ("text", short, long("t")),
    ];
    let licenses = licenses.into_iter().map(|(field, name, text)| {
        let license =
            json!({ "licenseId": "LicenseRef-a", "name": name, "extractedText": text }).to_string();
        let packages = items_in_rest_of_upload(license.len(), 95_000, |index| {
            json!({ "SPDXID": index.to_string(), "name": "a", "licenseConcluded": "LicenseRef-a" })
        });
        let text = document(&license, "", &packages, "");
        (format!("SPDX 2.3 {field} of a license"), text)
    });

    let packages = items_in_rest_of_upload(
        0,
        1000,
        |index| json!({ "SPDXID": format!("p{index}"), "name": format!("p{index}") }),
    );
    let relationships = |shared: &str, write: &dyn Fn(usize) -> [String; 3]| {
        items_in_rest_of_upload(shared.len() + packages.len(), 95_000, |index| {
            let [from, kind, to] = write(index);
            json!({ "spdxElementId": from, "relationshipType": kind, "relatedSpdxElement": to })
        })
    };
    let source = json!({
        "SPDXID": "s", "name": "s", "primaryPackagePurpose": "SOURCE",
        "downloadLocation": format!("https://{}", long("u")),
    })
    .to_string();
    let addresses = [("known", "p"), ("unknown", "x")].map(|(field, target)| {
        let relationships = relationships(&source, &|index| {
            let target = format!("{target}{}", index % 1000);
            ["s".to_owned(), "GENERATES".to_owned(), target]
        });
        let packages = format!("{source},{packages}");
        let text = document("", "", &packages, &relationships);
        (format!("SPDX 2.3 source address of {field} packages"), text)
    });
    let file = json!({ "SPDXID": "f", "fileName": long("f") }).to_string();
    let contains = relationships(&file, &|index| {
        let package = format!("p{}", index % 1000);
        [package, "CONTAINS".to_owned(), "f".to_owned()]
    });
    let path = (
        "SPDX 2.3 path of a file".to_owned(),
        document("", &file, &packages, &contains),
    );
    licenses.chain(addresses).chain([path]).collect()
}

fn spdx3_files_with_shared_text(shared_bytes: usize) -> Vec<(String, String)> {
    let long = |text: &str| text.repeat(shared_bytes / text.len());
    let graph = |elements: &[Value], write: &dyn Fn(usize) -> Value| {
        let elements: Vec<String> = elements.iter().map(Value::to_string).collect();
        let elements = elements.join(",");
        let packages = items_in_rest_of_upload(elements.len(), 190_000, write);
        format!(r#"{{"@context":"https://spdx.org/rdf/3.0.1/x","@graph":[{elements},{packages}]}}"#)
    };
    let short = "a".to_owned();
    let address = format!("https://{}", long("u"));
    let creators = [
        ("name", long("n"), short.clone()),
        ("name with brackets", long("<"), short.clone()),
        ("contact", short.clone(), address),
    ];
    let creators = creators.into_iter().map(|(field, name, contact)| {
        let contact = json!({ "externalIdentifierType": "urlScheme", "identifier": contact });
        let creator = json!({
            "type": "Organization", "spdxId": "o", "name": name, "externalIdentifier": [contact],
        });
        let text = graph(&[creator], &|index| {
            json!({ "type": "software_Package", "spdxId": index.to_string(), "name": "a", "originatedBy": ["o"] })
        });
        (format!("SPDX 3.0 {field} of a creator"), text)
    });

    let reference = "LicenseRef-a".to_owned();
    let licenses = [
        ("expression", long("l"), short.clone(), short.clone()),
        (
            "references",
            long("LicenseRef-a "),
            short.clone(),
            short.clone(),
        ),
        ("name", reference.clone(), long("n"), short.clone()),
        ("text", reference, short, long("t")),
    ];
    let licenses = licenses.into_iter().map(|(field, expression, name, text)| {
        let expression = json!({
            "type": "simplelicensing_LicenseExpression", "spdxId": "l",
            "simplelicensing_licenseExpression": expression,
            "simplelicensing_customIdToUri": [{ "key": "LicenseRef-a", "value": "t" }],
        });
        let license = json!({
            "type": "expandedlicensing_CustomLicense", "spdxId": "t", "name": name,
            "simplelicensing_licenseText": text,
        });
        let text = graph(&[expression, license], &|index| {
            let id = (index / 2).to_string();
            if index % 2 == 0 {
                json!({ "type": "software_Package", "spdxId": id, "name": "a" })
            } else {
                json!({
                    "type": "Relationship", "from": id, "to": ["l"],
                    "relationshipType": "hasConcludedLicense",
                })
            }
        });
        (format!("SPDX 3.0 {field} of a license"), text)
    });
    let license = json!({
        "type": "simplelicensing_LicenseExpression", "spdxId": "l",
        "simplelicensing_licenseExpression": "MIT",
    });
    let licenses_of_one_id = json!({
        "type": "Relationship", "from": "a", "relationshipType": "hasConcludedLicense",
        "to": vec!["l"; shared_bytes / 4],
    });
    let text = graph(
        &[license, licenses_of_one_id],
        &|index| json!({ "type": "software_Package", "spdxId": "a", "name": index.to_string() }),
    );
    let licenses_of_one_id = ("SPDX 3.0 licenses of one id".to_owned(), text);
    creators
        .chain(licenses)
        .chain([licenses_of_one_id])
        .collect()
}

#[test]
#[ignore = "measures time, only useful in a release build"]
fn texts_that_many_packages_share_are_read_or_refused_quickly() {
    let mut slow = Vec::new();
    for shared_bytes in [16_000, MAX_UPLOAD_BYTES / 2] {
        let files = [
            cyclonedx_files_with_shared_text(shared_bytes),
            spdx2_files_with_shared_text(shared_bytes),
            spdx3_files_with_shared_text(shared_bytes),
        ];
        for (name, text) in files.into_iter().flatten() {
            let start = Instant::now();
            let result = try_read(&text);
            let elapsed = start.elapsed();
            let outcome = result.map(|read| read.packages.len());
            println!(
                "{name}: {shared_bytes} shared, {} bytes, {elapsed:?}, {outcome:?}",
                text.len()
            );
            if elapsed > Duration::from_secs(2) {
                slow.push((name, shared_bytes, elapsed));
            }
        }
    }
    assert_eq!(slow, []);
}

fn arbitrary_json() -> impl Strategy<Value = Value> {
    let texts = [
        "a",
        "b",
        "c",
        "",
        "NONE",
        "SPDXRef-DOCUMENT",
        "file",
        "excluded",
        "incomplete",
        "MIT",
        "1.0",
        "software_Package",
        "software_File",
        "Relationship",
        "dependsOn",
        "contains",
        "DEPENDS_ON",
        "CONTAINS",
        "GENERATES",
        "SOURCE",
        "FILE",
        "complete",
        "generates",
    ];
    let keys = [
        "name",
        "version",
        "bom-ref",
        "ref",
        "dependsOn",
        "components",
        "type",
        "scope",
        "licenses",
        "license",
        "expression",
        "aggregate",
        "assemblies",
        "dependencies",
        "SPDXID",
        "spdxElementId",
        "relatedSpdxElement",
        "relationshipType",
        "spdxId",
        "from",
        "to",
        "completeness",
        "primaryPackagePurpose",
        "software_primaryPurpose",
    ];
    let leaf = prop_oneof![
        prop::sample::select(texts.to_vec()).prop_map(Value::from),
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
    ];
    leaf.prop_recursive(4, 64, 8, move |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::from),
            prop::collection::btree_map(prop::sample::select(keys.to_vec()), inner, 0..8).prop_map(
                |fields| {
                    let fields = fields.into_iter();
                    fields.map(|(key, value)| (key.to_owned(), value)).collect()
                }
            ),
        ]
    })
}

proptest! {
    #[test]
    fn no_upload_panics(
        parts in prop::collection::vec(arbitrary_json(), 6),
        text in "\\PC{0,60}",
    ) {
        let [primary, components, dependencies, compositions, packages, files] = &parts[..] else {
            unreachable!()
        };
        let mut bom = cyclonedx(primary, components, dependencies);
        bom["compositions"] = compositions.clone();
        let _ = try_read(&bom.to_string());
        let mut document = spdx2(packages, files, &[]);
        document["relationships"] = dependencies.clone();
        let _ = try_read(&document.to_string());
        let graph = json!({ "@context": "https://spdx.org/rdf/3.0.1/x", "@graph": components });
        let _ = try_read(&graph.to_string());
        let _ = try_read(&text);
        let _ = try_read(&xml(&text));
    }

    #[test]
    fn every_link_between_random_components_is_kept_or_missing(
        links in prop::collection::vec((0..8_usize, 0..4_usize, 0..10_usize), 0..20),
        kinds in prop::collection::vec(0..4_usize, 8),
    ) {
        let packages: Vec<Value> = kinds.iter().enumerate().map(|(index, kind)| {
            let purpose = ["LIBRARY", "FILE", "SOURCE", "LIBRARY"][*kind];
            let id = index.to_string();
            json!({ "SPDXID": id, "name": format!("p{index}"), "primaryPackagePurpose": purpose })
        }).collect();
        let links: Vec<(String, &str, String)> = links.iter().map(|(from, kind, to)| {
            let kind = ["DEPENDS_ON", "CONTAINS", "GENERATES", "DEPENDENCY_OF"][*kind];
            (from.to_string(), kind, to.to_string())
        }).collect();
        let relationships: Vec<(&str, &str, &str)> =
            links.iter().map(|(from, kind, to)| (&**from, *kind, &**to)).collect();
        let document = spdx2(&json!(packages), &json!([]), &relationships);
        let Ok(read) = try_read(&document.to_string()) else {
            prop_assert!(!kinds.contains(&0));
            return Ok(());
        };
        let names: std::collections::HashSet<&str> = names(&read).into_iter().collect();
        for (index, kind) in kinds.iter().enumerate() {
            let name = format!("p{index}");
            prop_assert!(*kind != 0 || names.contains(&*name));
        }
        let has_missing_link = relationships.iter().any(|(from, kind, to)| {
            let is_unknown = |id: &str| id.parse::<usize>().is_ok_and(|id| id >= 8);
            *kind != "GENERATES" && (is_unknown(from) || is_unknown(to))
        });
        let has_missing_dependency = read.packages.iter().any(|package| {
            package.dependencies.iter().any(|name| !names.contains(&**name))
        });
        let has_sources = relationships.iter().any(|(_, kind, _)| *kind == "GENERATES");
        prop_assert!(has_missing_link || !has_missing_dependency);
        prop_assert!(has_missing_dependency || !has_missing_link || has_sources);
        prop_assert!(!read.records_dependencies);
    }
}
