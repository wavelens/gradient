/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::NonZeroU32;

use clap::Args;
use gradient_derive::config_group;

#[config_group("build")]
#[derive(Args, Debug, Clone)]
pub struct BuildArgs {
    /// Build or eval job attempts before a transient failure is permanent.
    #[arg(default_value = "3")]
    pub max_attempts: NonZeroU32,
    /// Free re-queues of a derivation available in a cache within one evaluation, before
    /// building the derivation like any other. A re-queue does not count as a build attempt.
    /// This threshold is the only bound on that loop.
    #[arg(default_value = "2")]
    pub substitute_miss_escalation_threshold: NonZeroU32,
    /// Times a build can retry after missing inputs before failing instead of retrying again.
    #[arg(default_value = "3")]
    pub inputs_unavailable_max_loops: NonZeroU32,
    /// Seconds before retrying a transient build failure, doubled for every previous attempt.
    #[arg(default_value = "30")]
    pub retry_backoff_secs: u64,
    /// Build timeout in seconds for derivations without `timeout`. Set it to `0` to disable
    /// the timeout.
    #[arg(default_value = "14400")]
    pub default_timeout_secs: u64,
    /// Timeout in seconds without build output for derivations without `maxSilent`. Set it to
    /// `0` to disable the timeout.
    #[arg(default_value = "3600")]
    pub default_max_silent_secs: u64,
    /// Unfinished evaluations that one exec job can start through build requests.
    #[arg(default_value = "10")]
    pub max_unfinished_build_requests_per_exec_job: NonZeroU32,
    /// Nested levels of build requests from exec jobs. Jobs of an unapproved fork pull request
    /// can start one level.
    #[arg(default_value = "3")]
    pub max_build_request_depth: NonZeroU32,
    /// Upper limit in seconds for the build timeout of every derivation, also of derivations that
    /// disable their timeout. Set it to `0` to disable the limit.
    #[arg(default_value = "604800")]
    pub max_timeout_secs: u64,
    /// Upper limit in seconds for the time without build output of every derivation, also of
    /// derivations that disable their `maxSilent` timeout. Set it to `0` to disable the limit.
    #[arg(default_value = "604800")]
    pub max_silent_secs: u64,
}
