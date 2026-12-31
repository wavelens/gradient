/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The server can stop before saving the result. A delivery can then go out more than once. Requests and emails include the ID of the queue row, so receivers can detect duplicates.

use anyhow::{Context, Result, anyhow};
use gradient_ci::CiContext;
use gradient_ci::actions::{active_actions_for_task, execute_action, matching_actions};
use gradient_ci::exec_job_comment::{
    CommentEditedTooSoon, ExecAppCommentKey, post_or_edit_exec_job_comment,
};
use gradient_ci::learned_results_update::apply_build_results;
use gradient_ci::product_releases::{
    DatabaseErrorAction, LockReadersBusy, UploadTemporaryErrorAction, apply_sbom_evaluation,
    create_product_releases_on_tag_match, update_next_product_release_sbom, upload_release_sbom,
};
use gradient_ci::pull_request_summary::{new_pr_summary_delivery, sync_pull_request_summary};
use gradient_ci::reactions::{react_to_source_comment_on_terminal, started_by_pr_comment};
use gradient_ci::reporting::{CommitStatusCheckWithIds, check_context_kind_for_event};
use gradient_ci::task_commit_status_posting::{
    load_task_git_host_connection,
    post_commit_status_reports_for_task_check_event_and_record_attempt,
    task_should_post_commit_statuses,
};
use gradient_db::attribute_build_learning::{AttributeSkipPatterns, repository_key_with_flake_dir};
use gradient_db::deliveries::pending::{
    NewPendingDelivery, Outcome, PendingDelivery, PendingDeliveryKind, enqueue_many,
    enqueue_or_increment_revision, enqueue_or_increment_revision_many, mark_delivered,
    should_stop_retrying,
};
use gradient_db::deliveries::trigger_fire::TriggerFire;
use gradient_db::eval_cache::DecodedCompactionJob;
use gradient_db::lookup::by_id;
use gradient_db::pull_request_summaries;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_sources::sbom_publish::sign_unsigned_sboms;
use gradient_types::events::{Envelope, Event, EventOwner, evaluation};
use gradient_types::ids::{BuildAttemptId, PendingDeliveryId, TaskActionId, WebhookId};
use gradient_types::*;
use gradient_util::outbound_http_status_error::OutboundHttpNonSuccessStatusError;
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, QueryFilter, TransactionTrait,
};
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::time::Instant;
use tracing::warn;

use crate::deliver::EffectsCtx;

#[derive(Debug, PartialEq)]
pub enum ConsumedDeliveryWork {
    SinglePendingDelivery(PendingDelivery),
    DatabaseOnlyEventExpansionBatch(Vec<PendingDelivery>),
}

impl ConsumedDeliveryWork {
    pub fn pending_deliveries(&self) -> &[PendingDelivery] {
        match self {
            Self::SinglePendingDelivery(row) => std::slice::from_ref(row),
            Self::DatabaseOnlyEventExpansionBatch(rows) => rows,
        }
    }

    pub fn first_pending_delivery_id(&self) -> PendingDeliveryId {
        self.pending_deliveries()[0].id
    }
}

pub fn split_claimed_rows_into_delivery_jobs(
    rows: Vec<PendingDelivery>,
) -> Vec<ConsumedDeliveryWork> {
    let (mut batch, singles): (Vec<_>, Vec<_>) = rows.into_iter().partition(is_database_only_event);
    let batch = match batch.len() {
        0 => None,
        1 => batch.pop().map(ConsumedDeliveryWork::SinglePendingDelivery),
        _ => Some(ConsumedDeliveryWork::DatabaseOnlyEventExpansionBatch(batch)),
    };
    singles
        .into_iter()
        .map(ConsumedDeliveryWork::SinglePendingDelivery)
        .chain(batch)
        .collect()
}

fn is_database_only_event(row: &PendingDelivery) -> bool {
    row.kind == PendingDeliveryKind::Event && decode_event_from_delivery_payload(row).is_ok()
}

pub async fn consume_delivery_job_with_row_outcomes(
    ctx: &EffectsCtx,
    job: ConsumedDeliveryWork,
) -> Vec<(PendingDelivery, Outcome)> {
    match job {
        ConsumedDeliveryWork::SinglePendingDelivery(row) => {
            vec![consume_pending_delivery_row_and_pair_with_outcome(ctx, row).await]
        }
        ConsumedDeliveryWork::DatabaseOnlyEventExpansionBatch(rows) => {
            expand_event_rows_with_delivery_outcomes(ctx, rows).await
        }
    }
}

async fn expand_event_rows_with_delivery_outcomes(
    ctx: &EffectsCtx,
    rows: Vec<PendingDelivery>,
) -> Vec<(PendingDelivery, Outcome)> {
    let error = match enrich_events_plan_enqueue_and_run_reactions(ctx, &rows).await {
        Ok(()) => {
            return rows
                .into_iter()
                .map(|row| (row, Outcome::Delivered))
                .collect();
        }
        Err(e) => e,
    };
    warn!(
        error = %format!("{error:#}"),
        rows = rows.len(),
        "Event set expansion failed. Consume each event one by one so only failed events retry."
    );
    let mut finished = Vec::with_capacity(rows.len());
    for row in rows {
        finished.push(consume_pending_delivery_row_and_pair_with_outcome(ctx, row).await);
    }
    finished
}

async fn consume_pending_delivery_row_and_pair_with_outcome(
    ctx: &EffectsCtx,
    row: PendingDelivery,
) -> (PendingDelivery, Outcome) {
    let receiver = receiver_id(&row);
    if let Some(wait) =
        receiver.and_then(|id| ctx.receivers().wait_before_delivery(id, Instant::now()))
    {
        return (row, wait);
    }
    let outcome = match consume(ctx, &row).await {
        Ok(()) => Outcome::Delivered,
        Err(e) => failed_delivery_error_to_outcome(&e),
    };
    if let Some(id) = receiver {
        ctx.receivers()
            .record_delivery_outcome(id, &outcome, Instant::now());
    }
    (row, outcome)
}

fn receiver_id(row: &PendingDelivery) -> Option<uuid::Uuid> {
    let name = match row.kind {
        PendingDeliveryKind::WebhookDelivery => "webhook",
        PendingDeliveryKind::ActionDelivery => "action",
        PendingDeliveryKind::CommitStatusCheckDelivery
        | PendingDeliveryKind::PullRequestSummaryDelivery
        | PendingDeliveryKind::SourceCommentReactionDelivery
        | PendingDeliveryKind::PullRequestCommentDelivery => "task",
        _ => return None,
    };
    uuid_field(row, name).ok()
}

fn decode_event_from_delivery_payload(row: &PendingDelivery) -> Result<Event> {
    serde_json::from_value(row.payload.clone()).context("decode a stored event")
}

async fn consume(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    match row.kind {
        PendingDeliveryKind::Event => {
            enrich_events_plan_enqueue_and_run_reactions(ctx, std::slice::from_ref(row)).await
        }
        PendingDeliveryKind::LogFinalize => finalize(ctx, row).await,
        PendingDeliveryKind::ActionDelivery => deliver_action(ctx, row).await,
        PendingDeliveryKind::WebhookDelivery => deliver_webhook(ctx, row).await,
        PendingDeliveryKind::TriggerFire => fire_trigger(ctx, row).await,
        PendingDeliveryKind::EvalCacheCompact => compact_eval_cache(ctx, row).await,
        PendingDeliveryKind::TaskEventCommitStatusPost => {
            requeue_legacy_task_event_commit_status_post_as_check(ctx, row).await
        }
        PendingDeliveryKind::CommitStatusCheckDelivery => post_commit_status(ctx, row).await,
        PendingDeliveryKind::ChannelAdvance => deliver_channel_advance(ctx, row).await,
        PendingDeliveryKind::PullRequestSummaryDelivery
        | PendingDeliveryKind::SourceCommentReactionDelivery => {
            deliver_pull_request(ctx, row).await
        }
        PendingDeliveryKind::PullRequestCommentDelivery => {
            let key: ExecAppCommentKey = serde_json::from_value(row.payload.clone())
                .context("decode a stored exec app comment key")?;
            post_or_edit_exec_job_comment(&ctx.ci(), &key)
                .await
                .context("update the pull request comment of an exec job")
        }
        PendingDeliveryKind::LearnedResultsUpdate => deliver_learned_results_update(ctx, row).await,
        PendingDeliveryKind::CreateReleases => deliver_create_releases(ctx, row).await,
        PendingDeliveryKind::FinishReleaseSbom => deliver_finish_release_sbom(ctx, row).await,
        PendingDeliveryKind::SignPublishedSboms => consume_sbom_sign_request(ctx, row).await,
        PendingDeliveryKind::UploadPublishedSboms => upload_release_sboms(ctx, row).await,
    }
}

async fn deliver_learned_results_update(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    apply_build_results(
        &ctx.ci(),
        TaskId::new(uuid_field(row, "task")?),
        EvaluationId::new(uuid_field(row, "evaluation")?),
    )
    .await
}

async fn deliver_channel_advance(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    gradient_db::channel_updates::publish_channel_update(
        &ctx.db(),
        TaskId::new(uuid_field(row, "task")?),
        EvaluationId::new(uuid_field(row, "evaluation")?),
    )
    .await
}

fn failed_delivery_error_to_outcome(e: &anyhow::Error) -> Outcome {
    if e.is::<LockReadersBusy>() {
        return Outcome::WaitingForLockReader;
    }
    if let Some(CommentEditedTooSoon(wait)) = e.downcast_ref() {
        return Outcome::Waiting(*wait);
    }
    let error = format!("{e:#}");
    let rejection = e
        .chain()
        .find_map(|cause| cause.downcast_ref::<OutboundHttpNonSuccessStatusError>());
    match rejection {
        Some(rejection) if rejection.is_not_retryable() => Outcome::PermanentFailure(error),
        Some(OutboundHttpNonSuccessStatusError {
            retry_after_duration: Some(delay),
            ..
        }) => Outcome::RetryAfterDelay(error, *delay),
        _ => Outcome::Retry(error),
    }
}

async fn compact_eval_cache(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    match decode_queued_eval_cache_compaction_from_delivery_payload(row)? {
        Some(queued) => {
            gradient_db::eval_cache::compact(&ctx.db(), &queued.store, &queued.copies).await
        }
        None => Ok(()),
    }
}

fn decode_queued_eval_cache_compaction_from_delivery_payload(
    row: &PendingDelivery,
) -> Result<Option<DecodedCompactionJob>> {
    let queued = gradient_db::eval_cache::decode_queued_compaction_payload(&row.payload)?;
    if queued.is_none() {
        warn!(key = %row.key, "Discard compaction of the eval cache with no project.");
    }
    Ok(queued)
}

fn field<'a>(row: &'a PendingDelivery, name: &str) -> Result<&'a JsonValue> {
    row.payload
        .get(name)
        .ok_or_else(|| anyhow!("pending delivery payload has no {name}"))
}

fn uuid_field(row: &PendingDelivery, name: &str) -> Result<uuid::Uuid> {
    field(row, name)?
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("pending delivery payload {name} is not a uuid"))
}

pub(crate) fn action_delivery_payload(action: TaskActionId, envelope: &Envelope) -> JsonValue {
    serde_json::json!({
        "action": action,
        "event": envelope.event.name(),
        "envelope": envelope.to_json(),
    })
}

type PlannedEventDeliveries = (
    PendingDeliveryId,
    Vec<(PendingDeliveryKind, NewPendingDelivery)>,
);

fn plan_deliveries(
    envelope: &Envelope,
    actions: &[MTaskAction],
    hooks: &[MWebhook],
    commit_status: Option<&(TaskId, CommitStatusCheckWithIds)>,
    parent: PendingDeliveryId,
) -> Vec<(PendingDeliveryKind, NewPendingDelivery)> {
    let name = envelope.event.name();
    let owner = envelope.event.owner();
    let event_owner_id = (owner.project.map(ProjectId::into_inner))
        .or(owner.cache.map(CacheId::into_inner))
        .or(owner.team.map(TeamId::into_inner));
    let to_commit_status = commit_status.map(|(task, check)| {
        (
            PendingDeliveryKind::CommitStatusCheckDelivery,
            task_commit_status_check_delivery_queue_key(*task, check),
            serde_json::json!({
                "task": task,
                "event": name,
                "envelope": envelope.to_json(),
            }),
        )
    });
    let to_actions = actions.iter().map(|action| {
        (
            PendingDeliveryKind::ActionDelivery,
            format!("{}:{name}:{parent}", action.id),
            action_delivery_payload(action.id, envelope),
        )
    });
    let to_hooks = hooks.iter().map(|hook| {
        (
            PendingDeliveryKind::WebhookDelivery,
            format!("{}:{name}:{parent}", hook.id),
            serde_json::json!({
                "webhook": hook.id,
                "event": name,
                "envelope": envelope.to_json(),
            }),
        )
    });
    to_actions
        .chain(to_hooks)
        .chain(to_commit_status)
        .map(|(kind, key, payload)| {
            let row = NewPendingDelivery {
                key,
                payload,
                event_owner_id,
            };
            (kind, row)
        })
        .collect()
}

#[derive(Default)]
struct EventSubscriberCache {
    cached_active_task_actions_by_task_id: HashMap<TaskId, Vec<MTaskAction>>,
    event_owners_with_webhooks: Vec<(EventOwner, Vec<MWebhook>)>,
    task_id_to_reports_commit_status: HashMap<TaskId, bool>,
}

impl EventSubscriberCache {
    async fn compute_event_deliveries_using_subscriber_cache(
        &mut self,
        ci: &CiContext,
        envelope: &Envelope,
        parent: PendingDeliveryId,
    ) -> Result<Vec<(PendingDeliveryKind, NewPendingDelivery)>> {
        let owner = envelope.event.owner();
        let name = envelope.event.name();
        let content = envelope.event.content();

        let actions = match owner.task {
            Some(task) => {
                let all = match self.cached_active_task_actions_by_task_id.entry(task) {
                    Entry::Occupied(cached) => cached.into_mut(),
                    Entry::Vacant(slot) => slot.insert(
                        active_actions_for_task(ci, task)
                            .await
                            .context("load the task's actions")?,
                    ),
                };
                matching_actions(all.clone(), &name, &content)
            }
            None => Vec::new(),
        };

        let candidates = match self
            .event_owners_with_webhooks
            .iter()
            .find(|(cached, _)| *cached == owner)
        {
            Some((_, hooks)) => hooks,
            None => {
                let hooks = gradient_ci::webhooks::candidates(&ci.db.worker_db, &owner)
                    .await
                    .context("load the event's webhooks")?;
                self.event_owners_with_webhooks.push((owner, hooks));
                &self.event_owners_with_webhooks[self.event_owners_with_webhooks.len() - 1].1
            }
        };
        let hooks: Vec<MWebhook> = candidates
            .iter()
            .filter(|h| {
                gradient_ci::webhooks::routes_to(h, &owner, &name, envelope.event.personal())
            })
            .cloned()
            .collect();

        let commit_status = match owner.task {
            Some(task) if check_context_kind_for_event(&name).is_some() => {
                let reports = match self.task_id_to_reports_commit_status.entry(task) {
                    Entry::Occupied(cached) => *cached.get(),
                    Entry::Vacant(slot) => *slot.insert(
                        load_task_git_host_connection(ci, task)
                            .await
                            .context("load the task's git host connection")?
                            .is_some_and(|(task, allowed)| {
                                task_should_post_commit_statuses(&task, allowed.connection())
                            }),
                    ),
                };
                match reports {
                    true => commit_status_check_updated_by_event_name_and_content(&name, &content)?
                        .map(|check| (task, check)),
                    false => None,
                }
            }
            _ => None,
        };

        Ok(plan_deliveries(
            envelope,
            &actions,
            &hooks,
            commit_status.as_ref(),
            parent,
        ))
    }
}

async fn enrich_events_plan_enqueue_and_run_reactions(
    ctx: &EffectsCtx,
    rows: &[PendingDelivery],
) -> Result<()> {
    let events = rows
        .iter()
        .map(decode_event_from_delivery_payload)
        .collect::<Result<Vec<_>>>()?;
    let db = ctx.db();
    let enriched =
        crate::enrich::fill_event_fields_in_batch(&db.worker_db, &db.store_path_mapping, events)
            .await?;
    let envelopes: Vec<(PendingDeliveryId, Envelope)> = rows
        .iter()
        .zip(enriched)
        .filter_map(|(row, event)| Some((row.id, Envelope::now(event?))))
        .collect();

    let ci = ctx.ci();
    let mut subscribers = EventSubscriberCache::default();
    let mut plan = Vec::new();
    for (parent, envelope) in &envelopes {
        let mut deliveries = subscribers
            .compute_event_deliveries_using_subscriber_cache(&ci, envelope, *parent)
            .await?;
        if let Event::EvaluationReported(reported) = &envelope.event {
            deliveries.extend(plan_pr_deliveries(&ci, reported).await?);
            deliveries.extend(plan_release_delivery(&ci, reported).await?);
            deliveries.extend(plan_learned_results_update(&ci, reported).await?);
        }
        plan.push((*parent, deliveries));
    }
    insert_planned_deliveries_into_pending_delivery(&ci, plan).await
}

/// Follow-up deliveries get saved and the event is marked as delivered in one transaction. Repeated events find no pending rows and plan nothing.
async fn insert_planned_deliveries_into_pending_delivery(
    ci: &CiContext,
    mut plan: Vec<PlannedEventDeliveries>,
) -> Result<()> {
    plan.retain(|(_, deliveries)| !deliveries.is_empty());
    if plan.is_empty() {
        return Ok(());
    }

    let txn = ci
        .db
        .worker_db
        .begin()
        .await
        .context("begin the delivery expansion")?;
    if let Err(e) = insert_planned_delivery_rows_by_kind(&txn, plan).await {
        txn.rollback()
            .await
            .context("roll back the delivery expansion")?;
        return Err(e);
    }
    txn.commit()
        .await
        .context("commit the delivery expansion")?;

    Ok(())
}

async fn insert_planned_delivery_rows_by_kind(
    txn: &DatabaseTransaction,
    plan: Vec<PlannedEventDeliveries>,
) -> Result<()> {
    let events: Vec<PendingDeliveryId> = plan.iter().map(|(event, _)| *event).collect();
    let newly_delivered = mark_delivered(txn, &events)
        .await
        .context("mark the events as delivered")?;
    let mut by_kind: Vec<(PendingDeliveryKind, Vec<NewPendingDelivery>)> = Vec::new();
    for (kind, row) in plan
        .into_iter()
        .filter(|(event, _)| newly_delivered.contains(event))
        .flat_map(|(_, deliveries)| deliveries)
    {
        match by_kind.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, rows)) => rows.push(row),
            None => by_kind.push((kind, vec![row])),
        }
    }
    for (kind, rows) in by_kind {
        match kind {
            PendingDeliveryKind::CommitStatusCheckDelivery
            | PendingDeliveryKind::PullRequestSummaryDelivery
            | PendingDeliveryKind::CreateReleases => {
                enqueue_or_increment_revision_many(txn, kind, rows).await
            }
            _ => enqueue_many(txn, kind, rows).await,
        }
        .context("enqueue a delivery")?;
    }
    Ok(())
}

fn commit_status_check_updated_by_event_name_and_content(
    event: &str,
    content: &JsonValue,
) -> Result<Option<CommitStatusCheckWithIds>> {
    if content.get("evaluation_kind").and_then(|v| v.as_str()) == Some("input_update") {
        return Ok(None);
    }
    CommitStatusCheckWithIds::commit_status_check_from_event_name_and_content(event, content)
}

fn task_commit_status_check_delivery_queue_key(
    task: TaskId,
    check: &CommitStatusCheckWithIds,
) -> String {
    match check {
        CommitStatusCheckWithIds::Approval { approval, .. } => {
            format!("{task}:approval:{approval}")
        }
        CommitStatusCheckWithIds::Evaluation { evaluation } => {
            format!("{task}:evaluation:{evaluation}")
        }
        CommitStatusCheckWithIds::Build { build_job, .. } => format!("{task}:build:{build_job}"),
        CommitStatusCheckWithIds::ExecJob { job, .. } => format!("{task}:exec_job:{job}"),
    }
}

fn read_task_event_and_content_from_payload(
    row: &PendingDelivery,
) -> Result<(TaskId, &str, JsonValue)> {
    let task = TaskId::new(uuid_field(row, "task")?);
    let event = field(row, "event")?
        .as_str()
        .ok_or_else(|| anyhow!("pending delivery payload event is not a string"))?;
    let content = field(row, "envelope")?
        .get("content")
        .cloned()
        .unwrap_or_default();
    Ok((task, event, content))
}

async fn post_commit_status(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    let (task, event, content) = read_task_event_and_content_from_payload(row)?;
    let Some(check) = commit_status_check_updated_by_event_name_and_content(event, &content)?
    else {
        return Ok(());
    };
    post_commit_status_reports_for_task_check_event_and_record_attempt(
        &ctx.ci(),
        task,
        event,
        &check,
        row.id,
    )
    .await
}

async fn requeue_legacy_task_event_commit_status_post_as_check(
    ctx: &EffectsCtx,
    row: &PendingDelivery,
) -> Result<()> {
    let (task, event, content) = read_task_event_and_content_from_payload(row)?;
    let Some(check) = commit_status_check_updated_by_event_name_and_content(event, &content)?
    else {
        return Ok(());
    };
    enqueue_or_increment_revision(
        &ctx.db().worker_db,
        PendingDeliveryKind::CommitStatusCheckDelivery,
        task_commit_status_check_delivery_queue_key(task, &check),
        row.payload.clone(),
    )
    .await
    .context("requeue commit status deliveries from an old instance per check")
}

async fn live_webhook<C: ConnectionTrait>(
    db: &C,
    row: &PendingDelivery,
) -> Result<Option<MWebhook>> {
    let id = WebhookId::new(uuid_field(row, "webhook")?);
    let hook = EWebhook::find_by_id(id)
        .one(db)
        .await
        .context("look up the webhook of a delivery")?;
    Ok(hook.filter(|h| h.active))
}

async fn deliver_webhook(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    let ci = ctx.ci();
    let Some(hook) = live_webhook(&ci.db.worker_db, row).await? else {
        return Ok(());
    };
    let envelope = field(row, "envelope")?;
    let (_, answer) = gradient_ci::webhooks::deliver(&ci, &hook, envelope, row.id).await?;
    answer
}

async fn plan_pr_deliveries(
    ci: &CiContext,
    reported: &evaluation::Reported,
) -> Result<Vec<(PendingDeliveryKind, NewPendingDelivery)>> {
    let (false, Some(project), Some(task), Ok(status)) = (
        reported.created,
        reported.project,
        reported.task,
        EvaluationStatus::try_from(i32::from(reported.status)),
    ) else {
        return Ok(Vec::new());
    };
    if !status.is_terminal() {
        return Ok(Vec::new());
    }
    let db = &ci.db.worker_db;
    let Some(evaluation) = EEvaluation::find_by_id(reported.evaluation_id)
        .one(db)
        .await
        .context("look up the evaluation of an event")?
    else {
        return Ok(Vec::new());
    };

    let mut deliveries = Vec::new();
    if let Some(pr_number) = branch_key::pull_request_number(&evaluation.branch)
        && pull_request_summaries::of_pull_request(db, task, pr_number)
            .await
            .context("look up the pull request summary")?
            .is_some()
    {
        deliveries.push((
            PendingDeliveryKind::PullRequestSummaryDelivery,
            new_pr_summary_delivery(project, task, pr_number),
        ));
    }
    if started_by_pr_comment(&evaluation) {
        deliveries.push((
            PendingDeliveryKind::SourceCommentReactionDelivery,
            NewPendingDelivery {
                key: evaluation.id.to_string(),
                payload: serde_json::json!({ "task": task, "evaluation": evaluation.id }),
                event_owner_id: Some(project.into_inner()),
            },
        ));
    }
    Ok(deliveries)
}

async fn plan_release_delivery(
    ci: &CiContext,
    reported: &evaluation::Reported,
) -> Result<Option<(PendingDeliveryKind, NewPendingDelivery)>> {
    let status = EvaluationStatus::try_from(i32::from(reported.status));
    let (false, Some(task), Ok(EvaluationStatus::Completed | EvaluationStatus::Failed)) =
        (reported.created, reported.task, status)
    else {
        return Ok(None);
    };
    let has_products = EProduct::find()
        .filter(CProduct::Task.eq(task))
        .one(&ci.db.worker_db)
        .await
        .context("look up the products of a task")?
        .is_some();
    let evaluation = reported.evaluation_id;
    Ok(has_products.then(|| {
        let delivery = NewPendingDelivery {
            key: evaluation.to_string(),
            payload: serde_json::json!({ "evaluation": evaluation }),
            event_owner_id: reported.project.map(ProjectId::into_inner),
        };
        (PendingDeliveryKind::CreateReleases, delivery)
    }))
}

async fn deliver_create_releases(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    let ci = ctx.ci();
    let evaluation = EvaluationId::new(uuid_field(row, "evaluation")?);
    let Some(evaluation) = EEvaluation::find_by_id(evaluation)
        .one(&ci.db.worker_db)
        .await
        .context("look up the evaluation of a release")?
    else {
        return Ok(());
    };
    let created = create_product_releases_on_tag_match(&ci, &evaluation, evaluation.status).await;
    update_next_product_release_sbom(&ci, &evaluation, evaluation.status)
        .await
        .context("update the next release")?;
    created.context("create the releases of a tag")
}

async fn deliver_finish_release_sbom(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    let evaluation = EvaluationId::new(uuid_field(row, "evaluation")?);
    let ci = ctx.ci();
    let on_database_error =
        if row.attempts > 0 && should_stop_retrying(&ci.db.worker_db, row.id).await? {
            DatabaseErrorAction::StoreFailure
        } else {
            DatabaseErrorAction::ReturnError
        };
    apply_sbom_evaluation(&ci, evaluation, on_database_error)
        .await
        .context("store the result of an SBOM evaluation")
}

async fn consume_sbom_sign_request(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    let project = ProjectId::new(uuid_field(row, "project")?);
    sign_unsigned_sboms(&ctx.db(), project)
        .await
        .context("sign the published SBOMs of a project")
}

async fn upload_release_sboms(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    let release = ProductReleaseId::new(uuid_field(row, "release")?);
    let ci = ctx.ci();
    let on_temporary_error =
        if row.attempts > 0 && should_stop_retrying(&ci.db.worker_db, row.id).await? {
            UploadTemporaryErrorAction::StoreFailure
        } else {
            UploadTemporaryErrorAction::ReturnError
        };
    upload_release_sbom(&ci, release, on_temporary_error)
        .await
        .context("attach the published SBOM of a release")
}

async fn plan_learned_results_update(
    ci: &CiContext,
    reported: &evaluation::Reported,
) -> Result<Option<(PendingDeliveryKind, NewPendingDelivery)>> {
    let is_terminal = EvaluationStatus::try_from(i32::from(reported.status))
        .is_ok_and(|status| status.is_terminal());
    let (false, true, Some(project), Some(task)) = (
        reported.created,
        is_terminal,
        reported.project,
        reported.task,
    ) else {
        return Ok(None);
    };
    let db = &ci.db.worker_db;
    let Some(repository_key) = by_id::<ETask, _>(db, task)
        .await
        .context("look up the task of an evaluation")?
        .and_then(|task| repository_key_with_flake_dir(&task.repository))
    else {
        return Ok(None);
    };
    let patterns = AttributeSkipPatterns::load_for_repository(db, project, &repository_key)
        .await
        .context("load the attributes that pull requests can skip")?;
    if patterns.is_empty() {
        return Ok(None);
    }
    let evaluation = reported.evaluation_id;
    Ok(Some((
        PendingDeliveryKind::LearnedResultsUpdate,
        NewPendingDelivery {
            key: evaluation.to_string(),
            payload: serde_json::json!({ "task": task, "evaluation": evaluation }),
            event_owner_id: Some(project.into_inner()),
        },
    )))
}

async fn deliver_pull_request(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    let ci = ctx.ci();
    let task = TaskId::new(uuid_field(row, "task")?);
    if row.kind == PendingDeliveryKind::PullRequestSummaryDelivery {
        let pr_number = field(row, "pr_number")?
            .as_u64()
            .ok_or_else(|| anyhow!("pending delivery payload pr_number is not a number"))?;
        return sync_pull_request_summary(&ci, task, pr_number)
            .await
            .context("update the pull request summary");
    }
    let evaluation = EvaluationId::new(uuid_field(row, "evaluation")?);
    match EEvaluation::find_by_id(evaluation)
        .one(&ci.db.worker_db)
        .await
        .context("look up the evaluation of a reaction")?
    {
        Some(evaluation) => react_to_source_comment_on_terminal(&ci, task, &evaluation)
            .await
            .context("add a reaction to the pull request comment"),
        None => Ok(()),
    }
}

async fn finalize(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    let attempt = BuildAttemptId::new(uuid_field(row, "attempt")?);

    gradient_db::status::logging::finalize_build_log(&ctx.db(), attempt).await
}

async fn fire_trigger(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    let fire: TriggerFire =
        serde_json::from_value(row.payload.clone()).context("decode a stored trigger fire")?;

    gradient_scheduler::trigger_firing::fire(ctx.scheduler(), &fire, row.attempts).await
}

async fn deliver_action(ctx: &EffectsCtx, row: &PendingDelivery) -> Result<()> {
    let ci = ctx.ci();
    let action_id = TaskActionId::new(uuid_field(row, "action")?);
    let event = field(row, "event")?
        .as_str()
        .ok_or_else(|| anyhow!("pending delivery payload event is not a string"))?
        .to_owned();
    let envelope = field(row, "envelope")?.clone();

    let Some(action) = ETaskAction::find_by_id(action_id)
        .one(&ci.db.worker_db)
        .await
        .context("look up the action of a delivery")?
    else {
        return Ok(());
    };
    if !action.active {
        warn!(%action_id, "skipping a delivery for a deactivated action");
        return Ok(());
    }

    let status = execute_action(&ci, action, &event, envelope, Some(row.id)).await?;
    match status
        .and_then(|code| u16::try_from(code).ok())
        .and_then(|code| StatusCode::from_u16(code).ok())
        .filter(|status| !status.is_success())
    {
        Some(status) => Err(
            OutboundHttpNonSuccessStatusError::create_error_from_response_status_and_headers(
                status,
                &HeaderMap::new(),
                format!("the action ended with status {status}"),
            )
            .into(),
        ),
        None => Ok(()),
    }
}

#[cfg(test)]
mod release_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_db::deliveries::pending::PendingDelivery;
    use gradient_entity::attribute_path_result::PathChangeRule;
    use gradient_entity::build::BuildStatus;
    use gradient_fixtures::mock::mock_db;
    use gradient_test_support::git_daemon_and_fork_repository_fixtures::{
        GitDaemonProcessGuard,
        create_forked_repository_with_base_commit_and_fork_commit_and_return_fork_head_commit_hash,
        start_git_daemon_on_free_loopback_port_serving_base_directory,
    };
    use gradient_types::ids::{BuildJobId, EvaluationId, PendingDeliveryId};
    use gradient_types::input::hex_to_vec;
    use sea_orm::IntoActiveModel;

    const VM_DRV: &str = "/nix/store/h3gw4zy8gryn820kjys1na70a9d6gy6r-vm.drv";
    const FAILED_VM_DRV: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-vm.drv";

    fn row(payload: JsonValue) -> PendingDelivery {
        PendingDelivery {
            id: PendingDeliveryId::now_v7(),
            kind: PendingDeliveryKind::ActionDelivery,
            key: "k".into(),
            payload,
            attempts: 0,
            revision: 0,
        }
    }

    fn rejection(status: u16, headers: &[(&'static str, &str)]) -> anyhow::Error {
        let mut map = reqwest::header::HeaderMap::new();
        for (name, value) in headers {
            map.insert(*name, value.parse().unwrap());
        }
        anyhow::Error::new(
            OutboundHttpNonSuccessStatusError::create_error_from_response_status_and_headers(
                reqwest::StatusCode::from_u16(status).unwrap(),
                &map,
                "rejected".into(),
            ),
        )
        .context("send Git host status report")
    }

    #[test]
    fn a_rejected_request_is_given_up_and_a_rate_limit_waits() {
        assert!(matches!(
            failed_delivery_error_to_outcome(&rejection(422, &[])),
            Outcome::PermanentFailure(_)
        ));
        assert!(matches!(
            failed_delivery_error_to_outcome(&rejection(502, &[])),
            Outcome::Retry(_)
        ));
        assert_eq!(
            failed_delivery_error_to_outcome(&rejection(429, &[("retry-after", "1200")])),
            Outcome::RetryAfterDelay(
                "send Git host status report: rejected".into(),
                std::time::Duration::from_secs(1200)
            )
        );
        assert!(matches!(
            failed_delivery_error_to_outcome(&anyhow!("connection reset")),
            Outcome::Retry(_)
        ));
    }

    #[test]
    fn a_count_that_waits_for_a_lock_file_reader_is_not_a_failure() {
        let busy =
            anyhow::Error::new(LockReadersBusy).context("store the result of an SBOM evaluation");
        assert_eq!(
            failed_delivery_error_to_outcome(&busy),
            Outcome::WaitingForLockReader
        );
    }

    #[test]
    fn a_comment_edited_too_soon_waits_without_a_failure() {
        let wait = std::time::Duration::from_secs(6);
        let too_soon = anyhow::Error::new(CommentEditedTooSoon(wait)).context("edit the comment");
        assert_eq!(
            failed_delivery_error_to_outcome(&too_soon),
            Outcome::Waiting(wait)
        );
    }

    #[test]
    fn a_missing_field_names_itself() {
        let r = row(serde_json::json!({"action": "not-a-uuid"}));

        assert!(
            uuid_field(&r, "action")
                .unwrap_err()
                .to_string()
                .contains("not a uuid")
        );
        assert!(
            field(&r, "event")
                .unwrap_err()
                .to_string()
                .contains("no event")
        );
    }

    const FINGERPRINT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn an_eval_cache_compaction_queued_without_a_project_is_dropped() {
        let queued_before_the_upgrade = row(serde_json::json!({
            "cache": uuid::Uuid::now_v7(),
            "fingerprint": FINGERPRINT,
            "copies": [],
        }));

        assert!(
            decode_queued_eval_cache_compaction_from_delivery_payload(&queued_before_the_upgrade)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn an_eval_cache_compaction_runs_for_the_project_it_names() {
        let project = gradient_types::ids::ProjectId::now_v7();
        let queued = row(serde_json::json!({
            "cache": uuid::Uuid::now_v7(),
            "project": project,
            "fingerprint": FINGERPRINT,
            "copies": [],
        }));

        let compaction = decode_queued_eval_cache_compaction_from_delivery_payload(&queued)
            .unwrap()
            .expect("a compaction with a project runs");
        assert_eq!(compaction.store.project, project);
        assert_eq!(compaction.store.fingerprint.as_str(), FINGERPRINT);
    }

    fn event_row(event: impl Into<Event>) -> PendingDelivery {
        PendingDelivery {
            kind: PendingDeliveryKind::Event,
            key: uuid::Uuid::now_v7().to_string(),
            ..row(serde_json::to_value(event.into()).unwrap())
        }
    }

    fn audited(metadata: JsonValue) -> gradient_types::events::audit::Audited {
        gradient_types::events::audit::Audited {
            action: gradient_types::events::audit::Action::ProjectCreate,
            user: None,
            owner: EventOwner::default(),
            metadata: Some(metadata),
        }
    }

    #[test]
    fn split_claimed_rows_into_delivery_jobs_puts_database_only_event_rows_in_one_job_and_each_other_row_in_its_own_job()
     {
        let (first, second) = (
            event_row(audited(serde_json::json!({}))),
            event_row(audited(serde_json::json!({}))),
        );
        let evaluation_report = event_row(evaluation::Reported::default());
        let undecodable = PendingDelivery {
            kind: PendingDeliveryKind::Event,
            ..row(serde_json::json!({"NoSuchEvent": {}}))
        };
        let action = row(serde_json::json!({}));

        assert_eq!(
            split_claimed_rows_into_delivery_jobs(vec![
                first.clone(),
                evaluation_report.clone(),
                undecodable.clone(),
                second.clone(),
                action.clone(),
            ]),
            vec![
                ConsumedDeliveryWork::SinglePendingDelivery(undecodable),
                ConsumedDeliveryWork::SinglePendingDelivery(action),
                ConsumedDeliveryWork::DatabaseOnlyEventExpansionBatch(vec![
                    first,
                    evaluation_report,
                    second
                ]),
            ]
        );
    }

    async fn store_event_row(db: &sea_orm::DatabaseConnection, row: &PendingDelivery) {
        use sea_orm::{ActiveModelTrait, IntoActiveModel};

        gradient_entity::pending_delivery::Model {
            id: row.id,
            kind: row.kind,
            key: row.key.clone(),
            payload: row.payload.clone(),
            ..Default::default()
        }
        .into_active_model()
        .insert(db)
        .await
        .expect("the event is stored");
    }

    #[tokio::test]
    async fn event_with_nul_payload_retried_alone_while_healthy_events_get_one_delivery() {
        use gradient_entity::pending_delivery;
        use gradient_entity::webhook::WebhookScope;
        use sea_orm::{ActiveModelTrait, IntoActiveModel};

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let user = gradient_fixtures::rows::user()
            .into_active_model()
            .insert(&db.connection())
            .await
            .expect("the user is stored");
        MWebhook {
            id: WebhookId::now_v7(),
            scope: WebhookScope::Instance,
            name: "all".into(),
            url: "https://example.com/hook".into(),
            events: serde_json::json!([]),
            active: true,
            created_by: Some(user.id),
            ..Default::default()
        }
        .into_active_model()
        .insert(&db.connection())
        .await
        .expect("the webhook is stored");
        let state = gradient_test_support::state::TestState::new()
            .worker_db(db.connection())
            .build();
        let ctx = EffectsCtx::new(
            state.ci(),
            std::sync::Arc::new(gradient_scheduler::Scheduler::new(std::sync::Arc::clone(
                &state,
            ))),
        );
        let healthy = [
            event_row(audited(serde_json::json!({"note": "first"}))),
            event_row(audited(serde_json::json!({"note": "second"}))),
        ];
        let poisoned = event_row(audited(serde_json::json!({"note": "\u{0}"})));
        let poisoned_before_damage = PendingDelivery {
            payload: healthy[0].payload.clone(),
            ..poisoned.clone()
        };
        for row in healthy.iter().chain([&poisoned_before_damage]) {
            store_event_row(&db.connection(), row).await;
        }

        let outcomes = consume_delivery_job_with_row_outcomes(
            &ctx,
            ConsumedDeliveryWork::DatabaseOnlyEventExpansionBatch(vec![
                healthy[0].clone(),
                poisoned.clone(),
                healthy[1].clone(),
            ]),
        )
        .await;

        let outcome_of = |wanted: &PendingDelivery| {
            outcomes
                .iter()
                .find(|(row, _)| row.id == wanted.id)
                .map(|(_, outcome)| outcome.clone())
                .expect("every row has an outcome")
        };
        assert_eq!(outcomes.len(), 3);
        assert_eq!(outcome_of(&healthy[0]), Outcome::Delivered);
        assert_eq!(outcome_of(&healthy[1]), Outcome::Delivered);
        assert!(matches!(outcome_of(&poisoned), Outcome::Retry(_)));
        let mut webhook_delivery_parents: Vec<String> = db
            .rows::<pending_delivery::Entity>()
            .await
            .into_iter()
            .filter(|row| row.kind == PendingDeliveryKind::WebhookDelivery)
            .map(|row| row.key.rsplit(':').next().unwrap_or_default().to_owned())
            .collect();
        webhook_delivery_parents.sort();
        let mut healthy_ids: Vec<String> = healthy.iter().map(|row| row.id.to_string()).collect();
        healthy_ids.sort();
        assert_eq!(webhook_delivery_parents, healthy_ids);

        db.execute("UPDATE pending_delivery SET delivered_at = now()")
            .await;
        let stored = db.rows::<pending_delivery::Entity>().await.len();
        let repeated = consume_delivery_job_with_row_outcomes(
            &ctx,
            ConsumedDeliveryWork::SinglePendingDelivery(healthy[0].clone()),
        )
        .await;
        assert_eq!(repeated[0].1, Outcome::Delivered);
        assert_eq!(
            db.rows::<pending_delivery::Entity>().await.len(),
            stored,
            "a repeated event queues nothing twice"
        );

        drop((ctx, state));
        db.finish().await;
    }

    #[tokio::test]
    async fn an_ended_pull_request_evaluation_queues_its_comment_calls_for_the_external_workers() {
        use gradient_entity::pending_delivery::DeliveryLocation;

        let evaluation_id = EvaluationId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation_id)
            .evaluation_status(EvaluationStatus::Completed)
            .evaluation_option(|evaluation| {
                evaluation.branch = branch_key::pull_request(7);
                evaluation.source_comment = Some(serde_json::json!({
                    "owner": "acme", "repo": "widgets", "pr_number": 7, "comment_id": 5,
                }));
            })
            .into_database()
            .await;
        let conn = db.connection();
        let task = db.task_of(evaluation_id).await;
        let project = db.project_of(evaluation_id).await;
        let state = gradient_test_support::state::TestState::new()
            .worker_db(db.connection())
            .build();
        let reported = evaluation::Reported {
            evaluation_id,
            status: i16::try_from(i32::from(EvaluationStatus::Completed)).unwrap(),
            task: Some(task),
            project: Some(project),
            ..Default::default()
        };

        let without_summary = plan_pr_deliveries(&state.ci(), &reported).await.unwrap();
        pull_request_summaries::enable(&conn, task, 7)
            .await
            .expect("the summary is on");
        let planned = plan_pr_deliveries(&state.ci(), &reported).await.unwrap();
        let running = plan_pr_deliveries(
            &state.ci(),
            &evaluation::Reported {
                status: i16::try_from(i32::from(EvaluationStatus::Building)).unwrap(),
                ..reported
            },
        )
        .await
        .unwrap();

        let kinds = |rows: &[(PendingDeliveryKind, NewPendingDelivery)]| {
            rows.iter().map(|(kind, _)| *kind).collect::<Vec<_>>()
        };
        assert_eq!(
            kinds(&without_summary),
            [PendingDeliveryKind::SourceCommentReactionDelivery]
        );
        assert_eq!(
            kinds(&planned),
            [
                PendingDeliveryKind::PullRequestSummaryDelivery,
                PendingDeliveryKind::SourceCommentReactionDelivery
            ]
        );
        assert!(planned.iter().all(|(kind, row)| {
            kind.delivery_location() == DeliveryLocation::ExternalDelivery
                && row.event_owner_id == Some(project.into_inner())
        }));
        assert!(running.is_empty());

        drop(state);
        db.finish().await;
    }

    struct ParentAndHeadEvaluationSetup {
        db: gradient_fixtures::database::TestDatabase,
        state: std::sync::Arc<gradient_core::ServerState>,
        evaluations: [EvaluationId; 2],
        head: Vec<u8>,
        _repository: (tempfile::TempDir, GitDaemonProcessGuard),
    }

    impl ParentAndHeadEvaluationSetup {
        async fn new(head_derivation: &str, head_status: BuildStatus) -> Self {
            let served = tempfile::tempdir().unwrap();
            let head =
                create_forked_repository_with_base_commit_and_fork_commit_and_return_fork_head_commit_hash(
                    served.path(),
                    "src/main.rs",
                    "docs/guide.md",
                );
            let parent = std::process::Command::new("git")
                .current_dir(served.path().join("external/repo"))
                .args(["rev-parse", "HEAD~1"])
                .output()
                .unwrap()
                .stdout;
            let parent = String::from_utf8(parent).unwrap().trim().to_owned();
            let (daemon, daemon_url) =
                start_git_daemon_on_free_loopback_port_serving_base_directory(served.path());
            let url = format!("{daemon_url}/external/repo");

            let evaluations = [EvaluationId::now_v7(), EvaluationId::now_v7()];
            let mut seeded = gradient_fixtures::shape::shape();
            for (evaluation_id, commit, minutes, derivation, status) in [
                (evaluations[0], &parent, 0, VM_DRV, BuildStatus::Completed),
                (evaluations[1], &head, 1, head_derivation, head_status),
            ] {
                seeded = seeded.evaluation(evaluation_id);
                if evaluation_id != evaluations[0] {
                    seeded = seeded.same_task_as(evaluations[0]);
                }
                seeded = seeded
                    .evaluation_status(EvaluationStatus::Completed)
                    .task_option(|task| {
                        task.wildcard = "checks.*.*,packages.*.*".into();
                        task.auto_learn_wildcards = vec!["checks.*.*".into()];
                        task.repository = url.clone();
                    })
                    .repository(&url)
                    .commit_hash(&hex_to_vec(commit).unwrap())
                    .branch(&branch_key::branch("main"))
                    .evaluation_option(|e| {
                        e.created_at += std::time::Duration::from_secs(60 * minutes);
                        e.pr_base_branch_name = Some("main".into());
                    })
                    .derivation(derivation)
                    .entry_point("checks.x86_64-linux.vm")
                    .entry_point("packages.x86_64-linux.app")
                    .job()
                    .build_status(status);
            }
            let db = seeded.into_database().await;
            let state = gradient_test_support::state::TestState::new()
                .worker_db(db.connection())
                .build();
            Self {
                db,
                state,
                evaluations,
                head: hex_to_vec(&head).unwrap(),
                _repository: (served, daemon),
            }
        }

        async fn run_learned_results_update(&self, evaluation_id: EvaluationId) {
            let ctx = EffectsCtx::new(
                self.state.ci(),
                std::sync::Arc::new(gradient_scheduler::Scheduler::new(std::sync::Arc::clone(
                    &self.state,
                ))),
            );
            let (kind, planned) =
                plan_learned_results_update(&self.state.ci(), &self.reported(evaluation_id).await)
                    .await
                    .unwrap()
                    .expect("an ended evaluation of a skippable attribute updates the results");
            let delivery = PendingDelivery {
                kind,
                ..row(planned.payload)
            };
            consume(&ctx, &delivery).await.unwrap();
        }

        async fn reported(&self, evaluation_id: EvaluationId) -> evaluation::Reported {
            evaluation::Reported {
                evaluation_id,
                status: i16::try_from(i32::from(EvaluationStatus::Completed)).unwrap(),
                task: Some(self.db.task_of(evaluation_id).await),
                project: Some(self.db.project_of(evaluation_id).await),
                ..Default::default()
            }
        }
    }

    #[tokio::test]
    async fn ended_target_branch_evaluations_count_the_changed_files_of_skippable_attributes() {
        let setup = ParentAndHeadEvaluationSetup::new(VM_DRV, BuildStatus::Completed).await;
        let [first, second] = setup.evaluations;
        for evaluation_id in [first, second, second] {
            setup.run_learned_results_update(evaluation_id).await;
        }

        let learned = setup.db.rows::<EAttributeBuildLearning>().await;
        assert_eq!(
            learned
                .iter()
                .map(|l| (l.attribute.as_str(), l.latest_build_commit_hash.clone()))
                .collect::<Vec<_>>(),
            [("checks.x86_64-linux.vm", Some(setup.head.clone()))]
        );
        assert_eq!(
            setup
                .db
                .rows::<EAttributePathResult>()
                .await
                .into_iter()
                .map(|row| (row.path, row.successful_changes_since_failure))
                .collect::<Vec<_>>(),
            [("docs".to_owned(), 1)]
        );

        setup
            .db
            .execute("UPDATE task SET auto_learn_wildcards = '{}'")
            .await;
        let disabled =
            plan_learned_results_update(&setup.state.ci(), &setup.reported(second).await)
                .await
                .unwrap();
        assert!(disabled.is_none());

        let ParentAndHeadEvaluationSetup { db, state, .. } = setup;
        drop(state);
        db.finish().await;
    }

    #[tokio::test]
    async fn a_missed_failure_counts_only_for_the_tasks_that_would_have_skipped_the_attribute() {
        let setup =
            ParentAndHeadEvaluationSetup::new(FAILED_VM_DRV, BuildStatus::DependencyFailed).await;
        let evaluated = setup.db.rows::<ETask>().await.remove(0);
        let ignore_docs = MTask {
            skip_path_rules: gradient_entity::task::SkipPathRules(vec![ConfiguredPathRule {
                attributes: vec!["checks.*.*".into()],
                path: "docs".into(),
                rule: PathChangeRule::IgnorePathChanges,
            }]),
            ..evaluated.clone()
        };
        let skipping = MTask {
            id: TaskId::now_v7(),
            name: "skipping".into(),
            ..ignore_docs.clone()
        };
        let only_evaluating = MTask {
            id: TaskId::now_v7(),
            name: "only-evaluating".into(),
            only_evaluate: true,
            ..ignore_docs.clone()
        };
        let evaluating_packages = MTask {
            id: TaskId::now_v7(),
            name: "evaluating-packages".into(),
            wildcard: "packages.*.*".into(),
            ..ignore_docs.clone()
        };
        let replacing_input = MTask {
            id: TaskId::now_v7(),
            name: "replacing-input".into(),
            ..ignore_docs
        };
        let db = setup.db.connection();
        let replaced = gradient_entity::task_flake_input_override::Model {
            id: gradient_types::ids::FlakeInputOverrideId::now_v7(),
            task: replacing_input.id,
            input_name: "nixpkgs".into(),
            url: Some("github:NixOS/nixpkgs/master".into()),
            ..Default::default()
        };
        for task in [
            &skipping,
            &only_evaluating,
            &evaluating_packages,
            &replacing_input,
        ] {
            ETask::insert(task.clone().into_active_model())
                .exec(&db)
                .await
                .unwrap();
        }
        gradient_entity::task_flake_input_override::Entity::insert(replaced.into_active_model())
            .exec(&db)
            .await
            .unwrap();

        for evaluation_id in setup.evaluations {
            setup.run_learned_results_update(evaluation_id).await;
        }

        let missed = setup
            .db
            .rows::<gradient_entity::task_attribute_missed_failures::Entity>()
            .await;
        assert_eq!(
            missed
                .iter()
                .map(|row| (row.task, row.skipped_failed_builds))
                .collect::<Vec<_>>(),
            [(skipping.id, 1)]
        );

        drop(db);
        let ParentAndHeadEvaluationSetup { db, state, .. } = setup;
        drop(state);
        db.finish().await;
    }

    #[tokio::test]
    async fn a_delivery_for_a_deleted_webhook_settles() {
        let db = mock_db()
            .append_query_results([Vec::<MWebhook>::new()])
            .into_connection();
        let r = row(serde_json::json!({
            "webhook": uuid::Uuid::now_v7(),
            "event": "gc.swept",
            "envelope": {},
        }));
        assert!(live_webhook(&db, &r).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_delivery_for_a_deactivated_webhook_settles() {
        let db = mock_db()
            .append_query_results([vec![MWebhook {
                active: false,
                ..Default::default()
            }]])
            .into_connection();
        let r = row(serde_json::json!({ "webhook": uuid::Uuid::now_v7() }));
        assert!(live_webhook(&db, &r).await.unwrap().is_none());
    }

    #[test]
    fn one_plan_holds_every_action_and_webhook_delivery() {
        let env = Envelope::now(
            gradient_types::events::build::Reported {
                status: 3,
                ..Default::default()
            }
            .into(),
        );
        let actions = vec![MTaskAction {
            id: TaskActionId::now_v7(),
            ..Default::default()
        }];
        let hooks = vec![MWebhook {
            id: WebhookId::now_v7(),
            ..Default::default()
        }];
        let commit_status_check_with_task_id =
            commit_status_check_updated_by_event_name_and_content(
                &env.event.name(),
                &env.event.content(),
            )
            .unwrap()
            .map(|check| (TaskId::now_v7(), check));
        let parent = PendingDeliveryId::now_v7();
        let plan = plan_deliveries(
            &env,
            &actions,
            &hooks,
            commit_status_check_with_task_id.as_ref(),
            parent,
        );
        let kinds: Vec<_> = plan.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(
            kinds,
            vec![
                PendingDeliveryKind::ActionDelivery,
                PendingDeliveryKind::WebhookDelivery,
                PendingDeliveryKind::CommitStatusCheckDelivery
            ]
        );
        assert!(
            plan[..2]
                .iter()
                .all(|(_, row)| row.key.ends_with(&format!(":build.completed:{parent}")))
        );
    }

    fn planned_delivery_queue_keys_for_kind(
        plan: &[(PendingDeliveryKind, NewPendingDelivery)],
        kind: PendingDeliveryKind,
    ) -> Vec<String> {
        plan.iter()
            .filter(|(planned, _)| *planned == kind)
            .map(|(_, row)| row.key.clone())
            .collect()
    }

    #[test]
    fn build_queued_and_completed_plan_same_commit_status_queue_key_but_different_action_delivery_keys()
     {
        let task = TaskId::now_v7();
        let actions = vec![MTaskAction {
            id: TaskActionId::now_v7(),
            ..Default::default()
        }];
        let build = gradient_types::events::build::Reported {
            build_id: BuildJobId::now_v7(),
            evaluation_id: EvaluationId::now_v7(),
            ..Default::default()
        };
        let delivery_plan_for_build_status = |status| {
            let env = Envelope::now(
                gradient_types::events::build::Reported {
                    status,
                    ..build.clone()
                }
                .into(),
            );
            let check = commit_status_check_updated_by_event_name_and_content(
                &env.event.name(),
                &env.event.content(),
            )
            .unwrap()
            .map(|check| (task, check));
            plan_deliveries(
                &env,
                &actions,
                &[],
                check.as_ref(),
                PendingDeliveryId::now_v7(),
            )
        };

        let queued = delivery_plan_for_build_status(1);
        let completed = delivery_plan_for_build_status(3);

        let status_keys = planned_delivery_queue_keys_for_kind(
            &queued,
            PendingDeliveryKind::CommitStatusCheckDelivery,
        );
        assert_eq!(status_keys.len(), 1);
        assert_eq!(
            status_keys,
            planned_delivery_queue_keys_for_kind(
                &completed,
                PendingDeliveryKind::CommitStatusCheckDelivery
            )
        );
        assert_ne!(
            planned_delivery_queue_keys_for_kind(&queued, PendingDeliveryKind::ActionDelivery),
            planned_delivery_queue_keys_for_kind(&completed, PendingDeliveryKind::ActionDelivery)
        );
    }

    #[test]
    fn evaluation_queued_maps_to_check_but_input_update_maps_to_none() {
        let evaluation_id = EvaluationId::now_v7();
        let build_evaluation_event_and_return_commit_status_check =
            |phase, evaluation_kind: Option<&str>| {
                let env = Envelope::now(
                    evaluation::Reported {
                        evaluation_id,
                        phase,
                        evaluation_kind: evaluation_kind.map(str::to_owned),
                        ..Default::default()
                    }
                    .into(),
                );
                commit_status_check_updated_by_event_name_and_content(
                    &env.event.name(),
                    &env.event.content(),
                )
                .unwrap()
            };

        assert_eq!(
            build_evaluation_event_and_return_commit_status_check(evaluation::Phase::Queued, None),
            Some(CommitStatusCheckWithIds::Evaluation {
                evaluation: evaluation_id
            })
        );
        assert_eq!(
            build_evaluation_event_and_return_commit_status_check(
                evaluation::Phase::Queued,
                Some("input_update")
            ),
            None
        );
    }

    #[test]
    fn action_delivery_carries_the_envelope() {
        let env = Envelope::now(
            evaluation::Reported {
                phase: evaluation::Phase::Completed,
                ..Default::default()
            }
            .into(),
        );
        let payload = action_delivery_payload(TaskActionId::nil(), &env);
        assert_eq!(payload["event"], "evaluation.completed");
        assert_eq!(payload["envelope"]["event"], "evaluation.completed");
        assert!(payload["envelope"]["content"].is_object());
    }

    #[test]
    fn plan_task_commit_status_post_for_report_status_task() {
        let env = Envelope::now(
            evaluation::Reported {
                phase: evaluation::Phase::Completed,
                ..Default::default()
            }
            .into(),
        );
        let build_task_with_report_status = |report_status| MTask {
            report_status,
            ..Default::default()
        };
        let make_git_host_connection_with_reports_status = |reports_status| MGitHostConnection {
            reports_status,
            ..Default::default()
        };

        assert!(task_should_post_commit_statuses(
            &build_task_with_report_status(true),
            &make_git_host_connection_with_reports_status(true)
        ));
        assert!(!task_should_post_commit_statuses(
            &build_task_with_report_status(true),
            &make_git_host_connection_with_reports_status(false)
        ));
        assert!(!task_should_post_commit_statuses(
            &build_task_with_report_status(false),
            &make_git_host_connection_with_reports_status(true)
        ));
        assert!(
            plan_deliveries(&env, &[], &[], None, PendingDeliveryId::now_v7())
                .iter()
                .all(|(kind, _)| *kind != PendingDeliveryKind::CommitStatusCheckDelivery)
        );
    }
}
