/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use clap::Args;
use gradient_derive::config_group;

#[config_group("exec")]
#[derive(Args, Debug, Clone)]
pub struct ExecArgs {
    /// Whether to enable exec jobs. When disabled, exec entry points fail with a message
    /// instead of starting a job.
    #[arg(default_value = "true")]
    pub enable: bool,

    /// Maximum total bytes that the outputs of one exec job can occupy on the server. The server
    /// can reject uploads that go over this limit. Set it to `0` for no limit.
    #[arg(default_value = "53687091200")]
    pub max_output_bytes_per_job: u64,

    /// Maximum number of exec jobs for one evaluation. Each node of an app is one job.
    /// Evaluations that require more fail every exec app.
    #[arg(default_value = "500")]
    pub max_jobs: u32,

    /// The maximum number of `dependsOn` patterns that one exec app can have. Apps with more
    /// patterns than this fail.
    #[arg(default_value = "50")]
    pub max_depends_on_patterns: u32,

    /// The maximum size of the exec settings of one app, in bytes, as JSON. Apps that have a
    /// larger config fail.
    #[arg(default_value = "262144")]
    pub max_spec_bytes: u64,
}
