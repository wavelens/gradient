/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::authorization::WebSocketAuthorizationRecheck;
use crate::error::WebResult;
use async_stream::stream;
use axum::body::Body;
use futures::stream::BoxStream;
use futures::{Stream, StreamExt, pin_mut};
use gradient_core::ServerState;
use gradient_db::status::log_tail::LogTail;
use gradient_types::BuildAttemptId;
use std::sync::Arc;
use std::time::Duration;

pub const KEEPALIVE: Duration = Duration::from_secs(15);
pub const MAX_CHUNK_BYTES: usize = 256 * 1024;

/// Idle proxies cut a silent stream, and the client drops a chunk above its line cap.
pub fn keepalive_chunks<S, E>(inner: S) -> impl Stream<Item = Result<String, E>>
where
    S: Stream<Item = Result<String, E>>,
{
    stream! {
        yield Ok(String::new());
        pin_mut!(inner);
        loop {
            match tokio::time::timeout(KEEPALIVE, inner.next()).await {
                Ok(Some(Ok(chunk))) => {
                    for piece in split_chunk(chunk) {
                        yield Ok(piece);
                    }
                }
                Ok(Some(Err(e))) => {
                    yield Err(e);
                    break;
                }
                Ok(None) => break,
                Err(_) => yield Ok(String::new()),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("The caller no longer has access to this log.")]
struct LogAccessEnded;

pub fn chunks_until_access_lost<S>(
    log: S,
    access: WebSocketAuthorizationRecheck,
) -> impl Stream<Item = Result<String, axum::Error>>
where
    S: Stream<Item = Result<String, axum::Error>>,
{
    stream! {
        let access_lost = access.wait_until_access_lost();
        pin_mut!(log, access_lost);
        loop {
            let chunk = tokio::select! {
                biased;
                _ = &mut access_lost => Some(Err(axum::Error::new(LogAccessEnded))),
                chunk = log.next() => chunk,
            };
            let Some(chunk) = chunk else { break };
            let ended = chunk.is_err();
            yield chunk;
            if ended {
                break;
            }
        }
    }
}

pub fn split_chunk(chunk: String) -> Vec<String> {
    if chunk.len() <= MAX_CHUNK_BYTES {
        return vec![chunk];
    }

    let mut pieces = Vec::new();
    let mut rest = chunk.as_str();
    while rest.len() > MAX_CHUNK_BYTES {
        let limit = char_boundary_at_or_below(rest, MAX_CHUNK_BYTES);
        let cut = rest[..limit].rfind('\n').map_or(limit, |at| at + 1);
        pieces.push(rest[..cut].to_owned());
        rest = &rest[cut..];
    }
    if !rest.is_empty() {
        pieces.push(rest.to_owned());
    }

    pieces
}

pub(crate) fn char_boundary_at_or_below(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LogBodyFormat {
    Text,
    JsonAnswer,
}

pub async fn stream_filtered_log(
    state: Arc<ServerState>,
    attempt: Option<BuildAttemptId>,
    format: LogBodyFormat,
    filter: impl Fn(String) -> String + Send + 'static,
) -> WebResult<Body> {
    let mut tail = LogTail::default();
    let first = match attempt {
        Some(attempt) => {
            tail.appended(&state.web_db, state.log_storage.as_ref(), attempt)
                .await?
        }
        None => None,
    };
    let parts = async_stream::try_stream! {
        if format == LogBodyFormat::JsonAnswer {
            yield r#"{"error":false,"message":""#.to_owned();
        }
        let mut part = first;
        while let Some(attempt) = attempt
            && let Some(stored) = part
        {
            let text = filter(stored);
            yield match format {
                LogBodyFormat::Text => text,
                LogBodyFormat::JsonAnswer => json_string_content(&text)?,
            };
            part = tail
                .appended(&state.web_db, state.log_storage.as_ref(), attempt)
                .await
                .inspect_err(|error| {
                    tracing::warn!(%attempt, error = format!("{error:#}"), "Failed to read the rest of a build log.");
                })?;
        }
        if format == LogBodyFormat::JsonAnswer {
            yield r#""}"#.to_owned();
        }
    };
    let parts: BoxStream<'static, anyhow::Result<String>> = Box::pin(parts);
    Ok(Body::from_stream(parts))
}

fn json_string_content(text: &str) -> serde_json::Result<String> {
    let mut quoted = serde_json::to_string(text)?;
    quoted.pop();
    quoted.remove(0);
    Ok(quoted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chunk_above_the_cap_is_split_at_line_ends_without_loss() {
        let line = format!("{}\n", "x".repeat(1000));
        let chunk = line.repeat(700);

        let pieces = split_chunk(chunk.clone());

        assert!(pieces.len() > 1);
        assert!(pieces.iter().all(|p| p.len() <= MAX_CHUNK_BYTES));
        assert!(pieces[..pieces.len() - 1].iter().all(|p| p.ends_with('\n')));
        assert_eq!(pieces.concat(), chunk);
    }

    #[test]
    fn a_single_line_above_the_cap_is_split_on_char_boundaries() {
        let chunk = "ä".repeat(MAX_CHUNK_BYTES);

        let pieces = split_chunk(chunk.clone());

        assert_eq!(pieces.len(), 2);
        assert_eq!(pieces.concat(), chunk);
    }

    #[test]
    fn a_character_across_the_cap_stays_whole() {
        let chunk = format!("line\n{}", "\u{FFFD}".repeat(MAX_CHUNK_BYTES));

        let pieces = split_chunk(chunk.clone());

        assert!(pieces.iter().all(|p| p.len() <= MAX_CHUNK_BYTES));
        assert_eq!(pieces.concat(), chunk);
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_stream_sends_empty_keepalives_and_ends_with_the_error_of_its_source() {
        let (tx, rx) = futures::channel::mpsc::unbounded::<Result<String, String>>();
        let out = keepalive_chunks(rx);
        pin_mut!(out);

        assert_eq!(out.next().await, Some(Ok(String::new())));
        tx.unbounded_send(Ok("a> first\n".into())).unwrap();
        assert_eq!(out.next().await, Some(Ok("a> first\n".into())));

        let quiet_sender = async move {
            tokio::time::sleep(KEEPALIVE * 2 + Duration::from_secs(1)).await;
            tx.unbounded_send(Ok("a> second\n".into())).unwrap();
            tx.unbounded_send(Err("log unreadable".into())).unwrap();
            drop(tx);
        };
        let rest = async {
            let mut items = Vec::new();
            while let Some(item) = out.next().await {
                items.push(item);
            }
            items
        };
        let ((), items) = tokio::join!(quiet_sender, rest);

        let shown = |text: &str| Ok(text.to_owned());
        assert_eq!(
            items,
            [
                shown(""),
                shown(""),
                shown("a> second\n"),
                Err("log unreadable".to_owned())
            ]
        );
    }
}
