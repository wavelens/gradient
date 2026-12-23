/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::OnceLock;

use anyhow::Result;
use gradient_util::http::{
    DEFAULT_TIMEOUT, DOWNLOAD_MAX_REDIRECTS, HttpClientForUserSuppliedUrls, HttpProtocolSelection,
    idle_timed_download_builder, untimed_client_builder,
};
use gradient_util::http_validation::DestinationUrlRejectedError;

static DOWNLOAD_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static UPLOAD_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

pub fn presigned_object_upload_client() -> &'static reqwest::Client {
    UPLOAD_CLIENT.get_or_init(|| {
        untimed_client_builder()
            .connect_timeout(DEFAULT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build the HTTP client for object uploads")
    })
}

/// The server provides the initial URL. That URL can point to a private address on the instance
/// storage. Only redirects to another host go through the allowed list of private addresses.
pub async fn download_binary_cache_file(
    url: &str,
    client_for_redirects: &HttpClientForUserSuppliedUrls,
) -> Result<reqwest::Response> {
    let client = DOWNLOAD_CLIENT.get_or_init(|| {
        idle_timed_download_builder(DEFAULT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build the download HTTP client")
    });
    let mut url = reqwest::Url::parse(url).map_err(DestinationUrlRejectedError::Parse)?;
    for _ in 0..=DOWNLOAD_MAX_REDIRECTS {
        let response = client
            .get(url.clone())
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let Some(target) = redirect_target(&url, &response)? else {
            return Ok(response);
        };
        if url.scheme() == "https" && target.scheme() == "http" {
            return Err(DestinationUrlRejectedError::HttpsToHttpRedirect.into());
        }
        if target.origin() != url.origin() {
            return Ok(client_for_redirects
                .download_get_request_builder(
                    target.as_str(),
                    HttpProtocolSelection::Negotiated,
                    None,
                )?
                .send()
                .await
                .map_err(reqwest::Error::without_url)?);
        }
        url = target;
    }
    Err(DestinationUrlRejectedError::TooManyRedirects(DOWNLOAD_MAX_REDIRECTS).into())
}

fn redirect_target(
    url: &reqwest::Url,
    response: &reqwest::Response,
) -> Result<Option<reqwest::Url>, DestinationUrlRejectedError> {
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|location| location.to_str().ok());
    match (response.status().as_u16(), location) {
        (301 | 302 | 303 | 307 | 308, Some(location)) => Ok(Some(url.join(location)?)),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn server_with_blob() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(path("/blob"))
            .respond_with(ResponseTemplate::new(200).set_body_string("nar"))
            .mount(&server)
            .await;
        server
    }

    async fn redirect(server: &MockServer, from: &str, to: &str) {
        Mock::given(path(from))
            .respond_with(ResponseTemplate::new(307).insert_header("location", to))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn storage_of_the_instance_on_a_private_address_answers_also_after_its_own_redirect() {
        let server = server_with_blob().await;
        redirect(&server, "/nar", "/blob").await;

        let response = download_binary_cache_file(
            &format!("{}/nar", server.uri()),
            HttpClientForUserSuppliedUrls::shared_public_only(),
        )
        .await
        .unwrap();

        assert_eq!(response.text().await.unwrap(), "nar");
    }

    #[tokio::test]
    async fn a_redirect_to_a_private_address_of_another_host_is_refused_unless_an_admin_allows_it()
    {
        let private = server_with_blob().await;
        let cache = MockServer::start().await;
        redirect(&cache, "/nar", &format!("{}/blob", private.uri())).await;
        let url = format!("{}/nar", cache.uri());

        let refused =
            download_binary_cache_file(&url, HttpClientForUserSuppliedUrls::shared_public_only())
                .await
                .unwrap_err();
        assert!(
            matches!(
                refused.downcast_ref(),
                Some(DestinationUrlRejectedError::UnsafeAddress(_))
            ),
            "{refused:#}"
        );

        let allowed = gradient_util::http_validation::UserUrlDestinationAllowlist::parse(&[
            "127.0.0.0/8".to_owned(),
        ])
        .unwrap();
        let client = HttpClientForUserSuppliedUrls::new(allowed).unwrap();
        let response = download_binary_cache_file(&url, &client).await.unwrap();
        assert_eq!(response.text().await.unwrap(), "nar");
    }

    #[tokio::test]
    async fn an_endless_redirect_is_stopped() {
        let server = MockServer::start().await;
        redirect(&server, "/nar", "/nar").await;

        let error = download_binary_cache_file(
            &format!("{}/nar", server.uri()),
            HttpClientForUserSuppliedUrls::shared_public_only(),
        )
        .await
        .unwrap_err();

        assert!(
            matches!(
                error.downcast_ref(),
                Some(DestinationUrlRejectedError::TooManyRedirects(_))
            ),
            "{error:#}"
        );
    }
}
