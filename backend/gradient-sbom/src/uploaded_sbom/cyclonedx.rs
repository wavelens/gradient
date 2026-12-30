/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

use serde_json::Value;

use super::json_fields::{as_text, list, object, one_or_many, text, texts};
use super::package_text::{
    NamedCreator, format_creator, join_license_expressions, sha512_digest, version_text,
    write_strongest_hash,
};
use super::parsed_sbom::{ComponentKind, LinkKind, SbomComponent, SbomComponents};
use super::{SupplierSbom, purl_ecosystem};
use crate::input::LockFilePackage;
use crate::model::PackageFile;

const FILE_NAME: &str = "bsi:component:filename";

pub(super) fn read_cyclonedx(bom: &Value) -> Result<SupplierSbom, String> {
    let mut components = SbomComponents::default();
    let mut excluded = HashSet::new();
    let metadata = object(bom, "metadata")?.unwrap_or(&Value::Null);
    let primary = object(metadata, "component")?;
    if let Some(primary) = primary
        && let Some(index) = add_component(&mut components, primary, None, &mut excluded)?
    {
        components.set_primary(index);
    }
    for component in list(bom, "components")? {
        add_component(&mut components, component, None, &mut excluded)?;
    }
    add_services(&mut components, bom)?;

    let primary_id = primary.map_or(Ok(None), |primary| text(primary, "bom-ref"))?;
    for entry in list(bom, "dependencies")? {
        let from = text(entry, "ref")?.ok_or("a dependency entry has no \"ref\"")?;
        components.set_dependencies_complete(from, true);
        let mut targets =
            texts(entry.get("dependsOn"), "dependsOn")?.collect::<Result<Vec<_>, String>>()?;
        if primary_id == Some(from) {
            targets.retain(|to| !excluded.contains(to));
        }
        components.link_ids(from, LinkKind::DependsOn, targets)?;
    }
    for composition in list(bom, "compositions")? {
        read_composition(&mut components, composition)?;
    }
    components.into_read_result()
}

fn add_component<'v>(
    components: &mut SbomComponents,
    value: &'v Value,
    container: Option<usize>,
    excluded: &mut HashSet<&'v str>,
) -> Result<Option<usize>, String> {
    let id = text(value, "bom-ref")?;
    let kind = match text(value, "type")? {
        Some("cryptographic-asset") => {
            if let Some(id) = id {
                components.add_id_without_package(id);
            }
            return Ok(None);
        }
        Some("file") => ComponentKind::PackageOrFile,
        _ if is_package_list_of_trivy(value)? => ComponentKind::PackageOrFile,
        _ => ComponentKind::Package,
    };
    let component = read_component(value, kind)?;
    if component.is_development_only {
        excluded.extend(id);
    }
    let index = components.add(id, component)?;
    if let Some(container) = container {
        components.link_components(container, LinkKind::Contains, index);
    }
    for part in list(value, "components")? {
        add_component(components, part, Some(index), excluded)?;
    }
    Ok(Some(index))
}

fn is_package_list_of_trivy(component: &Value) -> Result<bool, String> {
    Ok(property(component, "aquasecurity:trivy:Class")? == Some("lang-pkgs"))
}

fn add_services(components: &mut SbomComponents, container: &Value) -> Result<(), String> {
    for service in list(container, "services")? {
        if let Some(id) = text(service, "bom-ref")? {
            components.add_id_without_package(id);
        }
        add_services(components, service)?;
    }
    Ok(())
}

fn read_composition(components: &mut SbomComponents, composition: &Value) -> Result<(), String> {
    let aggregate = text(composition, "aggregate")?.unwrap_or("not_specified");
    let is_complete = aggregate == "complete";
    let is_incomplete = aggregate.starts_with("incomplete");
    let parts = ["assemblies", "dependencies"];
    for key in parts {
        for id in texts(composition.get(key), key)? {
            let id = id?;
            components.set_completeness_statement(id, is_complete);
            if !is_complete || key == "dependencies" {
                components.set_dependencies_complete(id, is_complete);
            }
            if is_incomplete {
                components.mark_incomplete(Some(id));
            }
        }
    }
    let covers_whole_sbom = parts
        .iter()
        .chain(&["vulnerabilities"])
        .all(|key| composition.get(key).is_none());
    match (covers_whole_sbom, is_complete) {
        (true, true) => components.mark_unstated_dependencies_complete(),
        (true, false) => components.mark_all_dependencies_incomplete(),
        (false, _) => {}
    }
    if covers_whole_sbom && is_incomplete {
        components.mark_incomplete(None);
    }
    Ok(())
}

fn read_component(value: &Value, kind: ComponentKind) -> Result<SbomComponent, String> {
    let name = text(value, "name")?.unwrap_or_default();
    let name = match text(value, "group")? {
        Some(group) if !name.is_empty() && !name.starts_with(&format!("{group}/")) => {
            format!("{group}/{name}")
        }
        _ => name.to_owned(),
    };

    let references = list(value, "externalReferences")?;
    let distribution = reference(references, "distribution")?;
    let hashes = hashes(value)?;
    let file = read_file(value, &name, distribution, &hashes)?;
    let source = match reference(references, "source-distribution")? {
        Some(source) => Some(source),
        None => distribution.filter(|_| file.is_none()),
    };
    let address = |reference: Option<&'_ Value>| -> Result<Option<String>, String> {
        let address = reference.map_or(Ok(None), |reference| text(reference, "url"))?;
        Ok(address.map(str::to_owned))
    };
    let homepage = match reference(references, "website")? {
        Some(website) => text(website, "url")?,
        None => None,
    };
    let (license, declared_license) = read_licenses(value)?;
    let purl = text(value, "purl")?;
    Ok(SbomComponent {
        package: LockFilePackage {
            ecosystem: purl.and_then(purl_ecosystem),
            name,
            version: version_text(text(value, "version")?, kind).to_owned(),
            license,
            declared_license,
            author: format_creator(&read_creators(value)?, homepage),
            repository: address(reference(references, "vcs")?)?,
            source: address(source)?,
            checksum: write_strongest_hash(hashes),
            purl: purl.map(str::to_owned),
            cpe: text(value, "cpe")?.map(str::to_owned),
            ..LockFilePackage::default()
        },
        file,
        kind,
        is_development_only: text(value, "scope")? == Some("excluded"),
    })
}

fn read_file(
    component: &Value,
    name: &str,
    distribution: Option<&Value>,
    component_hashes: &[(&str, &str)],
) -> Result<Option<PackageFile>, String> {
    let path = match property(component, FILE_NAME)? {
        Some(path) => path,
        None if text(component, "type")? == Some("file") => name,
        None => return Ok(None),
    };
    let distribution_hashes = distribution.map_or(Ok(Vec::new()), hashes)?;
    let has_property = |key: &str, expected: &str| -> Result<bool, String> {
        Ok(property(component, key)?.is_some_and(|value| value.eq_ignore_ascii_case(expected)))
    };
    Ok(Some(PackageFile {
        path: path.to_owned(),
        executable: has_property("bsi:component:executable", "executable")?,
        archive: has_property("bsi:component:archive", "archive")?,
        structured: has_property("bsi:component:structured", "structured")?,
        sha512: sha512_digest(distribution_hashes)
            .or_else(|| sha512_digest(component_hashes.iter().copied())),
        download_url: match distribution {
            Some(distribution) => text(distribution, "url")?.map(str::to_owned),
            None => None,
        },
        ..PackageFile::default()
    }))
}

fn property<'v>(component: &'v Value, name: &str) -> Result<Option<&'v str>, String> {
    for property in list(component, "properties")? {
        if text(property, "name")? == Some(name) {
            return text(property, "value");
        }
    }
    Ok(None)
}

fn reference<'v>(references: &'v [Value], kind: &str) -> Result<Option<&'v Value>, String> {
    for reference in references {
        if text(reference, "type")? == Some(kind) {
            return Ok(Some(reference));
        }
    }
    Ok(None)
}

fn hashes(value: &Value) -> Result<Vec<(&str, &str)>, String> {
    let mut hashes = Vec::new();
    for hash in list(value, "hashes")? {
        if let (Some(algorithm), Some(digest)) = (text(hash, "alg")?, text(hash, "content")?) {
            hashes.push((algorithm, digest));
        }
    }
    Ok(hashes)
}

fn read_licenses(component: &Value) -> Result<(Option<String>, Option<String>), String> {
    let mut concluded = Vec::new();
    let mut declared = Vec::new();
    let mut unmarked = Vec::new();
    for entry in list(component, "licenses")? {
        let license = object(entry, "license")?.unwrap_or(entry);
        let license_text = match (text(entry, "expression")?, text(license, "id")?) {
            (Some(expression), _) => Some(expression),
            (None, Some(id)) => Some(id),
            (None, None) => text(license, "name")?,
        };
        let acknowledgement = match text(license, "acknowledgement")? {
            Some(acknowledgement) => Some(acknowledgement),
            None => text(entry, "acknowledgement")?,
        };
        let licenses = match acknowledgement {
            Some("concluded") => &mut concluded,
            Some("declared") => &mut declared,
            _ => &mut unmarked,
        };
        licenses.extend(license_text);
    }
    let declared = join_license_expressions(declared);
    let declared = match property(component, "gradient:declaredLicense")? {
        None => declared,
        written => written.map(str::to_owned),
    };
    let license = join_license_expressions(concluded)
        .or_else(|| join_license_expressions(unmarked))
        .or_else(|| declared.clone());
    Ok((license, declared))
}

fn read_creators(component: &Value) -> Result<Vec<NamedCreator<'_>>, String> {
    let mut creators = Vec::new();
    for manufacturer in one_or_many(component.get("manufacturer")) {
        creators.extend(read_organization(manufacturer)?);
    }
    for author in list(component, "authors")? {
        creators.extend(NamedCreator::new(
            text(author, "name")?,
            text(author, "email")?,
        ));
    }
    creators.extend(text(component, "author")?.and_then(creator_from_text));
    for supplier in one_or_many(component.get("supplier")) {
        creators.extend(read_organization(supplier)?);
    }
    creators.extend(text(component, "publisher")?.and_then(creator_from_text));
    Ok(creators)
}

fn creator_from_text(creator: &str) -> Option<NamedCreator<'_>> {
    creator
        .split_inclusive('>')
        .filter_map(|part| NamedCreator::from_text(part.trim_start_matches([',', ' ']), ['<', '>']))
        .find(|creator| creator.email_or_url.is_some())
        .or_else(|| NamedCreator::from_text(creator, ['<', '>']))
}

fn read_organization(organization: &Value) -> Result<Option<NamedCreator<'_>>, String> {
    let mut contacts = Vec::new();
    for contact in one_or_many(organization.get("contact")) {
        contacts.extend(text(contact, "email")?);
    }
    for url in one_or_many(organization.get("url")) {
        contacts.extend(as_text(Some(url), "url")?);
    }
    Ok(NamedCreator::new(text(organization, "name")?, contacts))
}
