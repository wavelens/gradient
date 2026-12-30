/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod address;
mod answers;
mod cyclonedx;
#[cfg(test)]
mod cyclonedx_spdx_compare_tests;
#[cfg(test)]
mod example_bom_tests;
mod input;
mod license;
mod lock_files;
mod matchable_package_identifiers;
mod merge;
mod model;
mod public_registry;
mod repository;
mod spdx;
mod stdlib_package;
mod uploaded_sbom;
mod writer_inputs;

pub use ::spdx::expression::Operator;
pub use address::{resolve_mirror_address, strip_secrets_from_address};
pub use answers::*;
pub use cyclonedx::write_cyclonedx_json;
pub use gradient_lockfile_reader::address::{source_address, strip_url_secrets};
pub use gradient_lockfile_reader::{KNOWN_LOCK_FILES, MAX_PACKAGES_PER_FILE, TOO_MANY_PACKAGES};
pub use input::*;
pub use license::{
    DETECTOR_REVISION, DetectedLicense, LicenseDetector, LicenseExpression, NixMetaLicense,
};
pub use lock_files::*;
pub use matchable_package_identifiers::escape_cpe_punctuation;
pub use merge::{
    CoveredEcosystems, DELIVERED_DOC_TEST_WEB_FILES_ECOSYSTEM, UNKNOWN_ECOSYSTEM,
    VENDORED_C_ECOSYSTEM, WEB_FILES_ECOSYSTEM, contact_from_answer, detect_lockfile_ecosystem,
    is_archive_file, is_non_product_folder, is_web_file, merge_sbom_inputs,
    registry_address_from_answer, repository_owner_and_path,
};
pub use model::*;
pub use public_registry::PublicRegistry;
pub use repository::source_matches_repository;
pub use spdx::write_spdx_3_json_ld;
pub use stdlib_package::standard_library_package;
pub use uploaded_sbom::{
    ProductNameVersion, SupplierSbom, read_uploaded_sbom, shorten_text_with_hash,
};
pub use writer_inputs::{
    DocumentFields, MAX_SBOM_FILE_TEXT_BYTE_COUNT, MAX_SBOM_PACKAGE_FILE_LINK_COUNT,
    SERVER_VERSION, SbomTooLargeError,
};
