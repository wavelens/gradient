/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_lockfile_reader::checksum::checksum_to_algorithm_hex;
use gradient_lockfile_reader::package_list::version_or_empty;
use std::collections::HashSet;

use super::parsed_sbom::ComponentKind;
use super::shorten_sbom_text::{shorten_text_with_hash, text_exceeds_limit};
use crate::address::is_email_address;
use crate::license::is_unknown_license_ref;

const MAX_LICENSE_NAME_AND_TEXT_BYTES: usize = 4096;

#[derive(Debug)]
pub(super) struct NamedCreator<'t> {
    name: Option<String>,
    pub(super) email_or_url: Option<&'t str>,
}

impl<'t> NamedCreator<'t> {
    pub(super) fn new(
        name: Option<&'t str>,
        contacts: impl IntoIterator<Item = &'t str>,
    ) -> Option<Self> {
        let mut url = None;
        let mut email = None;
        for contact in contacts {
            let contact = contact.trim();
            let address = contact.strip_prefix("mailto:").unwrap_or(contact);
            if is_email_address(address) {
                email = email.or(Some(address));
            } else if is_web_address(contact) {
                url = url.or(Some(contact));
            }
        }
        let email_or_url = email.or(url);
        let name = name.map(remove_creator_name_chars);
        let name = name.filter(|name| !name.is_empty());
        (name.is_some() || email_or_url.is_some()).then_some(Self { name, email_or_url })
    }

    pub(super) fn from_text(text: &'t str, brackets: [char; 2]) -> Option<Self> {
        let [open, close] = brackets;
        let text = text.trim();
        let (name, contact) = match text.rsplit_once(open) {
            Some((name, contact)) if contact.ends_with(close) => {
                (name.trim(), contact.trim_end_matches(close))
            }
            _ if is_email_address(text) || is_web_address(text) => ("", text),
            _ => (text, ""),
        };
        Self::new(Some(name), [contact])
    }
}

fn remove_creator_name_chars(name: &str) -> String {
    name.replace(['<', '>', '"'], "").trim().to_owned()
}

fn is_web_address(text: &str) -> bool {
    !text_exceeds_limit(text) && (text.starts_with("https://") || text.starts_with("http://"))
}

pub(super) fn format_creator<'c, 't: 'c>(
    creators: impl IntoIterator<Item = &'c NamedCreator<'t>>,
    homepage: Option<&str>,
) -> Option<String> {
    let mut first_name = None;
    for creator in creators {
        if creator.email_or_url.is_some() {
            return format_name_and_contact(creator.name.as_deref(), creator.email_or_url);
        }
        first_name = first_name.or(creator.name.as_deref());
    }
    let homepage = homepage.filter(|homepage| is_web_address(homepage));
    format_name_and_contact(first_name, homepage)
}

fn format_name_and_contact(name: Option<&str>, contact: Option<&str>) -> Option<String> {
    match (name, contact) {
        (Some(name), Some(contact)) if name.contains(',') => {
            Some(format!("\"{name}\" <{contact}>"))
        }
        (Some(name), Some(contact)) => Some(format!("{name} <{contact}>")),
        (name, contact) => name.or(contact).map(str::to_owned),
    }
}

pub(super) fn version_text(version: Option<&str>, kind: ComponentKind) -> &str {
    let version = version_or_empty(version.unwrap_or_default());
    let is_hash_of_file = kind == ComponentKind::PackageOrFile && version.starts_with("sha256:");
    let is_placeholder = version == "NOASSERTION" || version.eq_ignore_ascii_case("unknown");
    if is_hash_of_file || is_placeholder {
        ""
    } else {
        version
    }
}

pub(super) fn known_license(license: &str) -> Option<&str> {
    let license = license.trim();
    (!matches!(license, "" | "NOASSERTION" | "NONE")).then_some(license)
}

pub(super) fn join_license_expressions<'t>(
    licenses: impl IntoIterator<Item = &'t str>,
) -> Option<String> {
    let mut known = HashSet::new();
    let licenses = licenses.into_iter().filter_map(known_license);
    let licenses: Vec<&str> = licenses.filter(|license| known.insert(*license)).collect();
    match licenses.as_slice() {
        [] => None,
        [license] => Some((*license).to_owned()),
        licenses => {
            let parts = licenses.iter().map(|license| {
                if license.contains([' ', '/']) {
                    format!("({license})")
                } else {
                    (*license).to_owned()
                }
            });
            Some(parts.collect::<Vec<_>>().join(" AND "))
        }
    }
}

pub(super) fn unlisted_license_ref_ids(expression: &str) -> impl Iterator<Item = &str> {
    expression
        .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '/'))
        .filter(|word| is_unknown_license_ref(word))
}

pub(super) fn write_reference_text(name: Option<&str>, text: Option<&str>) -> String {
    let name = name.and_then(known_license);
    let name = name.map_or(String::new(), |name| format!(": {name}"));
    let name_and_text = format!("{name}\n{}", text.unwrap_or_default());
    shorten_text_with_hash(name_and_text.trim_end(), MAX_LICENSE_NAME_AND_TEXT_BYTES)
}

pub(super) fn append_license_ref_texts<'t>(
    mut license: String,
    texts_by_reference: impl Iterator<Item = (&'t str, &'t str)>,
) -> String {
    let mut known = HashSet::new();
    let mut texts = String::new();
    for (reference, text) in texts_by_reference {
        if texts.len() > MAX_LICENSE_NAME_AND_TEXT_BYTES {
            break;
        }
        if known.insert(reference) {
            texts.push_str("\n\n");
            texts.push_str(reference);
            texts.push_str(text);
        }
    }
    license.push_str(&shorten_text_with_hash(
        &texts,
        MAX_LICENSE_NAME_AND_TEXT_BYTES,
    ));
    license
}

pub(super) fn write_strongest_hash<'t>(
    hashes: impl IntoIterator<Item = (&'t str, &'t str)>,
) -> Option<String> {
    let hashes = hashes.into_iter().filter_map(|(algorithm, digest)| {
        let algorithm = algorithm.replace('-', "").to_ascii_lowercase();
        matches!(&*algorithm, "sha256" | "sha384" | "sha512")
            .then(|| checksum_to_algorithm_hex(&format!("{algorithm}:{digest}")))
            .flatten()
    });
    hashes.max_by_key(String::len)
}

pub(super) fn sha512_digest<'t>(
    hashes: impl IntoIterator<Item = (&'t str, &'t str)>,
) -> Option<String> {
    let checksum = write_strongest_hash(hashes)?;
    checksum.strip_prefix("sha512:").map(str::to_owned)
}
