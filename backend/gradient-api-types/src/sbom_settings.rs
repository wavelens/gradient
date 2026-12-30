/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ManufacturerResponse {
    pub name: Option<String>,
    pub contact: Option<String>,
    pub security_contact: Option<String>,
    /// PGP public key as armored text. Customers encrypt reports about vulnerabilities with this key.
    pub report_encryption_key: Option<String>,
    /// Name of the cache whose key signs published SBOMs.
    pub signing_cache: Option<String>,
    pub managed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ManufacturerRequest {
    #[serde(
        default,
        deserialize_with = "crate::deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub contact: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub security_contact: Option<Option<String>>,
    /// PGP public key as armored text. Customers encrypt reports about vulnerabilities with this key.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub report_encryption_key: Option<Option<String>>,
    /// The name of the cache that the project can write to. Use `null` to delete the cache. Change the name only with the `manageProjectSettings` permission.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub signing_cache: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ProjectLicense {
    pub id: CustomLicenseId,
    pub license_ref: String,
    pub name: String,
    pub text: String,
    pub managed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CustomLicenseCreateRequest {
    /// `LicenseRef-` followed by letters, digits, dots and hyphens, for example `LicenseRef-Acme-Commercial`.
    pub license_ref: String,
    pub name: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChangeCustomLicenseRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct LockFileParser {
    /// Null for a reader that ships with the server.
    pub id: Option<LockFileParserId>,
    pub name: String,
    pub file_pattern: String,
    pub pname: Option<String>,
    /// How to read the file. Null for a program and for a reader that reads no packages. Files of a reader without both are questions of the release.
    pub settings: Option<TextLockReadSettings>,
    /// True if a WebAssembly program can read the file.
    pub is_wasm: bool,
    /// The reason for a compilation refusal from the server for the program of this reader. Null when the program can compile, or when no release needed the program since the last start of the server.
    pub compile_refusal_reason: Option<String>,
    /// `true` for a reader that is bundled with the server. Nobody can change it. Project readers with the same file name replace it.
    pub built_in: bool,
    pub managed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckLockFileParserRequest {
    /// A WebAssembly program in base64 form, up to 10 MiB. See the SBOM guide for the functions that need export.
    pub wasm: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ReadableFileNamesResponse {
    /// File names that the program can read, as patterns with `*`. Empty if the program does not export `file_names`.
    pub file_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateLockFileParserRequest {
    pub name: String,
    /// File name such as `custom.lock`, or a pattern with `*` such as `*.lock`.
    pub file_pattern: String,
    /// Use this reader only for files of the package with this name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<TextLockReadSettings>,
    /// A WebAssembly program in base64 form, up to 10 MiB. The reader can read a file instead of `settings`. See the SBOM guide for the functions that need export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasm: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChangeLockFileParserRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_pattern: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub pname: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<TextLockReadSettings>,
    /// A WebAssembly program in base64 form, up to 10 MiB. The reader can read a file instead of `settings`. See the SBOM guide for the functions that need export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasm: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ProjectFilePattern {
    pub file_pattern: String,
    pub executable: bool,
    pub archive: bool,
    pub managed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateFilePatternRequest {
    /// File name, or a pattern with `*` such as `*.rom`. Files with a pattern that is neither executable nor archive count as neither.
    pub file_pattern: String,
    #[serde(default)]
    pub executable: bool,
    #[serde(default)]
    pub archive: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FilePatternUpdateRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<bool>,
}
