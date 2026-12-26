/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use harmonia_store_content_address::{ContentAddress, make_store_path_from_ca};
use harmonia_store_path::{StoreDir, StorePath, StorePathSet};
use harmonia_utils_hash::{Hash, Sha256};

fn fingerprinted(
    kind: &str,
    refs: &StorePathSet,
    refers_to_itself: bool,
    digest: &Sha256,
    name: &str,
) -> anyhow::Result<StorePath> {
    let store_dir = StoreDir::default();
    let refs: String = refs
        .iter()
        .map(|r| format!(":{}", store_dir.display(r)))
        .collect();
    let own = if refers_to_itself { ":self" } else { "" };
    let fingerprint = format!("{kind}{refs}{own}:sha256:{digest:x}:{store_dir}:{name}");
    Ok(StorePath::from_hash(
        &Sha256::digest(fingerprint),
        name.parse()?,
    ))
}

pub fn path_for(name: &str, ca: &ContentAddress, refs: &StorePathSet) -> anyhow::Result<StorePath> {
    path_for_with_self_reference(name, ca, refs, false)
}

pub fn path_for_with_self_reference(
    name: &str,
    ca: &ContentAddress,
    other_refs: &StorePathSet,
    refers_to_itself: bool,
) -> anyhow::Result<StorePath> {
    match ca {
        ContentAddress::NixArchive(Hash::SHA256(digest)) if refers_to_itself => {
            fingerprinted("source", other_refs, true, digest, name)
        }
        _ if refers_to_itself => anyhow::bail!(
            "A store path can reference itself only with a recursive SHA-256 content address: {ca}"
        ),
        ContentAddress::Text(digest) => fingerprinted("text", other_refs, false, digest, name),
        ContentAddress::NixArchive(Hash::SHA256(digest)) => {
            fingerprinted("source", other_refs, false, digest, name)
        }
        other => Ok(make_store_path_from_ca(
            &StoreDir::default(),
            name.parse()?,
            *other,
        )),
    }
}
