/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use clap::{Args, ValueEnum};
use gradient_derive::config_group;
use gradient_entity::git_host_connection::GitHostType;

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHostSoftwareChoice {
    Gitea,
    Forgejo,
}

impl From<GitHostSoftwareChoice> for GitHostType {
    fn from(choice: GitHostSoftwareChoice) -> Self {
        match choice {
            GitHostSoftwareChoice::Gitea => Self::Gitea,
            GitHostSoftwareChoice::Forgejo => Self::Forgejo,
        }
    }
}

#[config_group("gitea_app")]
#[derive(Args, Debug, Clone)]
pub struct GiteaOAuth2ApplicationArgs {
    /// Base URL of the Gitea or Forgejo instance that has the OAuth2 application registered (example: `https://codeberg.org`).
    pub instance_base_url: Option<String>,
    /// Software to host Git on an instance. Gitea and Forgejo share one API, so this value can only affect UI labels.
    #[arg(value_enum, default_value_t = GitHostSoftwareChoice::Forgejo)]
    #[show_in_admin_config_view]
    pub git_host_type: GitHostSoftwareChoice,
    /// The client ID for the OAuth2 application.
    #[show_in_admin_config_view]
    pub client_id: Option<String>,
    /// Path to the client secret file for the OAuth2 application. Register the application on the Git host with the redirect URI `<serve URL>/api/v1/git-host-connections/oauth/callback`.
    #[show_in_admin_config_view]
    pub client_secret_file: Option<String>,
}
