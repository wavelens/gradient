/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::ActionError;
use crate::actions::crypto::decrypt_with_server_key;
use crate::actions::send::action_result_from_http_response;
use crate::actions::{ExecutorOk, strip_url_path};
use crate::context::CiContext;
use anyhow::{Context, Result};
use gradient_types::ids::PendingDeliveryId;
use serde_json::Value as JsonValue;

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
        .map_err(strip_url_path)
        .context("send HTTP request")?;
    action_result_from_http_response("Web request target", resp).await
}
