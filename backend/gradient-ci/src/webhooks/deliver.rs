/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::sign;
use crate::ActionError;
use crate::actions::{
    MAX_BODY_BYTES, decrypt_secret_with_file, read_capped, strip_url_path, truncate,
};
use crate::context::CiContext;
use anyhow::{Context, Result, anyhow};
use gradient_types::ids::PendingDeliveryId;
use gradient_types::*;
use gradient_util::outbound_http_status_error::OutboundHttpNonSuccessStatusError;
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use sea_orm::ConnectionTrait;
use serde_json::Value as JsonValue;
use std::time::Instant;
use tracing::warn;

gradient_db::sql! {
    TOUCH_WEBHOOK_LAST_FIRED = "UPDATE webhook SET last_fired_at = $1, updated_at = $1 \
             WHERE id IN (SELECT id FROM webhook WHERE id = $2 FOR UPDATE SKIP LOCKED)",
        params = [Now, NewUuid];
}

/// Transport errors are recorded on the delivery row, not returned.
pub async fn deliver(
    ctx: &CiContext,
    hook: &MWebhook,
    envelope: &JsonValue,
    delivery: PendingDeliveryId,
) -> Result<(MWebhookDelivery, Result<()>)> {
    let event = envelope
        .get("event")
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_owned();
    let body = serde_json::to_string(envelope).context("serialize webhook envelope")?;
    let started = Instant::now();
    let result = post(ctx, hook, &event, &body, delivery).await;
    let duration_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
    let (response_status, response_body, answer) = match result {
        Ok((status, _, text)) if status.is_success() => (Some(status), Some(text), Ok(())),
        Ok((status, headers, text)) => {
            let refused =
                OutboundHttpNonSuccessStatusError::create_error_from_response_status_and_headers(
                    status,
                    &headers,
                    format!("webhook answered {status}: {}", truncate(text.clone(), 512)),
                );
            (Some(status), Some(text), Err(refused.into()))
        }
        Err(e) => (None, None, Err(e)),
    };
    let error_message = match (&answer, response_status) {
        (Err(e), None) => Some(truncate(format!("{e:#}"), MAX_BODY_BYTES)),
        _ => None,
    };

    let recorded = MWebhookDelivery {
        id: WebhookDeliveryId::new(delivery.into_inner()),
        webhook_id: hook.id,
        event,
        request_body: truncate(body, MAX_BODY_BYTES),
        response_status: response_status.map(|status| i32::from(status.as_u16())),
        response_body,
        error_message,
        success: answer.is_ok(),
        duration_ms,
        delivered_at: gradient_types::now(),
    };
    if let Err(e) =
        gradient_db::webhooks::save_delivery_keep_newest(&ctx.db.worker_db, recorded.clone()).await
    {
        warn!(error = %e, webhook = %hook.id, "failed to store the history entry of a webhook delivery");
    }

    if answer.is_ok() {
        touch_last_fired(ctx, hook.id).await;
    }
    Ok((recorded, answer))
}

async fn post(
    ctx: &CiContext,
    hook: &MWebhook,
    event: &str,
    body: &str,
    delivery: PendingDeliveryId,
) -> Result<(StatusCode, HeaderMap, String)> {
    let request = ctx
        .db
        .user_supplied_url_http_client
        .request_builder_for_checked_url(reqwest::Method::POST, &hook.url)
        .map_err(|cause| ActionError::UrlRejected { cause })?;
    let secret = decrypt_secret_with_file(&ctx.db.config.secrets.crypt_file, &hook.secret)?;
    let signature = sign(secret.expose().as_bytes(), body.as_bytes())
        .ok_or_else(|| anyhow!("webhook secret cannot key an HMAC"))?;
    let resp = request
        .header("Content-Type", "application/json")
        .header("X-Gradient-Event", event)
        .header("X-Gradient-Delivery", delivery.to_string())
        .header("X-Gradient-Signature", signature)
        .body(body.to_owned())
        .send()
        .await
        .map_err(strip_url_path)
        .context("send HTTP request")?;
    let (status, headers) = (resp.status(), resp.headers().clone());
    Ok((status, headers, read_capped(resp, MAX_BODY_BYTES).await))
}

async fn touch_last_fired(ctx: &CiContext, id: WebhookId) {
    let update = TOUCH_WEBHOOK_LAST_FIRED.bind([
        gradient_types::now().into(),
        sea_orm::Value::Uuid(Some(id.into_inner())),
    ]);
    if let Err(e) = ctx.db.worker_db.execute_raw(update).await {
        warn!(error = %e, webhook = %id, "failed to update webhook last_fired_at");
    }
}
