/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_types::triggers::TriggerConfig;
use gradient_types::*;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use tracing::debug;

use crate::context::CiContext;

pub async fn initial_branch(ctx: &CiContext, task: &MTask) -> Result<Option<String>> {
    let db = &ctx.db.worker_db;
    let mut triggers = gradient_db::triggers::of_task(db, task.id).await?;
    triggers.sort_by_key(|trigger| (trigger.created_at, trigger.id));
    let from_trigger = triggers
        .iter()
        .filter(|trigger| trigger.active)
        .filter_map(|trigger| TriggerConfig::parse_row(trigger.trigger_type, &trigger.config).ok())
        .filter(|config| {
            matches!(
                config,
                TriggerConfig::ReporterPush {
                    releases_only: false,
                    ..
                } | TriggerConfig::Polling { .. }
                    | TriggerConfig::Time { .. }
                    | TriggerConfig::PostRequest { .. }
            )
        })
        .filter_map(|config| config.trigger_branch().map(str::to_owned))
        .find(|branch| is_permanent_branch(branch));
    if from_trigger.is_some() {
        return Ok(from_trigger);
    }
    match gradient_sources::remote_default_branch(&ctx.db, task).await {
        Ok(branch) if is_permanent_branch(&branch) => return Ok(Some(branch)),
        Ok(_) => {}
        Err(error) => debug!(%error, task = %task.id, "no default branch from the repository"),
    }
    let newest = EEvaluation::find()
        .filter(CEvaluation::Task.eq(task.id))
        .filter(CEvaluation::Branch.starts_with(branch_key::branch("")))
        .filter(CEvaluation::Branch.not_like(format!("{}%", branch_key::MERGE_QUEUE_BRANCH_REFS)))
        .order_by_desc(CEvaluation::CreatedAt)
        .order_by_desc(CEvaluation::Id)
        .one(db)
        .await?;
    Ok(newest.and_then(|build| branch_key::branch_name(&build.branch).map(str::to_owned)))
}

fn is_permanent_branch(branch: &str) -> bool {
    !branch_key::is_unmerged_branch(&branch_key::branch(branch))
}
