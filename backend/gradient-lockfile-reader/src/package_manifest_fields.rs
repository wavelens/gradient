/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use serde_json::Value;

use crate::text_document_fields::text_field;

pub fn npm_license(manifest: &Value) -> Option<String> {
    let license = manifest.get("license").and_then(join_licenses_with_or);
    license.or_else(|| join_licenses_with_or(manifest.get("licenses")?))
}

pub fn join_licenses_with_or(license: &Value) -> Option<String> {
    let name = |license: &Value| {
        let name = license.as_str().or_else(|| text_field(license, "type"));
        name.filter(|name| !name.is_empty()).map(str::to_owned)
    };
    match license {
        Value::Array(licenses) => {
            let names: Vec<String> = licenses.iter().filter_map(name).collect();
            (!names.is_empty()).then(|| names.join(" OR "))
        }
        license => name(license),
    }
}

pub fn format_author(person: &Value, address_field: &str) -> Option<String> {
    let name = text_field(person, "name");
    let contact = text_field(person, "email").or_else(|| text_field(person, address_field));
    match (name, contact) {
        (Some(name), Some(contact)) => Some(format!("{name} <{contact}>")),
        (name, contact) => name.or(contact).map(str::to_owned),
    }
}
