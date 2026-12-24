/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::actions::ExecutorOk;
use crate::actions::summary::EventSummary;
use crate::context::CiContext;
use anyhow::{Result, anyhow};
use gradient_db::lookup::by_id;
use gradient_types::ids::PendingDeliveryId;
use gradient_types::{ETask, TaskId};
use serde_json::Value as JsonValue;

pub(crate) async fn execute_send_mail(
    ctx: &CiContext,
    task: TaskId,
    event: &str,
    envelope: &JsonValue,
    recipients: &[String],
    subject_template: Option<&str>,
    delivery: PendingDeliveryId,
) -> Result<ExecutorOk> {
    let project = by_id::<ETask, _>(&ctx.db.worker_db, task)
        .await?
        .ok_or_else(|| anyhow!("task {task} of a send_mail action no longer exists"))?
        .project;
    let recipients = gradient_db::teams::mail::resolve_mail_recipients(
        &ctx.db.worker_db,
        project,
        recipients,
        ctx.db
            .config
            .email
            .as_ref()
            .map(|email| email.unregistered_recipient_domains.as_slice())
            .unwrap_or_default(),
    )
    .await?;
    let refused = recipients.refused.join(", ");
    if recipients.allowed.is_empty() {
        return Err(if refused.is_empty() {
            anyhow!("send_mail action has no recipients")
        } else {
            anyhow!(
                "None of the recipients of this mail action can receive mail: {refused}. Use a team, a verified email address of an account on this server, or a domain that an administrator approved."
            )
        });
    }

    let summary = EventSummary::resolve(ctx, event, envelope).await?;
    let r = ctx
        .email
        .send_action_mail(
            &recipients.allowed,
            &summary.subject(subject_template),
            &summary.mail_body(),
            Some(&delivery.to_string()),
        )
        .await?;
    let response_body = if refused.is_empty() {
        r.server_response
    } else {
        format!(
            "{}\nNo mail went to these recipients that are not allowed: {refused}",
            r.server_response
        )
    };
    Ok(ExecutorOk {
        status_code: Some(r.status_code),
        response_body: Some(response_body),
    })
}
