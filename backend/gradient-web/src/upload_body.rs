/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::WebError;
use crate::refusal::SharedRefusal;
use axum::RequestExt as _;
use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::multipart::MultipartError;
use axum::extract::{FromRequest, Request};
use futures::{Stream, StreamExt as _, TryStreamExt as _};
use gradient_core::ServerState;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncBufRead;
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout, timeout_at};

const UPLOAD_PLACE_WAIT: Duration = Duration::from_secs(30);
const UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MIN_UPLOAD_SPEED_AFTER_FIRST_MINUTE: u64 = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
enum UploadBodyEndReason {
    #[error("no free place for the upload")]
    NoFreePlace,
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
        let request = limit_upload_body(request, Arc::clone(&state.memory.upload_request_bodies));
        Ok(Self {
            content: E::from_request(request, state).await?,
            stated_size,
        })
    }
}

fn limit_upload_body(request: Request, places: Arc<Semaphore>) -> Request {
    let (parts, body) = request.with_limited_body().into_parts();
    let limited = limit_upload_stream(body.into_data_stream(), places);
    Request::from_parts(parts, Body::from_stream(limited))
}

fn limit_upload_stream(
    body: impl Stream<Item = Result<Bytes, axum::Error>> + Send + Unpin + 'static,
    places: Arc<Semaphore>,
) -> impl Stream<Item = Result<Bytes, axum::Error>> + Send + 'static {
    futures::stream::once(async move {
        let place = timeout(UPLOAD_PLACE_WAIT, places.acquire_owned())
            .await
            .map_err(|_| axum::Error::new(UploadBodyEndReason::NoFreePlace))?
            .map_err(axum::Error::new)?;
        let started = Instant::now();
        Ok::<_, axum::Error>(futures::stream::try_unfold(
            (body, place, 0),
            move |(mut body, place, received)| async move {
                let allowed = Duration::from_secs(received / MIN_UPLOAD_SPEED_AFTER_FIRST_MINUTE);
                let slowest = started + UPLOAD_IDLE_TIMEOUT + allowed;
                let deadline = slowest.min(Instant::now() + UPLOAD_IDLE_TIMEOUT);
                let next = timeout_at(deadline, body.next())
                    .await
                    .map_err(|_| axum::Error::new(UploadBodyEndReason::TooSlow))?
                    .transpose()
                    .map_err(|e| match http_error_from_source(&e) {
                        Some(_) => e,
                        None => axum::Error::new(UploadBodyEndReason::Incomplete),
                    })?;
                Ok(next.map(|bytes| {
                    let received = received + bytes.len() as u64;
                    (bytes, (body, place, received))
                }))
            },
        ))
    })
    .try_flatten()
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
                UploadBodyEndReason::NoFreePlace => WebError::UploadBusy {
                    retry_after: UPLOAD_PLACE_WAIT,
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
    use tokio::io::AsyncReadExt as _;

    async fn read_all(
        body: impl Stream<Item = Result<Bytes, axum::Error>> + Send + Unpin + 'static,
        places: &Arc<Semaphore>,
    ) -> Result<usize, anyhow::Error> {
        let mut read = Vec::new();
        into_async_read(limit_upload_stream(body, Arc::clone(places)))
            .read_to_end(&mut read)
            .await?;
        Ok(read.len())
    }

    fn one_byte_every(pause: Duration) -> impl Stream<Item = Result<Bytes, axum::Error>> + Unpin {
        Box::pin(futures::stream::repeat(()).then(move |()| async move {
            tokio::time::sleep(pause).await;
            Ok(Bytes::from_static(b"x"))
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_without_data_or_with_very_slow_data_ends_and_frees_its_place() {
        let places = Arc::new(Semaphore::new(1));
        for body in [
            one_byte_every(Duration::from_secs(3600)),
            one_byte_every(Duration::from_secs(1)),
        ] {
            let started = Instant::now();
            let error = read_all(body, &places).await.unwrap_err();
            assert!(started.elapsed() <= Duration::from_secs(61));
            assert!(matches!(
                http_error_from_source(error.as_ref()),
                Some(WebError::BadRequest(..))
            ));
            assert_eq!(places.available_permits(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_waits_for_a_place_only_when_it_is_read() {
        let places = Arc::new(Semaphore::new(1));
        let unread = limit_upload_stream(
            Box::pin(futures::stream::iter([Ok(Bytes::from_static(b"abc"))])),
            Arc::clone(&places),
        );
        assert_eq!(places.available_permits(), 1);
        drop(unread);

        let held = Arc::clone(&places).acquire_owned().await.unwrap();
        let body = || Box::pin(futures::stream::iter([Ok(Bytes::from_static(b"abc"))]));
        let error = read_all(body(), &places).await.unwrap_err();
        assert!(matches!(
            http_error_from_source(error.as_ref()),
            Some(WebError::UploadBusy { .. })
        ));
        drop(held);
        assert_eq!(read_all(body(), &places).await.unwrap(), 3);
    }
}
