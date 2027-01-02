/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::{NonZeroU32, NonZeroU64};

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

    /// Minimum seconds between two polls of a repository polling trigger or a Nix channel polling
    /// trigger. This value is the poll interval for triggers with a shorter interval. Scans for due
    /// triggers happen every 5 seconds.
    #[arg(default_value = "60")]
    #[show_in_admin_config_view]
    pub min_poll_interval_secs: NonZeroU32,
}

#[cfg(test)]
mod tests {
    use crate::Cli;
    use clap::{CommandFactory, error::ErrorKind};
    use std::num::NonZeroU32;

    fn parse_min_poll_interval(arguments: &[&str]) -> Result<u32, ErrorKind> {
        Cli::command()
            .mut_args(|arg| arg.env(None))
            .try_get_matches_from([&["gradient-server"], arguments].concat())
            .map(|matches| {
                matches
                    .get_one::<NonZeroU32>("scheduler-min-poll-interval-secs")
                    .map_or(0, |seconds| seconds.get())
            })
            .map_err(|error| error.kind())
    }

    #[test]
    fn the_minimum_poll_interval_is_60_seconds_by_default_and_never_zero() {
        let flag = "--scheduler-min-poll-interval-secs";
        assert_eq!(parse_min_poll_interval(&[]), Ok(60));
        assert_eq!(parse_min_poll_interval(&[flag, "1"]), Ok(1));
        assert_eq!(
            parse_min_poll_interval(&[flag, "0"]),
            Err(ErrorKind::ValueValidation)
        );
    }
}
