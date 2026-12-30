/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_api_types::TextLockReadSettings;
use gradient_sbom::{
    LockFileParser as _, TextLockFile, contact_from_answer, registry_address_from_answer,
};
use gradient_wire::constants::RESERVED_PATTERN_PREFIX;

pub const MAX_NAME_CHARS: usize = 200;
const MAX_FILE_PATTERN_CHARS: usize = 255;
const LICENSE_REF_PREFIX: &str = "LicenseRef-";
const MAX_LICENSE_TEXT_CHARS: usize = 200_000;
const MAX_SETTINGS_CHARS: usize = 10_000;
const BYTES_PER_MIB: usize = 1024 * 1024;
pub const MAX_LOCK_FILE_READER_WASM_BYTES: usize = 10 * BYTES_PER_MIB;
const WASM_HEADER: &[u8] = b"\0asm";

#[derive(Debug, thiserror::Error)]
pub enum SbomCheckError {
    #[error("{0} must not be empty")]
    EmptyField(&'static str),
    #[error("{field} can have at most {max} characters")]
    FieldTooLong { field: &'static str, max: usize },
    #[error("{0} can't contain control characters such as line breaks")]
    ControlCharacter(&'static str),
    #[error("{0} can't contain NUL characters")]
    NulCharacter(&'static str),
    #[error(
        "The license id needs to start with LicenseRef- followed by letters, digits, dots and hyphens and can have at most {MAX_NAME_CHARS} characters"
    )]
    InvalidLicenseRef,
    #[error("{0}")]
    InvalidReaderSettings(String),
    #[error(
        "A file pattern is a file name without folders, with at most {MAX_FILE_PATTERN_CHARS} characters. Use * for any characters."
    )]
    InvalidFilePattern,
    #[error("{0} needs an email address or a website address such as https://example.com")]
    InvalidContact(&'static str),
    #[error(
        "{0} is the address of a package registry. Enter the address of the person or organization."
    )]
    ContactIsPackageRegistry(&'static str),
    #[error(
        "A program for a lock file reader can have at most {limit} MiB",
        limit = MAX_LOCK_FILE_READER_WASM_BYTES / BYTES_PER_MIB
    )]
    ProgramTooLarge,
    #[error("The program for the lock file reader isn't a compiled WebAssembly module")]
    NotWebAssembly,
    #[error(
        "A PGP private key is in this text. Enter only a public key with the prefix -----BEGIN PGP PUBLIC KEY BLOCK-----. Gradient doesn't store private keys."
    )]
    PrivateKeyInsteadOfPublicKey,
    #[error(
        "Paste exactly one complete block of PGP public key, from -----BEGIN PGP PUBLIC KEY BLOCK----- to -----END PGP PUBLIC KEY BLOCK-----. Add no other text around it."
    )]
    NotOneValidPgpPublicKey,
    #[error("A PGP public key can have at most 64 KiB")]
    KeyTooLarge,
}

pub fn check_name(field: &'static str, text: &str) -> Result<String, SbomCheckError> {
    check_request_text(field, text, MAX_NAME_CHARS)
}

pub fn check_request_text(
    field: &'static str,
    text: &str,
    max: usize,
) -> Result<String, SbomCheckError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(SbomCheckError::EmptyField(field));
    }
    if text.contains(char::is_control) {
        return Err(SbomCheckError::ControlCharacter(field));
    }
    if text.chars().count() > max {
        return Err(SbomCheckError::FieldTooLong { field, max });
    }
    Ok(text.to_owned())
}

pub fn check_contact(field: &'static str, text: &str) -> Result<String, SbomCheckError> {
    let text = check_name(field, text)?;
    let text = text.into();
    if registry_address_from_answer(&text).is_some() {
        return Err(SbomCheckError::ContactIsPackageRegistry(field));
    }
    contact_from_answer(&text)
        .map(|contact| contact.email_or_url)
        .ok_or(SbomCheckError::InvalidContact(field))
}

pub fn check_file_pattern(pattern: &str) -> Result<String, SbomCheckError> {
    let pattern = pattern.trim();
    let is_allowed = !matches!(pattern, "" | "." | "..")
        && pattern.chars().count() <= MAX_FILE_PATTERN_CHARS
        && !pattern.contains(['/', '\\'])
        && !pattern.contains(char::is_control)
        && pattern.chars().any(|character| character != '*')
        && !pattern.to_lowercase().starts_with(RESERVED_PATTERN_PREFIX);
    if is_allowed {
        Ok(pattern.to_owned())
    } else {
        Err(SbomCheckError::InvalidFilePattern)
    }
}

pub fn check_license_ref(license_ref: &str) -> Result<String, SbomCheckError> {
    let id = license_ref.trim();
    let is_id_character =
        |character: char| character.is_ascii_alphanumeric() || matches!(character, '-' | '.');
    let is_valid = id.len() <= MAX_NAME_CHARS
        && id
            .strip_prefix(LICENSE_REF_PREFIX)
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(is_id_character));
    if is_valid {
        Ok(id.to_owned())
    } else {
        Err(SbomCheckError::InvalidLicenseRef)
    }
}

pub fn check_license_text(text: String) -> Result<String, SbomCheckError> {
    let field = "The license text";
    if text.trim().is_empty() {
        return Err(SbomCheckError::EmptyField(field));
    }
    if text.contains('\0') {
        return Err(SbomCheckError::NulCharacter(field));
    }
    if text.chars().count() > MAX_LICENSE_TEXT_CHARS {
        let max = MAX_LICENSE_TEXT_CHARS;
        return Err(SbomCheckError::FieldTooLong { field, max });
    }
    Ok(text)
}

pub fn check_pname(pname: Option<&str>) -> Result<Option<String>, SbomCheckError> {
    pname
        .map(|pname| check_name("The package name", pname))
        .transpose()
}

pub fn reader_settings_to_sbom(
    settings: &TextLockReadSettings,
) -> Result<TextLockFile, SbomCheckError> {
    let invalid =
        |error: serde_json::Error| SbomCheckError::InvalidReaderSettings(error.to_string());
    let json = serde_json::to_string(settings).map_err(invalid)?;
    if json.contains("\\u0000") {
        return Err(SbomCheckError::NulCharacter("The settings"));
    }
    if json.chars().count() > MAX_SETTINGS_CHARS {
        let (field, max) = ("The settings", MAX_SETTINGS_CHARS);
        return Err(SbomCheckError::FieldTooLong { field, max });
    }
    serde_json::from_str(&json).map_err(invalid)
}

pub fn validate_reader_settings_json(
    settings: Option<&TextLockReadSettings>,
) -> Result<Option<serde_json::Value>, SbomCheckError> {
    let Some(settings) = settings else {
        return Ok(None);
    };
    let parser = reader_settings_to_sbom(settings)?;
    parser
        .parse("", b"")
        .map_err(|error| SbomCheckError::InvalidReaderSettings(error.to_string()))?;
    serde_json::to_value(settings)
        .map(Some)
        .map_err(|error| SbomCheckError::InvalidReaderSettings(error.to_string()))
}

pub fn check_wasm_program_size_and_header(program: &[u8]) -> Result<(), SbomCheckError> {
    if program.len() > MAX_LOCK_FILE_READER_WASM_BYTES {
        return Err(SbomCheckError::ProgramTooLarge);
    }
    if !program.starts_with(WASM_HEADER) {
        return Err(SbomCheckError::NotWebAssembly);
    }
    Ok(())
}
