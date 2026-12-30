/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#[cfg(test)]
pub(crate) mod tests;

use std::collections::HashMap;

use percent_encoding::utf8_percent_encode;
use serde_json::{Value, json};

use crate::LicenseExpression;
use crate::address::{PURL_ENCODED, is_email_address};
use crate::model::{BillOfMaterials, CreatorContact, CustomLicense, Manufacturer, PackageOrFile};
use crate::writer_inputs::{
    DependencyList, DocumentFields, DocumentFile, DocumentPackages, ListCompleteness, SBOM_WRITER,
    SbomTooLargeError, WrittenPackage, file_uri, percent_encode_uri, security_txt_url,
};

const SPDX_3_0_1_CONTEXT_URL: &str = "https://spdx.org/rdf/3.0.1/spdx-context.jsonld";
const CREATION_ID: &str = "_:creation";
const NO_DEPENDENCY_ELEMENT_ADDRESS: &str = "https://spdx.org/rdf/3.0.1/terms/Core/NoneElement";
const NO_ASSERTION_ELEMENT_ADDRESS: &str =
    "https://spdx.org/rdf/3.0.1/terms/Core/NoAssertionElement";
const BSI_SOFTWARE_ADDITIONAL_PURPOSE_COMMENT: &str =
    "software_additionalPurpose field is used to indicate the properties of BSI TR-03183-2";
const PACKAGE_NEEDED_NOT_DELIVERED_COMMENT: &str =
    "Needed by the product, but not delivered with it.";
const BUILD_ONLY_PACKAGE_COMMENT: &str =
    "Used only to build the product, not needed at runtime and not delivered with it.";

pub fn write_spdx_3_json_ld(
    bom: &BillOfMaterials,
    fields: &DocumentFields,
) -> Result<Vec<u8>, SbomTooLargeError> {
    let document = DocumentPackages::new(bom)?;
    let sbom_id = format!("urn:uuid:{}#{}", fields.serial, fields.document_version);
    let mut elements = ElementCollector::new(sbom_id.clone());
    let sbom_creator = elements.add_creator_company(bom.manufacturer.as_ref());
    let sbom_tool = elements.make_element_id("sbom-tool", "1");
    let tool = json!({"name": format!("{SBOM_WRITER} {}", fields.server_version)});
    elements.add_element("Tool", &sbom_tool, tool);
    elements.add_non_spdx_license_elements(&bom.custom_licenses);
    let main = elements.add_package_tree(&document, bom.manufacturer.as_ref());

    let element_ids: Vec<Value> = elements
        .elements
        .iter()
        .map(|element| element["spdxId"].clone())
        .collect();
    let mut sbom = json!({
        "type": "software_Sbom",
        "spdxId": sbom_id,
        "creationInfo": CREATION_ID,
        "software_sbomType": ["build"],
        "rootElement": [main],
    });
    sbom["element"] = element_ids.into();
    if let Some(comment) = sbom_comment(document.is_complete, fields) {
        sbom["comment"] = comment.into();
    }
    let mut graph = vec![
        json!({
            "type": "CreationInfo",
            "@id": CREATION_ID,
            "specVersion": "3.0.1",
            "created": fields.created_utc(),
            "createdBy": [sbom_creator],
            "createdUsing": [sbom_tool],
        }),
        json!({
            "type": "SpdxDocument",
            "spdxId": elements.make_element_id("document", "spdx"),
            "creationInfo": CREATION_ID,
            "profileConformance": ["core", "software", "simpleLicensing"],
            "rootElement": [sbom_id],
        }),
        sbom,
    ];
    graph.append(&mut elements.elements);
    let mut written = json!({"@context": SPDX_3_0_1_CONTEXT_URL});
    written["@graph"] = graph.into();
    Ok(written.to_string().into_bytes())
}

fn sbom_comment(is_complete: bool, fields: &DocumentFields) -> Option<String> {
    let mut lines = Vec::new();
    if fields.draft {
        lines.push("This SBOM is a draft.".to_owned());
    }
    if !is_complete {
        lines.push("This SBOM has missing values or packages.".to_owned());
    }
    if let Some(reason) = &fields.reason_for_missing {
        lines.push(format!("Reason for missing values: {reason}"));
    }
    if let Some(reason) = &fields.exchange_reason {
        lines.push(format!("Reason for the exchanged build: {reason}"));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

struct ElementCollector {
    sbom_id: String,
    elements: Vec<Value>,
    creator_ids: HashMap<CreatorContact, String>,
    license_ids: HashMap<LicenseExpression, String>,
    license_text_ids: HashMap<String, String>,
}

impl ElementCollector {
    fn new(sbom_id: String) -> Self {
        Self {
            sbom_id,
            elements: Vec::new(),
            creator_ids: HashMap::new(),
            license_ids: HashMap::new(),
            license_text_ids: HashMap::new(),
        }
    }

    fn make_element_id(&self, kind: &str, name: &str) -> String {
        let name = utf8_percent_encode(name, PURL_ENCODED);
        format!("{}/{kind}/{name}", self.sbom_id)
    }

    fn add_element(&mut self, element_type: &str, id: &str, mut element: Value) {
        element["type"] = element_type.into();
        element["spdxId"] = id.into();
        element["creationInfo"] = CREATION_ID.into();
        self.elements.push(element);
    }

    fn add_creator_company(&mut self, manufacturer: Option<&Manufacturer>) -> String {
        let id = self.make_element_id("sbom-creator", "1");
        match manufacturer {
            Some(Manufacturer { name, contact, .. }) => {
                let identifier = external_identifier_entry("urlScheme", contact);
                let company = json!({"name": name, "externalIdentifier": [identifier]});
                self.add_element("Organization", &id, company);
            }
            None => self.add_element("SoftwareAgent", &id, json!({"name": SBOM_WRITER})),
        }
        id
    }

    fn add_package_creator(&mut self, creator: &CreatorContact) -> String {
        if let Some(id) = self.creator_ids.get(creator) {
            return id.clone();
        }
        let mut id = self.make_element_id("creator", &creator.email_or_url);
        let identifier = external_identifier_entry("other", &creator.email_or_url);
        let mut organization = json!({"externalIdentifier": [identifier]});
        if let Some(name) = &creator.name {
            id = format!("{id}/{}", utf8_percent_encode(name, PURL_ENCODED));
            organization["name"] = name.as_str().into();
        }
        self.add_element("Organization", &id, organization);
        self.creator_ids.insert(creator.clone(), id.clone());
        id
    }

    fn add_non_spdx_license_elements(&mut self, licenses: &[CustomLicense]) {
        for license in licenses {
            if self.license_text_ids.contains_key(&license.license_ref) {
                continue;
            }
            let id = self.make_element_id("license-text", &license.license_ref);
            let text = json!({
                "name": license.name,
                "simplelicensing_licenseText": license.text,
            });
            self.add_element("simplelicensing_SimpleLicensingText", &id, text);
            self.license_text_ids
                .insert(license.license_ref.clone(), id);
        }
    }

    fn add_license_expression_once(&mut self, expression: &LicenseExpression) -> String {
        if let Some(id) = self.license_ids.get(expression) {
            return id.clone();
        }
        let text = expression.to_string();
        let id = self.make_element_id("license", &text);
        let mut references = expression.license_ref_ids();
        references.sort_unstable();
        references.dedup();
        let license_texts: Vec<Value> = references
            .into_iter()
            .filter_map(|reference| {
                let id = self.license_text_ids.get(reference)?;
                Some(json!({"type": "DictionaryEntry", "key": reference, "value": id}))
            })
            .collect();
        let mut license = json!({"simplelicensing_licenseExpression": text});
        if !license_texts.is_empty() {
            license["simplelicensing_customIdToUri"] = license_texts.into();
        }
        self.add_element("simplelicensing_LicenseExpression", &id, license);
        self.license_ids.insert(expression.clone(), id.clone());
        id
    }

    fn add_package_tree(
        &mut self,
        document: &DocumentPackages<'_>,
        manufacturer: Option<&Manufacturer>,
    ) -> String {
        let ids: Vec<String> = document
            .packages
            .iter()
            .map(|package| self.make_element_id("package", &package.id))
            .collect();
        for (position, written) in document.packages.iter().enumerate() {
            let security_txt = security_txt_url(manufacturer.filter(|_| position == document.main));
            self.add_package(written, &ids[position], security_txt.as_deref());
            self.add_depends_on(&ids[position], &written.dependencies, &ids);
            let build_only = written.dependencies.build_only_packages.iter().copied();
            if position != document.main {
                self.add_build_only_dependency(&ids[position], build_only, &ids);
            }
            let files: Vec<Value> = written
                .files
                .iter()
                .map(|file| {
                    let id = self.add_file(&written.package, file);
                    self.add_depends_on(&id, &file.dependencies, &ids);
                    id.into()
                })
                .collect();
            if !files.is_empty() {
                self.add_relationship(
                    &ids[position],
                    "hasDistributionArtifact",
                    files,
                    completeness_word(written.files_completeness),
                );
            }
        }
        let build_only = (0..document.packages.len())
            .filter(|&position| document.packages[position].package.build_only);
        self.add_build_only_dependency(&ids[document.main], build_only, &ids);
        ids[document.main].clone()
    }

    fn add_build_only_dependency(
        &mut self,
        from: &str,
        build_only: impl Iterator<Item = usize>,
        package_ids: &[String],
    ) {
        let to: Vec<Value> = build_only
            .map(|position| package_ids[position].as_str().into())
            .collect();
        if to.is_empty() {
            return;
        }
        let start = from.strip_prefix(&self.sbom_id).unwrap_or(from);
        let id = format!("{}/buildDependsOn{start}", self.sbom_id);
        let mut element = json!({
            "from": from,
            "relationshipType": "dependsOn",
            "scope": "build",
            "completeness": "noAssertion",
        });
        element["to"] = to.into();
        self.add_element("LifecycleScopedRelationship", &id, element);
    }

    fn add_package(&mut self, written: &WrittenPackage<'_>, id: &str, security_txt: Option<&str>) {
        let package = written.package.as_ref();
        let mut element = json!({"name": package.name.value});
        if let Some(version) = &package.version {
            element["software_packageVersion"] = version.value.as_str().into();
        }
        if let Some(creator) = &package.creator {
            element["originatedBy"] = json!([self.add_package_creator(&creator.value)]);
        }
        let purl = package.purl.as_deref().map(|purl| ("packageUrl", purl));
        let cpe = package.cpe.as_deref().map(|cpe| {
            let is_old_syntax = cpe.starts_with("cpe:/");
            (if is_old_syntax { "cpe22" } else { "cpe23" }, cpe)
        });
        let identifiers: Vec<Value> = purl
            .into_iter()
            .chain(cpe)
            .map(|(kind, identifier)| {
                json!({
                    "type": "ExternalIdentifier",
                    "externalIdentifierType": kind,
                    "identifier": identifier,
                })
            })
            .collect();
        if !identifiers.is_empty() {
            element["externalIdentifier"] = identifiers.into();
        }
        if let Some(url) = security_txt {
            element["externalRef"] = build_external_ref("securityOther", url);
        }
        if !package.delivered {
            element["comment"] = match package.build_only {
                true => BUILD_ONLY_PACKAGE_COMMENT.into(),
                false => PACKAGE_NEEDED_NOT_DELIVERED_COMMENT.into(),
            };
        }
        self.add_element("software_Package", id, element);
        self.add_package_license_relationships(id, package);
        if let Some(source_url) = &package.source_url {
            self.add_source_package(written, id, source_url);
        }
    }

    fn add_source_package(
        &mut self,
        written: &WrittenPackage<'_>,
        package_id: &str,
        source_url: &str,
    ) {
        let id = self.make_element_id("source", &written.id);
        let source = json!({
            "name": written.package.name.value,
            "software_primaryPurpose": "source",
            "externalRef": build_external_ref("sourceArtifact", &percent_encode_uri(source_url)),
        });
        self.add_element("software_Package", &id, source);
        self.add_relationship(&id, "generates", vec![package_id.into()], "complete");
    }

    fn add_file(&mut self, package: &PackageOrFile, written: &DocumentFile<'_>) -> String {
        let file = written.file;
        let purposes: Vec<&str> = [
            (file.executable, "executable"),
            (file.archive, "archive"),
            (file.structured, "container"),
            (!file.structured, "firmware"),
        ]
        .into_iter()
        .filter_map(|(applies, purpose)| applies.then_some(purpose))
        .collect();
        let mut element = json!({
            "name": written.name,
            "software_additionalPurpose": purposes,
            "comment": BSI_SOFTWARE_ADDITIONAL_PURPOSE_COMMENT,
        });
        if let Some(creator) = &package.creator {
            element["originatedBy"] = json!([self.add_package_creator(&creator.value)]);
        }
        if let Some(sha512) = &file.sha512 {
            element["verifiedUsing"] =
                json!([{"type": "Hash", "algorithm": "sha512", "hashValue": sha512}]);
        }
        if let Some(address) = file_uri(file) {
            element["externalRef"] = build_external_ref("binaryArtifact", &address);
        }
        let id = self.make_element_id("file", &written.id);
        self.add_element("software_File", &id, element);
        self.add_package_license_relationships(&id, package);
        id
    }

    fn add_package_license_relationships(&mut self, from: &str, package: &PackageOrFile) {
        let concluded = package.license.as_ref().map(|license| &license.value);
        let licenses = [
            ("hasConcludedLicense", concluded),
            ("hasDeclaredLicense", package.declared_license.as_ref()),
        ];
        for (relationship, license) in licenses {
            if let Some(license) = license {
                let id = self.add_license_expression_once(license);
                self.add_relationship(from, relationship, vec![id.into()], "complete");
            }
        }
    }

    fn add_depends_on(&mut self, from: &str, list: &DependencyList, package_ids: &[String]) {
        let mut needed: Vec<Value> = list
            .packages
            .iter()
            .map(|&position| package_ids[position].as_str().into())
            .collect();
        if needed.is_empty() {
            let without_packages = match list.completeness {
                ListCompleteness::Complete => NO_DEPENDENCY_ELEMENT_ADDRESS,
                ListCompleteness::Incomplete | ListCompleteness::Unknown => {
                    NO_ASSERTION_ELEMENT_ADDRESS
                }
            };
            needed.push(without_packages.into());
        }
        let completeness = completeness_word(list.completeness);
        self.add_relationship(from, "dependsOn", needed, completeness);
    }

    fn add_relationship(
        &mut self,
        from: &str,
        relationship: &str,
        to: Vec<Value>,
        completeness: &str,
    ) {
        let start = from.strip_prefix(&self.sbom_id).unwrap_or(from);
        let id = format!("{}/{relationship}{start}", self.sbom_id);
        let mut element = json!({
            "from": from,
            "relationshipType": relationship,
            "completeness": completeness,
        });
        element["to"] = to.into();
        self.add_element("Relationship", &id, element);
    }
}

fn completeness_word(completeness: ListCompleteness) -> &'static str {
    match completeness {
        ListCompleteness::Complete => "complete",
        ListCompleteness::Incomplete => "incomplete",
        ListCompleteness::Unknown => "noAssertion",
    }
}

fn external_identifier_entry(type_of_url: &str, contact: &str) -> Value {
    let (kind, identifier) = match is_email_address(contact) {
        true => ("email", contact.to_owned()),
        false => (type_of_url, percent_encode_uri(contact)),
    };
    json!({
        "type": "ExternalIdentifier",
        "externalIdentifierType": kind,
        "identifier": identifier,
    })
}

fn build_external_ref(kind: &str, address: &str) -> Value {
    json!([{"type": "ExternalRef", "externalRefType": kind, "locator": [address]}])
}
