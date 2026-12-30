/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::Multipart;
use gradient_wire::constants::MAX_REPORTED_FILE_SIZE;
use tokio::sync::Semaphore;

use crate::endpoints::sbom_settings::refusal::SbomRefusal;
use crate::error::{WebError, WebResult};
use crate::refusal::SharedRefusal;
use crate::upload_body::upload_error_to_http;

const MAX_FIELD_BYTES: usize = 64 * 1024;
const MAX_FIELDS: usize = 8;
#[expect(
    clippy::cast_possible_truncation,
    reason = "7 MiB fit into every usize"
)]
const MAX_FILE_BYTES: usize = MAX_REPORTED_FILE_SIZE as usize;
pub(crate) const MAX_FORM_BYTES: usize = MAX_FILE_BYTES + 256 * 1024;

static UPLOAD_PARSE_SEMAPHORE: Semaphore = Semaphore::const_new(2);

pub(super) struct UploadForm {
    pub file_name: String,
    pub file: Bytes,
    pub fields: HashMap<&'static str, String>,
    pub other_form_parts: HashMap<&'static str, Bytes>,
}

impl UploadForm {
    pub(super) fn take_required(&mut self, name: &'static str) -> Result<String, SbomRefusal> {
        self.fields
            .remove(name)
            .filter(|text| !text.is_empty())
            .ok_or(SbomRefusal::UploadFieldMissing(name))
    }
}

pub(super) async fn read_upload_fields_and_file_with_size_limit(
    mut multipart: Multipart,
    names: &[&'static str],
    other_part_names: &[&'static str],
) -> WebResult<UploadForm> {
    let unreadable = |reason| SbomRefusal::UploadUnreadable { reason };
    let mut upload = None;
    let mut fields = HashMap::new();
    let mut other_form_parts = HashMap::new();
    for _ in 0..MAX_FIELDS {
        let next = multipart.next_field().await;
        let Some(field) = next.map_err(upload_error_to_http(unreadable))? else {
            break;
        };
        if field.name() == Some("file") {
            let file_name = field.file_name().unwrap_or_default().to_owned();
            let file = field.bytes().await;
            let file = file.map_err(upload_error_to_http(unreadable))?;
            if file.len() > MAX_FILE_BYTES {
                return Err(SharedRefusal::RequestBodyTooLarge.into());
            }
            upload = Some((file_name, file));
        } else if let Some(name) = names.iter().find(|name| Some(**name) == field.name()) {
            let text = field.text().await;
            let text = text.map_err(upload_error_to_http(unreadable))?;
            if text.len() > MAX_FIELD_BYTES {
                return Err(SbomRefusal::UploadFieldTooLarge(name).into());
            }
            fields.insert(*name, text);
        } else if let Some(name) = other_part_names
            .iter()
            .find(|name| Some(**name) == field.name())
        {
            let part = field.bytes().await;
            other_form_parts.insert(*name, part.map_err(upload_error_to_http(unreadable))?);
        }
    }
    let (file_name, file) = upload.ok_or(SbomRefusal::UploadFieldMissing("file"))?;
    Ok(UploadForm {
        file_name,
        file,
        fields,
        other_form_parts,
    })
}

pub(super) async fn parse_uploaded_file_blocking<T: Send + 'static>(
    parse: impl FnOnce() -> T + Send + 'static,
) -> WebResult<T> {
    let permit = UPLOAD_PARSE_SEMAPHORE.acquire().await;
    let permit = permit.map_err(|error| WebError::Internal(error.into()))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        parse()
    })
    .await
    .map_err(|error| WebError::Internal(error.into()))
}
