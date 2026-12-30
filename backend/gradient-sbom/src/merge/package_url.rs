/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use percent_encoding::utf8_percent_encode;

use crate::address::PURL_ENCODED;
use crate::matchable_package_identifiers::PURL_ECOSYSTEMS;

pub(super) fn build_package_url(
    ecosystem: Option<&str>,
    name: &str,
    version: Option<&str>,
    github_repository: Option<&(String, String)>,
) -> String {
    let ecosystem = ecosystem.filter(|name| PURL_ECOSYSTEMS.contains(name));
    let package = match (ecosystem, github_repository) {
        (Some("pypi"), _) => format!(
            "pypi/{}",
            encode_package_name_parts(&normalize_package_name(name))
        ),
        (Some(ecosystem), _) => format!("{ecosystem}/{}", encode_package_name_parts(name)),
        (None, Some((owner, repository))) => {
            format!(
                "github/{}/{}",
                percent_encode_part(owner),
                percent_encode_part(repository)
            )
        }
        (None, None) => format!("generic/{}", percent_encode_part(name)),
    };
    match version {
        Some(version) => format!("pkg:{package}@{}", percent_encode_part(version)),
        None => format!("pkg:{package}"),
    }
}

fn percent_encode_part(text: &str) -> String {
    utf8_percent_encode(text, PURL_ENCODED).to_string()
}

fn encode_package_name_parts(name: &str) -> String {
    name.split('/')
        .map(percent_encode_part)
        .collect::<Vec<_>>()
        .join("/")
}

fn normalize_package_name(name: &str) -> String {
    name.to_lowercase().replace(['_', '.'], "-")
}
