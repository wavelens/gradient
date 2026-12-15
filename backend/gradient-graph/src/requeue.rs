/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::{
    DbContext,
    graph::can_start::settle_created,
    graph::needed_outputs::{
        ask_again_for_missing_outputs, forget_unneeded_outputs, unneeded_outputs_now_needed,
    },
    status::{emit_transition_effects, update_derivation_build_status},
};
use gradient_entity::build::BuildStatus;
use gradient_types::*;
use sea_orm::EntityTrait;
use tracing::debug;

use crate::messages::RequeueScope;

fn find_transient_failed_shared_builds_sql() -> String {
    format!(
        "SELECT * FROM derivation_build WHERE status = {failed_transient} AND updated_at <= $1",
        failed_transient = gradient_db::sql::status::build(BuildStatus::FailedTransient),
    )
}

gradient_db::sql_fn! {
    FIND_TRANSIENT_FAILED_SHARED_BUILDS = find_transient_failed_shared_builds_sql,
        params = [Now];
}

pub(crate) async fn apply(ctx: &DbContext, scope: RequeueScope) -> anyhow::Result<u64> {
    match scope {
        RequeueScope::TransientRetries => transient_retries(ctx).await,
        RequeueScope::NeededOutputs => needed_outputs(ctx).await,
    }
}

async fn needed_outputs(ctx: &DbContext) -> anyhow::Result<u64> {
    let needed = unneeded_outputs_now_needed(&ctx.worker_db).await?;
    let mut changes = forget_unneeded_outputs(&ctx.worker_db, &needed).await?;
    let (unprobed, asked) = ask_again_for_missing_outputs(&ctx.worker_db, &needed).await?;
    changes.extend(asked);
    emit_transition_effects(ctx, &changes).await?;
    ctx.memory.probe_requests.send(unprobed);

    Ok(needed.len() as u64)
}

/// A retry committed as `Queued` is dispatchable before anything checks its inputs.
async fn transient_retries(ctx: &DbContext) -> anyhow::Result<u64> {
    let base = ctx.config.build.retry_backoff_secs;
    let now = gradient_types::now();
    let shortest_backoff = chrono::Duration::seconds(i64::try_from(base).unwrap_or(i64::MAX));
    let failed_before = now
        .checked_sub_signed(shortest_backoff)
        .unwrap_or(chrono::NaiveDateTime::MIN);
    let transient = EDerivationBuild::find()
        .from_raw_sql(
            FIND_TRANSIENT_FAILED_SHARED_BUILDS
                .bind([sea_orm::Value::ChronoDateTime(Some(failed_before))]),
        )
        .all(&ctx.worker_db)
        .await?;
    let mut requeued = Vec::new();
    for shared_build in transient {
        if crate::policy::retry_backoff_elapsed(
            shared_build.attempt,
            shared_build.updated_at,
            now,
            base,
        ) {
            let derivation = shared_build.derivation;
            update_derivation_build_status(ctx, shared_build, BuildStatus::Created).await?;
            requeued.push(derivation);
        }
    }

    let settled = settle_created(&ctx.worker_db, &requeued).await?;
    if settled.len() < requeued.len() {
        debug!(
            settled = settled.len(),
            requeued = requeued.len(),
            "retried shared builds wait in Created until their inputs can be fetched"
        );
    }

    emit_transition_effects(ctx, &settled).await?;

    Ok(requeued.len() as u64)
}
