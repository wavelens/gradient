/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::input::port_in_range;
use clap::Args;
use gradient_derive::config_group;

#[config_group("ssh")]
#[derive(Args, Debug, Clone)]
pub struct SshArgs {
    #[arg(default_value = "false")]
    pub enable: bool,
    /// IP addresses for the SSH server to listen on. IPv6 addresses also accept IPv4 clients.
    /// The default `::` thus means listening on every address of both families.
    #[arg(value_delimiter = ',', default_value = "::")]
    #[show_in_admin_config_view]
    pub listen_addresses: Vec<String>,
    /// Port for the SSH server to listen on.
    #[arg(value_parser = port_in_range, default_value_t = 2222)]
    pub port: u16,
    /// A file for the OpenSSH private host key. The server can generate an ed25519 key in the base
    /// directory on first start if this file is absent. Multiple server instances on one database
    /// need the same key file. Otherwise SSH clients see a changed host key when they connect to
    /// another instance.
    #[show_in_admin_config_view]
    pub host_key_file: Option<String>,
}
