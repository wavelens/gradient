/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_api_types::ReleaseState;
use gradient_db::sbom::settings_checks::SbomCheckError;
use gradient_db::sbom::settings_reads::MAX_SBOM_ENTRIES_PER_KIND;

use crate::refusal::{Change, Refusal, RefusalStatus, SharedRefusal};
use crate::resource::Resource;

pub(crate) const MAX_LOOKUP_PACKAGES: usize = 1000;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SbomRefusal {
    #[error("{}", not_ready_message(.0))]
    NotReady(ReleaseState),
    #[error("Other users changed answers for the same packages. Try again.")]
    AnswersChangedConcurrently,
    #[error("Failed to read the upload: {reason}")]
    UploadUnreadable { reason: String },
    #[error("The upload needs the field \"{0}\"")]
    UploadFieldMissing(&'static str),
    #[error("The field \"{0}\" of the upload is too large")]
    UploadFieldTooLarge(&'static str),
    #[error("The upload field \"{0}\" needs a valid id")]
    UploadFieldInvalidId(&'static str),
    #[error("{0}")]
    FileUnreadable(String),
    #[error(
        "This request can't contain an SBOM file. Upload the file to `/releases/{{release}}/uploaded-contents`."
    )]
    UploadedSbomInAnswers,
    #[error("The admin turned off the license lookup")]
    LicenseLookupTurnedOff,
    #[error("Send between 1 and {MAX_LOOKUP_PACKAGES} packages")]
    LookupPackageCount,
    #[error("A project can have at most {MAX_SBOM_ENTRIES_PER_KIND} of these entries")]
    TooManyEntries,
    #[error("The project already has the license {0}")]
    LicenseExists(String),
    #[error("Answers for these packages use the license: {0}. Change them first.")]
    LicenseInUse(String),
    #[error("Already read by \"{0}\"")]
    ReaderExists(String),
    #[error("{0}")]
    ServerRefusedProgram(String),
    #[error("Send either settings or a program to the lock file reader. Don't send both.")]
    SettingsAndProgramSent,
    #[error("The project already has settings for files named {0}")]
    FilePatternExists(String),
    #[error(
        "The project can't write to the cache {0}. Select a cache with write access to sign SBOMs."
    )]
    SigningCacheNotWritable(String),
}

impl Refusal for SbomRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::NotReady(_)
            | Self::AnswersChangedConcurrently
            | Self::TooManyEntries
            | Self::LicenseExists(_)
            | Self::LicenseInUse(_)
            | Self::ReaderExists(_)
            | Self::FilePatternExists(_) => RefusalStatus::Conflict,
            Self::LicenseLookupTurnedOff => RefusalStatus::Forbidden,
            _ => RefusalStatus::BadRequest,
        }
    }
}

impl Refusal for SbomCheckError {
    fn status(&self) -> RefusalStatus {
        RefusalStatus::BadRequest
    }
}

fn not_ready_message(state: &ReleaseState) -> String {
    match state {
        ReleaseState::NoFinishedBuild => "This release has no finished build yet".to_owned(),
        ReleaseState::BuildRemoved => {
            "A cleanup deleted the build for this release. The server can't read those packages anymore.".to_owned()
        }
        ReleaseState::Waiting { .. } | ReleaseState::Ready { .. } => {
            "No worker has loaded the packages of this release. A worker must load them first."
                .to_owned()
        }
        ReleaseState::Reading { done, total } => {
            format!("Packages for this release haven't finished loading ({done} of {total})")
        }
        ReleaseState::Failed { message, .. } => {
            format!("Failed to read packages for this release: {message}")
        }
    }
}

pub(crate) fn refuse_managed_change(
    managed: bool,
    change: Change,
    resource: Resource,
) -> Result<(), SharedRefusal> {
    if managed {
        Err(SharedRefusal::StateManaged(change, resource))
    } else {
        Ok(())
    }
}
