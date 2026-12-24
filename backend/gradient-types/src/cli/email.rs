/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use clap::Args;
use gradient_derive::config_group;

#[config_group("email")]
#[derive(Args, Debug, Clone)]
pub struct EmailArgs {
    /// Whether to enable sending email.
    #[arg(default_value = "false")]
    pub enable: bool,
    /// Whether to enable email verification for new accounts.
    #[arg(default_value = "false")]
    pub require_verification: bool,
    /// SMTP server host name.
    #[show_in_admin_config_view]
    pub smtp_host: Option<String>,
    /// SMTP server port.
    #[arg(default_value = "587")]
    pub smtp_port: u16,
    /// SMTP user name.
    #[show_in_admin_config_view]
    pub smtp_username: Option<String>,
    #[show_in_admin_config_view]
    pub smtp_password_file: Option<String>,
    /// Option to require TLS for SMTP. Port 465 connections start with TLS. Other ports switch to TLS with `STARTTLS` and don't send a login without TLS. Without this option, the server can use TLS when TLS is available on the mail server.
    #[arg(default_value = "true")]
    pub smtp_use_tls: bool,
    /// Sender email address.
    #[show_in_admin_config_view]
    pub from_address: Option<String>,
    /// Sender display name.
    #[arg(default_value = "Gradient")]
    #[show_in_admin_config_view]
    pub from_name: String,
    /// Email domains where a mail action can send mail, even when the address doesn't belong to any account on this server. Each entry is an exact-match domain such as `example.com`. By default, mail action recipients are only teams and confirmed email addresses of active accounts.
    #[arg(value_delimiter = ',')]
    pub unregistered_recipient_domains: Vec<String>,
}
