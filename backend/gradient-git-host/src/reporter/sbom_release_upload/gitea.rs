/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use reqwest::StatusCode;
use serde::Deserialize;
use serde::de::IgnoredAny;
use url::Url;

use super::{
    SbomUploadError, UploadFailureReason, encode_url_part, ensure_repository_visible, has_digest,
    release_page_url,
};
use crate::client::{HostClient, HostError};

const ATTACH_FILES_PERMISSION: &str = "write:repository";

#[derive(Deserialize)]
struct GiteaRelease {
    id: i64,
    html_url: Option<String>,
    #[serde(default)]
    draft: bool,
}

#[derive(Deserialize)]
struct GiteaAttachment {
    id: i64,
    name: String,
    digest: Option<String>,
}

pub(in crate::reporter) async fn attach(
    client: &HostClient,
    owner: &str,
    repo: &str,
    tag: &str,
    files: &[(String, Vec<u8>)],
    files_to_delete: &[String],
) -> Result<Option<Url>, SbomUploadError> {
    let releases_path = format!("/repos/{owner}/{repo}/releases");
    let release: Option<GiteaRelease> = client
        .get_json_optional(&format!("{releases_path}/tags/{}", encode_url_part(tag)))
        .await
        .map_err(host_error)?;
    let Some(release) = release else {
        let repository = format!("/repos/{owner}/{repo}");
        ensure_repository_visible(client, &repository, ATTACH_FILES_PERMISSION).await?;
        return Ok(None);
    };
    if release.draft {
        return Ok(None);
    }
    let files_path = format!("{releases_path}/{}/assets", release.id);
    for (name, content) in files {
        ensure_release_asset(client, &files_path, name, content).await?;
    }
    for name in files_to_delete {
        for signature in list_attachments(client, &files_path, name).await? {
            delete(client, &files_path, signature.id).await?;
        }
    }
    Ok(Some(release_page_url(client, release.html_url.as_deref())))
}

/// Gitea can store several files with one name. Upload the new file first. Then remove every file with a lower id. So two concurrent uploads still leave exactly one file.
async fn ensure_release_asset(
    client: &HostClient,
    files_path: &str,
    name: &str,
    content: &[u8],
) -> Result<(), SbomUploadError> {
    let newest_first = async || -> Result<Vec<GiteaAttachment>, SbomUploadError> {
        let mut attachments = list_attachments(client, files_path, name).await?;
        attachments.sort_by_key(|attachment| std::cmp::Reverse(attachment.id));
        Ok(attachments)
    };
    let mut attachments = newest_first().await?;
    let newest = attachments.first();
    if newest.is_none_or(|newest| !has_digest(newest.digest.as_deref(), content)) {
        let _: IgnoredAny = client
            .post_file_json(
                &format!("{files_path}?name={}", encode_url_part(name)),
                "attachment",
                name,
                content.to_vec(),
            )
            .await
            .map_err(|error| upload_error(error, name))?;
        attachments = newest_first().await?;
    }
    for older in attachments.iter().skip(1) {
        delete(client, files_path, older.id).await?;
    }
    Ok(())
}

async fn list_attachments(
    client: &HostClient,
    files_path: &str,
    name: &str,
) -> Result<Vec<GiteaAttachment>, SbomUploadError> {
    let attachments: Vec<GiteaAttachment> =
        client.get_json(files_path).await.map_err(host_error)?;
    Ok(attachments
        .into_iter()
        .filter(|attachment| attachment.name == name)
        .collect())
}

async fn delete(
    client: &HostClient,
    files_path: &str,
    attachment: i64,
) -> Result<(), SbomUploadError> {
    match client.delete(&format!("{files_path}/{attachment}")).await {
        Err(error) if error.status() == Some(StatusCode::NOT_FOUND) => Ok(()),
        other => other.map_err(host_error),
    }
}

fn host_error(error: HostError) -> SbomUploadError {
    SbomUploadError::from_host_error(error, ATTACH_FILES_PERMISSION)
}

fn upload_error(error: HostError, name: &str) -> SbomUploadError {
    let error = host_error(error);
    let reason = match error.status() {
        Some(StatusCode::PAYLOAD_TOO_LARGE) => UploadFailureReason::FileTooLarge(name.to_owned()),
        Some(StatusCode::BAD_REQUEST) => UploadFailureReason::FileTypeRefused(name.to_owned()),
        Some(StatusCode::NOT_FOUND) if error.answer_contains("not enabled") => {
            UploadFailureReason::FeatureTurnedOff("attachments")
        }
        _ => return error,
    };
    error.with_reason(reason)
}

#[cfg(test)]
mod attach_tests;
