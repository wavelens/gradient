/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub(crate) mod crypto;
pub(crate) mod evaluation_rows;
mod executor;
mod matchers;
pub(crate) mod report;
pub(crate) mod send;
pub(crate) mod summary;

use crate::context::CiContext;
use gradient_types::{
    ActionConfig, ActionType, CTaskAction, ETaskAction, PatchGeneratorKind, TaskId,
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde_json::Value as JsonValue;

pub use crypto::{
    decrypt_action_secret, decrypt_secret_with_file, encrypt_action_secret,
    encrypt_secret_with_file, new_webhook_secret,
};
pub use executor::{execute_action, test_git_host_action};
pub use matchers::matches_event;

pub const MAX_BODY_BYTES: usize = 64 * 1024;

pub(crate) struct ExecutorOk {
    pub(crate) status_code: Option<i32>,
    pub(crate) response_body: Option<String>,
}

pub(crate) fn strip_url_path(mut error: reqwest::Error) -> reqwest::Error {
    if let Some(url) = error.url_mut() {
        url.set_path("");
        url.set_query(None);
        url.set_fragment(None);
    }
    error
}

pub(crate) async fn read_capped(mut resp: reqwest::Response, max: usize) -> String {
    let mut body = Vec::new();
    while body.len() < max {
        match resp.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) | Err(_) => break,
        }
    }
    truncate(String::from_utf8_lossy(&body).replace('\0', ""), max)
}

pub(crate) fn truncate(mut s: String, max: usize) -> String {
    if s.len() > max {
        if let Some((idx, _)) = s.char_indices().take_while(|(i, _)| *i <= max).last() {
            s.truncate(idx);
        } else {
            s.truncate(max);
        }
    }
    s
}

pub async fn active_actions_for_task(
    ctx: &CiContext,
    task_id: TaskId,
) -> Result<Vec<gradient_types::MTaskAction>, sea_orm::DbErr> {
    ETaskAction::find()
        .filter(CTaskAction::Task.eq(task_id))
        .filter(CTaskAction::Active.eq(true))
        .all(&ctx.db.worker_db)
        .await
}

/// A flake.lock `OpenPr` must act only on `input_update` evaluations.
pub fn matching_actions(
    actions: Vec<gradient_types::MTaskAction>,
    event: &str,
    payload: &JsonValue,
) -> Vec<gradient_types::MTaskAction> {
    let allows_project_credentials_and_privileged_actions = payload
        .get("allows_project_credentials_and_privileged_actions")
        .map(|allowed| allowed.as_bool() == Some(true));
    if allows_project_credentials_and_privileged_actions == Some(false) {
        return Vec::new();
    }
    let is_input_update =
        payload.get("evaluation_kind").and_then(|v| v.as_str()) == Some("input_update");

    actions
        .into_iter()
        .filter(|a| matches_event(a, event))
        .filter(|a| {
            allows_project_credentials_and_privileged_actions == Some(true)
                || !matches!(
                    a.action_type,
                    ActionType::OpenPr | ActionType::StartEvaluation
                )
        })
        .filter(|a| a.action_type != ActionType::OpenPr || opens_for(a, is_input_update))
        .collect()
}

fn opens_for(action: &gradient_types::MTaskAction, is_input_update: bool) -> bool {
    match serde_json::from_value::<ActionConfig>(action.config.clone()) {
        Ok(ActionConfig::OpenPr {
            generator: PatchGeneratorKind::ExecTree,
            ..
        }) => true,
        _ => is_input_update,
    }
}

#[cfg(test)]
pub(crate) mod tests;
