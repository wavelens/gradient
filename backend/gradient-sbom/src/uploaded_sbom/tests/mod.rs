/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod complete_or_partly_read;
mod hostile_files;
mod values_of_packages;

use serde_json::{Value, json};

use super::read_uploaded_sbom;
use crate::answers::AnswerContent;
use crate::input::{LockFilePackage, LockFileReadResult};
use crate::model::PackageFile;

macro_rules! fixture {
    ($path:literal) => {
        include_str!(concat!("../../../fixtures/uploaded/", $path))
    };
}

const CYCLONEDX_1_5: &str = fixture!("cyclonedx-1.5.json");
const CYCLONEDX_1_6: &str = fixture!("cyclonedx-1.6.xml");
const CYCLONEDX_1_7: &str = fixture!("cyclonedx-1.7.json");
const SPDX_2_3: &str = fixture!("spdx-2.3.json");
const SPDX_3_0: &str = fixture!("spdx-3.0.1.json");
const SUPPLIER_CYCLONEDX: &str = fixture!("supplier-tr-03183.cdx.json");
const SUPPLIER_SPDX: &str = fixture!("supplier-tr-03183.spdx.json");

fn incomplete_names(read: &LockFileReadResult) -> Vec<&str> {
    assert!(read.records_dependencies);
    let packages = read.packages.iter();
    packages
        .filter(|package| package.dependencies_incomplete)
        .map(|package| &*package.name)
        .collect()
}

fn read(text: &str) -> LockFileReadResult {
    try_read(text).unwrap()
}

fn try_read(text: &str) -> Result<LockFileReadResult, String> {
    Ok(read_uploaded_sbom("supplier.json", text.as_bytes())?.contents)
}

fn names(read: &LockFileReadResult) -> Vec<&str> {
    read.packages.iter().map(|package| &*package.name).collect()
}

fn package<'r>(read: &'r LockFileReadResult, name: &str) -> &'r LockFilePackage {
    let mut packages = read.packages.iter().filter(|package| package.name == name);
    let found = packages
        .next()
        .unwrap_or_else(|| panic!("{name} is not in {:?}", names(read)));
    assert!(packages.next().is_none(), "{name} is in the list twice");
    found
}

fn cyclonedx(primary: &Value, components: &Value, dependencies: &Value) -> Value {
    json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "metadata": { "component": primary },
        "components": components,
        "dependencies": dependencies,
    })
}

fn read_cyclonedx(components: &Value, dependencies: &Value) -> LockFileReadResult {
    let primary =
        json!({ "bom-ref": "app", "type": "application", "name": "app", "version": "1.0" });
    read(&cyclonedx(&primary, components, dependencies).to_string())
}

fn spdx2(packages: &Value, files: &Value, relationships: &[(&str, &str, &str)]) -> Value {
    let relationships: Vec<Value> = relationships
        .iter()
        .map(|(from, kind, to)| {
            json!({ "spdxElementId": from, "relationshipType": kind, "relatedSpdxElement": to })
        })
        .collect();
    json!({
        "spdxVersion": "SPDX-2.3",
        "SPDXID": "SPDXRef-DOCUMENT",
        "packages": packages,
        "files": files,
        "relationships": relationships,
    })
}

fn spdx3(elements: &[Value]) -> String {
    let mut graph = vec![json!({ "type": "CreationInfo", "@id": "_:c", "specVersion": "3.0.1" })];
    graph.extend(elements.iter().cloned());
    json!({ "@context": "https://spdx.org/rdf/3.0.1/spdx-context.jsonld", "@graph": graph })
        .to_string()
}

fn spdx3_package(name: &str) -> Value {
    json!({ "type": "software_Package", "spdxId": name, "name": name, "software_packageVersion": "1.0" })
}

fn spdx3_depends_on(from: &str, to: &[&str], completeness: &str) -> Value {
    json!({
        "type": "Relationship", "spdxId": format!("{from}-dependsOn"), "from": from, "to": to,
        "relationshipType": "dependsOn", "completeness": completeness,
    })
}
