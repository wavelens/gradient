/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cell::OnceCell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use serde_json::Value;

use super::json_fields::{as_list, as_text, one_or_many, texts};
use super::package_text::{
    NamedCreator, append_license_ref_texts, format_creator, join_license_expressions,
    known_license, sha512_digest, unlisted_license_ref_ids, version_text, write_reference_text,
    write_strongest_hash,
};
use super::parsed_sbom::{ComponentKind, LinkKind, SbomComponent, SbomComponents};
use super::{SupplierSbom, purl_ecosystem};
use crate::input::LockFilePackage;
use crate::model::PackageFile;

const LISTED_LICENSES: &str = "https://spdx.org/licenses/";
const SPDX_TERMS_AND_LICENSES: [&str; 2] = [LISTED_LICENSES, "https://spdx.org/rdf/"];

#[derive(Default)]
struct SharedElements<'v> {
    creators: HashMap<&'v str, NamedCreator<'v>>,
    licenses: HashMap<&'v str, &'v str>,
    license_text_by_expression: HashMap<&'v str, &'v str>,
    license_expression_refs: HashMap<&'v str, Vec<(&'v str, &'v str)>>,
    supplier_licenses: HashMap<&'v str, String>,
    concluded_licenses: HashMap<&'v str, Rc<PackageLicenses<'v>>>,
    declared_licenses: HashMap<&'v str, Rc<PackageLicenses<'v>>>,
}

struct PackageLicenses<'v> {
    license_ids: Vec<&'v str>,
    text: OnceCell<Option<String>>,
}

struct Relationship<'v> {
    from: &'v str,
    kind: String,
    targets: Vec<&'v str>,
    completeness: Option<&'v str>,
    is_only_for_development: bool,
    is_only_for_build: bool,
}

pub(super) fn read_spdx3(document: &Value) -> Result<SupplierSbom, String> {
    let elements = as_list(document.get("@graph"), "@graph")?;
    let mut shared = SharedElements::default();
    let mut relationships = Vec::new();
    for element in elements {
        shared.add(element)?;
        if element_type(element)?.ends_with("relationship") {
            relationships.push(read_relationship(element)?);
        }
    }
    let mut components = SbomComponents::default();
    shared.share_license_lists(&relationships, &mut components)?;

    let mut source_packages = HashSet::new();
    for element in elements {
        let id = element_id(element)?;
        let element_type = element_type(element)?;
        if element_type.ends_with("package") {
            if text(element, "primaryPurpose")? == Some("source") {
                source_packages.extend(id);
            }
            components.add(id, shared.read_package(element, id)?)?;
        } else if element_type == "file" {
            components.add(id, read_file(element, id)?)?;
        } else if let Some(id) = id {
            components.add_id_without_package(id);
        }
    }
    for element in elements {
        for id in texts(field(element, "rootElement"), "rootElement")? {
            components.set_primary_id(id?);
        }
        if element_type(element)?.ends_with("bom") {
            for id in texts(field(element, "element"), "element")? {
                let id = id?;
                if !SPDX_TERMS_AND_LICENSES
                    .iter()
                    .any(|start| id.starts_with(start))
                {
                    components.require_id(id);
                }
            }
        }
    }
    for relationship in &relationships {
        add_relationship(&mut components, relationship, &source_packages)?;
    }
    components.into_read_result()
}

fn field<'v>(element: &'v Value, name: &str) -> Option<&'v Value> {
    let fields = element.as_object()?;
    let has_name = |key: &str| {
        let name_without_profile = key.rsplit('_').next().unwrap_or(key);
        name_without_profile.eq_ignore_ascii_case(name)
    };
    let mut fields = fields.iter().filter(|(key, _)| has_name(key));
    fields.next().map(|(_, value)| value)
}

fn text<'v>(element: &'v Value, name: &str) -> Result<Option<&'v str>, String> {
    as_text(field(element, name), name)
}

fn element_type(element: &Value) -> Result<String, String> {
    let element_type = match text(element, "type")? {
        Some(element_type) => element_type,
        None => text(element, "@type")?.unwrap_or_default(),
    };
    let name = element_type.rsplit(['_', '/', ':']).next();
    Ok(name.unwrap_or_default().to_ascii_lowercase())
}

fn element_id(element: &Value) -> Result<Option<&str>, String> {
    match text(element, "spdxId")? {
        Some(id) => Ok(Some(id)),
        None => text(element, "@id"),
    }
}

fn read_relationship(element: &Value) -> Result<Relationship<'_>, String> {
    let scope = text(element, "scope")?;
    let targets = one_or_many(field(element, "to")).iter();
    let targets = targets.map(|target| {
        as_text(Some(target), "to")?.ok_or_else(|| "a relationship has no \"to\"".to_owned())
    });
    Ok(Relationship {
        from: text(element, "from")?.ok_or("a relationship has no \"from\"")?,
        kind: text(element, "relationshipType")?
            .unwrap_or_default()
            .to_ascii_lowercase(),
        targets: targets.collect::<Result<_, String>>()?,
        completeness: text(element, "completeness")?,
        is_only_for_development: scope
            .is_some_and(|scope| matches!(scope, "design" | "development" | "test")),
        is_only_for_build: scope == Some("build"),
    })
}

fn add_relationship(
    components: &mut SbomComponents,
    relationship: &Relationship<'_>,
    source_packages: &HashSet<&str>,
) -> Result<(), String> {
    let targets = || relationship.targets.iter().copied();
    let from = relationship.from;
    let kind = match &*relationship.kind {
        "dependson"
        | "hasdynamiclink"
        | "hasstaticlink"
        | "hasprerequisite"
        | "hasprovideddependency" => LinkKind::DependsOn,
        "hasoptionaldependency" | "hasoptionalcomponent" => LinkKind::OptionallyDependsOn,
        "contains" | "hasdistributionartifact" => LinkKind::Contains,
        "generates" => {
            if source_packages.contains(from) || components.is_file_without_package(from) {
                components.set_source_of(from, targets())?;
            }
            return Ok(());
        }
        "describes" => {
            for target in targets() {
                components.set_primary_id(target);
            }
            return Ok(());
        }
        _ => return Ok(()),
    };
    if kind != LinkKind::Contains && relationship.is_only_for_development {
        for target in targets() {
            if let Some(component) = components.component(target) {
                component.is_development_only = true;
            }
        }
        return Ok(());
    }
    if kind != LinkKind::Contains && !relationship.is_only_for_build {
        let is_complete = relationship.completeness == Some("complete");
        if relationship.completeness.is_some() {
            components.set_completeness_statement(from, is_complete);
        }
        components.set_dependencies_complete(from, is_complete);
    }
    if relationship.completeness == Some("incomplete") && !relationship.is_only_for_build {
        components.mark_incomplete(Some(from));
    }
    let is_element =
        |target: &&str| !target.ends_with("NoneElement") && !target.ends_with("NoAssertionElement");
    components.link_ids(from, kind, targets().filter(is_element))
}

impl<'v> SharedElements<'v> {
    fn add(&mut self, element: &'v Value) -> Result<(), String> {
        let Some(id) = element_id(element)? else {
            return Ok(());
        };
        match &*element_type(element)? {
            "agent" | "organization" | "person" | "softwareagent" => {
                let contacts = external_identifiers(element)?.into_iter();
                let contacts = contacts.filter_map(|(kind, value)| {
                    let kind = kind.to_ascii_lowercase();
                    matches!(&*kind, "email" | "urlscheme" | "other").then_some(value)
                });
                let creator = NamedCreator::new(text(element, "name")?, contacts);
                self.creators.extend(creator.map(|creator| (id, creator)));
            }
            "licenseexpression" => {
                let license = text(element, "licenseExpression")?;
                self.store_shared_license_text(id, license);
                let mut targets = HashMap::new();
                for entry in as_list(field(element, "customIdToUri"), "customIdToUri")? {
                    if let (Some(key), Some(target)) = (text(entry, "key")?, text(entry, "value")?)
                    {
                        targets.insert(key, target);
                    }
                }
                let references = unlisted_license_ref_ids(license.unwrap_or_default());
                let references = references
                    .filter_map(|id| targets.remove_entry(id))
                    .collect();
                self.license_expression_refs.insert(id, references);
            }
            "listedlicense" | "customlicense" | "simplelicensingtext" => {
                let name = text(element, "name")?;
                let license = id.strip_prefix(LISTED_LICENSES).or(name);
                self.store_shared_license_text(id, license);
                let text = write_reference_text(name, text(element, "licenseText")?);
                self.supplier_licenses.insert(id, text);
            }
            _ => {}
        }
        Ok(())
    }

    fn store_shared_license_text(&mut self, id: &'v str, license: Option<&'v str>) {
        if let Some(license) = license.and_then(known_license) {
            let texts = &mut self.license_text_by_expression;
            let shared = *texts.entry(license).or_insert(license);
            self.licenses.insert(id, shared);
        }
    }

    fn share_license_lists(
        &mut self,
        relationships: &[Relationship<'v>],
        components: &mut SbomComponents,
    ) -> Result<(), String> {
        for references in self.license_expression_refs.values_mut() {
            references.retain(|(_, target)| self.supplier_licenses.contains_key(target));
        }
        let mut package_licenses_by_ids: HashMap<Vec<&str>, Rc<PackageLicenses>> = HashMap::new();
        for (kind, licenses_of_packages) in [
            ("hasconcludedlicense", &mut self.concluded_licenses),
            ("hasdeclaredlicense", &mut self.declared_licenses),
        ] {
            let mut package_relationship_license_ids: HashMap<&str, Vec<&str>> = HashMap::new();
            for relationship in relationships.iter().filter(|found| found.kind == kind) {
                package_relationship_license_ids
                    .entry(relationship.from)
                    .or_default()
                    .extend(&relationship.targets);
            }
            for (package, mut license_ids) in package_relationship_license_ids {
                let mut known = HashSet::new();
                license_ids.retain(|id| known.insert(*id));
                let licenses = match package_licenses_by_ids.entry(license_ids) {
                    Entry::Occupied(entry) => Rc::clone(entry.get()),
                    Entry::Vacant(entry) => {
                        let license_ids = entry.key().clone();
                        let references = license_ids
                            .iter()
                            .filter_map(|id| self.license_expression_refs.get(id));
                        components.use_steps(references.map(Vec::len).sum())?;
                        Rc::clone(entry.insert(Rc::new(PackageLicenses {
                            license_ids,
                            text: OnceCell::new(),
                        })))
                    }
                };
                licenses_of_packages.insert(package, licenses);
            }
        }
        Ok(())
    }

    fn license_expression_with_texts(&self, license_ids: &[&'v str]) -> Option<String> {
        let licenses = license_ids.iter().filter_map(|id| {
            let license = self.licenses.get(id).copied();
            license.or_else(|| id.strip_prefix(LISTED_LICENSES))
        });
        let mut known_addresses = HashSet::new();
        let licenses = licenses.filter(|license| known_addresses.insert(license.as_ptr()));
        let expression = join_license_expressions(licenses)?;
        let references = license_ids
            .iter()
            .filter_map(|id| self.license_expression_refs.get(id));
        let texts = references.flatten().filter_map(|(reference, target)| {
            Some((*reference, &**self.supplier_licenses.get(target)?))
        });
        Some(append_license_ref_texts(expression, texts))
    }

    fn read_package(
        &self,
        package: &'v Value,
        id: Option<&'v str>,
    ) -> Result<SbomComponent, String> {
        let kind = match text(package, "primaryPurpose")? {
            Some("file") => ComponentKind::PackageOrFile,
            _ => ComponentKind::Package,
        };
        let license_text = |licenses: &HashMap<&str, Rc<PackageLicenses<'v>>>| {
            let licenses = licenses.get(id?)?;
            let text = licenses
                .text
                .get_or_init(|| self.license_expression_with_texts(&licenses.license_ids));
            text.clone()
        };
        let declared_license = license_text(&self.declared_licenses);
        let license = license_text(&self.concluded_licenses);
        let creators = one_or_many(field(package, "originatedBy")).iter();
        let creators = creators.chain(one_or_many(field(package, "suppliedBy")));
        let creators = creators
            .map(|creator| as_text(Some(creator), "originatedBy"))
            .collect::<Result<Vec<_>, String>>()?;
        let creators = creators.into_iter().flatten();
        let creators = creators.filter_map(|creator| self.creators.get(creator));

        let identifiers = external_identifiers(package)?;
        let identifier = |name: &str| {
            let mut values = identifiers.iter();
            let value = values.find(|(kind, _)| kind.eq_ignore_ascii_case(name));
            value.map(|(_, value)| *value)
        };
        let purl = text(package, "packageUrl")?.or_else(|| identifier("packageUrl"));
        let cpe = identifier("cpe23").or_else(|| identifier("cpe22"));
        let download = text(package, "downloadLocation")?.and_then(known_license);
        let source = external_reference(package, "sourceArtifact")?.or(download);
        Ok(SbomComponent {
            package: LockFilePackage {
                ecosystem: purl.and_then(purl_ecosystem),
                name: text(package, "name")?.unwrap_or_default().to_owned(),
                version: version_text(text(package, "packageVersion")?, kind).to_owned(),
                license: license.or_else(|| declared_license.clone()),
                declared_license,
                author: format_creator(creators, text(package, "homePage")?),
                repository: external_reference(package, "vcs")?.map(str::to_owned),
                source: source.map(str::to_owned),
                checksum: write_strongest_hash(hashes(package)?),
                purl: purl.map(str::to_owned),
                cpe: cpe.map(str::to_owned),
                ..LockFilePackage::default()
            },
            file: None,
            kind,
            is_development_only: false,
        })
    }
}

fn read_file(element: &Value, id: Option<&str>) -> Result<SbomComponent, String> {
    let path = text(element, "name")?.or(id).unwrap_or_default();
    let address = match external_reference(element, "binaryArtifact")? {
        Some(address) => Some(address),
        None => text(element, "binaryArtifact")?,
    };
    let mut file = PackageFile {
        path: path.to_owned(),
        sha512: sha512_digest(hashes(element)?),
        download_url: address.map(str::to_owned),
        ..PackageFile::default()
    };
    let purposes = one_or_many(field(element, "primaryPurpose")).iter();
    for purpose in purposes.chain(one_or_many(field(element, "additionalPurpose"))) {
        match as_text(Some(purpose), "additionalPurpose")? {
            Some("executable") => file.executable = true,
            Some("archive") => file.archive = true,
            Some("container") => file.structured = true,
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

fn hashes(element: &Value) -> Result<Vec<(&str, &str)>, String> {
    let mut hashes = Vec::new();
    for hash in as_list(field(element, "verifiedUsing"), "verifiedUsing")? {
        let algorithm = text(hash, "algorithm")?;
        if let (Some(algorithm), Some(digest)) = (algorithm, text(hash, "hashValue")?) {
            hashes.push((algorithm, digest));
        }
    }
    Ok(hashes)
}

fn external_identifiers(element: &Value) -> Result<Vec<(&str, &str)>, String> {
    let mut identifiers = Vec::new();
    for key in [
        "externalIdentifier",
        "externalIdentifiers",
        "externalIdentifers",
    ] {
        for identifier in as_list(field(element, key), key)? {
            let kind = text(identifier, "externalIdentifierType")?;
            if let (Some(kind), Some(value)) = (kind, text(identifier, "identifier")?) {
                identifiers.push((kind, value));
            }
        }
    }
    Ok(identifiers)
}

fn external_reference<'v>(element: &'v Value, kind: &str) -> Result<Option<&'v str>, String> {
    for reference in as_list(field(element, "externalRef"), "externalRef")? {
        let reference_type = text(reference, "externalRefType")?;
        if reference_type.is_some_and(|name| name.eq_ignore_ascii_case(kind))
            && let Some(address) = one_or_many(field(reference, "locator")).first()
        {
            return as_text(Some(address), "locator");
        }
    }
    Ok(None)
}
