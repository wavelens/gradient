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

    /// The maximum total bytes that output from one exec job can occupy on the server. Output
    /// uploads that exceed this limit cause the job to fail. Use `null` for no limit.
    pub max_output_bytes_per_job: Option<u64>,
}
