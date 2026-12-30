/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::output::{ExitKind, Output};
use crate::tui::watch::eval_is_terminal;
use connector::api::{AbortReason, EvaluationResponse};
use connector::{Client, ConnectorError};
use std::time::Duration;
use tokio::time::Instant;

pub const WATCH_POLL: Duration = Duration::from_secs(5);
pub const GRADIENT_WAIT_MAX_SECONDS: &str = "GRADIENT_WAIT_MAX_SECONDS";

pub async fn retry_read<T, Reply>(
    read: impl Fn() -> Reply,
    out: Output,
) -> Result<T, ConnectorError>
where
    Reply: Future<Output = Result<T, ConnectorError>>,
{
    let mut notice_shown = false;
    loop {
        match read().await {
            Err(e) if e.is_transient() => {
                if !std::mem::replace(&mut notice_shown, true) {
                    out.progress(format!("The server did not answer: {e}. Trying again..."));
                }
                tokio::time::sleep(WATCH_POLL).await;
            }
            settled => return settled,
        }
    }
}

pub async fn poll_evaluation_until_terminal(
    client: &Client,
    evaluation: &str,
    deadline: Option<Instant>,
    mut on_status_change: impl FnMut(&EvaluationResponse),
) -> Result<EvaluationResponse, ConnectorError> {
    let mut last_read: Option<EvaluationResponse> = None;
    loop {
        let polled = client.evals().get(evaluation).await;
        match &polled {
            Ok(eval) => {
                if last_read
                    .as_ref()
                    .is_none_or(|last| last.status != eval.status)
                {
                    on_status_change(eval);
                }
                if eval_is_terminal(eval.status) {
                    return polled;
                }
            }
            Err(e) if !e.is_transient() => return polled,
            Err(_) => {}
        }

        let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if left.is_some_and(|left| left.is_zero()) {
            return polled.or_else(|e| last_read.ok_or(e));
        }
        if let Ok(eval) = polled {
            last_read = Some(eval);
        }
        tokio::time::sleep(left.map_or(WATCH_POLL, |left| left.min(WATCH_POLL))).await;
    }
}

fn evaluation_status_line_note(eval: &EvaluationResponse) -> Option<String> {
    match &eval.history.abort_reason {
        Some(AbortReason::User) => eval
            .history
            .aborted_by
            .as_ref()
            .map(|user| format!("aborted by {user}")),
        Some(AbortReason::Superseded) => eval.history.superseded_by.as_ref().map(|evaluation| {
            format!("A newer push to the branch replaced this evaluation with {evaluation}")
        }),
        Some(AbortReason::NoConnectedWorkerCanBuildRequiredSystems) => {
            Some("No connected worker can build the required system.".to_owned())
        }
        None if eval_is_terminal(eval.status) => None,
        None => eval
            .history
            .expected_duration_ms
            .map(|ms| format!("about {} minutes on average", ms.div_ceil(60_000))),
    }
}

pub async fn print_status_changes_and_exit(
    client: &Client,
    evaluation: &str,
    timeout: Option<Duration>,
    out: Output,
) -> ! {
    let eval = poll_evaluation_until_terminal(
        client,
        evaluation,
        timeout.map(|timeout| Instant::now() + timeout),
        |eval| {
            out.ok(&serde_json::json!({
                "evaluation": eval.id,
                "status": eval.status,
                "error": eval.error,
                "abort_reason": eval.history.abort_reason,
                "aborted_by": eval.history.aborted_by,
                "superseded_by": eval.history.superseded_by,
                "expected_duration_ms": eval.history.expected_duration_ms,
            }));
            let line = format!("Evaluation {}: {}", eval.id, eval.status);
            out.human(match evaluation_status_line_note(eval) {
                Some(note) => format!("{line} ({note})"),
                None => line,
            });
        },
    )
    .await
    .unwrap_or_else(|e| out.fail(e));

    match ExitKind::exit_kind_from_evaluation_status(eval.status) {
        Some(kind) => {
            if let Some(error) = eval.error.as_deref().filter(|_| !out.is_json()) {
                out.progress(error);
            }
            kind.exit_with_code_without_printing()
        }
        None => out.err(
            ExitKind::EvaluationTimeout,
            format!(
                "Evaluation {evaluation} still in {} after {} seconds.",
                eval.status,
                timeout.unwrap_or_default().as_secs()
            ),
        ),
    }
}
