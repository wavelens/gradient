/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::NonZeroU32;

use clap::Args;
use gradient_derive::config_group;

#[config_group("database")]
#[derive(Args, Debug, Clone)]
pub struct DatabaseArgs {
    pub url: Option<String>,
    #[show_in_admin_config_view]
    pub url_file: Option<String>,

    /// Maximum connections of the scheduler and worker pool. Server processes each open up to
    /// the sum of {option}`services.gradient.database.maxConnections`,
    /// {option}`services.gradient.database.cache.maxConnections`,
    /// {option}`services.gradient.database.web.maxConnections` and
    /// {option}`services.gradient.database.visitor.maxConnections`. PostgreSQL's `max_connections`
    /// must accommodate that sum. The scheduler opens 2 more connections in a separate pool
    /// for refreshing waiting evaluations. `max_connections` must also accommodate them.
    #[arg(default_value = "16")]
    pub max_connections: NonZeroU32,

    /// Minimum connections kept open in the scheduler and worker pool.
    #[arg(default_value_t = 2)]
    pub min_connections: u32,

    /// Maximum connections of the cache query pool. It is separate from the scheduler pool to
    /// keep a large evaluation's prefetch traffic from starving job assignment.
    #[arg(default_value = "32")]
    pub cache_max_connections: NonZeroU32,

    /// Minimum connections kept open in the cache query pool.
    #[arg(default_value_t = 2)]
    pub cache_min_connections: u32,

    /// Maximum connections of the HTTP API pool.
    #[arg(default_value = "8")]
    pub web_max_connections: NonZeroU32,

    /// Minimum connections kept open in the HTTP API pool.
    #[arg(default_value_t = 1)]
    pub web_min_connections: u32,

    /// Maximum number of connections in the pool for binary cache requests, HTTP channel requests,
    /// and records of refused worker connections. These requests use this separate pool, so they
    /// don't block the web interface. Queries in this pool can take up to 10 seconds.
    #[arg(default_value = "8")]
    pub visitor_max_connections: NonZeroU32,

    /// Minimum connections kept open in the pool for binary cache and channel requests.
    #[arg(default_value_t = 1)]
    pub visitor_min_connections: u32,
}
