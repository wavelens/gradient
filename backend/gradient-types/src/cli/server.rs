/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::path::PathBuf;

use crate::input::port_in_range;
use clap::Args;
use gradient_derive::config_group;

#[config_group]
#[derive(Args, Debug, Clone)]
pub struct ServerArgs {
    /// IP address for the Gradient server to listen on.
    #[arg(default_value = "127.0.0.1")]
    pub listen_addr: String,
    /// Port for the Gradient server to listen on.
    #[arg(value_parser = port_in_range, default_value_t = 3000)]
    pub port: u16,
    /// Public URL of Gradient. Set this for a URL other than
    /// {option}`services.gradient.domain`, for example behind a port mapping.
    #[arg(default_value = "http://127.0.0.1:8000")]
    pub serve_url: String,
    /// Public URL of the Gradient frontend, used for links in CI status reports.
    #[arg(default_value = "http://127.0.0.1:8000")]
    pub frontend_url: String,
    /// URL of an image to display instead of the Gradient logo on the sign-in pages, in its
    /// original colors. Set it to `null` to keep the Gradient logo.
    pub frontend_logo_url: Option<String>,
    /// Whether requests for an HTML page on a URL of a binary cache redirect to the matching page in
    /// the web frontend. A click on a link to a store path in a terminal is one example. Redirects
    /// happen on the cache root, `nix-cache-info`, `gradient-cache-info`, `<hash>.narinfo` and
    /// `ls/<hash>`. Requests ask for an HTML page when their `Accept` headers list `text/html`. Nix,
    /// curl and API clients receive the plain response unchanged. Set this option to `false` on a
    /// server without a web frontend.
    #[arg(default_value = "true")]
    pub frontend_redirect_browser_requests_to_frontend_pages: bool,
    /// Git commit of the Gradient source on this server. The web interface can display this commit
    /// next to the version in the footer. The NixOS module of the Gradient flake can set this value
    /// from the flake revision. Set this value to `null` to show the version only.
    pub source_commit_hash: Option<String>,
    /// Domain attribute of the login cookie. Set the field to a parent domain such as
    /// `gradient.ci` to share the login session with sibling subdomains. Leave it unset to keep the
    /// cookie on the issuing host.
    #[arg(value_parser = parse_cookie_domain_hostname_or_empty)]
    pub cookie_domain: Option<String>,
    /// Hosts that the login page can use with the `next` query parameter to send the browser back after sign-in. Comma-separated list. Only https URLs on exactly these hostnames pass, with no port or credentials. Leave empty to allow only in-app paths.
    #[arg(value_delimiter = ',')]
    pub allowed_login_next_hosts: Vec<String>,
    /// Whether to enable TLS.
    #[arg(default_value = "true")]
    pub use_tls: bool,
    /// Whether to enable advertising HTTP/3 (QUIC) to clients.
    #[arg(default_value = "false")]
    pub use_quic: bool,
    /// Directory holding Gradient's state, NAR files and caches.
    #[arg(default_value = "/var/lib/gradient")]
    pub base_dir: PathBuf,
    /// Directory holding the credential files of the declarative state.
    #[arg(default_value = "/run/credentials/gradient-server")]
    pub credentials_dir: PathBuf,
    /// Whether to list public projects and caches to everyone. Set this option to `false` for `404`
    /// from `GET /api/v1/projects/public` and `GET /api/v1/caches/public`. Search operations skip
    /// public items. These items don't have the user's membership, share, subscription, or star.
    /// Cache dashboards skip public caches. These caches don't have membership, share, or
    /// subscription. Stars, dashboards, and direct links still work for public projects, tasks, and
    /// caches.
    #[arg(default_value = "true")]
    pub public_listing: bool,
    /// Days to keep job assignment records, finished deliveries, worker connection history,
    /// webhook and task action deliveries, expired sessions and CLI logins. Finished admin
    /// tasks, the audit log, per-build resource samples and finished cluster jobs share the same
    /// limit. Removed resource samples no longer feed build predictions. Finished cluster jobs
    /// without remaining members go on the next hourly pass. Active cluster jobs and the newest
    /// finished admin task of each kind stay exempt. Open worker connections stay until the
    /// next connection of the same worker. Set it to `0` to keep every record forever.
    #[arg(default_value_t = 90)]
    pub retention_days: u32,
    /// Control whether Gradient Wrapped, the yearly recap for this instance, can appear to all
    /// users. The web interface can open the current year's recap once per user between December 1
    /// and January 10 (UTC). Users can reopen the recap from a dashboard card. Set `false` to hide
    /// the recap and skip creation of a new recap.
    #[arg(default_value = "true")]
    pub yearly_recap_enabled: bool,
    /// Use this option to hide names of private projects, their tasks and builds and the name of
    /// the busiest worker in Gradient Wrapped. Counts and totals still include private projects.
    /// Recaps that already exist also respect this setting.
    #[arg(default_value = "false")]
    pub yearly_recap_public_projects_only: bool,
}

impl ServerArgs {
    /// Where granted worker uploads over `/proto` stage their `*.partial` files.
    pub fn nar_partial_dir(&self) -> std::path::PathBuf {
        self.base_dir.join("nar-partial")
    }

    /// Where chunked HTTP cache uploads stage their `*.partial` files.
    pub fn nar_upload_partial_dir(&self) -> std::path::PathBuf {
        self.base_dir.join("nar-upload-partial")
    }

    /// Where chunked source uploads stage their `*.partial` files.
    pub fn source_upload_partial_dir(&self) -> std::path::PathBuf {
        self.base_dir.join("source-upload-partial")
    }
}

fn parse_cookie_domain_hostname_or_empty(value: &str) -> Result<String, String> {
    let is_hostname = value.split('.').all(|label| {
        !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    });
    if value.is_empty() || is_hostname {
        Ok(value.to_owned())
    } else {
        Err("Use only a hostname such as gradient.ci, with no scheme, port, path, whitespace, or semicolon.".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use crate::Cli;
    use clap::{CommandFactory, error::ErrorKind};

    fn parse_cookie_domain(value: &str) -> Result<(), ErrorKind> {
        Cli::command()
            .mut_args(|arg| arg.env(None))
            .try_get_matches_from([
                "gradient-server".to_owned(),
                format!("--cookie-domain={value}"),
            ])
            .map(|_| ())
            .map_err(|error| error.kind())
    }

    #[test]
    fn cookie_domain_option_accepts_bare_hostname_or_empty_and_rejects_scheme_semicolon_space_port_or_path()
     {
        for valid in ["gradient.ci", "public.gradient.ci", "localhost", ""] {
            assert_eq!(parse_cookie_domain(valid), Ok(()), "{valid}");
        }
        for invalid in [
            "https://gradient.ci",
            "gradient.ci; Secure",
            "gradient .ci",
            "gradient.ci:443",
            "gradient.ci/path",
        ] {
            assert_eq!(
                parse_cookie_domain(invalid),
                Err(ErrorKind::ValueValidation),
                "{invalid}"
            );
        }
    }
}
