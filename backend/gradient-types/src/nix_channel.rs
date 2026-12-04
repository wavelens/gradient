/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_util::http_validation::{DestinationUrlRejectedError, UserUrlDestinationAllowlist};
use url::Url;

const TARBALL_EXTENSIONS: &[&str] = &[".tar.xz", ".tar.gz", ".tar.bz2", ".tar.zst", ".tgz", ".zip"];
const CHANNEL_TARBALL_FILE_NAME: &str = "nixexprs.tar.xz";

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidLookupName {
    #[error("Channel name is empty.")]
    Empty,
    #[error(
        "Start channel name \"{0}\" with a letter or underscore. Use only letters, digits, underscores and dashes."
    )]
    Pattern(String),
    #[error("`self` is a reserved channel name.")]
    Reserved,
}

#[derive(Debug, thiserror::Error)]
pub enum ChannelUrlError {
    #[error("Invalid channel URL: {0}")]
    Parse(#[from] url::ParseError),
    #[error("Use http or https for the channel URL. Got \"{0}\" instead.")]
    Scheme(String),
    #[error(
        "Channel URLs can't contain a username or password. Gradient doesn't support channels that need credentials."
    )]
    Credentials,
    #[error(transparent)]
    Refused(#[from] DestinationUrlRejectedError),
}

pub fn validate_nix_channel_name(name: &str) -> Result<(), InvalidLookupName> {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return Err(InvalidLookupName::Empty);
    };
    let valid = (first.is_ascii_alphabetic() || first == '_')
        && characters.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !valid {
        return Err(InvalidLookupName::Pattern(name.to_owned()));
    }
    if name == "self" {
        return Err(InvalidLookupName::Reserved);
    }
    Ok(())
}

pub fn validate_nix_channel_url(
    url: &str,
    allowlist: &UserUrlDestinationAllowlist,
) -> Result<Url, ChannelUrlError> {
    let parsed = Url::parse(url.trim())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ChannelUrlError::Scheme(parsed.scheme().to_owned()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ChannelUrlError::Credentials);
    }
    allowlist.check_destination_url_is_allowed(&parsed)?;
    Ok(parsed)
}

pub fn nix_channel_tarball_url(url: &str) -> String {
    let Ok(mut parsed) = Url::parse(url) else {
        return format!("{}/{CHANNEL_TARBALL_FILE_NAME}", url.trim_end_matches('/'));
    };
    if TARBALL_EXTENSIONS
        .iter()
        .any(|extension| parsed.path().ends_with(extension))
    {
        return url.to_owned();
    }
    let path = format!(
        "{}/{CHANNEL_TARBALL_FILE_NAME}",
        parsed.path().trim_end_matches('/')
    );
    parsed.set_path(&path);
    parsed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_names_follow_the_nix_identifier_rule_and_refuse_self() {
        for name in ["a", "nixpkgs-unstable", "_x", "A_1-b"] {
            assert_eq!(validate_nix_channel_name(name), Ok(()), "{name}");
        }
        assert_eq!(
            validate_nix_channel_name("self"),
            Err(InvalidLookupName::Reserved)
        );
        assert_eq!(validate_nix_channel_name(""), Err(InvalidLookupName::Empty));
        for name in ["1x", "a b", "-a", "a/b", "ä"] {
            assert_eq!(
                validate_nix_channel_name(name),
                Err(InvalidLookupName::Pattern(name.to_owned())),
                "{name}"
            );
        }
    }

    #[test]
    fn channel_urls_need_http_or_https_without_credentials_and_an_allowed_host() {
        let public_only = UserUrlDestinationAllowlist::default();
        let accepted =
            validate_nix_channel_url("https://channels.nixos.org/nixos-unstable", &public_only)
                .unwrap();
        assert_eq!(accepted.host_str(), Some("channels.nixos.org"));
        assert!(validate_nix_channel_url("http://example.com/c", &public_only).is_ok());

        let refused = |url: &str| validate_nix_channel_url(url, &public_only).unwrap_err();
        assert!(matches!(
            refused("https://u:p@h/"),
            ChannelUrlError::Credentials
        ));
        assert!(matches!(
            refused("https://u@example.com/"),
            ChannelUrlError::Credentials
        ));
        assert!(matches!(refused("ftp://example.com/c"), ChannelUrlError::Scheme(s) if s == "ftp"));
        assert!(matches!(
            refused("github:NixOS/nixpkgs"),
            ChannelUrlError::Scheme(_)
        ));
        assert!(matches!(refused("not a url"), ChannelUrlError::Parse(_)));
        assert!(matches!(
            refused("https://127.0.0.1/c"),
            ChannelUrlError::Refused(_)
        ));
        assert!(matches!(
            refused("https://localhost/c"),
            ChannelUrlError::Refused(_)
        ));
    }

    #[test]
    fn an_admin_allowed_private_host_is_accepted() {
        let allowlist = UserUrlDestinationAllowlist::parse(&["10.0.0.0/8".to_owned()]).unwrap();

        assert!(validate_nix_channel_url("http://10.1.2.3/channel", &allowlist).is_ok());
    }

    #[test]
    fn tarball_url_appends_nixexprs_unless_the_path_names_a_tarball() {
        assert_eq!(
            nix_channel_tarball_url("https://channels.nixos.org/nixos-unstable"),
            "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz"
        );
        assert_eq!(
            nix_channel_tarball_url("https://example.com/channel/"),
            "https://example.com/channel/nixexprs.tar.xz"
        );
        assert_eq!(
            nix_channel_tarball_url("https://example.com"),
            "https://example.com/nixexprs.tar.xz"
        );
        for url in [
            "https://example.com/x.tar.gz",
            "https://example.com/x.tar.xz",
            "https://example.com/x.tar.bz2",
            "https://example.com/x.tar.zst",
            "https://example.com/x.tgz",
            "https://github.com/NixOS/nixpkgs/archive/master.zip",
        ] {
            assert_eq!(nix_channel_tarball_url(url), url);
        }
    }
}
