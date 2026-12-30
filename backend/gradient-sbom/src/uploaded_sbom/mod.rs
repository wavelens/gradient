/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod cyclonedx;
mod json_fields;
mod package_text;
mod parsed_sbom;
mod shorten_sbom_text;
mod spdx2;
mod spdx3;
#[cfg(test)]
mod tests;
mod xml_to_json;

use serde_json::Value;
use shorten_sbom_text::shorten_long_texts;
pub use shorten_sbom_text::shorten_text_with_hash;

use crate::address::is_plain_text;
use crate::input::LockFileReadResult;
use gradient_lockfile_reader::text_document_fields::parse_json;
use gradient_lockfile_reader::utf8_text;

const MAX_NAME_LENGTH: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductNameVersion {
    pub name: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SupplierSbom {
    pub product: Option<ProductNameVersion>,
    pub contents: LockFileReadResult,
}

pub fn read_uploaded_sbom(file_name: &str, bytes: &[u8]) -> Result<SupplierSbom, String> {
    read_sbom(bytes).map_err(|reason| {
        let name = file_name.rsplit(['/', '\\']).next().unwrap_or(file_name);
        let name = name.chars().filter(|character| !character.is_control());
        let name: String = name.take(MAX_NAME_LENGTH).collect();
        format!(
            "{reason}. File {name} needs to be JSON or XML CycloneDX 1.4 or later, or JSON SPDX 2.3 or 3.0."
        )
    })
}

fn read_sbom(bytes: &[u8]) -> Result<SupplierSbom, String> {
    let text = utf8_text(bytes)?;
    if text.trim_start().starts_with('<') {
        let mut bom = xml_to_json::cyclonedx_xml_to_json(text)?;
        shorten_long_texts(&mut bom);
        return read_supported_cyclonedx(&bom);
    }
    let mut document: Value = parse_json(text)?;
    shorten_long_texts(&mut document);
    let spdx_version = document.get("spdxVersion").and_then(Value::as_str);
    if document.get("bomFormat").and_then(Value::as_str) == Some("CycloneDX") {
        read_supported_cyclonedx(&document)
    } else if spdx_version == Some("SPDX-2.3") {
        spdx2::read_spdx2(&document)
    } else if let Some(version) = spdx_version {
        Err(unsupported_format(version))
    } else if document.get("@graph").is_some() {
        match spdx3_version(&document) {
            Some(version) if version == "3.0" || version.starts_with("3.0.") => {
                spdx3::read_spdx3(&document)
            }
            version => Err(unsupported_format(&format!(
                "SPDX {}",
                version.unwrap_or_default()
            ))),
        }
    } else {
        Err("the file is no SBOM".to_owned())
    }
}

fn read_supported_cyclonedx(bom: &Value) -> Result<SupplierSbom, String> {
    let version = bom.get("specVersion").and_then(Value::as_str);
    let version = version.unwrap_or_default();
    let minor = version.strip_prefix("1.").map(str::parse::<u32>);
    if matches!(minor, Some(Ok(4..))) {
        cyclonedx::read_cyclonedx(bom)
    } else {
        Err(unsupported_format(&format!("CycloneDX {version}")))
    }
}

fn spdx3_version(document: &Value) -> Option<&str> {
    let elements = document.get("@graph")?.as_array()?.iter();
    let mut versions = elements.filter_map(|element| element.get("specVersion")?.as_str());
    versions.next().or_else(|| {
        let context = document.get("@context")?.as_str()?;
        context
            .strip_prefix("https://spdx.org/rdf/")?
            .split('/')
            .next()
    })
}

fn unsupported_format(found: &str) -> String {
    let found: String = found.trim().chars().take(MAX_NAME_LENGTH).collect();
    format!("the file is in the format {found}")
}

fn purl_ecosystem(purl: &str) -> Option<String> {
    let ecosystem = purl.strip_prefix("pkg:")?.split_once('/')?.0;
    let is_usable =
        is_plain_text(ecosystem) && !matches!(ecosystem, "bitbucket" | "generic" | "github");
    is_usable.then(|| ecosystem.to_ascii_lowercase())
}
