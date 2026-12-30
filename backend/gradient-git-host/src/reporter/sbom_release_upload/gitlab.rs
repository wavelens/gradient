/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde::de::IgnoredAny;
use url::Url;

use super::{
    SbomUploadError, UploadFailureReason, encode_url_part, ensure_repository_visible,
    release_page_url, sha256_hex,
};
use crate::client::{HostClient, HostError};
use crate::pr::gitlab::project_path;

const ATTACH_FILES_PERMISSION: &str = "api scope and the Developer role";
const SBOM_PACKAGE_NAME: &str = "sbom";

#[derive(Deserialize)]
struct GitlabRelease {
    #[serde(rename = "_links")]
    links: Option<GitlabReleaseAddresses>,
}

#[derive(Deserialize)]
struct GitlabReleaseAddresses {
    #[serde(rename = "self")]
    page: Option<String>,
}

#[derive(Deserialize)]
struct GitlabReleaseLink {
    id: i64,
    name: String,
    url: String,
}

#[derive(Deserialize)]
struct GitlabPackage {
    id: i64,
    name: String,
    version: Option<String>,
}

#[derive(Deserialize)]
struct GitlabPackageFile {
    id: i64,
    file_name: String,
    file_sha256: Option<String>,
}

/// GitLab releases contain links instead of files. The files go to the generic package registry. Download addresses of package files always point to the newest file with the same name and those addresses stay unchanged.
pub(in crate::reporter) async fn attach(
    client: &HostClient,
    owner: &str,
    repo: &str,
    tag: &str,
    files: &[(String, Vec<u8>)],
    files_to_delete: &[String],
) -> Result<Option<Url>, SbomUploadError> {
    let project = project_path(owner, repo);
    let release_path = format!("{project}/releases/{}", encode_url_part(tag));
    let release: Option<GitlabRelease> = client
        .get_json_optional(&release_path)
        .await
        .map_err(host_error)?;
    let Some(release) = release else {
        ensure_repository_visible(client, &project, ATTACH_FILES_PERMISSION).await?;
        return Ok(None);
    };
    let version = package_version_from_tag(tag);
    let stored = list_package_files(client, &project, &version).await?;
    let package_path = format!(
        "{project}/packages/generic/{SBOM_PACKAGE_NAME}/{}",
        encode_url_part(&version)
    );
    let links_path = format!("{release_path}/assets/links");
    for (name, content) in files {
        let file_path = format!("{package_path}/{}", encode_url_part(name));
        let newest = (stored.iter())
            .filter(|file| file.file_name == *name)
            .max_by_key(|file| file.id);
        let digest = newest.and_then(|file| file.file_sha256.as_deref());
        if digest != Some(sha256_hex(content).as_str()) {
            let _: IgnoredAny = client
                .send_file_json(Method::PUT, &file_path, content.to_vec())
                .await
                .map_err(|error| upload_error(error, name))?;
        }
        ensure_release_link(client, &links_path, name, &client.api_url(&file_path)).await?;
    }
    if !files_to_delete.is_empty() {
        for link in list_links(client, &links_path).await? {
            if files_to_delete.contains(&link.name) {
                delete_link(client, &links_path, link.id).await?;
            }
        }
    }
    let page = release.links.and_then(|links| links.page);
    Ok(Some(release_page_url(client, page.as_deref())))
}

async fn list_package_files(
    client: &HostClient,
    project: &str,
    version: &str,
) -> Result<Vec<GitlabPackageFile>, SbomUploadError> {
    let packages: Vec<GitlabPackage> = client
        .get_all_pages(&format!(
            "{project}/packages?package_type=generic&package_name={SBOM_PACKAGE_NAME}&package_version={}",
            encode_url_part(version)
        ))
        .await
        .map_err(|error| upload_error(error, SBOM_PACKAGE_NAME))?;
    let mut files = Vec::new();
    for package in packages {
        if package.name == SBOM_PACKAGE_NAME && package.version.as_deref() == Some(version) {
            let path = format!("{project}/packages/{}/package_files", package.id);
            let of_package: Vec<GitlabPackageFile> =
                client.get_all_pages(&path).await.map_err(host_error)?;
            files.extend(of_package);
        }
    }
    Ok(files)
}

async fn list_links(
    client: &HostClient,
    links_path: &str,
) -> Result<Vec<GitlabReleaseLink>, SbomUploadError> {
    client.get_all_pages(links_path).await.map_err(host_error)
}

async fn ensure_release_link(
    client: &HostClient,
    links_path: &str,
    name: &str,
    address: &str,
) -> Result<(), SbomUploadError> {
    let find = async || -> Result<Option<GitlabReleaseLink>, SbomUploadError> {
        let links = list_links(client, links_path).await?;
        Ok(links.into_iter().find(|link| link.name == name))
    };
    let body = serde_json::json!({ "name": name, "url": address, "link_type": "other" });
    match find().await? {
        Some(link) if link.url == address => Ok(()),
        Some(link) => client
            .put(&format!("{links_path}/{}", link.id), &body)
            .await
            .map_err(host_error),
        None => match client.post(links_path, &body).await {
            Err(error) if error.status() == Some(StatusCode::BAD_REQUEST) => {
                let is_there = find().await?.is_some_and(|link| link.url == address);
                is_there.then_some(()).ok_or_else(|| host_error(error))
            }
            other => other.map_err(host_error),
        },
    }
}

async fn delete_link(
    client: &HostClient,
    links_path: &str,
    link: i64,
) -> Result<(), SbomUploadError> {
    match client.delete(&format!("{links_path}/{link}")).await {
        Err(error) if error.status() == Some(StatusCode::NOT_FOUND) => Ok(()),
        other => other.map_err(host_error),
    }
}

fn package_version_from_tag(tag: &str) -> String {
    let is_allowed = |character: char| {
        character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '+' | '-')
    };
    let mut version = tag.replace(|character: char| !is_allowed(character), "-");
    while version.contains("..") {
        version = version.replace("..", ".-");
    }
    if version == tag {
        return version;
    }
    let hash = sha256_hex(tag.as_bytes());
    format!("{version}-{}", &hash[..8])
}

fn host_error(error: HostError) -> SbomUploadError {
    SbomUploadError::from_host_error(error, ATTACH_FILES_PERMISSION)
}

fn upload_error(error: HostError, name: &str) -> SbomUploadError {
    let error = host_error(error);
    let reason = match error.status() {
        Some(StatusCode::PAYLOAD_TOO_LARGE) => UploadFailureReason::FileTooLarge(name.to_owned()),
        Some(StatusCode::BAD_REQUEST) if error.answer_contains("too large") => {
            UploadFailureReason::FileTooLarge(name.to_owned())
        }
        Some(StatusCode::BAD_REQUEST) if error.answer_contains("Duplicate package") => {
            UploadFailureReason::DuplicateFilesRefused
        }
        Some(StatusCode::NOT_FOUND) => {
            UploadFailureReason::FeatureTurnedOff("the package registry")
        }
        _ => return error,
    };
    error.with_reason(reason)
}

#[cfg(test)]
mod attach_tests;
