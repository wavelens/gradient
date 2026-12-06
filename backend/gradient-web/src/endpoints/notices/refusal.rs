/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::refusal::{Refusal, RefusalStatus};

#[derive(Debug, thiserror::Error)]
pub(crate) enum NoticeRefusal {
    #[error("Title can't be empty.")]
    EmptyTitle,
    #[error("The title can have at most {max} characters.")]
    TitleTooLong { max: usize },
    #[error("The message can have at most {max} characters.")]
    MessageTooLong { max: usize },
    #[error("Set the end time later than the start time.")]
    EndNotAfterStart,
    #[error("Set the end time to a future date.")]
    EndInThePast,
    #[error("Sign in to manage notices.")]
    LoginRequired,
}

impl Refusal for NoticeRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::EmptyTitle
            | Self::TitleTooLong { .. }
            | Self::MessageTooLong { .. }
            | Self::EndNotAfterStart
            | Self::EndInThePast => RefusalStatus::BadRequest,
            Self::LoginRequired => RefusalStatus::Unauthorized,
        }
    }
}
