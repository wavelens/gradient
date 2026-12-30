/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SignatureCheckFailure {
    #[error("The key has to have the format `name:base64` with an Ed25519 public key of 32 bytes.")]
    InvalidKey,
    #[error("The signature file is corrupt. Put a 64-byte Ed25519 signature in `name:base64`.")]
    DamagedSignature,
    #[error("The SBOM signature came from key '{signature_key}', not from key '{key}'.")]
    OtherKeyName { signature_key: String, key: String },
    #[error(
        "The file does not match its signature. The file changed after signing, or another key with the name '{key}' signed it."
    )]
    FileDoesNotMatch { key: String },
}

pub fn verify_file_signature(
    file: &[u8],
    signature: &[u8],
    public_key: &str,
) -> Result<String, SignatureCheckFailure> {
    let (key, key_bytes) =
        parse_named_base64_bytes(public_key).ok_or(SignatureCheckFailure::InvalidKey)?;
    let verifying_key =
        VerifyingKey::from_bytes(&key_bytes).map_err(|_| SignatureCheckFailure::InvalidKey)?;
    let (signature_key, signature_bytes) = std::str::from_utf8(signature)
        .ok()
        .and_then(parse_named_base64_bytes)
        .ok_or(SignatureCheckFailure::DamagedSignature)?;
    if signature_key != key {
        return Err(SignatureCheckFailure::OtherKeyName { signature_key, key });
    }
    match verifying_key.verify_strict(file, &Signature::from_bytes(&signature_bytes)) {
        Ok(()) => Ok(key),
        Err(_) => Err(SignatureCheckFailure::FileDoesNotMatch { key }),
    }
}

fn parse_named_base64_bytes<const LENGTH: usize>(text: &str) -> Option<(String, [u8; LENGTH])> {
    let (name, encoded) = text.trim().rsplit_once(':')?;
    let bytes = STANDARD.decode(encoded).ok()?.try_into().ok()?;
    (!name.is_empty()).then(|| (name.to_owned(), bytes))
}
