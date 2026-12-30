/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#[cfg(test)]
pub(crate) mod tests;

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use crate::address::is_email_address;
use crate::model::{BillOfMaterials, Manufacturer, PackageOrFile};
use crate::writer_inputs::{
    DocumentFields, DocumentFile, DocumentPackages, ListCompleteness, SBOM_WRITER,
    SbomTooLargeError, WrittenPackage, file_uri, percent_encode_uri, security_txt_url,
};

const CYCLONEDX_1_6_JSON_SCHEMA_URL: &str = "http://cyclonedx.org/schema/bom-1.6.schema.json";
const DECLARED_LICENSE_PROPERTY: &str = "gradient:declaredLicense";

pub fn write_cyclonedx_json(
    bom: &BillOfMaterials,
    fields: &DocumentFields,
) -> Result<Vec<u8>, SbomTooLargeError> {
    let document = DocumentPackages::new(bom)?;
    let components: Vec<Value> = document
        .packages
        .iter()
        .enumerate()
        .filter(|(position, _)| *position != document.main)
        .map(|(_, package)| build_package_component("library", package, None))
        .collect();
    let (dependencies, compositions) = build_dependencies_and_compositions(&document);

    let mut written = json!({
        "$schema": CYCLONEDX_1_6_JSON_SCHEMA_URL,
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "serialNumber": format!("urn:uuid:{}", fields.serial),
        "version": fields.document_version,
    });
    written["metadata"] = build_metadata(bom, &document, fields);
    written["components"] = components.into();
    written["dependencies"] = dependencies.into();
    written["compositions"] = compositions.into();
    Ok(written.to_string().into_bytes())
}

fn build_metadata(
    bom: &BillOfMaterials,
    document: &DocumentPackages<'_>,
    fields: &DocumentFields,
) -> Value {
    let manufacturer = bom.manufacturer.as_ref();
    let mut properties = vec![build_property_entry(
        "gradient:complete",
        document.is_complete.to_string(),
    )];
    if fields.draft {
        properties.push(build_property_entry("gradient:draft", "true"));
    }
    let reasons = [
        ("gradient:reasonForMissing", &fields.reason_for_missing),
        ("gradient:exchangeReason", &fields.exchange_reason),
    ];
    for (name, reason) in reasons {
        properties.extend(
            reason
                .as_deref()
                .map(|reason| build_property_entry(name, reason)),
        );
    }
    properties.extend(bom.custom_licenses.iter().map(|license| {
        let name = format!("gradient:licenseText:{}", license.license_ref);
        build_property_entry(&name, license.text.as_str())
    }));

    let main = &document.packages[document.main];
    let tool =
        json!({"type": "application", "name": SBOM_WRITER, "version": fields.server_version});
    let mut metadata = json!({
        "timestamp": fields.created_utc(),
        "lifecycles": [{"phase": "build"}],
        "tools": {"components": [tool]},
        "component": build_package_component("application", main, manufacturer),
        "properties": properties,
    });
    if let Some(Manufacturer { name, contact, .. }) = manufacturer {
        metadata["manufacturer"] = build_organizational_entity(Some(name), contact);
    }
    metadata
}

fn build_package_component(
    kind: &str,
    written: &WrittenPackage<'_>,
    manufacturer: Option<&Manufacturer>,
) -> Value {
    let package = written.package.as_ref();
    let mut component = component_base(kind, &written.id, package);
    for (name, value) in [("purl", &package.purl), ("cpe", &package.cpe)] {
        if let Some(value) = value {
            component.insert(name.to_owned(), value.as_str().into());
        }
    }

    let source = package
        .source_url
        .as_deref()
        .map(|url| json!({"type": "source-distribution", "url": percent_encode_uri(url)}));
    let security_txt =
        security_txt_url(manufacturer).map(|url| json!({"type": "rfc-9116", "url": url}));
    let references: Vec<Value> = source.into_iter().chain(security_txt).collect();
    if !references.is_empty() {
        component.insert("externalReferences".to_owned(), references.into());
    }

    let mut properties: Vec<Value> = declared_license_property(package).into_iter().collect();
    properties.extend(
        package
            .store_paths
            .iter()
            .map(|path| build_property_entry("nix:store_path", path.as_str())),
    );
    if !package.delivered {
        let scope = match package.build_only {
            true => "excluded",
            false => "required",
        };
        component.insert("scope".to_owned(), scope.into());
        properties.push(build_property_entry("gradient:delivered", "false"));
    }
    if !properties.is_empty() {
        component.insert("properties".to_owned(), properties.into());
    }

    let files: Vec<Value> = written
        .files
        .iter()
        .map(|file| build_file_component(package, file))
        .collect();
    if !files.is_empty() {
        component.insert("components".to_owned(), files.into());
    }
    component.into()
}

fn build_file_component(package: &PackageOrFile, written: &DocumentFile<'_>) -> Value {
    let file = written.file;
    let mut component = component_base("file", &written.id, package);
    let mut properties = vec![
        build_property_entry("bsi:component:filename", written.name),
        build_property_entry(
            "bsi:component:executable",
            if file.executable {
                "executable"
            } else {
                "non-executable"
            },
        ),
        build_property_entry(
            "bsi:component:archive",
            if file.archive {
                "archive"
            } else {
                "no archive"
            },
        ),
        build_property_entry(
            "bsi:component:structured",
            if file.structured {
                "structured"
            } else {
                "unstructured"
            },
        ),
    ];
    properties.extend(declared_license_property(package));
    component.insert("properties".to_owned(), properties.into());

    let hashes = file
        .sha512
        .as_deref()
        .map(|content| json!([{"alg": "SHA-512", "content": content}]));
    let address = file_uri(file);
    let mut reference = address.map(|address| json!({"type": "distribution", "url": address}));
    match (&mut reference, hashes) {
        (Some(reference), Some(hashes)) => reference["hashes"] = hashes,
        (None, Some(hashes)) => {
            component.insert("hashes".to_owned(), hashes);
        }
        (_, None) => {}
    }
    if let Some(reference) = reference {
        component.insert("externalReferences".to_owned(), vec![reference].into());
    }
    component.into()
}

fn component_base(kind: &str, id: &str, package: &PackageOrFile) -> Map<String, Value> {
    let mut component = Map::new();
    component.insert("type".to_owned(), kind.into());
    component.insert("bom-ref".to_owned(), id.into());
    component.insert("name".to_owned(), package.name.value.as_str().into());
    if let Some(version) = &package.version {
        component.insert("version".to_owned(), version.value.as_str().into());
    }
    if let Some(creator) = &package.creator {
        let creator = &creator.value;
        let manufacturer =
            build_organizational_entity(creator.name.as_deref(), &creator.email_or_url);
        component.insert("manufacturer".to_owned(), manufacturer);
    }
    if let Some(licenses) = component_licenses(package) {
        component.insert("licenses".to_owned(), licenses);
    }
    component
}

fn build_organizational_entity(name: Option<&str>, contact: &str) -> Value {
    let mut entity = match is_email_address(contact) {
        true => json!({"contact": [{"email": contact}]}),
        false => json!({"url": [percent_encode_uri(contact)]}),
    };
    if let Some(name) = name {
        entity["name"] = name.into();
    }
    entity
}

fn component_licenses(package: &PackageOrFile) -> Option<Value> {
    let (expression, acknowledgement) = match (&package.license, &package.declared_license) {
        (Some(license), _) => (&license.value, "concluded"),
        (None, Some(declared)) => (declared, "declared"),
        (None, None) => return None,
    };
    Some(json!([{
        "expression": expression.to_string(),
        "acknowledgement": acknowledgement,
    }]))
}

fn declared_license_property(package: &PackageOrFile) -> Option<Value> {
    let license = package.declared_license.as_ref()?;
    Some(build_property_entry(
        DECLARED_LICENSE_PROPERTY,
        license.to_string(),
    ))
}

fn build_property_entry(name: &str, value: impl Into<Value>) -> Value {
    json!({"name": name, "value": value.into()})
}

fn build_dependencies_and_compositions(
    document: &DocumentPackages<'_>,
) -> (Vec<Value>, Vec<Value>) {
    let of_packages = document
        .packages
        .iter()
        .map(|package| (package.id.as_str(), &package.dependencies));
    let of_files = document
        .packages
        .iter()
        .flat_map(|package| &package.files)
        .map(|file| (file.id.as_str(), &file.dependencies));
    let lists: Vec<_> = of_packages.chain(of_files).collect();

    let dependencies = lists.iter().map(|(id, list)| {
        let needed: BTreeSet<usize> = list
            .packages
            .iter()
            .chain(&list.build_only_packages)
            .copied()
            .collect();
        let needed: Vec<Value> = needed
            .into_iter()
            .map(|position| document.packages[position].id.as_str().into())
            .collect();
        let mut entry = json!({"ref": id});
        entry["dependsOn"] = needed.into();
        entry
    });
    let aggregates = [
        (ListCompleteness::Complete, "complete"),
        (ListCompleteness::Incomplete, "incomplete"),
        (ListCompleteness::Unknown, "unknown"),
    ];
    let compositions = aggregates.into_iter().filter_map(|(completeness, word)| {
        let with_files = document.packages.iter().filter(|package| {
            !package.files.is_empty() && package.files_completeness == completeness
        });
        let with_files = with_files.map(|package| package.id.as_str().into());
        let with_dependencies = lists
            .iter()
            .filter(|(_, list)| list.completeness == completeness)
            .map(|(id, _)| Value::from(*id));
        let ids: [(&str, Vec<Value>); 2] = [
            ("assemblies", with_files.collect()),
            ("dependencies", with_dependencies.collect()),
        ];
        let mut composition = json!({"aggregate": word});
        for (key, ids) in ids {
            if !ids.is_empty() {
                composition[key] = ids.into();
            }
        }
        (composition.as_object()?.len() > 1).then_some(composition)
    });
    (dependencies.collect(), compositions.collect())
}
