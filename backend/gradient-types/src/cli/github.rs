/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use clap::Args;
use gradient_derive::config_group;

#[config_group("github")]
#[derive(Args, Debug, Clone)]
pub struct GitHubTokenArgs {
    /// Path to a file with a GitHub access token. The server can use this token only for the
    /// server's own read requests to github.com. Such requests include repository polling, head
    /// checks and commit details. The server can use this token only when both conditions are
    /// true. No HTTPS credentials for github.com exist
    /// for the project. The installation of the GitHub App for the task cannot provide a token.
    /// Workers never receive this token. Use a fine-grained token with read access to public
    /// repositories only.
    #[show_in_admin_config_view]
    pub access_token_file: Option<String>,
}
