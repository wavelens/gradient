/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use clap::Args;
use gradient_derive::config_group;
use url::Url;

#[config_group("sbom")]
#[derive(Args, Debug, Clone)]
pub struct SbomArgs {
    /// Address of the service for license and creator suggestions for Cargo and npm packages. Use a service with support for deps.dev API version 3. Options include a public server, a proxy, or a custom mirror. Leave the value empty to disable lookups. Requests for npm packages include only the SHA-512 checksum from the lockfile. Requests for crates from crates.io and npm packages without a checksum include the name and version. Requests never include scoped npm packages without a checksum, because they can be private. The client can send requests only after a click on the button on the SBOM page.
    #[arg(
        value_parser = parse_optional_http_url,
        default_value = "https://api.deps.dev/v3"
    )]
    pub license_api_address: String,
}

impl SbomArgs {
    pub fn license_lookup_url(&self) -> Option<Url> {
        Url::parse(&self.license_api_address).ok()
    }
}

fn parse_optional_http_url(text: &str) -> Result<String, String> {
    let text = text.trim();
    let is_usable = Url::parse(text).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    });
    if text.is_empty() || is_usable {
        return Ok(text.to_owned());
    }
    Err("Use an http or https address with a host. The address can't contain a user name, a password, a query or a fragment. Leave the value empty to turn the look-up of licenses off.".to_owned())
}

#[cfg(test)]
mod tests {
    use crate::Cli;
    use clap::Parser;

    fn address_of(value: Option<&str>) -> Result<Option<String>, String> {
        let flag = value.map(|value| format!("--sbom-license-api-address={value}"));
        let arguments = std::iter::once("gradient".to_owned()).chain(flag);
        Cli::try_parse_from(arguments)
            .map(|cli| cli.sbom.license_lookup_url().map(String::from))
            .map_err(|error| error.to_string())
    }

    #[test]
    fn the_license_api_address_is_checked_at_the_start() {
        let own = "http://deps.acme.example:8080/v3";
        assert_eq!(address_of(Some(own)), Ok(Some(own.to_owned())));
        let default = Some("https://api.deps.dev/v3".to_owned());
        assert_eq!(address_of(None), Ok(default));
        assert_eq!(address_of(Some("")), Ok(None));
        for wrong in [
            "deps.dev",
            "ftp://deps.dev/v3",
            "https://anna@deps.dev/v3",
            "https://anna:secret@deps.dev/v3",
            "https://deps.dev/v3?key=1",
            "https://",
        ] {
            let error = address_of(Some(wrong)).expect_err(wrong);
            assert!(error.contains("--sbom-license-api-address"), "{error}");
            assert!(error.contains("http or https"), "{error}");
        }
    }
}
