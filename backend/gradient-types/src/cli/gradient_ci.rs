/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use clap::Args;
use gradient_derive::config_group;

#[config_group("gradient_ci")]
#[derive(Args, Debug, Clone)]
pub struct GradientCiArgs {
    /// Whether to enable the Gradient.CI Servers offer on the workers pages.
    #[arg(default_value = "true")]
    pub enable: bool,
    /// The base URL of the compute shop. Workers are for sale at the shop and the connection dialog can open from there. Workers bought at the shop connect over a WebSocket address derived from this URL.
    #[arg(value_parser = parse_http_base_url, default_value = "https://servers.gradient.ci")]
    pub compute_shop_base_url: String,
}

fn parse_http_base_url(value: &str) -> Result<String, String> {
    let url = url::Url::parse(value).map_err(|error| error.to_string())?;
    match url.scheme() {
        "http" | "https" => Ok(value.to_owned()),
        scheme => Err(format!("Use an http or https URL, not {scheme}.")),
    }
}

#[cfg(test)]
mod tests {
    use crate::Cli;
    use clap::{CommandFactory, error::ErrorKind};

    fn parse_shop(value: &str) -> Result<(), ErrorKind> {
        Cli::command()
            .mut_args(|arg| arg.env(None))
            .try_get_matches_from([
                "gradient-server".to_owned(),
                format!("--gradient-ci-compute-shop-base-url={value}"),
            ])
            .map(|_| ())
            .map_err(|error| error.kind())
    }

    #[test]
    fn rejects_a_compute_shop_url_that_is_not_http_or_https() {
        assert_eq!(parse_shop("not a url"), Err(ErrorKind::ValueValidation));
        assert_eq!(
            parse_shop("ftp://shop.example"),
            Err(ErrorKind::ValueValidation)
        );
        assert_eq!(parse_shop("http://127.0.0.1:3200"), Ok(()));
    }
}
