/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod lock_files_to_read;
mod locked_input_sources;
mod package_manifest_fields;
#[cfg(test)]
mod tests;
mod text;
mod text_lock_guessing;
mod vendored_package_provenance;

pub(crate) use lock_files_to_read::downloaded_package_ecosystem;
pub use lock_files_to_read::{is_in_third_party_package, lock_files_to_read};
pub use locked_input_sources::read_locked_input_sources;
pub use package_manifest_fields::{
    PackageLicenseAuthorRepository, license_and_author_from_manifest,
};
pub use text::{ColumnSeparator, LockColumn, TextLockFile};
pub use text_lock_guessing::guess_text_lock_file;
pub use vendored_package_provenance::{
    is_license_file, is_license_or_manifest, is_package_manifest, join_vendored_sources_to_packages,
};

use std::fmt;

use crate::input::LockFileReadResult;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockFileReadError {
    Failed(String),
    TimedOut(String),
    RunInterrupted(String),
    CompileStartFailed(String),
}

impl LockFileReadError {
    pub fn is_server_cause(&self) -> bool {
        matches!(self, Self::RunInterrupted(_) | Self::CompileStartFailed(_))
    }
}

impl fmt::Display for LockFileReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Failed(text)
        | Self::TimedOut(text)
        | Self::RunInterrupted(text)
        | Self::CompileStartFailed(text)) = self;
        formatter.write_str(text)
    }
}

impl std::error::Error for LockFileReadError {}

impl From<String> for LockFileReadError {
    fn from(text: String) -> Self {
        Self::Failed(text)
    }
}

pub trait LockFileParser: Send + Sync {
    fn parse(&self, file_name: &str, bytes: &[u8])
    -> Result<LockFileReadResult, LockFileReadError>;
}
