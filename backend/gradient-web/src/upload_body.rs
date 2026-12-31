/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::authorization::RateLimitBucketOwner;
use crate::error::WebError;
use crate::refusal::SharedRefusal;
use axum::RequestExt as _;
use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::multipart::MultipartError;
use axum::extract::{FromRequest, Request};
use axum::http::HeaderMap;
use futures::{Stream, StreamExt as _, TryStreamExt as _};
use gradient_core::ServerState;
use gradient_util::shutdown::Shutdown;
use gradient_util::upload_progress::{UPLOAD_TURN_TIMEOUT, UploadBodyReadLimit};
use std::error::Error;
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncBufRead;
use tokio::time::timeout;
use uuid::Uuid;

const UPLOAD_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
const RETRY_AFTER_SECONDS: RangeInclusive<u64> = 5..=25;
const REFUSED_UPLOAD_CONNECTION_HOLD_SECONDS: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
enum UploadBodyEndReason {
    #[error("too many uploads run at the same time")]
    TooManyUploads,
    #[error("the upload is too slow")]
    TooSlow,
    #[error("the connection ended during the upload")]
    Incomplete,
}

pub struct UploadBody<E> {
    pub content: E,
    pub stated_size: Option<u64>,
}

impl<E> FromRequest<Arc<ServerState>> for UploadBody<E>
where
    E: FromRequest<Arc<ServerState>>,
{
    type Rejection = E::Rejection;

    async fn from_request(
        request: Request,
        state: &Arc<ServerState>,
    ) -> Result<Self, Self::Rejection> {
        let stated_size = request.body().size_hint().exact();
        let limit = Arc::clone(&state.memory.upload_body_read_limit);
        let request = limit_upload_body(request, limit, state.shutdown.clone());
        Ok(Self {
            content: E::from_request(request, state).await?,
            stated_size,
        })
    }
}

fn limit_upload_body(
    request: Request,
    limit: Arc<UploadBodyReadLimit>,
    shutdown: Shutdown,
) -> Request {
    let (parts, body) = request.with_limited_body().into_parts();
    let uploader = RateLimitBucketOwner::from_request_extensions(&parts.extensions)
        .map_or(Uuid::nil(), RateLimitBucketOwner::uuid);
    let wait = prefer_wait_seconds(&parts.headers);
    let limited = limit_upload_stream(body.into_data_stream(), limit, uploader, wait, shutdown);
    Request::from_parts(parts, Body::from_stream(limited))
}

fn prefer_wait_seconds(headers: &HeaderMap) -> Duration {
    headers
        .get_all("prefer")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split([',', ';']))
        .filter_map(|preference| preference.split_once('='))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("wait"))
        .and_then(|(_, seconds)| seconds.trim().parse().ok())
        .map_or(UPLOAD_WAIT_TIMEOUT, Duration::from_secs)
        .min(UPLOAD_TURN_TIMEOUT)
}

fn limit_upload_stream(
    body: impl Stream<Item = Result<Bytes, axum::Error>> + Send + Unpin + 'static,
    limit: Arc<UploadBodyReadLimit>,
    uploader: Uuid,
    wait: Duration,
    shutdown: Shutdown,
) -> impl Stream<Item = Result<Bytes, axum::Error>> + Send + 'static {
    futures::stream::once(async move {
        let guard = tokio::select! {
            biased;
            guard = limit.wait_for_upload_body_read(uploader, wait) => guard,
            () = shutdown.cancelled() => None,
        };
        let Some(guard) = guard else {
            shutdown.spawn(keep_refused_upload_body(body, shutdown.clone()));
            return Err(axum::Error::new(UploadBodyEndReason::TooManyUploads));
        };
        Ok::<_, axum::Error>(futures::stream::try_unfold(
            (body, guard),
            |(mut body, mut guard)| async move {
                let next = guard
                    .read_within_limits(body.next())
                    .await
                    .ok_or_else(|| axum::Error::new(UploadBodyEndReason::TooSlow))?
                    .transpose()
                    .map_err(|e| match http_error_from_source(&e) {
                        Some(_) => e,
                        None => axum::Error::new(UploadBodyEndReason::Incomplete),
                    })?;
                Ok(next.map(|bytes| {
                    guard.add_received(bytes.len());
                    (bytes, (body, guard))
                }))
            },
        ))
    })
    .try_flatten()
}

/// Reverse proxies that still send the body turn the closed connection into their own `502` and lose
/// the server's response.
async fn keep_refused_upload_body<B>(body: B, shutdown: Shutdown) {
    let hold = Duration::from_secs(REFUSED_UPLOAD_CONNECTION_HOLD_SECONDS);
    let _ = timeout(hold, shutdown.cancelled()).await;
    drop(body);
}

/// Checks that depend on other uploads belong after this wait. Other uploads can finish while the
/// body waits in the queue.
pub(crate) async fn wait_for_first_bytes(body: Body) -> Body {
    let mut body = body.into_data_stream().peekable();
    let _ = Pin::new(&mut body).peek().await;
    Body::from_stream(body)
}

pub(crate) fn into_async_read<S, E>(stream: S) -> impl AsyncBufRead + Send + Unpin
where
    S: Stream<Item = Result<Bytes, E>> + Send,
    E: Into<Box<dyn Error + Send + Sync>>,
{
    tokio_util::io::StreamReader::new(Box::pin(stream.map_err(std::io::Error::other)))
}

pub(crate) fn http_error_from_source(error: &(dyn Error + 'static)) -> Option<WebError> {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(reason) = error.downcast_ref::<UploadBodyEndReason>() {
            return Some(match reason {
                UploadBodyEndReason::TooManyUploads => WebError::UploadBusy {
                    retry_after: Duration::from_secs(rand::random_range(RETRY_AFTER_SECONDS)),
                },
                UploadBodyEndReason::TooSlow => SharedRefusal::UploadTooSlow.into(),
                UploadBodyEndReason::Incomplete => SharedRefusal::UploadIncomplete.into(),
            });
        }
        if error.is::<http_body_util::LengthLimitError>() {
            return Some(SharedRefusal::RequestBodyTooLarge.into());
        }
        let wrapped = error
            .downcast_ref::<std::io::Error>()
            .and_then(|error| error.get_ref());
        current = match wrapped {
            Some(wrapped) => Some(wrapped),
            None => error.source(),
        };
    }
    None
}

pub(crate) fn upload_error_to_http<R: Into<WebError>>(
    refusal: impl FnOnce(String) -> R,
) -> impl FnOnce(MultipartError) -> WebError {
    |e| http_error_from_source(&e).unwrap_or_else(|| refusal(e.to_string()).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::WebError;
    use axum::routing::put;
    use std::collections::BTreeSet;
    use std::pin::pin;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::Instant;

    async fn read_all(
        body: impl Stream<Item = Result<Bytes, axum::Error>> + Send + Unpin + 'static,
        limit: &Arc<UploadBodyReadLimit>,
        wait: Duration,
    ) -> Result<usize, anyhow::Error> {
        let mut read = Vec::new();
        let body = limit_upload_stream(body, Arc::clone(limit), Uuid::nil(), wait, Shutdown::new());
        into_async_read(body).read_to_end(&mut read).await?;
        Ok(read.len())
    }

    fn three_bytes() -> impl Stream<Item = Result<Bytes, axum::Error>> + Unpin {
        futures::stream::iter([Ok(Bytes::from_static(b"abc"))])
    }

    fn headers_with_prefer(value: &'static str) -> HeaderMap {
        [("prefer".parse().unwrap(), value.parse().unwrap())]
            .into_iter()
            .collect()
    }

    fn one_byte_every(pause: Duration) -> impl Stream<Item = Result<Bytes, axum::Error>> + Unpin {
        Box::pin(futures::stream::repeat(()).then(move |()| async move {
            tokio::time::sleep(pause).await;
            Ok(Bytes::from_static(b"x"))
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_without_data_or_with_very_slow_data_ends_and_starts_the_next() {
        let limit = Arc::new(UploadBodyReadLimit::new(1));
        for pause in [3600, 1].map(Duration::from_secs) {
            let started = Instant::now();
            let slow = read_all(one_byte_every(pause), &limit, Duration::ZERO);
            let next = limit.wait_for_upload_body_read(Uuid::from_u128(1), UPLOAD_TURN_TIMEOUT);

            let (slow, next) = tokio::join!(slow, next);

            assert!(started.elapsed() <= Duration::from_secs(61));
            assert!(next.is_some());
            let error = slow.unwrap_err();
            let Some(WebError::BadRequest(code, _)) = http_error_from_source(error.as_ref()) else {
                panic!("a slow body needs a 400 answer");
            };
            assert_eq!(code.as_str(), "upload_too_slow");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_body_is_asked_to_come_back_when_the_server_shuts_down() {
        let limit = Arc::new(UploadBodyReadLimit::new(1));
        let _held = limit
            .wait_for_upload_body_read(Uuid::nil(), Duration::ZERO)
            .await;
        let shutdown = Shutdown::new();
        let started = Instant::now();
        let waiting = limit_upload_stream(
            three_bytes(),
            limit,
            Uuid::nil(),
            UPLOAD_TURN_TIMEOUT,
            shutdown.clone(),
        );
        let mut waiting = pin!(waiting);

        let (answer, ()) = tokio::join!(waiting.next(), async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            shutdown.cancel();
        });

        let error = answer.unwrap().unwrap_err();
        assert!(matches!(
            http_error_from_source(&error),
            Some(WebError::UploadBusy { .. })
        ));
        assert_eq!(started.elapsed(), Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unread_body_takes_no_read() {
        let limit = Arc::new(UploadBodyReadLimit::new(2));

        let unread = limit_upload_stream(
            three_bytes(),
            Arc::clone(&limit),
            Uuid::nil(),
            Duration::ZERO,
            Shutdown::new(),
        );

        assert_eq!(limit.remaining_reads(), 2);
        drop(unread);
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_waits_as_long_as_its_client_allows_and_then_asks_to_send_it_again() {
        let limit = Arc::new(UploadBodyReadLimit::new(2));
        let held = limit
            .wait_for_upload_body_read(Uuid::nil(), Duration::ZERO)
            .await;
        let released_cli = prefer_wait_seconds(&HeaderMap::new());
        let error = read_all(three_bytes(), &limit, released_cli)
            .await
            .unwrap_err();
        assert!(matches!(
            http_error_from_source(error.as_ref()),
            Some(WebError::UploadBusy { .. })
        ));

        let patient = prefer_wait_seconds(&headers_with_prefer("wait=600"));
        let (read, ()) = tokio::join!(read_all(three_bytes(), &limit, patient), async {
            tokio::time::sleep(Duration::from_secs(500)).await;
            drop(held);
        });
        assert_eq!(read.unwrap(), 3);
    }

    #[tokio::test]
    async fn a_refused_upload_keeps_its_connection_until_a_proxy_has_read_the_answer() {
        let limit = Arc::new(UploadBodyReadLimit::new(1));
        let _held = limit
            .wait_for_upload_body_read(Uuid::nil(), Duration::ZERO)
            .await;
        let upload = async move |request: Request| {
            let read =
                Bytes::from_request(limit_upload_body(request, limit, Shutdown::new()), &()).await;
            read.map(|_| ()).map_err(|error| {
                http_error_from_source(&error).expect("the server refuses the upload")
            })
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = axum::serve(listener, put(upload));
        let proxy = async {
            let mut connection = TcpStream::connect(address).await.unwrap();
            let start_of_upload =
                b"PUT / HTTP/1.1\r\nhost: server\r\nprefer: wait=0\r\ncontent-length: 9999999\r\n\r\nabc";
            connection.write_all(start_of_upload).await.unwrap();
            let mut answer = vec![0; 4096];
            let length = connection.read(&mut answer).await.unwrap();
            let answer = String::from_utf8_lossy(&answer[..length]).into_owned();
            let next_read = timeout(Duration::from_secs(1), connection.read(&mut [0; 1])).await;
            (answer, next_read.is_err())
        };

        let (answer, connection_stays_open) = tokio::select! {
            result = proxy => result,
            _ = server.into_future() => panic!("the server ended"),
        };

        assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
        assert!(connection_stays_open);
    }

    #[test]
    fn refused_uploads_come_back_at_different_times_within_half_a_minute() {
        let pauses = (0..100).map(|_| {
            let error = axum::Error::new(UploadBodyEndReason::TooManyUploads);
            match http_error_from_source(&error) {
                Some(WebError::UploadBusy { retry_after }) => retry_after.as_secs(),
                _ => panic!("a refused upload needs a 503 answer"),
            }
        });
        let pauses: BTreeSet<_> = pauses.collect();

        assert!(pauses.len() > 5, "{pauses:?}");
        assert!(pauses.iter().all(|pause| (5..=25).contains(pause)));
    }

    #[test]
    fn the_wait_time_comes_from_the_prefer_header_within_the_limit_of_the_server() {
        for (value, seconds) in [
            ("wait=45", 45),
            ("respond-async, Wait = 45", 45),
            ("wait=99999999", 600),
            ("wait=soon", 20),
            ("respond-async", 20),
        ] {
            let wait = prefer_wait_seconds(&headers_with_prefer(value));
            assert_eq!(wait.as_secs(), seconds, "{value}");
        }
        assert!(
            UPLOAD_WAIT_TIMEOUT < Duration::from_secs(30),
            "Released command line clients give up after 30 seconds."
        );
    }
}
