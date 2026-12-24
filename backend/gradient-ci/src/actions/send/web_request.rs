/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::ActionError;
use crate::actions::ExecutorOk;
use crate::actions::crypto::decrypt_with_server_key;
use crate::actions::send::action_result_from_http_response;
use crate::context::CiContext;
use anyhow::{Context, Result};
use gradient_types::ids::PendingDeliveryId;
use serde_json::Value as JsonValue;

fn redact_url_in_error(mut error: reqwest::Error) -> reqwest::Error {
    if let Some(url) = error.url_mut() {
        url.set_path("");
        url.set_query(None);
        url.set_fragment(None);
    }
    error
}

pub(crate) async fn execute_send_web_request(
    ctx: &CiContext,
    event: &str,
    envelope: &JsonValue,
    url: &str,
    token: Option<&str>,
    delivery: PendingDeliveryId,
) -> Result<ExecutorOk> {
    let body = serde_json::to_string(envelope).context("serialize webhook envelope")?;
    let mut req = ctx
        .db
        .user_supplied_url_http_client
        .request_builder_for_checked_url(reqwest::Method::POST, url)
        .map_err(|cause| ActionError::UrlRejected { cause })?
        .header("Content-Type", "application/json")
        .header("X-Gradient-Event", event)
        .header("X-Gradient-Delivery", delivery.to_string())
        .body(body.clone());
    if let Some(tok) = token {
        let decrypted = decrypt_with_server_key(ctx, tok)?;
        if let Some(signature) = crate::webhooks::sign(decrypted.as_bytes(), body.as_bytes()) {
            req = req.header("X-Gradient-Signature", signature);
        }
    }
    let resp = req
        .send()
        .await
        .map_err(redact_url_in_error)
        .context("send HTTP request")?;
    action_result_from_http_response("Web request target", resp).await
}
