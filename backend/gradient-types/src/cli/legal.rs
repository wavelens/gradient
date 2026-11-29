/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use clap::Args;
use gradient_derive::config_group;
use url::Url;

#[config_group("legal")]
#[derive(Args, Debug, Clone)]
pub struct LegalPageUrls {
    /// URL of the terms of use page. The web app can link to the terms of use page from the footer and from a notice below the sign-in and registration forms.
    pub terms_of_use_url: Option<Url>,
    /// URL of the privacy policy page. The footer of the web app and the notice under the sign-in and registration forms contain links to the privacy policy page. Only URLs for the terms of use make that notice appear.
    pub privacy_policy_url: Option<Url>,
    /// URL of the imprint page. Footer links in the web app lead to the imprint page.
    pub imprint_url: Option<Url>,
    /// URL of the page for reporting illegal content. The web app links to it from the footer.
    pub illegal_content_report_url: Option<Url>,
}

#[cfg(test)]
mod tests {
    use crate::Cli;
    use clap::{CommandFactory, error::ErrorKind};

    fn parse_terms(value: &str) -> Result<(), ErrorKind> {
        Cli::command()
            .mut_args(|arg| arg.env(None))
            .try_get_matches_from([
                "gradient-server".to_owned(),
                format!("--legal-terms-of-use-url={value}"),
            ])
            .map(|_| ())
            .map_err(|error| error.kind())
    }

    #[test]
    fn rejects_a_legal_page_that_is_not_a_url() {
        assert_eq!(parse_terms("not a url"), Err(ErrorKind::ValueValidation));
        assert_eq!(parse_terms("https://example.org/terms"), Ok(()));
    }
}
