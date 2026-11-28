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
    #[arg(default_value = "https://servers.gradient.ci")]
    pub compute_shop_base_url: String,
}
