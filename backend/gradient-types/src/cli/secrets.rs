/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use clap::Args;
use gradient_derive::config_group;

/// Both files are required to run the server but deliberately default to empty. `--state-validate`,
/// a DB-free and secret-free build check, must parse without them. `init_state` rejects an
/// empty value on the live server path.
#[config_group("secrets")]
#[derive(Args, Debug, Clone)]
pub struct SecretsArgs {
    #[arg(default_value = "")]
    #[show_in_admin_config_view]
    pub crypt_file: String,
    /// File with the previous key of `crypt-file`. The server encrypts all stored secrets again with
    /// the current key at start.
    #[show_in_admin_config_view]
    pub old_crypt_file: Option<String>,
    #[arg(default_value = "")]
    #[show_in_admin_config_view]
    pub jwt_file: String,
}

#[cfg(test)]
mod tests {
    use crate::Cli;
    use clap::Parser;

    #[test]
    fn validate_state_parses_without_secret_files() {
        let cli = Cli::try_parse_from([
            "gradient-server",
            "--state-file",
            "s.json",
            "--state-validate",
        ])
        .expect("--state-validate must parse without secret files");
        assert!(cli.state.validate);
    }
}
