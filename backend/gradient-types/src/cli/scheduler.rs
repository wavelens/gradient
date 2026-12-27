/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::NonZeroU64;

use clap::{Args, ValueEnum};
use gradient_derive::config_group;

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScoringPolicy {
    Simple,
    ResourceAware,
    RoundRobin,
}

#[config_group("scheduler")]
#[derive(Args, Debug, Clone)]
pub struct SchedulerArgs {
    /// Policy to rank queued jobs for the requesting worker. `simple` can rank by availability of
    /// the path, NAR size, dependency count, wait time, builtins and reservation of fetch
    /// workers. `resource-aware` can rank by those factors plus memory fit, worker saturation,
    /// CPU, disk and network affinity and `preferLocalBuild`. `round-robin` can give the oldest
    /// queued job to every worker with a free slot and skip resource checks.
    #[arg(value_enum, default_value_t = ScoringPolicy::ResourceAware)]
    #[show_in_admin_config_view]
    pub scoring_policy: ScoringPolicy,

    /// Seconds for every member of a cluster job attempt to accept its assignment. Attempts not
    /// accepted by all members in time abort, and their cluster jobs return to the queue.
    #[arg(default_value = "30")]
    pub cluster_prepare_timeout_secs: NonZeroU64,

    /// Seconds cluster jobs that can start wait for enough simultaneously idle workers before
    /// reserving a placement. Reserved workers receive no new single jobs until the cluster
    /// job's start or the reservation's expiry.
    #[arg(default_value = "600")]
    pub cluster_reserve_after_secs: NonZeroU64,

    /// Number of seconds to keep a reservation for a cluster job before release. Cluster jobs wait
    /// one cluster-reserve-after period before they can reserve workers again.
    #[arg(default_value = "1800")]
    pub cluster_reserve_timeout_secs: NonZeroU64,

    /// Seconds for a worker to respond to an input fetch. A different worker takes over a fetch
    /// with no response in time if that worker can fetch it. Waiting evaluations end in failure if
    /// no connected workers remain.
    #[arg(default_value = "3600")]
    pub input_fetch_timeout_secs: NonZeroU64,

    /// The window in seconds around a build's expected upload time where other builds' uploads count
    /// as simultaneous. These uploads and all due downloads need storage time. The scheduler can
    /// subtract 1 point from the build score for each second of that storage time. Only builds with a
    /// transfer larger than 1 MiB get a penalty. Uploads that don't start within this many seconds of
    /// the expected time no longer count. Use 0 to disable the score penalty.
    #[arg(default_value = "120")]
    pub storage_backlog_secs: u64,
}
