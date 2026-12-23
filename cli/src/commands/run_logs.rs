/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::poll_evaluation_until_finished::retry_read;
use crate::commands::run::{
    INTERRUPTED_EXIT_CODE, first_failure, has_finished, has_started, job_exit_code,
};
use crate::logfmt::{StreamingTerminalEscapeSequenceFilter, stdout_filter_mode};
use crate::output::{ExitKind, Output};
use connector::api::{ExecJobStatus, ExecJobSummary};
use std::pin::Pin;
use std::process::exit;
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_secs(1);

struct FollowedJob {
    id: String,
    attr: String,
    printed: usize,
    lines: LinePrefixer,
    finished: bool,
    streaming_terminal_escape_filter: StreamingTerminalEscapeSequenceFilter,
}

pub(crate) async fn follow(
    client: &connector::Client,
    evaluation: &str,
    jobs: Vec<ExecJobSummary>,
    interrupted: Pin<&mut impl Future>,
    out: Output,
) -> ! {
    let prefixed = jobs.len() > 1;
    let mut followed: Vec<FollowedJob> = jobs
        .iter()
        .map(|job| FollowedJob::new(job, prefixed))
        .collect();
    tokio::select! {
        never = print_until_done_and_exit(client, evaluation, &mut followed, out) => never,
        _ = interrupted => abort_unfinished(client, &followed, out).await,
    }
}

async fn print_until_done_and_exit(
    client: &connector::Client,
    evaluation: &str,
    followed: &mut [FollowedJob],
    out: Output,
) -> ! {
    let exec_jobs = client.exec_jobs();
    let prefixed = followed.len() > 1;
    let mut exit_codes = Vec::new();
    loop {
        let statuses = retry_read(|| exec_jobs.of_evaluation(evaluation), out)
            .await
            .unwrap_or_else(|e| out.fail(e));
        for job in followed.iter_mut().filter(|job| !job.finished) {
            let Some(summary) = statuses.iter().find(|s| s.id.to_string() == job.id) else {
                out.err(
                    ExitKind::Api,
                    format!("This exec job disappeared from the server: {}", job.id),
                );
            };
            if has_started(summary.status) {
                job.print_new_output(client, out).await;
            }
            if has_finished(summary.status) {
                job.finish(summary, prefixed, out);
                exit_codes.push(job_exit_code(summary.status, summary.program_exit_code));
            }
        }
        if followed.iter().all(|job| job.finished) {
            exit(first_failure(&exit_codes));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn abort_unfinished(client: &connector::Client, followed: &[FollowedJob], out: Output) -> ! {
    out.progress("Aborting unfinished jobs...");
    for job in followed.iter().filter(|job| !job.finished) {
        if let Err(e) = client.exec_jobs().abort(&job.id, false).await {
            out.progress(format!("Failed to abort job {}: {e}", job.id));
        }
    }
    exit(INTERRUPTED_EXIT_CODE)
}

impl FollowedJob {
    fn new(job: &ExecJobSummary, prefixed: bool) -> Self {
        Self {
            id: job.id.to_string(),
            attr: job.entry_point.clone(),
            printed: 0,
            lines: LinePrefixer::new(prefixed.then(|| format!("{} | ", job.entry_point))),
            finished: false,
            streaming_terminal_escape_filter: StreamingTerminalEscapeSequenceFilter::new(
                stdout_filter_mode(),
            ),
        }
    }

    async fn print_new_output(&mut self, client: &connector::Client, out: Output) {
        let exec_jobs = client.exec_jobs();
        let exec_job_log_after_printed_reply =
            retry_read(|| exec_jobs.log(&self.id, self.printed), out)
                .await
                .unwrap_or_else(|e| {
                    out.err(
                        ExitKind::from(&e),
                        format!("Failed to read the log of {}: {e}", self.attr),
                    )
                });
        if exec_job_log_after_printed_reply.offset != self.printed {
            out.progress(format!("Logs for {} resumed in a new attempt.", self.attr));
        }
        self.printed = exec_job_log_after_printed_reply.total_bytes;
        let fresh = exec_job_log_after_printed_reply.log;
        if fresh.is_empty() {
            return;
        }
        out.write_filtered_log_chunk_to_stdout_without_newline_and_flush(
            &mut self.streaming_terminal_escape_filter,
            &self.lines.prefix(&fresh),
        );
    }

    fn finish(&mut self, summary: &ExecJobSummary, prefixed: bool, out: Output) {
        self.finished = true;
        if self.lines.end_line() {
            out.write_filtered_log_chunk_to_stdout_without_newline_and_flush(
                &mut self.streaming_terminal_escape_filter,
                "\n",
            );
        }
        let message = summary.message.as_deref().filter(|m| !m.is_empty());
        match message {
            Some(message) => out.progress(format!(
                "{} exited with status {}: {message}",
                self.attr, summary.status
            )),
            None if prefixed || summary.status != ExecJobStatus::Completed => out.progress(
                format!("{} exited with status {}.", self.attr, summary.status),
            ),
            None => {}
        }
    }
}

struct LinePrefixer {
    prefix: Option<String>,
    mid_line: bool,
}

impl LinePrefixer {
    fn new(prefix: Option<String>) -> Self {
        Self {
            prefix,
            mid_line: false,
        }
    }

    fn prefix(&mut self, text: &str) -> String {
        let mut prefixed = String::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            if let Some(prefix) = self.prefix.as_deref().filter(|_| !self.mid_line) {
                prefixed.push_str(prefix);
            }
            prefixed.push_str(line);
            self.mid_line = !line.ends_with('\n');
        }
        prefixed
    }

    fn end_line(&mut self) -> bool {
        std::mem::replace(&mut self.mid_line, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_of_several_jobs_carries_the_attribute_even_across_polls() {
        let mut lines = LinePrefixer::new(Some("apps.x.train | ".into()));

        assert_eq!(
            lines.prefix("epoch 1\nepo"),
            "apps.x.train | epoch 1\napps.x.train | epo"
        );
        assert_eq!(lines.prefix("ch 2\n"), "ch 2\n");
        assert!(!lines.end_line());
    }

    #[test]
    fn a_single_job_prints_its_output_unchanged() {
        let mut lines = LinePrefixer::new(None);

        assert_eq!(lines.prefix("a\nb"), "a\nb");
        assert!(lines.end_line());
    }
}
