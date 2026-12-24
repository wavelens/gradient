/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::path::PathBuf;

use clap::Args;
use gradient_derive::config_group;

#[config_group("nix_store")]
#[derive(Args, Debug, Clone)]
pub struct NixStoreArgs {
    /// Unix socket of the Nix daemon. Use this socket to add a store path to `/nix/store`.
    #[arg(default_value = "/nix/var/nix/daemon-socket/socket")]
    #[show_in_admin_config_view]
    pub daemon_socket: PathBuf,
    /// Directory for symlinks that serve as garbage collector roots for store paths cached in
    /// `/nix/store`. Place this directory inside `/nix/var/nix/gcroots/`.
    #[arg(default_value = "/nix/var/nix/gcroots/gradient-server")]
    #[show_in_admin_config_view]
    pub gcroots_dir: PathBuf,
    /// The compression level of zstd (-7 to 9) for NAR files served by the server from
    /// `/nix/store`.
    #[arg(
        value_parser = clap::value_parser!(i32).range(-7..=9),
        default_value_t = 1,
        allow_negative_numbers = true
    )]
    pub nar_zstd_level: i32,
    /// Maximum number of open connections to the Nix daemon.
    #[arg(default_value_t = 8)]
    pub daemon_max_connections: usize,
}
