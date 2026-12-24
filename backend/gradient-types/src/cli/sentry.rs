/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use clap::Args;
use gradient_derive::config_group;

pub const DEFAULT_SENTRY_DSN: &str =
    "https://5895e5a5d35f4dbebbcc47d5a722c402@reports.wavelens.io/1";

#[config_group("sentry")]
#[derive(Args, Debug, Clone)]
pub struct SentryArgs {
    /// Whether to send crash reports to a Sentry server. These reports go to Wavelens at
    /// `reports.wavelens.io` by default. Reports include the error text, call stack, server version
    /// and operating system. Reports don't include host names or logins from URLs.
    #[arg(default_value = "false")]
    pub enable: bool,
    /// Sentry DSN to use with {option}`services.gradient.sentry.enable` set. Set it to `null`
    /// to send reports to the upstream Wavelens instance at `reports.wavelens.io`.
    pub dsn: Option<String>,
}

pub fn effective_sentry_dsn(args: &SentryArgs) -> &str {
    args.dsn.as_deref().unwrap_or(DEFAULT_SENTRY_DSN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_sentry_dsn_returns_default_when_none() {
        let args = SentryArgs {
            enable: true,
            dsn: None,
        };
        assert_eq!(effective_sentry_dsn(&args), DEFAULT_SENTRY_DSN);
    }

    #[test]
    fn effective_sentry_dsn_returns_override_when_some() {
        let args = SentryArgs {
            enable: true,
            dsn: Some("https://example.invalid/9".to_string()),
        };
        assert_eq!(effective_sentry_dsn(&args), "https://example.invalid/9");
    }
}
