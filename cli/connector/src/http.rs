// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::ErrorResponseBody;
use crate::auth::CliPollOutcome;
use crate::error::ApiErrorDetails;
use crate::{Client, ConnectorError};
use bytes::Bytes;
use futures::stream::{Stream, StreamExt};
use reqwest::{RequestBuilder, Response, StatusCode};
use reqwest_streams::{JsonStreamResponse, error::StreamBodyKind};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, Message, http::HeaderValue};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

#[derive(Debug, Clone)]
pub struct DownloadedBinaryFile {
    pub suggested_filename: Option<String>,
    pub bytes: bytes::Bytes,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveUpdateEvent {
    pub event: String,
    pub at: String,
    pub content: serde_json::Value,
}

#[derive(serde::Deserialize)]
struct Envelope<T> {
    error: bool,
    message: T,
}

pub(crate) async fn decode<T: DeserializeOwned>(res: Response) -> Result<T, ConnectorError> {
    let status = res.status();
    decode_body(status, &res.bytes().await?)
}

pub(crate) fn decode_body<T: DeserializeOwned>(
    status: StatusCode,
    body: &[u8],
) -> Result<T, ConnectorError> {
    match serde_json::from_slice::<Envelope<T>>(body) {
        Ok(env) if !env.error && status != StatusCode::UNAUTHORIZED => Ok(env.message),
        Err(e)
            if status.is_success() && serde_json::from_slice::<Envelope<String>>(body).is_err() =>
        {
            Err(ConnectorError::Decode(e))
        }
        _ => Err(error_from_body(status, body)),
    }
}

fn error_from_body(status: reqwest::StatusCode, body: &[u8]) -> ConnectorError {
    let error = serde_json::from_slice::<ErrorResponseBody>(body).ok();
    if error
        .as_ref()
        .is_some_and(|error| error.code == "cli_auth_needs_browser_session")
    {
        return ConnectorError::WebBrowserSignInRequired;
    }
    let (message, machine_readable_parts) = match error {
        Some(error) => (
            Some(error.message),
            ApiErrorDetails {
                code: Some(error.code),
                missing_permissions: error.missing_permissions,
                existing_release: error.existing_release,
                published_sboms: error.published_sboms,
                ..ApiErrorDetails::default()
            },
        ),
        None => (
            serde_json::from_slice::<Envelope<String>>(body)
                .ok()
                .map(|envelope| envelope.message),
            ApiErrorDetails::default(),
        ),
    };
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return ConnectorError::Unauthorized(message);
    }
    ConnectorError::Api {
        status,
        message: message.unwrap_or_else(|| String::from_utf8_lossy(body).into_owned()),
        machine_readable_parts: Box::new(machine_readable_parts),
    }
}

pub(crate) async fn check_success(res: Response) -> Result<Response, ConnectorError> {
    let status = res.status();
    if status.is_success() {
        return Ok(res);
    }
    let retry_after = res
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok()?.parse().ok());
    let mut error = error_from_body(status, &res.bytes().await.unwrap_or_default());
    if let ConnectorError::Api {
        machine_readable_parts,
        ..
    } = &mut error
    {
        machine_readable_parts.retry_after_seconds = retry_after;
    }
    Err(error)
}

/// Escaped control characters can grow a line to 6 times the length of the text that the server puts
/// in it, which is at most 256 KiB.
const MAX_STREAM_LINE_BYTES: usize = 2 * 1024 * 1024;

pub(crate) async fn json_lines<T: DeserializeOwned + Send + 'static>(
    res: Response,
) -> Result<impl Stream<Item = Result<T, ConnectorError>> + use<T>, ConnectorError> {
    let res = check_success(res).await?;
    Ok(res.json_nl_stream::<T>(MAX_STREAM_LINE_BYTES).map(|line| {
        line.map_err(|e| {
            ConnectorError::Io(match e.kind() {
                StreamBodyKind::InputOutputError => {
                    std::io::Error::new(std::io::ErrorKind::ConnectionAborted, e)
                }
                _ => std::io::Error::other(e),
            })
        })
    }))
}

/// One limit for all reasons to send an upload request again. The pauses alone are long enough to
/// survive a server restart of about 4 minutes.
const UPLOAD_ATTEMPTS: u32 = 20;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetrySafety {
    Idempotent,
    RetryWhenUnprocessed,
}

pub(crate) async fn send_upload(
    client: &Client,
    timer: &TransferNoProgressTimer,
    safety: RetrySafety,
    build: impl Fn() -> Result<RequestBuilder, ConnectorError>,
) -> Result<Bytes, ConnectorError> {
    let mut attempt = 1;
    loop {
        let error = match send_upload_once(client, timer, build()?).await {
            Ok(body) => return Ok(body),
            Err(error) => error,
        };
        let Some(pause) = upload_retry_delay(client, &error, attempt, safety) else {
            return Err(error);
        };
        tokio::time::sleep(pause).await;
        attempt += 1;
    }
}

pub(crate) async fn send_upload_once(
    client: &Client,
    timer: &TransferNoProgressTimer,
    request: RequestBuilder,
) -> Result<Bytes, ConnectorError> {
    let response = timer
        .send_request_and_timeout_when_no_progress_for_idle_limit(
            request.header("prefer", "wait=600"),
        )
        .await?;
    client.record_received_response();
    Ok(check_success(response).await?.bytes().await?)
}

pub(crate) fn upload_retry_delay(
    client: &Client,
    error: &ConnectorError,
    attempt: u32,
    safety: RetrySafety,
) -> Option<Duration> {
    const LONGEST_WAIT_SECS: u64 = 60;
    let is_idempotent = safety == RetrySafety::Idempotent;
    let can_retry = match error {
        ConnectorError::Transport(e) if e.is_connect() => client.has_received_response(),
        ConnectorError::Transport(e) => is_idempotent && !e.is_builder(),
        ConnectorError::Api {
            status,
            machine_readable_parts: parts,
            ..
        } => match (*status, parts.retry_after_seconds) {
            (StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS, Some(secs)) => {
                return (attempt < UPLOAD_ATTEMPTS && secs <= LONGEST_WAIT_SECS)
                    .then(|| Duration::from_secs(secs.max(1)));
            }
            (StatusCode::TOO_MANY_REQUESTS, None) => true,
            _ => {
                is_idempotent
                    && (status.is_server_error()
                        || parts.code.as_deref() == Some("upload_too_slow"))
            }
        },
        ConnectorError::UploadOutcomeUnknown { .. } => true,
        _ => false,
    };
    can_retry.then(|| reconnect_delay(attempt)).flatten()
}

fn reconnect_delay(attempt: u32) -> Option<Duration> {
    (attempt < UPLOAD_ATTEMPTS).then(|| Duration::from_secs((1 << (attempt - 1).min(4)).min(15)))
}

#[derive(Clone)]
pub(crate) struct TransferNoProgressTimer {
    last_progress: Arc<Mutex<Instant>>,
    idle_limit: Duration,
}

impl TransferNoProgressTimer {
    const BODY_PIECE_SIZE: usize = 256 * 1024;

    pub(crate) fn new(idle_limit: Duration) -> Self {
        Self {
            last_progress: Arc::new(Mutex::new(Instant::now())),
            idle_limit,
        }
    }

    fn record_progress(&self) {
        *self
            .last_progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    fn idle_deadline(&self) -> Instant {
        *self
            .last_progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            + self.idle_limit
    }

    fn stalled_error(&self) -> ConnectorError {
        ConnectorError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "Transfer stalled: no data moved for {} seconds",
                self.idle_limit.as_secs()
            ),
        ))
    }

    pub(crate) fn request_body_stream_from_bytes_recording_progress(
        &self,
        bytes: Bytes,
    ) -> reqwest::Body {
        let timer = self.clone();
        let pieces = (0..bytes.len())
            .step_by(Self::BODY_PIECE_SIZE)
            .map(move |start| bytes.slice(start..(start + Self::BODY_PIECE_SIZE).min(bytes.len())));
        reqwest::Body::wrap_stream(futures::stream::iter(pieces).map(move |piece| {
            timer.record_progress();
            Ok::<_, std::io::Error>(piece)
        }))
    }

    pub(crate) async fn send_request_and_timeout_when_no_progress_for_idle_limit(
        &self,
        request: RequestBuilder,
    ) -> Result<Response, ConnectorError> {
        self.record_progress();
        let send = request.send();
        tokio::pin!(send);
        loop {
            let deadline = self.idle_deadline();
            tokio::select! {
                response = &mut send => return Ok(response?),
                () = tokio::time::sleep_until(deadline.into()) => {
                    if Instant::now() >= self.idle_deadline() {
                        return Err(self.stalled_error());
                    }
                }
            }
        }
    }

    pub(crate) fn response_body_byte_stream_failing_after_idle_timeout(
        self,
        response: Response,
    ) -> impl Stream<Item = Result<Bytes, ConnectorError>> {
        futures::stream::unfold(Some(Box::pin(response.bytes_stream())), move |body| {
            let timer = self.clone();
            async move {
                let mut body = body?;
                match tokio::time::timeout(timer.idle_limit, body.next()).await {
                    Ok(Some(piece)) => Some((piece.map_err(ConnectorError::from), Some(body))),
                    Ok(None) => None,
                    Err(_) => Some((Err(timer.stalled_error()), None)),
                }
            }
        })
    }
}

pub(crate) fn join_api_url(base: &str, segments: &[&str]) -> Result<String, ConnectorError> {
    segments.iter().try_fold(
        format!("{}/api/v1", base.trim_end_matches('/')),
        |url, segment| match *segment {
            "" | "." | ".." => Err(ConnectorError::InvalidPathSegment((*segment).to_owned())),
            segment => Ok(format!("{url}/{}", encode_url_component(segment))),
        },
    )
}

fn encode_url_component(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

pub(crate) async fn decode_cli_poll(res: Response) -> Result<CliPollOutcome, ConnectorError> {
    let status = res.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Ok(CliPollOutcome::RateLimited);
    }
    let bytes = res.bytes().await?;

    if let Ok(env) = serde_json::from_slice::<Envelope<String>>(&bytes)
        && !env.error
    {
        return Ok(CliPollOutcome::Token(env.message));
    }

    if let Ok(env) = serde_json::from_slice::<ErrorResponseBody>(&bytes) {
        return match env.code.as_str() {
            "cli_auth_pending" => Ok(CliPollOutcome::Pending),
            "cli_auth_expired" => Ok(CliPollOutcome::Expired),
            "cli_auth_denied" => Ok(CliPollOutcome::Denied),
            _ => Err(error_from_body(status, &bytes)),
        };
    }

    Err(ConnectorError::Api {
        status,
        message: String::from_utf8_lossy(&bytes).into_owned(),
        machine_readable_parts: Box::default(),
    })
}

pub(crate) async fn decode_raw_string(res: Response) -> Result<String, ConnectorError> {
    Ok(check_success(res).await?.text().await?)
}

pub(crate) async fn decode_downloaded_file(
    res: Response,
) -> Result<DownloadedBinaryFile, ConnectorError> {
    let res = check_success(res).await?;
    let suggested_filename = res
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .and_then(content_disposition_filename);
    Ok(DownloadedBinaryFile {
        suggested_filename,
        bytes: res.bytes().await?,
    })
}

fn content_disposition_filename(header: &str) -> Option<String> {
    header
        .split(';')
        .find_map(|part| part.trim().strip_prefix("filename="))
        .map(|name| name.trim_matches('"').to_owned())
        .filter(|name| !name.is_empty())
}

pub(crate) async fn open_api_websocket(
    client: &Client,
    path_segments: &[&str],
    query: &[(&str, String)],
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, ConnectorError> {
    let url = websocket_url(&join_api_url(client.base_url(), path_segments)?);
    let url = reqwest::Url::parse_with_params(&url, query).map_err(io_error)?;
    let mut request = url.as_str().into_client_request().map_err(io_error)?;
    if let Some(token) = client.token() {
        let bearer = HeaderValue::from_str(&format!("Bearer {token}")).map_err(io_error)?;
        request.headers_mut().insert("Authorization", bearer);
    }
    let tls = Connector::Rustls(Arc::new(crate::rustls_config()));
    let (socket, _) = tokio::time::timeout(
        client.timeout(),
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(tls)),
    )
    .await
    .map_err(|e| ConnectorError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, e)))?
    .map_err(convert_websocket_error)?;
    Ok(socket)
}

pub(crate) async fn open_live_events_websocket_stream(
    client: &Client,
    path_segments: &[&str],
) -> Result<impl Stream<Item = Result<LiveUpdateEvent, ConnectorError>> + use<>, ConnectorError> {
    let socket = open_api_websocket(client, path_segments, &[]).await?;
    Ok(socket.filter_map(|message| {
        std::future::ready(match message {
            Ok(Message::Text(text)) => Some(serde_json::from_str(&text).map_err(Into::into)),
            Ok(_) => None,
            Err(e) => Some(Err(convert_websocket_error(e))),
        })
    }))
}

fn websocket_url(http_url: &str) -> String {
    match http_url.split_once("://") {
        Some(("https", rest)) => format!("wss://{rest}"),
        Some(("http", rest)) => format!("ws://{rest}"),
        _ => http_url.to_owned(),
    }
}

pub(crate) fn convert_websocket_error(error: tungstenite::Error) -> ConnectorError {
    match error {
        tungstenite::Error::Http(response) => error_from_body(
            response.status(),
            response.body().as_deref().unwrap_or_default(),
        ),
        tungstenite::Error::Io(_)
        | tungstenite::Error::ConnectionClosed
        | tungstenite::Error::AlreadyClosed
        | tungstenite::Error::Protocol(_) => ConnectorError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            error,
        )),
        _ => io_error(error),
    }
}

pub(crate) fn io_error(error: impl std::error::Error + Send + Sync + 'static) -> ConnectorError {
    ConnectorError::Io(std::io::Error::other(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api_error(
        status: u16,
        code: Option<&str>,
        retry_after_seconds: Option<u64>,
    ) -> ConnectorError {
        ConnectorError::Api {
            status: StatusCode::from_u16(status).unwrap(),
            message: String::new(),
            machine_readable_parts: Box::new(ApiErrorDetails {
                code: code.map(str::to_owned),
                retry_after_seconds,
                ..ApiErrorDetails::default()
            }),
        }
    }

    #[test]
    fn all_reasons_to_send_an_upload_again_share_one_limit_of_about_four_minutes() {
        let client = Client::builder()
            .base_url("http://localhost")
            .build()
            .unwrap();
        let busy = api_error(503, Some("upload_capacity_exhausted"), Some(5));
        let lost = api_error(502, None, None);
        let unknown = ConnectorError::UploadOutcomeUnknown {
            store_path: "/nix/store/x".into(),
        };
        let delay = |error: &ConnectorError, attempt| {
            upload_retry_delay(&client, error, attempt, RetrySafety::Idempotent)
        };

        assert_eq!(delay(&busy, 19), Some(Duration::from_secs(5)));
        for error in [&lost, &unknown] {
            let pauses: Duration = (1..UPLOAD_ATTEMPTS).filter_map(|n| delay(error, n)).sum();
            assert_eq!(pauses, Duration::from_secs(240));
        }
        for error in [&busy, &lost, &unknown] {
            assert_eq!(delay(error, UPLOAD_ATTEMPTS), None);
        }
    }

    #[test]
    fn only_a_failure_that_can_pass_is_worth_another_upload_attempt() {
        let client = Client::builder()
            .base_url("http://localhost")
            .build()
            .unwrap();
        let retries = |error: &ConnectorError, safety| {
            upload_retry_delay(&client, error, 1, safety).is_some()
        };
        for (error, when_idempotent, when_unprocessed) in [
            (api_error(400, Some("upload_too_slow"), None), true, false),
            (api_error(500, Some("internal"), None), true, false),
            (api_error(504, None, None), true, false),
            (api_error(429, None, None), true, true),
            (api_error(503, None, Some(25)), true, true),
            (api_error(503, None, Some(3600)), false, false),
            (api_error(400, Some("input_validation"), None), false, false),
            (
                api_error(409, Some("cache_limit_reached"), None),
                false,
                false,
            ),
        ] {
            assert_eq!(
                retries(&error, RetrySafety::Idempotent),
                when_idempotent,
                "{error:?}"
            );
            assert_eq!(
                retries(&error, RetrySafety::RetryWhenUnprocessed),
                when_unprocessed,
                "{error:?}"
            );
        }
    }

    #[test]
    fn a_user_supplied_name_stays_one_url_component() {
        let url = |segment| join_api_url("https://ci.example/", &["builds", segment, "log"]).ok();
        let expected = |segment| Some(format!("https://ci.example/api/v1/builds/{segment}/log"));
        assert_eq!(url("web-app_1.x~"), expected("web-app_1.x~"));
        assert_eq!(url("a/b?c#d"), expected("a%2Fb%3Fc%23d"));
        assert_eq!(url("x&y=1 z"), expected("x%26y%3D1%20z"));
        assert_eq!(url("ü"), expected("%C3%BC"));
        assert_eq!(url("../../admin"), expected("..%2F..%2Fadmin"));
        assert_eq!(url("%2e%2e"), expected("%252e%252e"));
        assert_eq!(url(".\t."), expected(".%09."));
    }

    #[test]
    fn a_name_the_url_parser_would_drop_is_refused() {
        for segment in ["", ".", ".."] {
            assert!(matches!(
                join_api_url("https://ci.example", &["builds", segment]),
                Err(ConnectorError::InvalidPathSegment(refused)) if refused == segment
            ));
        }
    }

    #[test]
    fn websockets_use_the_websocket_scheme_of_the_server() {
        assert_eq!(
            websocket_url("https://ci.example/api/v1/exec/j/shell?attach=true"),
            "wss://ci.example/api/v1/exec/j/shell?attach=true"
        );
        assert_eq!(
            websocket_url("http://localhost:3000/api/v1/x"),
            "ws://localhost:3000/api/v1/x"
        );
    }

    #[test]
    fn the_attachment_filename_comes_from_content_disposition() {
        assert_eq!(
            content_disposition_filename(r#"attachment; filename="report.db""#).as_deref(),
            Some("report.db")
        );
        assert_eq!(content_disposition_filename("attachment"), None);
    }
}
