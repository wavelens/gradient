/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::WebError;
use axum::Json;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use gradient_core::ServerState;
use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, Error as _};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub struct JsonBody<T>(pub T);

struct DenyUnknownFields<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for DenyUnknownFields<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut unknown = Vec::new();
        let value =
            serde_ignored::deserialize(deserializer, |path| unknown.push(path.to_string()))?;
        if unknown.is_empty() {
            Ok(Self(value))
        } else {
            Err(D::Error::custom(format!(
                "Unknown fields {}",
                unknown.join(", ")
            )))
        }
    }
}

impl<T, S> FromRequest<S> for JsonBody<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = WebError;

    async fn from_request(request: Request, state: &S) -> Result<Self, WebError> {
        let Json(DenyUnknownFields(value)) =
            Json::<DenyUnknownFields<T>>::from_request(request, state).await?;
        Ok(Self(value))
    }
}

pub struct Path<T>(pub T);

impl<T, S> FromRequestParts<S> for Path<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = WebError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, WebError> {
        let axum::extract::Path(value) =
            axum::extract::Path::<T>::from_request_parts(parts, state).await?;
        Ok(Self(value))
    }
}

pub struct Query<T>(pub T);

impl<T, S> FromRequestParts<S> for Query<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = WebError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, WebError> {
        let axum::extract::Query(value) =
            axum::extract::Query::<T>::from_request_parts(parts, state).await?;
        Ok(Self(value))
    }
}

pub(crate) const DEPENDENCY_CLOSURE_PERMIT_WAIT: Duration = Duration::from_secs(10);

pub struct DependencyClosurePermit {
    permit: OwnedSemaphorePermit,
}

impl DependencyClosurePermit {
    pub async fn acquire(permits: &Arc<Semaphore>) -> Result<Self, WebError> {
        let permits = Arc::clone(permits);
        let busy = || WebError::DependencyWalkBusy {
            retry_after: DEPENDENCY_CLOSURE_PERMIT_WAIT,
        };
        tokio::time::timeout(DEPENDENCY_CLOSURE_PERMIT_WAIT, permits.acquire_owned())
            .await
            .map_err(|_| busy())?
            .map(|permit| Self { permit })
            .map_err(|_| busy())
    }

    pub(crate) fn semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(self.permit.semaphore())
    }
}

impl FromRequestParts<Arc<ServerState>> for DependencyClosurePermit {
    type Rejection = WebError;

    async fn from_request_parts(_: &mut Parts, state: &Arc<ServerState>) -> Result<Self, WebError> {
        Self::acquire(&state.memory.dependency_closure_permits).await
    }
}

#[cfg(test)]
mod tests;
