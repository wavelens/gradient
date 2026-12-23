/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::build::{BuildParams, failure_message, submit_build_request};
use crate::commands::logstream::stream_eval_logs;
use crate::commands::poll_evaluation_until_finished::retry_read;
use crate::commands::run_forward::{self, PortForward, parse_forward};
use crate::commands::run_waiting::{WaitingLines, ended_before_start};
use crate::commands::{run_logs, run_terminal};
use crate::input::client_from_config;
use crate::output::{ExitKind, Output};
use crate::tui::watch::eval_is_terminal;
use clap::Args;
use connector::api::{ExecJobStatus, ExecJobSummary, RunOptions};
use std::io::IsTerminal;
use std::process::exit;
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const DEFAULT_TARGET: &str = ".#default";
const LAST_MESSAGES_WAIT: Duration = Duration::from_secs(5);
pub(crate) const INTERRUPTED_EXIT_CODE: i32 = 130;

#[derive(Args, Debug)]
pub struct RunArgs {
    /// Flake attribute to run. A bare `.#name` means `apps.<system>.name` (default: `apps.<system>.default`)
    target: Option<String>,
    /// Track the job log instead of connecting this terminal to the program
    #[arg(long)]
    no_shell: bool,
    /// Number of CPUs for the guest
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    cpus: Option<u32>,
    /// Memory for the guest (MB)
    #[arg(long, value_name = "MB", value_parser = clap::value_parser!(u64).range(1..))]
    memory: Option<u64>,
    /// Give the guest internet access
    #[arg(long)]
    network: bool,
    /// Worker labels the job must have (comma-separated)
    #[arg(long, value_delimiter = ',')]
    labels: Vec<String>,
    /// Limits for total time and time without output (seconds or as `30m`). Workers set upper bounds
    #[arg(long, value_parser = parse_timeout)]
    timeout: Option<u64>,
    /// Target system (default: this machine)
    #[arg(long)]
    system: Option<String>,
    /// Connect this terminal to the program for a running job (no upload and no evaluation)
    #[arg(long, value_name = "JOB_ID", conflicts_with_all = ["target", "no_shell", "cpus", "memory", "network", "labels", "timeout", "system"])]
    attach: Option<String>,
    /// Forward a local port to a port in the guest (example: `ssh -L`, repeatable)
    #[arg(short = 'L', long = "forward", value_name = "[LOCAL:]PORT", value_parser = parse_forward)]
    forwards: Vec<PortForward>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunMode {
    Interactive,
    Logs,
}

pub(crate) fn run_mode(wants_terminal: bool, jobs: usize) -> RunMode {
    match wants_terminal && jobs == 1 {
        true => RunMode::Interactive,
        false => RunMode::Logs,
    }
}

pub async fn handle_run(args: RunArgs, out: Output) {
    if let Some(job) = &args.attach {
        let client = client_from_config(out);
        run_terminal::reattach(&client, job, &args.forwards, out).await;
    }

    let listeners = run_forward::open_local_listeners(&args.forwards, out).await;
    let wants_terminal = !args.no_shell && !out.is_json() && has_terminal();
    let params = BuildParams {
        target: Some(
            args.target
                .clone()
                .unwrap_or_else(|| DEFAULT_TARGET.to_owned()),
        ),
        system: args.system.clone(),
        overrides: Vec::new(),
        run: Some(run_options(&args, wants_terminal)),
    };
    let (client, started) = submit_build_request(params, false, out).await;
    let mut interrupted = std::pin::pin!(tokio::signal::ctrl_c());
    let evaluation = started.evaluation.to_string();
    out.progress(format!("Evaluation: {evaluation}"));

    let jobs = tokio::select! {
        jobs = follow_builds_until_started(&client, &evaluation, out) => jobs,
        _ = &mut interrupted => abort_evaluation(&client, &evaluation, out).await,
    };
    if !listeners.is_empty() {
        if jobs.len() > 1 {
            for job in &jobs {
                let _ = client.exec_jobs().abort(&job.id.to_string(), true).await;
            }
            out.err(
                ExitKind::Api,
                "Each port forward needs exactly one matching job. This run found several.",
            );
        }
        run_forward::start(&client, &jobs[0].id.to_string(), listeners, out);
    }
    match run_mode(wants_terminal, jobs.len()) {
        RunMode::Interactive if !has_finished(jobs[0].status) => {
            run_terminal::attach(&client, &jobs[0].id.to_string(), out).await
        }
        RunMode::Interactive | RunMode::Logs => {
            run_logs::follow(&client, &evaluation, jobs, interrupted, out).await
        }
    }
}

async fn abort_evaluation(client: &connector::Client, evaluation: &str, out: Output) -> ! {
    out.progress(format!("Aborting evaluation {evaluation}..."));
    if let Err(e) = client.evals().abort(evaluation, false).await {
        out.progress(format!("Failed to abort evaluation {evaluation}: {e}"));
    }
    exit(INTERRUPTED_EXIT_CODE)
}

#[expect(
    clippy::disallowed_methods,
    reason = "check only whether stdout is a terminal"
)]
fn has_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn run_options(args: &RunArgs, interactive: bool) -> RunOptions {
    RunOptions {
        interactive,
        cpus: args.cpus,
        memory_mb: args.memory,
        network: args.network.then_some(true),
        labels: (!args.labels.is_empty()).then(|| args.labels.clone()),
        timeout_secs: args.timeout,
        ports: args.forwards.iter().map(|forward| forward.guest).collect(),
    }
}

async fn follow_builds_until_started(
    client: &connector::Client,
    evaluation: &str,
    out: Output,
) -> Vec<ExecJobSummary> {
    let builds = stream_eval_logs(client, evaluation, out);
    tokio::pin!(builds);
    let mut builds_followed = false;
    let mut lines = WaitingLines::default();
    let started = tokio::select! {
        started = wait_until_started(client, evaluation, &mut lines, out) => started,
        followed = &mut builds => {
            if let Err(e) = followed {
                out.progress(format!("Failed to stream build log: {e}"));
            }
            builds_followed = true;
            wait_until_started(client, evaluation, &mut lines, out).await
        }
    };
    let failure = match started {
        Ok(jobs) => return jobs,
        Err(failure) => failure,
    };
    if !builds_followed {
        let _ = tokio::time::timeout(LAST_MESSAGES_WAIT, &mut builds).await;
    }
    let _ = client.evals().abort(evaluation, false).await;
    out.err(ExitKind::Api, failure)
}

async fn wait_until_started(
    client: &connector::Client,
    evaluation: &str,
    lines: &mut WaitingLines,
    out: Output,
) -> Result<Vec<ExecJobSummary>, String> {
    let exec_jobs = client.exec_jobs();
    loop {
        let jobs = retry_read(|| exec_jobs.of_evaluation(evaluation), out)
            .await
            .map_err(|e| format!("Failed to list exec jobs: {e}"))?;
        if jobs.is_empty() {
            if let Some(failure) = failure_without_jobs(client, evaluation).await {
                return Err(failure);
            }
        } else if let Some(failure) = ended_before_start(&jobs) {
            return Err(failure);
        } else if jobs.iter().all(|job| has_started(job.status)) {
            return Ok(jobs);
        } else {
            for line in lines.changed(&jobs) {
                out.progress(line);
            }
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn failure_without_jobs(client: &connector::Client, evaluation: &str) -> Option<String> {
    let eval = client.evals().get(evaluation).await.ok()?;
    eval_is_terminal(eval.status).then(|| {
        failure_message(eval.status, eval.error.as_deref())
            .unwrap_or_else(|| "The exec job did not start for this evaluation.".to_owned())
    })
}

pub(crate) fn has_started(status: ExecJobStatus) -> bool {
    !matches!(
        status,
        ExecJobStatus::Created | ExecJobStatus::Queued | ExecJobStatus::Starting
    )
}

pub(crate) fn has_finished(status: ExecJobStatus) -> bool {
    matches!(
        status,
        ExecJobStatus::Completed | ExecJobStatus::Failed | ExecJobStatus::Aborted
    )
}

pub(crate) fn job_exit_code(status: ExecJobStatus, program_exit_code: Option<i32>) -> i32 {
    match (status, program_exit_code) {
        (ExecJobStatus::Completed, None | Some(0)) => 0,
        (_, Some(code @ 1..=255)) => code,
        _ => 1,
    }
}

pub(crate) fn first_failure(exit_codes: &[i32]) -> i32 {
    exit_codes
        .iter()
        .copied()
        .find(|&code| code != 0)
        .unwrap_or(0)
}

pub(crate) fn parse_timeout(raw: &str) -> Result<u64, String> {
    let invalid =
        || format!("timeout \"{raw}\": use seconds or durations like 90s, 30m, 2h, 1h30m");
    let raw = raw.trim();
    if let Ok(seconds) = raw.parse::<u64>() {
        return (seconds > 0).then_some(seconds).ok_or_else(invalid);
    }

    let mut total: u64 = 0;
    let mut digits = String::new();
    for c in raw.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = unit_seconds(c).ok_or_else(invalid)?;
        let amount: u64 = digits.parse().map_err(|_| invalid())?;
        digits.clear();
        total = amount
            .checked_mul(unit)
            .and_then(|seconds| total.checked_add(seconds))
            .ok_or_else(invalid)?;
    }
    match digits.is_empty() && total > 0 {
        true => Ok(total),
        false => Err(invalid()),
    }
}

fn unit_seconds(unit: char) -> Option<u64> {
    match unit {
        's' => Some(1),
        'm' => Some(60),
        'h' => Some(3600),
        'd' => Some(86400),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_single_job_with_a_terminal_runs_interactively() {
        assert_eq!(run_mode(true, 1), RunMode::Interactive);
        assert_eq!(run_mode(true, 2), RunMode::Logs);
        assert_eq!(run_mode(false, 1), RunMode::Logs);
    }

    #[test]
    fn a_timeout_is_seconds_or_a_duration() {
        assert_eq!(parse_timeout("90"), Ok(90));
        assert_eq!(parse_timeout("90s"), Ok(90));
        assert_eq!(parse_timeout("30m"), Ok(1800));
        assert_eq!(parse_timeout("1h30m"), Ok(5400));
        assert_eq!(parse_timeout("2d"), Ok(172_800));
    }

    #[test]
    fn a_timeout_without_a_positive_amount_or_with_an_unknown_unit_is_refused() {
        for bad in ["", "0", "0m", "m", "10x", "1h30", "-5", "1.5h"] {
            assert!(parse_timeout(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn only_a_completed_job_exits_with_zero_and_a_program_exit_code_from_1_to_255_is_kept() {
        assert_eq!(job_exit_code(ExecJobStatus::Failed, Some(0)), 1);
        assert_eq!(job_exit_code(ExecJobStatus::Aborted, Some(0)), 1);
        assert_eq!(job_exit_code(ExecJobStatus::Completed, Some(0)), 0);
        assert_eq!(job_exit_code(ExecJobStatus::Completed, Some(256)), 1);
        assert_eq!(job_exit_code(ExecJobStatus::Completed, Some(-1)), 1);
        assert_eq!(job_exit_code(ExecJobStatus::Failed, Some(3)), 3);
        assert_eq!(job_exit_code(ExecJobStatus::Completed, None), 0);
        assert_eq!(job_exit_code(ExecJobStatus::Aborted, None), 1);
        assert_eq!(job_exit_code(ExecJobStatus::Failed, None), 1);
    }

    #[test]
    fn several_jobs_exit_with_the_first_non_zero_code() {
        assert_eq!(first_failure(&[0, 4, 2]), 4);
        assert_eq!(first_failure(&[0, 0]), 0);
        assert_eq!(first_failure(&[]), 0);
    }
}
