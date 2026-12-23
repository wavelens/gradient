/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::{NonZeroU64, NonZeroUsize};

use clap::Args;
use gradient_derive::config_group;

#[config_group("cache")]
#[derive(Args, Debug, Clone)]
pub struct CacheArgs {
    /// Maximum simultaneous narinfo requests that all upstream caches share. Upstream caches that
    /// announce WantMassQuery over HTTP/2 use their own limit,
    /// {option}`services.gradient.cache.upstreamHttp2QueryConcurrency`, instead.
    #[arg(default_value = "32")]
    pub upstream_query_concurrency: NonZeroUsize,

    /// Maximum number of concurrent narinfo requests to upstream caches that advertise
    /// WantMassQuery over HTTP/2. Such upstream caches each get a separate limit. All other
    /// upstream caches share {option}`services.gradient.cache.upstreamQueryConcurrency`.
    #[arg(default_value = "128")]
    pub upstream_http2_query_concurrency: NonZeroUsize,

    /// Storage limit for NAR files for the whole instance (GB). An upload to any cache can fail
    /// when its size plus 10 MiB is more than the free space. New evaluations for all projects
    /// wait. Per-cache limits still apply. Use `0` to disable this limit.
    #[arg(default_value_t = 0)]
    pub max_storage_gb: u32,

    /// Storage limit for the uploads of one user account (GB). Every stored path that the user
    /// uploaded counts until the server deletes the file, also after the deletion of the cache. An
    /// upload with a key of a cache counts for the user who created that cache. An upload with a key
    /// of a project counts for the user who created that project. Build outputs from workers do not
    /// count. Use `0` to disable this limit.
    #[arg(default_value_t = 0)]
    pub max_user_storage_gb: u32,

    /// Seconds between passes that sign unsigned cache entries. Uploads receive a signature at
    /// once. Only three kinds of rows need this pass. They are subscription placeholders, unsigned
    /// leftovers and published dependency outputs. The cache publishes dependency outputs every
    /// 300 seconds and on every wake.
    #[arg(default_value = "3600")]
    pub sign_sweep_interval_secs: NonZeroU64,

    /// Seconds between passes of the DWARF build ID index backfill. Uploads enter the index
    /// immediately. Only paths cached before the index existed or interrupted by a restart need
    /// the pass.
    #[arg(default_value = "300")]
    pub debug_index_interval_secs: NonZeroU64,
}
