/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub(super) mod gitea;
pub(super) mod github;
pub(super) mod gitlab;

use std::fmt;

use reqwest::StatusCode;
use serde::de::IgnoredAny;
use sha2::{Digest, Sha256};
use url::Url;

use crate::client::{HostClient, HostError};

#[derive(Debug)]
pub struct SbomUploadError {
    pub reason: UploadFailureReason,
    source: Option<Box<HostError>>,
}

impl fmt::Display for SbomUploadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.reason.fmt(f)
    }
}

impl std::error::Error for SbomUploadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        let source = self.source.as_deref()?;
        Some(source)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UploadFailureReason {
    #[error("The Git host rejected the token for this connection. Check the token.")]
    TokenRefused,
    #[error("The connection to the Git host has no permission to attach files. It needs: {0}.")]
    MissingPermission(&'static str),
    #[error(
        "The Git host didn't find the release or one of its files during the upload. Either the connection has no permission to attach files (it needs: {0}) or the release was deleted."
    )]
    WriteNotFound(&'static str),
    #[error(
        "The Git host shows no such repository to this connection. Check the address of the task and the access of the connection to the repository."
    )]
    RepositoryNotFound,
    #[error("The Git host rejected {0} because the file is too large.")]
    FileTooLarge(String),
    #[error(
        "The Git host doesn't allow the file type of {0} on releases. An admin of the Git host can allow it."
    )]
    FileTypeRefused(String),
    #[error("This release is immutable on GitHub. Its files can't change.")]
    ReleaseIsImmutable,
    #[error(
        "GitLab refused a second package file with the same name. Turn on Allow duplicates for generic packages in the group settings."
    )]
    DuplicateFilesRefused,
    #[error("The Git host has {0} turned off for this repository.")]
    FeatureTurnedOff(&'static str),
    #[error("The Git host answered with status {0}.")]
    OtherStatus(StatusCode),
    #[error("The Git host didn't answer.")]
    NoAnswer,
}

impl SbomUploadError {
    fn without_source(reason: UploadFailureReason) -> Self {
        Self {
            reason,
            source: None,
        }
    }

    fn from_host_error(error: HostError, permission: &'static str) -> Self {
        let reason = match error.status() {
            Some(StatusCode::UNAUTHORIZED) => UploadFailureReason::TokenRefused,
            Some(_) if error.is_token_access_refused() => {
                UploadFailureReason::MissingPermission(permission)
            }
            Some(status) => UploadFailureReason::OtherStatus(status),
            None => UploadFailureReason::NoAnswer,
        };
        Self {
            reason,
            source: Some(Box::new(error)),
        }
    }

    fn with_reason(self, reason: UploadFailureReason) -> Self {
        Self { reason, ..self }
    }

    fn status(&self) -> Option<StatusCode> {
        self.source.as_deref().and_then(HostError::status)
    }

    fn answer_contains(&self, text: &str) -> bool {
        (self.source.as_deref()).is_some_and(|error| error.body_start().contains(text))
    }
}

fn sha256_hex(content: &[u8]) -> String {
    hex::encode(Sha256::digest(content))
}

fn encode_url_part(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

fn has_digest(digest: Option<&str>, content: &[u8]) -> bool {
    digest
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .is_some_and(|digest| digest.eq_ignore_ascii_case(&sha256_hex(content)))
}

async fn ensure_repository_visible(
    client: &HostClient,
    repository_path: &str,
    permission: &'static str,
) -> Result<(), SbomUploadError> {
    let repository: Option<IgnoredAny> = client
        .get_json_optional(repository_path)
        .await
        .map_err(|error| SbomUploadError::from_host_error(error, permission))?;
    let not_found = || SbomUploadError::without_source(UploadFailureReason::RepositoryNotFound);
    repository.map(|_| ()).ok_or_else(not_found)
}

fn release_page_url(client: &HostClient, address: Option<&str>) -> Url {
    let is_web = |url: &Url| matches!(url.scheme(), "http" | "https");
    address
        .and_then(|address| Url::parse(address).ok())
        .filter(is_web)
        .unwrap_or_else(|| {
            Url::parse(client.base_url()).expect("A validated base URL is a valid URL.")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) const CYCLONEDX_NAME: &str = "app-1.0.cdx.json";
    pub(super) const SPDX_NAME: &str = "app-1.0.spdx.json";

    pub(super) fn sbom_files(content: &str) -> Vec<(String, Vec<u8>)> {
        [CYCLONEDX_NAME, SPDX_NAME]
            .map(|name| (name.to_owned(), format!("{name} {content}").into_bytes()))
            .to_vec()
    }

    pub(super) fn signed_sbom_files(content: &str) -> Vec<(String, Vec<u8>)> {
        sbom_files(content)
            .into_iter()
            .flat_map(|(name, file)| {
                let signature = (format!("{name}.sig"), format!("key:{content}").into_bytes());
                [(name, file), signature]
            })
            .collect()
    }

    pub(super) fn sbom_signature_file_names() -> Vec<String> {
        [CYCLONEDX_NAME, SPDX_NAME]
            .map(|name| format!("{name}.sig"))
            .to_vec()
    }

    pub(super) fn content_of(files: &[(String, Vec<u8>)], name: &str) -> Option<Vec<u8>> {
        let file = files.iter().find(|(listed, _)| listed == name);
        file.map(|(_, content)| content.clone())
    }

    #[test]
    fn only_web_addresses_become_the_release_link() {
        let base_url = "https://git.example.com".parse().unwrap();
        let client = HostClient::gitea(crate::client::http_client_allow_loopback(), base_url, "");
        for (address, expected) in [
            (Some("https://example.com/r"), "https://example.com/r"),
            (Some("javascript:alert(1)"), "https://git.example.com/"),
            (None, "https://git.example.com/"),
        ] {
            let page = release_page_url(&client, address);
            assert_eq!(page.as_str(), expected);
        }
    }
}
