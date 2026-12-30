/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::{ErrorCode, WebError};
pub use gradient_api_types::index_and_display_names::*;
use serde::{Deserialize, Deserializer, de::Error};
use utoipa::IntoParams;

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct NameAvailabilityQuery {
    #[serde(deserialize_with = "deserialize_name_with_max_length")]
    #[param(max_length = 64)]
    pub name: String,
}

fn deserialize_name_with_max_length<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let name = String::deserialize(deserializer)?;
    if name.chars().count() > MAX_SLUG_NAME_CHARACTER_COUNT {
        return Err(D::Error::custom(
            IndexOrDisplayNameValidationError::SlugNameTooLong,
        ));
    }
    Ok(name)
}

impl From<NameError> for WebError {
    fn from(err: NameError) -> Self {
        match err {
            NameError::Index { subject } => {
                Self::BadRequest(ErrorCode::INVALID_NAME, format!("Invalid {subject}"))
            }
            NameError::Display { label, reason } => {
                Self::BadRequest(ErrorCode::BAD_REQUEST, format!("Invalid {label}: {reason}"))
            }
        }
    }
}
