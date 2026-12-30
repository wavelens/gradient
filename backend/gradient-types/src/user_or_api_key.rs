/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::{ApiId, MEvaluation, UserId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserOrApiKey {
    User(UserId),
    ApiKey(ApiId),
}

impl UserOrApiKey {
    pub fn from_evaluation(evaluation: &MEvaluation) -> Option<Self> {
        evaluation
            .started_by
            .map(Self::User)
            .or(evaluation.started_by_api_key_id.map(Self::ApiKey))
    }

    pub fn split_into_ids(user_or_api_key: Option<Self>) -> (Option<UserId>, Option<ApiId>) {
        match user_or_api_key {
            Some(Self::User(user)) => (Some(user), None),
            Some(Self::ApiKey(key)) => (None, Some(key)),
            None => (None, None),
        }
    }
}
