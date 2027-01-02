/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::lookup::{by_id, by_ids};
use std::time::Duration;

use chrono::{NaiveDateTime, Utc};

use gradient_types::TaskTriggerId;
use gradient_types::triggers::next_poll_due_time;

pub(crate) const HEAD_RESOLVE_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);
pub(crate) const MAX_CHECK_ATTEMPTS: i32 = 5;
const SKIPPED_EVALUATION_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

pub(crate) fn polling_due(
    trigger_id: TaskTriggerId,
    last_fired_at: Option<NaiveDateTime>,
    rate_limit_reset_at: Option<NaiveDateTime>,
    interval_secs: u32,
    min_poll_interval_secs: u32,
    now: NaiveDateTime,
) -> bool {
    rate_limit_reset_at.is_none_or(|reset| now >= reset)
        && last_fired_at.is_none_or(|t| {
            now >= next_poll_due_time(trigger_id, t, interval_secs, min_poll_interval_secs)
        })
}

pub(crate) fn cron_due(cron_expr: &str, after: NaiveDateTime, now: NaiveDateTime) -> bool {
    use cron::Schedule;
    use std::str::FromStr;
    let Ok(sched) = Schedule::from_str(cron_expr) else {
        return false;
    };
    let after_utc = chrono::DateTime::<Utc>::from_naive_utc_and_offset(after, Utc);
    let now_utc = chrono::DateTime::<Utc>::from_naive_utc_and_offset(now, Utc);
    sched
        .after(&after_utc)
        .next()
        .map(|next| next <= now_utc)
        .unwrap_or(false)
}

use gradient_ci::trigger::{InputUpdateOutcome, maybe_trigger_input_update};
use gradient_ci::{
    ApplyInput, ApplyOutcome, EvaluationCodeTrust, PathFilterBaseCommit,
    PathFilterCommitComparison, PullRequestContext, apply_trigger,
    should_fire_trigger_for_path_filter,
};
use gradient_db::deliveries::trigger_fire::{
    TriggerFire, enqueue_delayed_trigger_fire, enqueue_trigger_fires,
};
use gradient_db::projects::can_start_project_work;
use gradient_db::{DbContext, WorkerDb};
use gradient_entity::evaluation::WalkMode;
use gradient_entity::task_trigger as ept;
use gradient_sources::{
    BranchCheckOutcome, BranchHead, SourceError, TaskUpdateCheck, check_task_updates,
    get_commit_info,
};
use gradient_types::triggers::{
    ChangedFilePathFilter, MIN_CRON_INTERVAL_SECONDS, TriggerConfig, TriggerType,
};
use gradient_types::*;
use gradient_util::supervision::{Pass, PassError};
use gradient_util::sync::Mutex;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, error, info, warn};

use super::Scheduler;
use crate::nix_channel_polling_trigger_firing::poll_channels_and_start_evaluation;

pub(crate) struct TriggerDispatch {
    pub(crate) db: DbContext,
}

impl Pass for TriggerDispatch {
    const NAME: &'static str = "trigger-dispatch";
    const BUDGET: Duration = crate::loops::ASSIGN_BUDGET;

    fn period(&self) -> Duration {
        crate::loops::ASSIGN_TICK
    }

    async fn run(&self) -> Result<(), PassError> {
        fire_once(&self.db).await.map_err(Into::into)
    }
}

pub(crate) async fn fire_once(db: &DbContext) -> anyhow::Result<()> {
    let now = gradient_types::now();

    let triggers = active_triggers(&db.worker_db).await?;
    if triggers.is_empty() {
        return Ok(());
    }
    let tasks = tasks_of(&db.worker_db, &triggers).await?;

    let min_poll_interval_secs = db.config.scheduler.min_poll_interval_secs.get();
    let due: Vec<TriggerFire> = triggers
        .iter()
        .filter(|trig| tasks.get(&trig.task).is_some_and(|task| task.active))
        .filter_map(|trig| due_fire(trig, min_poll_interval_secs, now))
        .collect();
    if due.is_empty() {
        return Ok(());
    }

    enqueue_trigger_fires(&db.worker_db, &due).await?;
    Ok(())
}

pub async fn fire(
    scheduler: &Scheduler,
    fire: &TriggerFire,
    failed_tries: i32,
) -> anyhow::Result<()> {
    let Some((trig, task, cfg)) = load_pending_firing(&scheduler.db.worker_db, fire).await? else {
        return Ok(());
    };
    let now = gradient_types::now();
    let db = &scheduler.db.worker_db;
    if !can_start_project_work(db, &scheduler.db.config.trust, task.project).await? {
        info!(task = %task.name, "The trigger starts no evaluation because nobody with an active account can start evaluations in the project");
        return stamp_last_fired(db, &trig, None, now).await;
    }

    let sources = &scheduler.db;
    let branch = cfg.trigger_branch().map(str::to_owned);
    let resolve = check_task_updates(sources, &task, branch.as_deref());
    let resolved = resolve_head(resolve, &task.name).await;
    if let Err(e) = gradient_db::tasks::record_fetch(
        &scheduler.db.worker_db,
        task.id,
        now,
        resolved
            .as_ref()
            .err()
            .map(|failure| failure.reason.as_str()),
    )
    .await
    {
        warn!(error = %e, task = %task.name, "Failed to record the repository fetch result");
    }
    if let Err(failure) = &resolved
        && retries_failed_check(&cfg)
        && failed_tries < MAX_CHECK_ATTEMPTS
    {
        anyhow::bail!(
            "The repository check of the trigger failed: {}",
            failure.reason
        );
    }
    let rate_limit_reset_at = match (&resolved, &cfg) {
        (
            Err(HeadCheckFailure {
                rate_limit_reset_at: Some(reset),
                ..
            }),
            TriggerConfig::Polling { .. } | TriggerConfig::NixChannelPolling { .. },
        ) if reset.naive_utc() > now => {
            warn!(
                task = %task.name,
                %reset,
                "A rate limit from the Git host blocked the repository check for the trigger. The next poll waits for the limit to reset."
            );
            Some(reset.naive_utc())
        }
        _ => None,
    };
    if let Ok(task_update_check_result) = resolved {
        let outcome =
            apply_resolved_head(scheduler, &trig, &task, &cfg, task_update_check_result).await;
        if fire.requires_force_evaluation
            && matches!(outcome, Some(ApplyOutcome::SkippedConcurrency))
        {
            requeue_trigger_fire_later(&scheduler.db.worker_db, trig.id, now).await?;
        }
    }

    stamp_last_fired(&scheduler.db.worker_db, &trig, rate_limit_reset_at, now).await
}

async fn requeue_trigger_fire_later(
    db: &WorkerDb,
    trigger: TaskTriggerId,
    now: NaiveDateTime,
) -> Result<(), sea_orm::DbErr> {
    enqueue_delayed_trigger_fire(
        db,
        &TriggerFire {
            trigger,
            last_fired_at: Some(now),
            requires_force_evaluation: true,
        },
        SKIPPED_EVALUATION_RETRY_DELAY,
    )
    .await
}

async fn active_triggers(db: &WorkerDb) -> Result<Vec<ept::Model>, sea_orm::DbErr> {
    ept::Entity::find()
        .filter(ept::Column::Active.eq(true))
        .filter(
            Condition::any()
                .add(ept::Column::TriggerType.eq(i16::from(TriggerType::Polling)))
                .add(ept::Column::TriggerType.eq(i16::from(TriggerType::Time)))
                .add(
                    Condition::all()
                        .add(ept::Column::TriggerType.eq(i16::from(TriggerType::NixChannelPolling)))
                        .add(ept::Column::Task.in_subquery(tasks_of_projects_with_nix_channels())),
                ),
        )
        .order_by_asc(ept::Column::LastFiredAt)
        .all(db)
        .await
}

fn tasks_of_projects_with_nix_channels() -> sea_orm::sea_query::SelectStatement {
    use gradient_entity::{project, task};
    use sea_orm::sea_query::ExprTrait;
    sea_orm::sea_query::Query::select()
        .column((task::Entity, CTask::Id))
        .from(task::Entity)
        .inner_join(
            project::Entity,
            Expr::col((project::Entity, CProject::Id)).equals((task::Entity, CTask::Project)),
        )
        .and_where(Expr::col((project::Entity, CProject::EnableNixChannels)).eq(true))
        .to_owned()
}

async fn tasks_of(
    db: &WorkerDb,
    triggers: &[ept::Model],
) -> Result<std::collections::HashMap<TaskId, MTask>, sea_orm::DbErr> {
    let task_ids: Vec<_> = triggers
        .iter()
        .map(|t| t.task)
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();

    by_ids::<ETask, _>(db, &task_ids).await
}

fn parse_config(trig: &ept::Model) -> Option<TriggerConfig> {
    match TriggerConfig::parse_row(trig.trigger_type, &trig.config) {
        Ok(cfg) => Some(cfg),
        Err(e) => {
            warn!(trigger_id = %trig.id, error = %e, "skipping trigger with invalid config");
            None
        }
    }
}

fn due_fire(
    trig: &ept::Model,
    min_poll_interval_secs: u32,
    now: NaiveDateTime,
) -> Option<TriggerFire> {
    let due = match parse_config(trig)? {
        TriggerConfig::Polling { interval_secs, .. }
        | TriggerConfig::NixChannelPolling { interval_secs, .. } => polling_due(
            trig.id,
            trig.last_fired_at,
            trig.rate_limit_reset_at,
            interval_secs,
            min_poll_interval_secs,
            now,
        ),
        TriggerConfig::Time { cron, .. } => {
            trig.last_fired_at.is_none_or(|last_fired_at| {
                now - last_fired_at >= chrono::Duration::seconds(MIN_CRON_INTERVAL_SECONDS.into())
            }) && cron_due(&cron, trig.last_fired_at.unwrap_or(trig.created_at), now)
        }
        _ => false,
    };

    due.then_some(TriggerFire {
        trigger: trig.id,
        last_fired_at: trig.last_fired_at,
        requires_force_evaluation: false,
    })
}

async fn load_pending_firing(
    db: &WorkerDb,
    fire: &TriggerFire,
) -> Result<Option<(ept::Model, MTask, TriggerConfig)>, sea_orm::DbErr> {
    let Some(trig) = by_id::<ept::Entity, _>(db, fire.trigger).await? else {
        return Ok(None);
    };
    let stale = !fire.requires_force_evaluation
        && trig.last_fired_at != fire.last_fired_at
        && trig.trigger_type != TriggerType::PostRequest;
    if !trig.active || stale {
        return Ok(None);
    }
    let Some(task) = by_id::<ETask, _>(db, trig.task).await? else {
        return Ok(None);
    };
    if !task.active || (fire.requires_force_evaluation && !task.force_evaluation) {
        return Ok(None);
    }

    Ok(parse_config(&trig).map(|cfg| (trig, task, cfg)))
}

async fn apply_resolved_head(
    scheduler: &Scheduler,
    trig: &ept::Model,
    task: &MTask,
    cfg: &TriggerConfig,
    task_update_check_result: TaskUpdateCheck,
) -> Option<ApplyOutcome> {
    let TaskUpdateCheck {
        outcome,
        head,
        newest_evaluation_commit_hash,
    } = task_update_check_result;
    if matches!(cfg, TriggerConfig::NixChannelPolling { .. }) {
        if outcome == BranchCheckOutcome::AdminForcedEvaluationDue {
            return apply_to_task(scheduler, trig, task, cfg, head).await;
        }
        poll_channels_and_start_evaluation(scheduler, trig, task, cfg, head).await;
        return None;
    }
    if outcome == BranchCheckOutcome::AdminForcedEvaluationDue {
        return apply_to_task(scheduler, trig, task, cfg, head).await;
    }
    let input_update = maybe_trigger_input_update(
        &scheduler.db.worker_db,
        task,
        &head.branch,
        head.commit.clone(),
        Some(trig.id),
        None,
    )
    .await
    .unwrap_or_else(|e| {
        warn!(error = %e, trigger_id = %trig.id, "input_update trigger failed");
        InputUpdateOutcome::NotConfigured
    });
    if outcome == BranchCheckOutcome::RemoteBranchHeadIsNewestEvaluation
        && (input_update != InputUpdateOutcome::NotConfigured
            || !cfg.trigger_type().starts_evaluation_on_evaluated_head())
    {
        return None;
    }
    if let Some(filter) = cfg.path_filter()
        && let Some(base) = newest_evaluation_commit_hash
        && !trigger_path_filter_allows_head_commit(
            scheduler,
            trig,
            task,
            SkippedComparison {
                head: head.commit.clone(),
                base,
                filter: filter.clone(),
            },
        )
        .await
    {
        info!(task = %task.name, trigger_id = %trig.id, "Skip evaluation because no changed files match the path filter of the trigger.");
        return None;
    }
    apply_to_task(scheduler, trig, task, cfg, head).await
}

async fn trigger_path_filter_allows_head_commit(
    scheduler: &Scheduler,
    trig: &ept::Model,
    task: &MTask,
    comparison: SkippedComparison,
) -> bool {
    if scheduler
        .last_path_filter_skipped_comparison_by_trigger_id
        .trigger_was_last_skipped_for_this_comparison(trig.id, &comparison)
    {
        return false;
    }
    let head_commit_passes_trigger_path_filter = should_fire_trigger_for_path_filter(
        &scheduler.db.worker_db,
        &scheduler.db,
        task,
        &comparison.filter,
        PathFilterCommitComparison {
            base: &PathFilterBaseCommit::CommitHashBytes(comparison.base.clone()),
            head: &comparison.head,
            head_repository: None,
        },
        HEAD_RESOLVE_BUDGET,
    )
    .await;
    if head_commit_passes_trigger_path_filter {
        scheduler
            .last_path_filter_skipped_comparison_by_trigger_id
            .remove_trigger_skip(trig.id);
    } else {
        scheduler
            .last_path_filter_skipped_comparison_by_trigger_id
            .record_trigger_skipped_for_comparison(trig.id, comparison);
    }
    head_commit_passes_trigger_path_filter
}

#[derive(Debug, Default, Clone)]
pub(crate) struct PathFilterSkippedComparisonsByTriggerId(
    Arc<Mutex<HashMap<TaskTriggerId, SkippedComparison>>>,
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkippedComparison {
    head: Vec<u8>,
    base: Vec<u8>,
    filter: ChangedFilePathFilter,
}

impl PathFilterSkippedComparisonsByTriggerId {
    fn trigger_was_last_skipped_for_this_comparison(
        &self,
        trigger: TaskTriggerId,
        comparison: &SkippedComparison,
    ) -> bool {
        self.0.lock().get(&trigger) == Some(comparison)
    }

    fn record_trigger_skipped_for_comparison(
        &self,
        trigger: TaskTriggerId,
        comparison: SkippedComparison,
    ) {
        self.0.lock().insert(trigger, comparison);
    }

    fn remove_trigger_skip(&self, trigger: TaskTriggerId) {
        self.0.lock().remove(&trigger);
    }
}

pub(crate) async fn apply_to_task(
    scheduler: &Scheduler,
    trig: &ept::Model,
    task: &MTask,
    cfg: &TriggerConfig,
    head: BranchHead,
) -> Option<ApplyOutcome> {
    let metadata = commit_metadata(&scheduler.db, task, &head.commit).await;
    let missing_metadata = metadata.is_none();
    let (message, author) = metadata.unzip();
    let outcome = apply_trigger(
        &scheduler.db.worker_db,
        &scheduler.db.events,
        task,
        ApplyInput {
            trigger_id: Some(trig.id),
            trigger_type: cfg.trigger_type(),
            branch: head.branch,
            commit_hash: head.commit.clone(),
            commit_message: message,
            author_name: author,
            manual: false,
            honors_skip_marker: trigger_config_honors_skip_marker(cfg),
            code_trust: EvaluationCodeTrust::CodeWithProjectCredentials,
            pull_request: PullRequestContext::default(),
            repository_override: None,
            wildcard_override: None,
            source_comment: None,
            started_by: None,
            walk_mode: WalkMode::Pruned,
        },
    )
    .await;

    match &outcome {
        Ok(ApplyOutcome::Created {
            evaluation,
            aborted_evaluations,
        }) => {
            for &(aborted_id, hard_abort) in aborted_evaluations {
                scheduler
                    .stop_aborted_evaluation(aborted_id, hard_abort)
                    .await;
            }
            if missing_metadata {
                fill_commit_row_message_author_and_fetched_at_from_git(
                    &scheduler.db,
                    task.clone(),
                    evaluation.commit,
                    head.commit,
                );
            }
            info!(task = %task.name, trigger_id = %trig.id, evaluation_id = %evaluation.id, "trigger created evaluation");
            scheduler.db.record_evaluation_created(evaluation).await;
        }
        Ok(other) => {
            debug!(task = %task.name, trigger_id = %trig.id, ?other, "trigger applied without creating eval");
        }
        Err(e) => {
            error!(error = %e, trigger_id = %trig.id, "trigger application failed");
        }
    }
    outcome.ok()
}

fn retries_failed_check(cfg: &TriggerConfig) -> bool {
    matches!(
        cfg,
        TriggerConfig::Time { .. } | TriggerConfig::PostRequest { .. }
    )
}

fn trigger_config_honors_skip_marker(cfg: &TriggerConfig) -> bool {
    matches!(
        cfg,
        TriggerConfig::Polling { .. } | TriggerConfig::PostRequest { .. }
    )
}

async fn commit_metadata(
    sources: &DbContext,
    task: &MTask,
    commit_hash: &[u8],
) -> Option<(String, String)> {
    tokio::time::timeout(
        HEAD_RESOLVE_BUDGET,
        get_commit_info(sources, task, commit_hash),
    )
    .await
    .ok()?
    .ok()
    .map(|commit| (commit.message, commit.author_name))
}

fn fill_commit_row_message_author_and_fetched_at_from_git(
    sources: &DbContext,
    task: MTask,
    commit: CommitId,
    commit_hash: Vec<u8>,
) {
    let sources_for_task = sources.clone();
    sources.shutdown.spawn(async move {
        let filled = match get_commit_info(&sources_for_task, &task, &commit_hash).await {
            Ok(info) => gradient_db::commits::fill_message_from_git(
                &sources_for_task.worker_db,
                commit,
                info.message,
                info.author_name,
            )
            .await
            .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(error) = filled {
            warn!(%error, %commit, task = %task.name, "failed to complete commit message from git");
        }
    });
}

#[derive(Debug, PartialEq, Eq)]
struct HeadCheckFailure {
    reason: String,
    rate_limit_reset_at: Option<chrono::DateTime<Utc>>,
}

async fn resolve_head<F, T>(resolve: F, task: &str) -> Result<T, HeadCheckFailure>
where
    F: std::future::Future<Output = Result<T, SourceError>>,
{
    match tokio::time::timeout(HEAD_RESOLVE_BUDGET, resolve).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => {
            warn!(error = %e, %task, "trigger commit resolution failed");
            let rate_limit_reset_at = match &e {
                SourceError::HostRateLimitRefused {
                    rate_limit_reset_at,
                    ..
                } => *rate_limit_reset_at,
                _ => None,
            };
            Err(HeadCheckFailure {
                reason: e.to_string(),
                rate_limit_reset_at,
            })
        }
        Err(_) => {
            warn!(%task, budget_secs = HEAD_RESOLVE_BUDGET.as_secs(), "trigger commit resolution timed out");
            Err(HeadCheckFailure {
                reason: format!(
                    "repository did not respond within {} seconds",
                    HEAD_RESOLVE_BUDGET.as_secs()
                ),
                rate_limit_reset_at: None,
            })
        }
    }
}

async fn stamp_last_fired(
    db: &WorkerDb,
    trig: &ept::Model,
    rate_limit_reset_at: Option<NaiveDateTime>,
    now: NaiveDateTime,
) -> anyhow::Result<()> {
    let unchanged = match trig.last_fired_at {
        Some(at) => ept::Column::LastFiredAt.eq(at),
        None => ept::Column::LastFiredAt.is_null(),
    };
    ept::Entity::update_many()
        .col_expr(ept::Column::LastFiredAt, Expr::value(now))
        .col_expr(
            ept::Column::RateLimitResetAt,
            Expr::value(rate_limit_reset_at),
        )
        .col_expr(ept::Column::UpdatedAt, Expr::value(now))
        .filter(ept::Column::Id.eq(trig.id))
        .filter(unchanged)
        .exec(db)
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    fn tid() -> TaskTriggerId {
        TaskTriggerId::now_v7()
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_remote_gives_up_its_slot_instead_of_the_pass() {
        let hang = std::future::pending::<Result<(bool, Vec<u8>), SourceError>>();
        assert!(
            resolve_head(hang, "never-answers")
                .await
                .is_err_and(|e| e.reason.contains("did not respond")),
            "the pass moves on to the next trigger and stores why"
        );

        let ok = std::future::ready(Ok::<_, SourceError>((true, vec![1u8])));
        assert_eq!(resolve_head(ok, "answers").await, Ok((true, vec![1u8])));
    }

    #[tokio::test]
    async fn a_rate_limited_check_keeps_the_reset_time_and_the_readable_reason() {
        let reset = chrono::DateTime::parse_from_rfc3339("2030-01-01T12:00:00Z")
            .unwrap()
            .to_utc();
        let limited = std::future::ready(Err::<(), _>(SourceError::HostRateLimitRefused {
            host: "github.com".into(),
            rate_limit_reset_at: Some(reset),
        }));

        let failure = resolve_head(limited, "limited").await.unwrap_err();

        assert_eq!(failure.rate_limit_reset_at, Some(reset));
        assert!(
            failure
                .reason
                .starts_with("github.com rejected the request due to rate limiting. Limits reset at 2030-01-01 12:00:00 UTC."),
            "{}",
            failure.reason
        );
    }

    #[tokio::test]
    async fn a_rate_limited_polling_trigger_is_due_after_reset_and_keeps_the_poll_time() {
        use gradient_fixtures::mock::{all_statements, exec_ok, mock_db};
        let trigger = tid();
        let now = dt("2030-01-01 11:00:00");
        let reset = dt("2030-01-01 11:40:00");

        assert!(!polling_due(
            trigger,
            Some(now),
            Some(reset),
            300,
            1,
            dt("2030-01-01 11:39:59")
        ));
        assert!(polling_due(trigger, Some(now), Some(reset), 300, 1, reset));

        let db = WorkerDb::new(mock_db().append_exec_results([exec_ok()]).into_connection());
        let trig = ept::Model {
            id: trigger,
            ..Default::default()
        };
        stamp_last_fired(&db, &trig, Some(reset), now)
            .await
            .expect("stamp");

        let statements = all_statements(db.into_transaction_log());
        let values = statements[0].values.clone().expect("parameters").0;
        assert!(values.contains(&sea_orm::Value::from(now)), "{values:?}");
        assert!(values.contains(&sea_orm::Value::from(reset)), "{values:?}");
        assert!(
            statements[0].sql.contains("\"rate_limit_reset_at\""),
            "{statements:?}"
        );
    }

    #[test]
    fn test_skip_marker_honored_by_polling_and_post_request_triggers_but_not_time_and_reporter_triggers()
     {
        let honoring = [
            TriggerConfig::Polling {
                interval_secs: 60,
                branch: None,
                path_filter: Default::default(),
            },
            TriggerConfig::PostRequest {
                branch: None,
                path_filter: Default::default(),
            },
        ];
        let ignoring = [
            TriggerConfig::Time {
                cron: "0 * * * * *".into(),
                branch: None,
            },
            TriggerConfig::ReporterPush {
                branches: vec![],
                tags: vec![],
                releases_only: false,
                include_flake_inputs: false,
                path_filter: Default::default(),
            },
            TriggerConfig::ReporterPullRequest {
                branches: vec![],
                actions: vec![],
                require_approval: true,
                path_filter: Default::default(),
            },
        ];
        assert!(honoring.iter().all(trigger_config_honors_skip_marker));
        assert!(!ignoring.iter().any(trigger_config_honors_skip_marker));
    }

    #[test]
    fn a_stored_cron_trigger_for_every_second_fires_at_most_every_ten_seconds() {
        let now = dt("2026-05-06 10:00:00");
        let fired_seconds_ago = |seconds: i64| ept::Model {
            id: tid(),
            trigger_type: TriggerType::Time,
            config: serde_json::json!({ "cron": "* * * * * *" }),
            active: true,
            last_fired_at: Some(now - chrono::Duration::seconds(seconds)),
            ..Default::default()
        };
        assert_eq!(due_fire(&fired_seconds_ago(9), 60, now), None);
        assert!(due_fire(&fired_seconds_ago(10), 60, now).is_some());
    }

    #[test]
    fn a_poll_waits_for_the_larger_of_the_trigger_interval_and_the_server_minimum() {
        let now = dt("2026-05-06 10:00:00");
        let due = |interval_secs: u32, minimum: u32, seconds_ago: i64| {
            let trigger = ept::Model {
                id: tid(),
                trigger_type: TriggerType::Polling,
                config: serde_json::json!({ "interval_secs": interval_secs }),
                active: true,
                last_fired_at: Some(now - chrono::Duration::seconds(seconds_ago)),
                ..Default::default()
            };
            due_fire(&trigger, minimum, now).is_some()
        };
        assert!(!due(10, 60, 59));
        assert!(due(10, 60, 66));
        assert!(!due(10, 10, 9));
        assert!(due(10, 10, 11));
        assert!(due(1, 1, 1));
        assert!(!due(300, 60, 299));
        assert!(due(300, 60, 330));
    }

    #[test]
    fn post_request_trigger_never_fired_with_old_created_at_is_not_due_on_timed_trigger_pass() {
        let now = dt("2026-05-06 10:00:00");
        let trig = ept::Model {
            id: tid(),
            trigger_type: TriggerType::PostRequest,
            config: serde_json::json!({}),
            active: true,
            last_fired_at: None,
            created_at: now - chrono::Duration::days(365),
            ..Default::default()
        };
        assert_eq!(due_fire(&trig, 60, now), None);
    }

    #[tokio::test]
    async fn active_triggers_query_filters_only_polling_and_time_trigger_types() {
        use gradient_fixtures::mock::{all_statements, mock_db};
        let db = WorkerDb::new(
            mock_db()
                .append_query_results([Vec::<ept::Model>::new()])
                .into_connection(),
        );

        assert!(active_triggers(&db).await.expect("query").is_empty());

        let statements = all_statements(db.into_transaction_log());
        assert_eq!(statements.len(), 1, "{statements:?}");
        assert!(statements[0].sql.starts_with("SELECT"), "{statements:?}");
        let values = statements[0].values.clone().expect("parameters").0;
        let type_param = |t: TriggerType| sea_orm::Value::SmallInt(Some(i16::from(t)));
        assert!(
            values.contains(&type_param(TriggerType::Polling)),
            "{values:?}"
        );
        assert!(
            values.contains(&type_param(TriggerType::Time)),
            "{values:?}"
        );
        assert!(
            values.contains(&type_param(TriggerType::NixChannelPolling)),
            "{values:?}"
        );
        assert!(
            statements[0].sql.contains("\"enable_nix_channels\""),
            "{statements:?}"
        );
        assert!(
            !values.contains(&type_param(TriggerType::PostRequest)),
            "{values:?}"
        );
    }

    #[test]
    fn polling_no_prior_fires_now() {
        assert!(polling_due(
            tid(),
            None,
            None,
            60,
            1,
            dt("2026-05-06 10:00:00")
        ));
    }

    #[test]
    fn polling_under_interval_does_not_fire() {
        assert!(!polling_due(
            tid(),
            Some(dt("2026-05-06 10:00:00")),
            None,
            60,
            1,
            dt("2026-05-06 10:00:30")
        ));
    }

    #[test]
    fn polling_well_past_interval_plus_max_jitter_fires() {
        let id = tid();
        assert!(polling_due(
            id,
            Some(dt("2026-05-06 10:00:00")),
            None,
            60,
            1,
            dt("2026-05-06 10:01:30")
        ));
    }

    #[test]
    fn polling_does_not_fire_before_interval_plus_jitter() {
        let id = TaskTriggerId::now_v7();
        let last = dt("2026-05-06 10:00:00");
        let exactly_at = next_poll_due_time(id, last, 100, 1);
        let just_before = exactly_at - chrono::Duration::seconds(1);
        assert!(!polling_due(id, Some(last), None, 100, 1, just_before));
        assert!(polling_due(id, Some(last), None, 100, 1, exactly_at));
    }

    #[test]
    fn cron_every_minute_fires_after_minute_boundary() {
        let last = dt("2026-05-06 10:00:30");
        let now = dt("2026-05-06 10:01:05");
        assert!(cron_due("0 * * * * *", last, now));
    }

    #[test]
    fn cron_does_not_fire_before_next_boundary() {
        let last = dt("2026-05-06 10:01:00");
        let now = dt("2026-05-06 10:01:30");
        assert!(!cron_due("0 * * * * *", last, now));
    }

    #[test]
    fn cron_invalid_does_not_fire() {
        let now = dt("2026-05-06 10:00:00");
        assert!(!cron_due("garbage", now, now));
    }

    #[test]
    fn a_new_cron_trigger_waits_for_its_first_scheduled_time() {
        let created = dt("2026-05-06 03:00:00");
        assert!(!cron_due("0 0 2 * * *", created, dt("2026-05-06 03:00:05")));
        assert!(cron_due("0 0 2 * * *", created, dt("2026-05-07 02:00:01")));
    }
}
