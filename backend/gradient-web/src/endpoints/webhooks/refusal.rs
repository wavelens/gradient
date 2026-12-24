/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::handlers::{MAX_WEBHOOKS_PER_OWNER, MIN_TEST_DELIVERY_INTERVAL};
use crate::refusal::{Refusal, RefusalStatus};

#[derive(Debug, thiserror::Error)]
pub(crate) enum WebhookRefusal {
    #[error("{0}")]
    InvalidEventFilter(String),
    #[error("{0}")]
    InvalidUrl(String),
    #[error(
        "This owner already has {MAX_WEBHOOKS_PER_OWNER} webhooks, which is the maximum. Delete one first."
    )]
    OwnerWebhookLimitReached,
    #[error("The last test of this webhook was less than {} seconds ago. Try again later.", MIN_TEST_DELIVERY_INTERVAL.as_secs())]
    WebhookTestTooSoon,
    #[error(
        "This delivery can't be resent because the previous send already completed, a send is in progress, the delivery was deleted, or the webhook is inactive."
    )]
    FailedMessageNotResendable,
    #[error("login required")]
    LoginRequired,
}

impl Refusal for WebhookRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::InvalidEventFilter(_) | Self::InvalidUrl(_) => RefusalStatus::UnprocessableEntity,
            Self::OwnerWebhookLimitReached | Self::FailedMessageNotResendable => {
                RefusalStatus::Conflict
            }
            Self::WebhookTestTooSoon => RefusalStatus::TooManyRequests,
            Self::LoginRequired => RefusalStatus::Unauthorized,
        }
    }
}
