/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::StorePathMapper;
use gradient_types::fetch_source_allowlist_and_request_validation::AllowedFetchRequest;
use gradient_types::https_git_url_host::https_host_from_repository_url;
use gradient_types::input::check_repository_url_is_ssh;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputRequest {
    pub fetch_key: String,
    pub canonical_input_request_json: String,
    pub ssh_git_url: Option<String>,
    pub https_git_url: Option<String>,
    pub content_hash_store_path: Option<String>,
    pub unpinned_tarball_url: Option<String>,
}

impl InputRequest {
    pub fn parse(request: &str, mapper: &StorePathMapper) -> Result<Self, String> {
        let request = AllowedFetchRequest::parse(request).map_err(|e| e.to_string())?;
        let canonical_input_request_json = request.get_canonical_fetch_request_json();
        let content_hash_store_path = request
            .pin()
            .map(|pin| mapper.inbound_text_if_exact_store_path(&pin))
            .transpose()
            .map_err(|e| e.to_string())?;
        if let Some(pin) = &content_hash_store_path
            && let Some(claimed) = request.store_path()
            && claimed != pin
        {
            return Err(format!(
                "Store path {claimed} does not match the store path {pin} from the content hash of the request."
            ));
        }
        let https_git_url =
            serde_json::from_str::<serde_json::Value>(&canonical_input_request_json)
                .is_ok_and(|json| json["args"]["type"] == "git")
                .then(|| request.url_to_fetch())
                .flatten()
                .filter(|url| https_host_from_repository_url(url).is_some())
                .map(str::to_owned);
        Ok(Self {
            fetch_key: content_hash_store_path
                .clone()
                .unwrap_or_else(|| canonical_input_request_json.clone()),
            ssh_git_url: request
                .url_to_fetch()
                .filter(|url| check_repository_url_is_ssh(url))
                .map(str::to_owned),
            https_git_url,
            unpinned_tarball_url: request
                .is_tarball_fetch_tree_without_nar_hash()
                .then(|| request.url_to_fetch().map(str::to_owned))
                .flatten(),
            content_hash_store_path,
            canonical_input_request_json,
        })
    }

    pub fn https_git_host(&self) -> Option<String> {
        https_host_from_repository_url(self.https_git_url.as_deref()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::RotatedHashMapping;
    use gradient_types::ids::CacheId;
    use gradient_types::{IdentityMapping, StorePathMapping};
    use std::sync::Arc;

    fn mapper(mapping: impl StorePathMapping + 'static) -> StorePathMapper {
        StorePathMapper::for_cache(Arc::new(mapping), CacheId::nil())
    }

    fn parse(request: &str) -> Result<InputRequest, String> {
        InputRequest::parse(request, &mapper(IdentityMapping))
    }

    #[test]
    fn requests_without_a_store_path_share_a_key_regardless_of_attribute_order() {
        let first = parse(
            r#"{"builtin":"fetchTree","args":{"type":"git","url":"git+ssh://git@example.com/r","rev":"abc"}}"#,
        )
        .unwrap();
        let second = parse(
            r#"{"args":{"rev":"abc","url":"git+ssh://git@example.com/r","type":"git"},"builtin":"fetchTree"}"#,
        )
        .unwrap();

        assert_eq!(first.fetch_key, second.fetch_key);
        assert_eq!(
            first.ssh_git_url.as_deref(),
            Some("git+ssh://git@example.com/r")
        );
    }

    const NAR_HASH: &str = "sha256-OXhFkURii0pxIkZ2DeaOUN+tybxn+ccJvfDKIsA2UXk=";

    fn github_fetch_tree_request_json_with_optional_store_path(store_path: Option<&str>) -> String {
        let mut request = serde_json::json!({
            "builtin": "fetchTree",
            "args": {"type": "github", "owner": "o", "repo": "r", "narHash": NAR_HASH},
        });
        if let Some(store_path) = store_path {
            request["storePath"] = store_path.into();
        }
        request.to_string()
    }

    fn nix_store_path_from_fetch_request_content_hash(request: &str) -> String {
        AllowedFetchRequest::parse(request).unwrap().pin().unwrap()
    }

    #[test]
    fn fetch_key_equals_content_pin_when_worker_store_path_matches() {
        let request = github_fetch_tree_request_json_with_optional_store_path(None);
        let pin = nix_store_path_from_fetch_request_content_hash(&request);

        let parsed = parse(&request).unwrap();
        assert_eq!(parsed.fetch_key, pin);
        assert_eq!(
            parsed.content_hash_store_path.as_deref(),
            Some(pin.as_str())
        );
        assert_eq!(
            parse(&github_fetch_tree_request_json_with_optional_store_path(
                Some(&pin)
            ))
            .unwrap()
            .fetch_key,
            pin
        );
    }

    #[test]
    fn refuses_a_request_whose_store_path_disagrees_with_the_nar_hash() {
        let request = github_fetch_tree_request_json_with_optional_store_path(Some(
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-source",
        ));

        assert!(parse(&request).is_err());
    }

    #[test]
    fn the_pinned_store_path_has_the_stored_form_of_the_project() {
        let request = github_fetch_tree_request_json_with_optional_store_path(None);
        let pin = nix_store_path_from_fetch_request_content_hash(&request);
        let mapper = mapper(RotatedHashMapping);
        let stored = mapper.inbound_text_if_exact_store_path(&pin).unwrap();
        assert_ne!(stored, pin);

        let request = github_fetch_tree_request_json_with_optional_store_path(Some(&stored));
        let parsed = InputRequest::parse(&request, &mapper).unwrap();
        assert_eq!(parsed.content_hash_store_path, Some(stored));
    }

    #[test]
    fn fetch_request_without_content_hash_does_not_use_worker_store_path_as_fetch_key() {
        let request = parse(
            r#"{"builtin":"fetchTree","args":{"type":"tarball","url":"https://example.com/x.tar.gz"},"storePath":"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-source"}"#,
        )
        .unwrap();

        assert_eq!(request.fetch_key, request.canonical_input_request_json);
        assert_eq!(request.content_hash_store_path, None);
        assert_eq!(request.ssh_git_url, None);
        assert!(parse(r#"{"builtin":"fetchTree"}"#).is_err());
    }

    #[test]
    fn parsing_git_input_request_sets_https_host_only_for_https_urls() {
        let https = parse(
            r#"{"builtin":"fetchTree","args":{"type":"git","url":"https://Git.Example.org:8443/r.git"}}"#,
        )
        .unwrap();
        let ssh = parse(
            r#"{"builtin":"fetchTree","args":{"type":"git","url":"git+ssh://git@example.com/r"}}"#,
        )
        .unwrap();

        assert_eq!(https.ssh_git_url, None);
        assert_eq!(
            https.https_git_host().as_deref(),
            Some("git.example.org:8443")
        );
        assert_eq!(ssh.https_git_url, None);
    }

    #[test]
    fn requests_for_host_files_are_refused() {
        for request in [
            r#"{"builtin":"fetchTree","args":{"type":"path","path":"/run/credentials/x","narHash":"sha256-AAAA"}}"#,
            r#"{"builtin":"fetchTarball","args":{"url":"file:///etc/passwd","name":"source"}}"#,
            r#"{"builtin":"fetchTree","args":{"type":"tarball","url":"file:///etc/passwd"}}"#,
            r#"{"builtin":"fetchTree","args":{"type":"git","url":"/srv/repo"}}"#,
        ] {
            assert!(parse(request).is_err(), "{request}");
        }
    }

    #[test]
    fn the_canonical_request_is_the_parsed_one() {
        let request = parse(
            r#"{"args":{"url":"https://example.com/x.tar.gz","type":"tarball"},"builtin":"fetchTree"}"#,
        )
        .unwrap();

        assert_eq!(
            request.canonical_input_request_json,
            r#"{"builtin":"fetchTree","args":{"type":"tarball","url":"https://example.com/x.tar.gz"}}"#
        );
    }

    #[test]
    fn only_a_tarball_fetch_tree_without_nar_hash_has_an_unpinned_tarball_url() {
        let url = |request: &str| parse(request).unwrap().unpinned_tarball_url;

        assert_eq!(
            url(
                r#"{"builtin":"fetchTree","args":{"type":"tarball","url":"https://example.com/x.tar.gz"}}"#
            ),
            Some("https://example.com/x.tar.gz".to_owned())
        );
        assert_eq!(
            url(&format!(
                r#"{{"builtin":"fetchTree","args":{{"type":"tarball","url":"https://example.com/x.tar.gz","narHash":"{NAR_HASH}"}}}}"#
            )),
            None
        );
        assert_eq!(
            url(r#"{"builtin":"fetchTarball","args":{"url":"https://example.com/x.tar.gz"}}"#),
            None
        );
    }
}
