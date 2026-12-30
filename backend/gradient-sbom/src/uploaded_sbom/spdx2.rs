/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::json_fields::{list, text, texts};
use super::package_text::{
    NamedCreator, append_license_ref_texts, format_creator, known_license, sha512_digest,
    unlisted_license_ref_ids, version_text, write_reference_text, write_strongest_hash,
};
use super::parsed_sbom::{ComponentKind, LinkKind, SbomComponent, SbomComponents};
use super::{SupplierSbom, purl_ecosystem};
use crate::input::LockFilePackage;
use crate::model::PackageFile;

const DOCUMENT_ID: &str = "SPDXRef-DOCUMENT";

pub(super) fn read_spdx2(document: &Value) -> Result<SupplierSbom, String> {
    let mut components = SbomComponents::default();
    let mut source_packages = HashSet::new();
    components.add_id_without_package(DOCUMENT_ID);
    let mut supplier_licenses = HashMap::new();
    for license in list(document, "hasExtractedLicensingInfos")? {
        if let Some(id) = text(license, "licenseId")? {
            let (name, extracted_text) = (text(license, "name")?, text(license, "extractedText")?);
            if let Entry::Vacant(entry) = supplier_licenses.entry(id) {
                entry.insert(write_reference_text(name, extracted_text));
            }
        }
    }
    for package in list(document, "packages")? {
        let id = text(package, "SPDXID")?;
        if text(package, "primaryPackagePurpose")? == Some("SOURCE") {
            source_packages.extend(id);
        }
        components.add(id, read_package(package, &supplier_licenses)?)?;
    }
    for file in list(document, "files")? {
        components.add(text(file, "SPDXID")?, read_file(file)?)?;
    }
    for snippet in list(document, "snippets")? {
        if let Some(id) = text(snippet, "SPDXID")? {
            components.add_id_without_package(id);
        }
    }
    for package in list(document, "packages")? {
        for file in texts(package.get("hasFiles"), "hasFiles")? {
            if let Some(id) = text(package, "SPDXID")? {
                components.link_ids(id, LinkKind::Contains, [file?])?;
            }
        }
    }
    for id in texts(document.get("documentDescribes"), "documentDescribes")? {
        components.set_primary_id(id?);
    }
    for relationship in list(document, "relationships")? {
        let from = relationship_end(relationship, "spdxElementId")?;
        let to = relationship_end(relationship, "relatedSpdxElement")?;
        let kind = text(relationship, "relationshipType")?.unwrap_or_default();
        add_relationship(&mut components, from, kind, to, &source_packages)?;
    }
    components.into_read_result()
}

fn relationship_end<'v>(relationship: &'v Value, key: &str) -> Result<&'v str, String> {
    text(relationship, key)?.ok_or_else(|| format!("a relationship has no \"{key}\""))
}

fn add_relationship(
    components: &mut SbomComponents,
    from: &str,
    kind: &str,
    to: &str,
    source_packages: &HashSet<&str>,
) -> Result<(), String> {
    let (from, kind, to) = match kind {
        "DEPENDS_ON" | "HAS_PREREQUISITE" | "DYNAMIC_LINK" | "STATIC_LINK" => {
            (from, LinkKind::DependsOn, to)
        }
        "DEPENDENCY_OF"
        | "RUNTIME_DEPENDENCY_OF"
        | "BUILD_DEPENDENCY_OF"
        | "PROVIDED_DEPENDENCY_OF"
        | "PREREQUISITE_FOR" => (to, LinkKind::DependsOn, from),
        "OPTIONAL_DEPENDENCY_OF" | "OPTIONAL_COMPONENT_OF" => {
            (to, LinkKind::OptionallyDependsOn, from)
        }
        "CONTAINS" | "DISTRIBUTION_ARTIFACT" => (from, LinkKind::Contains, to),
        "CONTAINED_BY" | "PACKAGE_OF" => (to, LinkKind::Contains, from),
        "DEV_DEPENDENCY_OF" | "TEST_DEPENDENCY_OF" | "DEV_TOOL_OF" | "BUILD_TOOL_OF"
        | "TEST_TOOL_OF" | "TEST_OF" | "TEST_CASE_OF" => {
            if let Some(component) = components.component(from) {
                component.is_development_only = true;
            }
            return Ok(());
        }
        "DESCRIBES" => {
            components.set_primary_id(to);
            return Ok(());
        }
        "DESCRIBED_BY" => {
            components.set_primary_id(from);
            return Ok(());
        }
        "GENERATES" | "GENERATED_FROM" => {
            let (source, built) = if kind == "GENERATES" {
                (from, to)
            } else {
                (to, from)
            };
            if source_packages.contains(source) || components.is_file_without_package(source) {
                components.set_source_of(source, [built])?;
            }
            return Ok(());
        }
        _ => return Ok(()),
    };
    match to {
        "NONE" if kind == LinkKind::DependsOn => {
            components.set_dependencies_complete(from, true);
            Ok(())
        }
        "NONE" | "NOASSERTION" => Ok(()),
        to => components.link_ids(from, kind, [to]),
    }
}

fn read_package(
    value: &Value,
    supplier_licenses: &HashMap<&str, String>,
) -> Result<SbomComponent, String> {
    let kind = match text(value, "primaryPackagePurpose")? {
        Some("FILE") => ComponentKind::PackageOrFile,
        _ if is_package_list_of_trivy(value)? => ComponentKind::PackageOrFile,
        _ => ComponentKind::Package,
    };
    let checksums = checksums(value)?;
    let download_location = text(value, "downloadLocation")?.and_then(known_license);
    let file = text(value, "packageFileName")?.map(|path| PackageFile {
        path: path.to_owned(),
        sha512: sha512_digest(checksums.iter().copied()),
        download_url: download_location.map(str::to_owned),
        ..PackageFile::default()
    });
    let add_license_texts_for_field = |field: &str| -> Result<Option<String>, String> {
        let license = text(value, field)?.and_then(known_license);
        Ok(license.map(|license| {
            let used = unlisted_license_ref_ids(license);
            let used = used.filter_map(|id| Some((id, &**supplier_licenses.get(id)?)));
            append_license_ref_texts(license.to_owned(), used)
        }))
    };
    let declared_license = add_license_texts_for_field("licenseDeclared")?;
    let license = add_license_texts_for_field("licenseConcluded")?;
    let creators = [text(value, "originator")?, text(value, "supplier")?];
    let creators = creators.into_iter().flatten();
    let creators: Vec<_> = creators.filter_map(creator_from_text).collect();
    let purl = external_reference(value, "purl")?;
    let source = download_location.filter(|_| file.is_none());
    let cpe = match external_reference(value, "cpe23Type")? {
        Some(cpe) => Some(cpe),
        None => external_reference(value, "cpe22Type")?,
    };
    Ok(SbomComponent {
        package: LockFilePackage {
            ecosystem: purl.and_then(purl_ecosystem),
            name: text(value, "name")?.unwrap_or_default().to_owned(),
            version: version_text(text(value, "versionInfo")?, kind).to_owned(),
            license: license.or_else(|| declared_license.clone()),
            declared_license,
            author: format_creator(&creators, text(value, "homepage")?),
            source: source.map(str::to_owned),
            checksum: write_strongest_hash(checksums),
            purl: purl.map(str::to_owned),
            cpe: cpe.map(str::to_owned),
            ..LockFilePackage::default()
        },
        file,
        kind,
        is_development_only: false,
    })
}

fn is_package_list_of_trivy(package: &Value) -> Result<bool, String> {
    for annotation in list(package, "annotations")? {
        if text(annotation, "comment")? == Some("Class: lang-pkgs") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_file(value: &Value) -> Result<SbomComponent, String> {
    let path = text(value, "fileName")?.unwrap_or_default();
    let mut file = PackageFile {
        path: path.to_owned(),
        sha512: sha512_digest(checksums(value)?),
        ..PackageFile::default()
    };
    for file_type in texts(value.get("fileTypes"), "fileTypes")? {
        match file_type? {
            "BINARY" => file.executable = true,
            "ARCHIVE" => file.archive = true,
            _ => {}
        }
    }
    Ok(SbomComponent {
        package: LockFilePackage {
            name: path.to_owned(),
            ..LockFilePackage::default()
        },
        file: Some(file),
        kind: ComponentKind::File,
        is_development_only: false,
    })
}

fn checksums(value: &Value) -> Result<Vec<(&str, &str)>, String> {
    let mut checksums = Vec::new();
    for checksum in list(value, "checksums")? {
        let algorithm = text(checksum, "algorithm")?;
        if let (Some(algorithm), Some(digest)) = (algorithm, text(checksum, "checksumValue")?) {
            checksums.push((algorithm, digest));
        }
    }
    Ok(checksums)
}

fn external_reference<'v>(package: &'v Value, kind: &str) -> Result<Option<&'v str>, String> {
    for reference in list(package, "externalRefs")? {
        let reference_type = text(reference, "referenceType")?;
        if reference_type.is_some_and(|name| name.rsplit('/').next() == Some(kind)) {
            return text(reference, "referenceLocator");
        }
    }
    Ok(None)
}

fn creator_from_text(creator: &str) -> Option<NamedCreator<'_>> {
    let creator = known_license(creator)?;
    let name = creator
        .strip_prefix("Organization:")
        .or_else(|| creator.strip_prefix("Person:"))
        .unwrap_or(creator);
    NamedCreator::from_text(name, ['(', ')'])
}
