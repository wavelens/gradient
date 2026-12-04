/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::refusal::{Refusal, RefusalStatus};

#[derive(Debug, thiserror::Error)]
pub(crate) enum ChannelDownloadRefusal {
    #[error("Authentication required to read the channel of this task")]
    AuthenticationRequired,
    #[error("This task does not publish a Nix channel")]
    NotAChannelTask,
    #[error(
        "Channel updates don't exist yet. The channel can proceed after a successful first evaluation of the channel branch."
    )]
    NoUpdateYet,
    #[error(
        "Retention removed the tarball of this channel update. Download the current channel instead."
    )]
    TarballRemoved,
}

impl Refusal for ChannelDownloadRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::AuthenticationRequired => RefusalStatus::Unauthorized,
            Self::NotAChannelTask | Self::NoUpdateYet => RefusalStatus::NotFound,
            Self::TarballRemoved => RefusalStatus::Gone,
        }
    }
}
