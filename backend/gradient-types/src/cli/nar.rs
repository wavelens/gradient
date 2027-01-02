/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::{NonZeroU64, NonZeroUsize};

use clap::Args;
use gradient_derive::config_group;

#[config_group("nar")]
#[derive(Args, Debug, Clone)]
pub struct NarArgs {
    /// Maximum size in bytes of a NAR uploaded to the cache upload endpoint.
    #[arg(default_value = "536870912")]
    pub max_upload_size: NonZeroUsize,

    /// Size in bytes up to which NAR downloads come from the server itself instead of a
    /// presigned S3 URL. NARs up to this size also stay in the in-memory cache. Uploads do not
    /// depend on this value.
    #[arg(default_value_t = 1024 * 1024)]
    pub small_bytes: u64,

    /// Capacity in bytes of the in-memory NAR cache. Set it to `0` to disable the cache.
    #[arg(default_value_t = 512 * 1024 * 1024)]
    pub hot_cache_bytes: u64,

    /// Seconds to wait for a NAR object stream from storage (for example an S3 GET) before
    /// answering the worker with `NarAbort`. Workers retry after a `NarAbort`.
    #[arg(default_value = "60")]
    pub storage_open_timeout_secs: NonZeroU64,

    /// Seconds an outbound `NarPush` chunk can wait while no queued message leaves the WebSocket.
    /// A longer wait stops the transfer with `NarAbort`. The wait counts once for each started
    /// 512 KiB of the last message. The default of 30 seconds can detect a stopped connection after
    /// 60 seconds for a default chunk and after up to 270 seconds for a full group of small NARs.
    #[arg(default_value = "30")]
    pub send_chunk_timeout_secs: NonZeroU64,

    /// Size in bytes of each outbound `NarPush` chunk, from 4 KiB to 4 MiB.
    /// Smaller chunks can help slow or high-latency links like Tailscale over DERP.
    #[arg(
        value_parser = clap::value_parser!(u64).range(crate::NAR_CHUNK_BYTES_RANGE),
        default_value_t = 512 * 1024,
    )]
    pub chunk_bytes: u64,

    /// NAR serving tasks that can run at once per worker connection, bounding memory and
    /// storage fan-out for large batches.
    #[arg(default_value = "32")]
    pub max_concurrent_serves: NonZeroUsize,

    /// NAR downloads from storage that can run at once across all connections, keeping the
    /// storage near its best total throughput. Sessions of cache clients can use at most half.
    /// One worker can use at most a quarter for large NARs and a sixteenth for evaluation caches.
    /// A slow worker then leaves downloads for other workers. This value can also delay builds. A
    /// build with large downloads can wait while that many other large downloads take place.
    #[arg(default_value = "64")]
    pub max_concurrent_downloads: NonZeroUsize,

    /// Maximum age in seconds for unfinished uploads. Use the last write as the start of the age.
    /// Use this limit for files staged under {file}`<services.gradient.baseDir>` and chunked HTTP
    /// uploads in NAR storage. The next cleanup can remove uploads older than this. Set the value to
    /// `0` to keep all unfinished uploads.
    #[arg(default_value_t = 86400)]
    pub partial_ttl_secs: u64,
}
