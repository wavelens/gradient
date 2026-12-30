/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_util::http_base_url::ValidatedHttpBaseUrl;
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use url::Url;

use super::{
    SbomUploadError, UploadFailureReason, encode_url_part, ensure_repository_visible, has_digest,
    release_page_url,
};
use crate::client::{HostClient, HostError};

const ATTACH_FILES_PERMISSION: &str = "Contents: write";
const TEMPORARY_UPLOAD_PREFIX: &str = "uploading-";

#[derive(Deserialize)]
struct GithubRelease {
    id: i64,
    html_url: Option<String>,
    #[serde(default)]
    immutable: bool,
}

#[derive(Deserialize)]
struct GithubAsset {
    id: i64,
    name: String,
    state: Option<String>,
    digest: Option<String>,
}

struct GitHubReleaseFiles<'a> {
    api: &'a HostClient,
    uploads: HostClient,
    releases_path: String,
    release: GithubRelease,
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
    let release: Option<GithubRelease> = client
        .get_json_optional(&format!("{releases_path}/tags/{}", encode_url_part(tag)))
        .await
        .map_err(read_error)?;
    let Some(release) = release else {
        let repository = format!("/repos/{owner}/{repo}");
        ensure_repository_visible(client, &repository, ATTACH_FILES_PERMISSION).await?;
        return Ok(None);
    };
    let page = release_page_url(client, release.html_url.as_deref());
    let target = GitHubReleaseFiles {
        api: client,
        uploads: client.with_base_url(uploads_base_url(client.validated_base_url())),
        releases_path,
        release,
    };
    for (name, content) in files {
        let first_try = target.ensure_release_asset(name, content).await;
        let is_name_taken =
            |error: &SbomUploadError| error.status() == Some(StatusCode::UNPROCESSABLE_ENTITY);
        match first_try {
            Err(error) if is_name_taken(&error) => {
                target.ensure_release_asset(name, content).await?;
            }
            other => other?,
        }
    }
    for name in files_to_delete {
        for asset in target.list_files().await? {
            if matches_release_file_name(name, &asset.name) {
                target.delete(asset.id).await?;
            }
        }
    }
    Ok(Some(page))
}

impl GitHubReleaseFiles<'_> {
    async fn list_files(&self) -> Result<Vec<GithubAsset>, SbomUploadError> {
        let path = format!("{}/{}/assets", self.releases_path, self.release.id);
        self.api.get_all_pages(&path).await.map_err(read_error)
    }

    /// GitHub does not allow two files with one name. The new file can go up under a temporary name first. Only then can the run delete the old file and rename the new one. A stopped run can leave a temporary file behind. The next run can find it and rename it.
    async fn ensure_release_asset(
        &self,
        name: &str,
        content: &[u8],
    ) -> Result<(), SbomUploadError> {
        let temporary_name = format!("{TEMPORARY_UPLOAD_PREFIX}{name}");
        let assets = self.list_files().await?;
        let uploaded = |wanted: &str| {
            assets.iter().find(|asset| {
                let is_uploaded = asset
                    .state
                    .as_deref()
                    .is_none_or(|state| state == "uploaded");
                is_uploaded && matches_release_file_name(wanted, &asset.name)
            })
        };
        let has_final_name = uploaded(name);
        let current = has_final_name.or_else(|| uploaded(&temporary_name));
        let is_current = |asset: &&GithubAsset| Some(asset.id) == current.map(|asset| asset.id);
        let leftovers = assets.iter().filter(|asset| {
            let is_ours = matches_release_file_name(name, &asset.name)
                || matches_release_file_name(&temporary_name, &asset.name);
            is_ours && !is_current(asset)
        });
        let is_equal = current.is_some_and(|asset| has_digest(asset.digest.as_deref(), content));
        if self.release.immutable && !(is_equal && has_final_name.is_some()) {
            return Err(SbomUploadError::without_source(
                UploadFailureReason::ReleaseIsImmutable,
            ));
        }
        for leftover in leftovers {
            self.delete(leftover.id).await?;
        }
        let Some(current) = current else {
            self.upload(name, content).await?;
            return Ok(());
        };
        if has_final_name.is_none() {
            self.rename(current.id, name).await?;
        }
        if is_equal {
            return Ok(());
        }
        let new = self.upload(&temporary_name, content).await?;
        self.delete(current.id).await?;
        self.rename(new.id, name).await
    }

    async fn upload(&self, name: &str, content: &[u8]) -> Result<GithubAsset, SbomUploadError> {
        let path = format!(
            "{}/{}/assets?name={}",
            self.releases_path,
            self.release.id,
            encode_url_part(name)
        );
        let sent = self
            .uploads
            .send_file_json(Method::POST, &path, content.to_vec());
        sent.await.map_err(|error| {
            let is_too_large = error.status() == Some(StatusCode::PAYLOAD_TOO_LARGE);
            let error = write_error(error);
            if is_too_large {
                return error.with_reason(UploadFailureReason::FileTooLarge(name.to_owned()));
            }
            error
        })
    }

    async fn rename(&self, asset: i64, name: &str) -> Result<(), SbomUploadError> {
        let path = format!("{}/assets/{asset}", self.releases_path);
        let body = serde_json::json!({ "name": name });
        self.api.patch(&path, &body).await.map_err(write_error)
    }

    async fn delete(&self, asset: i64) -> Result<(), SbomUploadError> {
        let path = format!("{}/assets/{asset}", self.releases_path);
        match self.api.delete(&path).await {
            Err(error) if error.status() == Some(StatusCode::NOT_FOUND) => Ok(()),
            other => other.map_err(write_error),
        }
    }
}

fn read_error(error: HostError) -> SbomUploadError {
    SbomUploadError::from_host_error(error, ATTACH_FILES_PERMISSION)
}

fn write_error(error: HostError) -> SbomUploadError {
    let error = read_error(error);
    if error.status() == Some(StatusCode::NOT_FOUND) {
        return error.with_reason(UploadFailureReason::WriteNotFound(ATTACH_FILES_PERMISSION));
    }
    error
}

fn uploads_base_url(api: &ValidatedHttpBaseUrl) -> ValidatedHttpBaseUrl {
    let api_url = api.as_str();
    let uploads = match (
        api_url.strip_suffix("/api/v3"),
        api_url.strip_prefix("https://api."),
    ) {
        (Some(host), _) => Some(format!("{host}/api/uploads")),
        (None, Some(host)) if host == "github.com" || host.ends_with(".ghe.com") => {
            Some(format!("https://uploads.{host}"))
        }
        _ => None,
    };
    uploads
        .and_then(|uploads| uploads.parse().ok())
        .unwrap_or_else(|| api.clone())
}

fn matches_release_file_name(wanted: &str, on_github: &str) -> bool {
    let is_kept =
        |character: char| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-');
    wanted.len() == on_github.len()
        && wanted
            .chars()
            .zip(on_github.chars())
            .all(|(ours, theirs)| ours == theirs || (!is_kept(ours) && theirs == '.'))
}

#[cfg(test)]
mod attach_tests;
