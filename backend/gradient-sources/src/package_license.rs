/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use futures::StreamExt;
use gradient_sbom::{LicenseExpression, Operator, repository_owner_and_path};
use gradient_util::http::read_response_body_with_limit;
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::time::{Instant, timeout_at};
use tracing::debug;
use url::Url;

const PARALLEL_REQUESTS: usize = 16;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const SOURCE_REPOSITORY_LABEL: &str = "SOURCE_REPO";

/// The request holds only `archive_checksum` if it is set, because the name of the package can be private.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageLookupKey {
    pub system: String,
    pub name: String,
    pub version: String,
    pub archive_checksum: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackageRecord {
    pub license: Option<LicenseExpression>,
    pub creator: Option<String>,
    pub creator_repository: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackageVersion {
    version_key: Option<PackageNameVersion>,
    #[serde(default)]
    licenses: Vec<String>,
    #[serde(default)]
    links: Vec<PackageLink>,
}

#[derive(Deserialize)]
struct PackageLink {
    label: String,
    url: String,
}

#[derive(Deserialize)]
struct PackageNameVersion {
    name: String,
    version: String,
}

#[derive(Deserialize)]
struct ChecksumSearchResponse {
    #[serde(default)]
    results: Vec<ChecksumSearchResult>,
}

#[derive(Deserialize)]
struct ChecksumSearchResult {
    version: PackageVersion,
}

/// The license database gave no usable answer. The same request can succeed later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerError;

pub async fn look_up(
    http: &Client,
    address: &Url,
    packages: &[PackageLookupKey],
) -> Vec<Result<PackageRecord, ServerError>> {
    let deadline = Instant::now() + LOOKUP_TIMEOUT;
    let requests: Vec<_> = packages
        .iter()
        .map(|package| look_up_package(http, address, package))
        .map(|record| async move {
            timeout_at(deadline, record)
                .await
                .unwrap_or(Err(ServerError))
        })
        .collect();
    futures::stream::iter(requests)
        .buffered(PARALLEL_REQUESTS)
        .collect()
        .await
}

async fn look_up_package(
    http: &Client,
    address: &Url,
    package: &PackageLookupKey,
) -> Result<PackageRecord, ServerError> {
    let found: Option<PackageVersion> = match &package.archive_checksum {
        None => get_json_from_license_api(http, package_version_url(address, package)).await?,
        Some(checksum) => {
            let url = package_checksum_url(address, checksum);
            let found: Option<ChecksumSearchResponse> =
                get_json_from_license_api(http, url).await?;
            let results = found.into_iter().flat_map(|found| found.results);
            let mut versions = results.map(|result| result.version);
            versions.find(|found| {
                found
                    .version_key
                    .as_ref()
                    .is_some_and(|key| key.name == package.name && key.version == package.version)
            })
        }
    };
    Ok(found.map(PackageRecord::from).unwrap_or_default())
}

impl From<PackageVersion> for PackageRecord {
    fn from(found: PackageVersion) -> Self {
        let licenses = found.licenses.iter();
        let licenses: Option<Vec<LicenseExpression>> =
            licenses.map(|license| license.parse().ok()).collect();
        let mut repositories = found
            .links
            .iter()
            .filter(|link| link.label == SOURCE_REPOSITORY_LABEL);
        let (creator, creator_repository) = repositories
            .find_map(|link| repository_owner_and_path(&link.url))
            .unzip();
        Self {
            license: licenses.and_then(|licenses| {
                LicenseExpression::combine_expressions_with_operator(licenses, Operator::And)
            }),
            creator,
            creator_repository,
        }
    }
}

async fn get_json_from_license_api<T: DeserializeOwned>(
    http: &Client,
    url: Option<Url>,
) -> Result<Option<T>, ServerError> {
    let Some(url) = url else {
        return Ok(None);
    };
    let request = async {
        let response = http.get(url).timeout(REQUEST_TIMEOUT).send().await?;
        if matches!(
            response.status(),
            StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST
        ) {
            return Ok(None);
        }
        let response = response.error_for_status()?;
        let body = read_response_body_with_limit(response, MAX_RESPONSE_BYTES).await?;
        anyhow::Ok(Some(serde_json::from_slice(&body)?))
    };
    request.await.map_err(|error| {
        debug!(%error, "license lookup failed");
        ServerError
    })
}

fn package_checksum_url(address: &Url, checksum: &str) -> Option<Url> {
    let digest = hex::decode(checksum.strip_prefix("sha512:")?).ok()?;
    let mut url = address.clone();
    url.path_segments_mut().ok()?.pop_if_empty().push("query");
    url.query_pairs_mut()
        .append_pair("hash.type", "SHA512")
        .append_pair("hash.value", &BASE64_STANDARD.encode(digest));
    Some(url)
}

fn package_version_url(address: &Url, package: &PackageLookupKey) -> Option<Url> {
    let (system, name, version) = (&*package.system, &*package.name, &*package.version);
    let is_path_step = |part: &&str| part.is_empty() || matches!(*part, "." | "..");
    if [system, name, version].iter().any(is_path_step) {
        return None;
    }
    let mut url = address.clone();
    let parts = ["systems", system, "packages", name, "versions", version];
    url.path_segments_mut().ok()?.pop_if_empty().extend(parts);
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn package(system: &str, name: &str, version: &str) -> PackageLookupKey {
        PackageLookupKey {
            system: system.to_owned(),
            name: name.to_owned(),
            version: version.to_owned(),
            archive_checksum: None,
        }
    }

    #[tokio::test]
    async fn a_package_that_can_be_private_is_looked_up_by_checksum_only() {
        gradient_util::http::init_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(|request: &Request| {
                let mut query = request.url.query_pairs();
                let digest = query.find(|(key, _)| key == "hash.value");
                let digest = digest.map(|(_, digest)| BASE64_STANDARD.decode(&*digest));
                match digest {
                    Some(Ok(digest)) if digest[0] == 0xab => ResponseTemplate::new(200)
                        .set_body_json(json!({ "results": [
                            { "version": {
                                "versionKey": { "system": "NPM", "name": "other", "version": "1.3.0" },
                                "licenses": ["GPL-3.0-only"],
                            } },
                            { "version": {
                                "versionKey": { "system": "NPM", "name": "left-pad", "version": "1.3.0" },
                                "licenses": ["WTFPL"],
                                "links": [{ "label": "SOURCE_REPO", "url": "git+ssh://git@github.com/stevemao/left-pad.git" }],
                            } },
                        ] })),
                    _ => ResponseTemplate::new(404),
                }
            })
            .mount(&server)
            .await;
        let by_checksum = |name: &str, digest: &str| PackageLookupKey {
            archive_checksum: Some(format!("sha512:{digest}")),
            ..package("npm", name, "1.3.0")
        };

        let found = look_up(
            &gradient_util::http::build_client().expect("client"),
            &server.uri().parse().expect("address"),
            &[
                by_checksum("left-pad", &"ab".repeat(64)),
                by_checksum("renamed-pad", &"ab".repeat(64)),
                by_checksum("@acme/secret", &"cd".repeat(64)),
                by_checksum("@acme/broken", "xy"),
            ],
        )
        .await;

        let left_pad = PackageRecord {
            license: "WTFPL".parse().ok(),
            creator: Some("stevemao <https://github.com/stevemao>".to_owned()),
            creator_repository: Some("github.com/stevemao/left-pad".to_owned()),
        };
        let nothing = Ok(PackageRecord::default());
        assert_eq!(
            found,
            [Ok(left_pad), nothing.clone(), nothing.clone(), nothing]
        );
        let requests = server.received_requests().await.unwrap_or_default();
        assert_eq!(requests.len(), 3);
        for request in &requests {
            let sent = request.url.to_string();
            assert!(!sent.contains("acme") && !sent.contains("pad"), "{sent}");
            assert!(request.body.is_empty());
        }
    }

    #[tokio::test]
    async fn an_outage_is_not_the_same_as_a_package_without_a_license() {
        gradient_util::http::init_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(|request: &Request| {
                let path = request.url.path();
                let of_name = |name: &str| path.contains(&format!("/packages/{name}/"));
                if of_name("broken") {
                    ResponseTemplate::new(200).set_body_string("<html>")
                } else if of_name("slow") {
                    ResponseTemplate::new(200)
                        .set_delay(REQUEST_TIMEOUT * 6)
                        .set_body_json(json!({ "licenses": ["MIT"] }))
                } else if of_name("missing") {
                    ResponseTemplate::new(404)
                } else {
                    ResponseTemplate::new(503)
                }
            })
            .mount(&server)
            .await;
        let names = ["missing", "outage", "broken", "slow"];
        let packages = names.map(|name| package("cargo", name, "1.0.0"));
        let http = gradient_util::http::build_client().expect("client");

        let address = server.uri().parse().expect("address");
        let found = look_up(&http, &address, &packages).await;
        let failed = Err(ServerError);
        let missing = Ok(PackageRecord::default());
        assert_eq!(found, [missing, failed.clone(), failed.clone(), failed]);

        let address = "http://127.0.0.1:1".parse().expect("address");
        let found = look_up(&http, &address, &packages[..1]).await;
        assert_eq!(found, [Err(ServerError)]);
    }

    #[test]
    fn the_creator_is_the_owner_of_the_source_repository_on_a_known_host() {
        let creator = |links: serde_json::Value| {
            let found = json!({ "licenses": ["non-standard"], "links": links });
            let found: PackageVersion = serde_json::from_value(found).expect("a package version");
            PackageRecord::from(found).creator
        };
        let link = |label: &str, url: &str| json!([{ "label": label, "url": url }]);
        for url in [
            "https://github.com/rust-lang/libc",
            "git+https://github.com/rust-lang/libc.git",
        ] {
            assert_eq!(
                creator(link("SOURCE_REPO", url)).as_deref(),
                Some("rust-lang <https://github.com/rust-lang>"),
                "{url}"
            );
        }
        for links in [
            json!([]),
            link("HOMEPAGE", "https://github.com/rust-lang/libc"),
            link("SOURCE_REPO", "https://github.com"),
            link("SOURCE_REPO", "https://git.acme.example/team/libc"),
            link("SOURCE_REPO", "https://www.npmjs.com/package/left-pad"),
            link("SOURCE_REPO", "not an address"),
        ] {
            assert_eq!(creator(links.clone()), None, "{links}");
        }
    }

    #[tokio::test]
    async fn lookup_sends_only_names_and_versions_of_public_packages() {
        gradient_util::http::init_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(|request: &Request| {
                let path = request.url.path();
                if path.contains("%40scope%2Fui") || path.contains("@scope%2Fui") {
                    ResponseTemplate::new(200).set_body_json(json!({ "licenses": ["MIT", "ISC"] }))
                } else if path.contains("odd") {
                    ResponseTemplate::new(200)
                        .set_body_json(json!({ "licenses": ["non-standard"] }))
                } else {
                    ResponseTemplate::new(404)
                }
            })
            .mount(&server)
            .await;

        let found = look_up(
            &gradient_util::http::build_client().expect("client"),
            &server.uri().parse().expect("address"),
            &[
                package("npm", "@scope/ui", "1.0.0"),
                package("cargo", "odd", "2.0.0"),
                package("cargo", "missing", "2.0.0"),
                package("go", "..", "v1"),
                package("npm", "a/../../../secret?x=1#y", "1"),
            ],
        )
        .await;

        let licenses: Vec<_> = found
            .into_iter()
            .map(|record| record.map(|record| record.license))
            .collect();
        assert_eq!(licenses[0], Ok("ISC AND MIT".parse().ok()));
        assert!(licenses[1..].iter().all(|license| *license == Ok(None)));
        let requests = server.received_requests().await.unwrap_or_default();
        assert_eq!(requests.len(), 4);
        for request in &requests {
            assert!(request.body.is_empty());
            assert_eq!(request.url.query(), None);
            assert_eq!(request.url.path_segments().map(Iterator::count), Some(6));
        }
    }
}
