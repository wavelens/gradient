/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::poll_evaluation_until_finished::retry_read;
use crate::output::Output;
use connector::{ConnectorError, LiveUpdateEvent};
use futures::{Stream, StreamExt};
use std::time::Duration;

const FOLLOWED_EVALUATION_OR_BUILD_FINISH_RECHECK_INTERVAL: Duration = Duration::from_secs(15);
const RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// Finish checks run right after socket open, after each status event and on a timer. The server can drop events for clients that lag behind.
pub async fn print_live_events_until_finished<Events, Connection, Finished>(
    connect: impl Fn() -> Connection,
    finished: impl Fn() -> Finished,
    out: Output,
) where
    Connection: Future<Output = Result<Events, ConnectorError>>,
    Events: Stream<Item = Result<LiveUpdateEvent, ConnectorError>>,
    Finished: Future<Output = Result<bool, ConnectorError>>,
{
    let mut events = Box::pin(connect().await.unwrap_or_else(|e| out.fail(e)));
    let mut recheck = tokio::time::interval(FOLLOWED_EVALUATION_OR_BUILD_FINISH_RECHECK_INTERVAL);
    loop {
        let connected = tokio::select! {
            _ = recheck.tick() => true,
            event = events.next() => match event {
                Some(Ok(event)) => {
                    out.ok(&event);
                    out.human(format!("{} {} {}", event.at, event.event, event.content));
                    if event.event.ends_with(".progress") || event.event.ends_with(".activity") {
                        continue;
                    }
                    true
                }
                Some(Err(e)) if !e.is_transient() => out.fail(e),
                Some(Err(_)) | None => false,
            },
        };
        if retry_read(&finished, out)
            .await
            .unwrap_or_else(|e| out.fail(e))
        {
            return;
        }
        if !connected {
            out.progress("The live connection ended. Connecting again...");
            tokio::time::sleep(RECONNECT_DELAY).await;
            events.set(
                retry_read(&connect, out)
                    .await
                    .unwrap_or_else(|e| out.fail(e)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn build_successful_live_update_event_with_name(
        name: &str,
    ) -> Result<LiveUpdateEvent, ConnectorError> {
        Ok(LiveUpdateEvent {
            event: name.to_owned(),
            at: "2026-11-09T00:00:00Z".to_owned(),
            content: serde_json::json!({}),
        })
    }

    #[tokio::test]
    async fn live_event_follow_stops_when_finish_check_done_after_start_or_status_event_but_not_after_progress_event()
     {
        let checks = AtomicUsize::new(0);
        print_live_events_until_finished(
            || async {
                Ok(futures::stream::iter([
                    build_successful_live_update_event_with_name("build.progress"),
                    build_successful_live_update_event_with_name("build.status_changed"),
                ])
                .chain(futures::stream::pending()))
            },
            || async { Ok(checks.fetch_add(1, Ordering::SeqCst) == 1) },
            Output::new(true),
        )
        .await;
        assert_eq!(checks.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn following_continues_after_a_closed_connection_and_a_failed_status_request() {
        let server_error = || ConnectorError::Api {
            status: reqwest::StatusCode::BAD_GATEWAY,
            message: String::new(),
            machine_readable_parts: Box::default(),
        };
        let connections = AtomicUsize::new(0);
        let checks = AtomicUsize::new(0);
        print_live_events_until_finished(
            || async {
                match connections.fetch_add(1, Ordering::SeqCst) {
                    1 => Err(server_error()),
                    _ => Ok(futures::stream::empty()),
                }
            },
            || async {
                match checks.fetch_add(1, Ordering::SeqCst) {
                    1 => Err(server_error()),
                    _ => Ok(connections.load(Ordering::SeqCst) == 3),
                }
            },
            Output::new(true),
        )
        .await;
        assert_eq!(connections.load(Ordering::SeqCst), 3);
    }
}
