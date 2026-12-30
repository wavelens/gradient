// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::{Client, ConnectorError, http};
use async_stream::stream;
use futures::stream::{Stream, StreamExt};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout};

const LOG_READ_TIMEOUT_SECS: u64 = 60;
const LOG_READ_TIMEOUT: Duration = Duration::from_secs(LOG_READ_TIMEOUT_SECS);
const MAX_ATTEMPTS_WITHOUT_LOG_TEXT: u32 = 12;
const MAX_RECONNECT_DELAY_SECS: u64 = 30;

impl Client {
    pub(crate) async fn stream_log_lines<F: Fn(&ConnectorError)>(
        &self,
        path_segments: &[&str],
        on_reconnect: F,
    ) -> Result<impl Stream<Item = Result<String, ConnectorError>> + use<F>, ConnectorError> {
        let client = self.clone();
        let path_segments: Vec<String> = path_segments.iter().map(|s| (*s).to_owned()).collect();
        let connect = move || {
            let segments: Vec<&str> = path_segments.iter().map(String::as_str).collect();
            let request =
                client.authenticated_request_without_time_limit(reqwest::Method::POST, &segments);
            async move { http::json_lines(request?.send().await?).await }
        };
        open_log_stream(connect, on_reconnect).await
    }
}

async fn open_log_stream<Connection, Text>(
    connect: impl Fn() -> Connection,
    on_reconnect: impl Fn(&ConnectorError),
) -> Result<impl Stream<Item = Result<String, ConnectorError>>, ConnectorError>
where
    Connection: Future<Output = Result<Text, ConnectorError>>,
    Text: Stream<Item = Result<String, ConnectorError>>,
{
    let first_connection = within_read_timeout(connect()).await??;
    Ok(stream! {
        let mut connection = Ok(first_connection);
        let mut returned = ReturnedLineHashes::default();
        let mut attempts_without_text = 0;
        loop {
            let connected_at = Instant::now();
            let error = match connection {
                Ok(text) => {
                    let mut text = Box::pin(text);
                    loop {
                        match within_read_timeout(text.next()).await {
                            Ok(Some(Ok(chunk))) => {
                                let new_lines = returned.take_new_lines(&chunk);
                                if !new_lines.is_empty()
                                    || connected_at.elapsed() >= LOG_READ_TIMEOUT
                                {
                                    attempts_without_text = 0;
                                }
                                if !new_lines.is_empty() {
                                    yield Ok(new_lines);
                                }
                            }
                            Ok(Some(Err(e))) | Err(e) => break Some(e),
                            Ok(None) => break None,
                        }
                    }
                }
                Err(e) => Some(e),
            };
            let retry = error.as_ref().filter(|e| {
                e.is_transient() && attempts_without_text < MAX_ATTEMPTS_WITHOUT_LOG_TEXT
            });
            let Some(retry) = retry else {
                if let Some(line) = returned.last_line_without_newline_if_new() {
                    yield Ok(line);
                }
                if let Some(e) = error {
                    yield Err(e);
                }
                return;
            };
            on_reconnect(retry);
            let delay_secs = (1 << attempts_without_text).min(MAX_RECONNECT_DELAY_SECS);
            sleep(Duration::from_secs(delay_secs)).await;
            attempts_without_text += 1;
            returned.reset_for_connection();
            connection = within_read_timeout(connect()).await.flatten();
        }
    })
}

async fn within_read_timeout<T>(read: impl Future<Output = T>) -> Result<T, ConnectorError> {
    timeout(LOG_READ_TIMEOUT, read).await.map_err(|_| {
        ConnectorError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("No log data arrived for {LOG_READ_TIMEOUT_SECS} seconds."),
        ))
    })
}

/// Every new connection makes the server send the log again from the first line. This struct keeps
/// the hashes of all lines already returned, in order, for each build name, so the reader can spot
/// repeated lines.
#[derive(Default)]
struct ReturnedLineHashes {
    by_build_name: HashMap<u64, ReturnedLinesOfBuild>,
    unfinished_line: String,
}

#[derive(Default)]
struct ReturnedLinesOfBuild {
    line_hashes: Vec<u64>,
    received_on_this_connection: usize,
}

impl ReturnedLineHashes {
    fn reset_for_connection(&mut self) {
        self.unfinished_line.clear();
        for build in self.by_build_name.values_mut() {
            build.received_on_this_connection = 0;
        }
    }

    fn take_new_lines(&mut self, chunk: &str) -> String {
        self.unfinished_line.push_str(chunk);
        let finished = self.unfinished_line.rfind('\n').map_or(0, |at| at + 1);
        let unfinished_line = self.unfinished_line.split_off(finished);
        let lines = std::mem::replace(&mut self.unfinished_line, unfinished_line);
        lines
            .split_inclusive('\n')
            .filter(|line| self.record_line_and_return_whether_new(line))
            .collect()
    }

    fn last_line_without_newline_if_new(&mut self) -> Option<String> {
        let line = std::mem::take(&mut self.unfinished_line);
        (!line.is_empty() && self.record_line_and_return_whether_new(&line)).then_some(line)
    }

    fn record_line_and_return_whether_new(&mut self, line: &str) -> bool {
        let build_name = line.split_once("> ").map_or("", |(name, _)| name);
        let build = self.by_build_name.entry(hash(build_name)).or_default();
        let line_hash = hash(line);
        let position = build.received_on_this_connection;
        build.received_on_this_connection += 1;
        if build.line_hashes.get(position) == Some(&line_hash) {
            return false;
        }
        build.line_hashes.truncate(position);
        build.line_hashes.push(line_hash);
        true
    }
}

fn hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;
    use std::cell::RefCell;

    type Connection = Result<Vec<Result<String, ConnectorError>>, ConnectorError>;

    fn server_error() -> ConnectorError {
        ConnectorError::Api {
            status: StatusCode::BAD_GATEWAY,
            message: String::new(),
            machine_readable_parts: Box::default(),
        }
    }

    fn text(chunks: &[&str]) -> Vec<Result<String, ConnectorError>> {
        chunks.iter().map(|chunk| Ok((*chunk).to_owned())).collect()
    }

    fn cut_after(chunks: &[&str]) -> Connection {
        let mut items = text(chunks);
        items.push(Err(server_error()));
        Ok(items)
    }

    async fn read(connections: Vec<Connection>) -> (String, Option<ConnectorError>, usize) {
        let connections = RefCell::new(connections.into_iter());
        let reconnects = RefCell::new(0);
        let log = open_log_stream(
            || {
                let next = connections
                    .borrow_mut()
                    .next()
                    .unwrap_or(Err(server_error()));
                std::future::ready(next.map(futures::stream::iter))
            },
            |_| *reconnects.borrow_mut() += 1,
        )
        .await
        .unwrap();
        let items: Vec<_> = log.collect().await;
        let mut shown = String::new();
        let mut error = None;
        for item in items {
            match item {
                Ok(chunk) => shown.push_str(&chunk),
                Err(e) => error = Some(e),
            }
        }
        let reconnects = *reconnects.borrow();
        (shown, error, reconnects)
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_connection_adds_only_the_lines_not_shown_before() {
        let (shown, error, reconnects) = read(vec![
            cut_after(&["", "a> 1\nb> 1\n", "a> 2\na> "]),
            Err(server_error()),
            Ok(text(&["a> 1\na> 2\na> 3\n", "b> 1\nb> 1\n", "b> end"])),
        ])
        .await;

        assert_eq!(shown, "a> 1\nb> 1\na> 2\na> 3\nb> 1\nb> end");
        assert!(error.is_none());
        assert_eq!(reconnects, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_log_of_a_new_attempt_is_shown_from_its_first_different_line() {
        let (shown, _, _) = read(vec![
            cut_after(&["start\nfirst attempt\nfailed\n"]),
            Ok(text(&["start\nsecond attempt\nfailed\n"])),
        ])
        .await;

        assert_eq!(
            shown,
            "start\nfirst attempt\nfailed\nsecond attempt\nfailed\n"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_permanent_error_ends_the_log() {
        let (shown, error, reconnects) = read(vec![
            cut_after(&["one\ntw"]),
            Err(ConnectorError::Unauthorized(None)),
        ])
        .await;

        assert_eq!(shown, "one\n");
        assert!(matches!(error, Some(ConnectorError::Unauthorized(_))));
        assert_eq!(reconnects, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_never_sends_new_text_ends_the_log_with_its_error() {
        let (shown, error, reconnects) = read(vec![cut_after(&["one\n"])]).await;

        assert_eq!(shown, "one\n");
        assert!(matches!(error, Some(ConnectorError::Api { .. })));
        assert_eq!(
            reconnects,
            usize::try_from(MAX_ATTEMPTS_WITHOUT_LOG_TEXT).unwrap()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn connections_that_all_stay_silent_end_the_log() {
        let connections = RefCell::new(0);
        let log = open_log_stream(
            || {
                *connections.borrow_mut() += 1;
                std::future::ready(Ok(
                    futures::stream::pending::<Result<String, ConnectorError>>(),
                ))
            },
            |_| {},
        )
        .await
        .unwrap();

        let items: Vec<_> = timeout(Duration::from_secs(24 * 60 * 60), log.collect())
            .await
            .expect("the log ends");
        assert!(matches!(items.as_slice(), [Err(ConnectorError::Io(_))]));
        assert_eq!(*connections.borrow(), MAX_ATTEMPTS_WITHOUT_LOG_TEXT + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_connection_is_replaced() {
        let connections = RefCell::new(0);
        let log = open_log_stream(
            || {
                *connections.borrow_mut() += 1;
                let silent = *connections.borrow() == 1;
                let rest = match silent {
                    true => futures::stream::pending().boxed(),
                    false => futures::stream::empty().boxed(),
                };
                std::future::ready(Ok(futures::stream::iter(text(&["one\n"])).chain(rest)))
            },
            |e| assert!(e.to_string().contains("60 seconds"), "{e}"),
        )
        .await
        .unwrap();

        let shown: Vec<String> = log.map(Result::unwrap).collect().await;
        assert_eq!(shown, ["one\n"]);
        assert_eq!(*connections.borrow(), 2);
    }
}
