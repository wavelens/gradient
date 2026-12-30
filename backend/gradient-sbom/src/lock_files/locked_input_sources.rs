/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;

use harmonia_store_content_address::{ContentAddress, make_store_path_from_ca};
use harmonia_store_path::StoreDir;
use harmonia_utils_hash::fmt::SRI;
use harmonia_utils_hash::{Algorithm, Hash, HashView as _};
use percent_encoding::percent_decode_str;
use serde_json::Value;

use gradient_lockfile_reader::address::{source_address, strip_url_secrets};
use gradient_lockfile_reader::text_document_fields::{parse_json, table_field, text_field};

pub fn read_locked_input_sources(flake_lock: &[u8]) -> BTreeMap<String, String> {
    let lock = std::str::from_utf8(flake_lock)
        .ok()
        .and_then(|text| parse_json(text).ok())
        .unwrap_or_default();
    table_field(&lock, "nodes")
        .filter_map(|(_, node)| {
            let locked = node.get("locked")?;
            let path = store_path_from_nar_hash(text_field(locked, "narHash")?)?;
            Some((path, public_source_address(locked)?))
        })
        .collect()
}

fn store_path_from_nar_hash(nar_hash: &str) -> Option<String> {
    let hash = nar_hash.parse::<SRI<Hash>>().ok()?.into_hash();
    if hash.algorithm() != Algorithm::SHA256 {
        return None;
    }
    let store = StoreDir::default();
    let address = ContentAddress::NixArchive(hash);
    let path = make_store_path_from_ca(&store, "source".parse().ok()?, address);
    Some(store.display(&path).to_string())
}

fn public_source_address(locked: &Value) -> Option<String> {
    let default_host = match text_field(locked, "type")? {
        "github" => "github.com",
        "gitlab" => "gitlab.com",
        "sourcehut" => "git.sr.ht",
        "git" => {
            let commit = text_field(locked, "rev")?;
            return source_address(text_field(locked, "url")?, commit);
        }
        "tarball" | "file" => return strip_url_secrets(text_field(locked, "url")?),
        _ => return None,
    };
    let host = text_field(locked, "host").unwrap_or(default_host);
    let owner = percent_decode_str(text_field(locked, "owner")?).decode_utf8_lossy();
    let repository = text_field(locked, "repo")?;
    source_address(
        &format!("https://{host}/{owner}/{repository}"),
        text_field(locked, "rev")?,
    )
}
