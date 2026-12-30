/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;

const DIGEST_LENGTHS: [(&str, usize); 5] = [
    ("md5", 16),
    ("sha1", 20),
    ("sha256", 32),
    ("sha384", 48),
    ("sha512", 64),
];

fn digest_length(algorithm: &str) -> Option<usize> {
    let mut known = DIGEST_LENGTHS.iter();
    known
        .find(|(name, _)| *name == algorithm)
        .map(|(_, length)| *length)
}

pub fn integrity_to_hex(integrity: &str) -> Option<String> {
    let digests = integrity.split_whitespace().filter_map(|part| {
        let (algorithm, digest) = part.split('?').next()?.split_once('-')?;
        let length = digest_length(algorithm)?;
        let digest = BASE64_STANDARD.decode(digest).ok()?;
        (digest.len() == length).then_some((algorithm, digest))
    });
    let (algorithm, digest) = digests.max_by_key(|(_, digest)| digest.len())?;
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(format!("{algorithm}:{digest}"))
}

pub fn checksum_to_algorithm_hex(checksum: &str) -> Option<String> {
    let algorithm_of_length = || match checksum.len() {
        64 => Some("sha256"),
        96 => Some("sha384"),
        128 => Some("sha512"),
        _ => None,
    };
    parse_known_checksum(checksum)
        .or_else(|| format_checksum(algorithm_of_length()?, checksum))
        .or_else(|| integrity_to_hex(checksum))
}

pub fn parse_known_checksum(checksum: &str) -> Option<String> {
    let (algorithm, digest) = checksum.split_once(':')?;
    matches!(algorithm, "sha256" | "sha384" | "sha512")
        .then(|| format_checksum(algorithm, digest))
        .flatten()
}

pub fn format_checksum(algorithm: &str, digest: &str) -> Option<String> {
    let is_hex = Some(digest.len()) == digest_length(algorithm).map(|length| length * 2)
        && digest.bytes().all(|b| b.is_ascii_hexdigit());
    is_hex.then(|| format!("{algorithm}:{}", digest.to_ascii_lowercase()))
}
