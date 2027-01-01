/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::approval::{
    PullRequestApprovalContext, abort_branch_evaluations, login_can_push_to_repository,
    store_pending_approval_for_untrusted_fork_pull_request_commit_and_post_approval_check,
};
use super::commands::fetch_pr_snapshot;
use super::flake_input_push::trigger_input_updates_for_push;
use super::installation::event_repo_matches_task;
use super::response::{
    QueuedEvaluation, SkippedTask, TaskEvaluationNotStartedReason, WebhookTriggerOutcome,
};
use crate::endpoints::projects::gradient_task_sync::start_default_branch_syncs;
use crate::error::WebResult;
use anyhow::Context;
use gradient_ci::CiContext;
use gradient_ci::product_releases::{
    queue_sbom_upload_after_release_created, tag_matches_patterns,
};
use gradient_ci::trigger::TriggerError;
use gradient_ci::{
    ApplyError, ApplyInput, ApplyOutcome, EvaluationCodeTrust, PathFilterBaseCommit,
    PathFilterCommitComparison, PullRequestBranches, PullRequestContext, apply_trigger,
    parse_owner_repo, should_fire_trigger_for_path_filter, skipped_attributes_for_pull_request,
};
use gradient_db::lookup::by_id;
use gradient_db::products::load_task_products;
use gradient_db::projects::can_start_project_work;
use gradient_db::{DbContext, WebDb};
use gradient_entity::evaluation::WalkMode;
use gradient_entity::task_trigger as ept;
use gradient_git_host::{ParsedMergeGroupEvent, ParsedPushEvent, ParsedReleaseEvent};
use gradient_scheduler::Scheduler;
use gradient_types::branch_key;
use gradient_types::triggers::{TriggerConfig, TriggerType};
use gradient_types::wildcard::glob_matches;
use gradient_types::*;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::{info, warn};

pub(super) const CHANGED_PATHS_CHECK_TIMEOUT: Duration = Duration::from_secs(8);
const PULL_REQUEST_HEAD_LOOKUP_TIMEOUT: Duration = Duration::from_secs(4);
pub(super) const COMMIT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy)]
enum PushRefKind<'a> {
    Branch(&'a str),
    Tag(&'a str),
}

impl<'a> PushRefKind<'a> {
    fn of(push: &'a ParsedPushEvent) -> Self {
        if push.is_tag {
            Self::Tag(&push.ref_name)
        } else {
            Self::Branch(&push.ref_name)
        }
    }

    fn branch_key(self) -> String {
        match self {
            Self::Branch(name) => branch_key::branch(name),
            Self::Tag(name) => branch_key::tag(name),
        }
    }
}

pub(super) async fn trigger_push_for_connection(
    ci: &CiContext,
    scheduler: &Arc<Scheduler>,
    connection_id: GitHostConnectionId,
    push: &ParsedPushEvent,
) -> WebResult<WebhookTriggerOutcome> {
    start_default_branch_syncs(&ci.db, connection_id, push).await?;
    let mut outcome = trigger_task_repository_push(ci, scheduler, connection_id, push).await?;
    outcome.merge(trigger_input_updates_for_push(ci, connection_id, push).await?);
    Ok(outcome)
}

async fn trigger_task_repository_push(
    ci: &CiContext,
    scheduler: &Arc<Scheduler>,
    connection_id: GitHostConnectionId,
    push: &ParsedPushEvent,
) -> WebResult<WebhookTriggerOutcome> {
    let ref_kind = PushRefKind::of(push);
    let path_filter_base_commit_description = match ref_kind {
        PushRefKind::Branch(_) => Some(PathFilterBaseCommit::NewestEvaluationOnBranch(
            ref_kind.branch_key(),
        )),
        PushRefKind::Tag(_) => None,
    };
    fan_out_triggers(
        ci,
        scheduler,
        connection_id,
        &push.repository_urls,
        TriggerType::ReporterPush,
        ref_kind.branch_key(),
        EventCommit::Known(push.commit_hash.clone()),
        push.commit_message.clone(),
        push.author_name.clone(),
        |cfg| match cfg {
            TriggerConfig::ReporterPush {
                branches,
                tags,
                releases_only,
                ..
            } => {
                if *releases_only {
                    return FilterResult::Skip;
                }
                let matches = match ref_kind {
                    PushRefKind::Branch(name) => glob_matches(branches, name),
                    PushRefKind::Tag(name) => glob_matches(tags, name),
                };
                if matches {
                    FilterResult::Fire
                } else {
                    FilterResult::SkipFilter(TaskEvaluationNotStartedReason::Filter)
                }
            }
            _ => FilterResult::Skip,
        },
        None,
        None,
        false,
        true,
        None,
        None,
        path_filter_base_commit_description,
    )
    .await
}

/// The queue branch is the branch key, and the push event for that branch dedups against this
/// evaluation. The base branch picks the trigger.
pub(super) async fn trigger_merge_group_for_connection(
    ci: &CiContext,
    scheduler: &Arc<Scheduler>,
    connection_id: GitHostConnectionId,
    group: &ParsedMergeGroupEvent,
) -> WebResult<WebhookTriggerOutcome> {
    fan_out_triggers(
        ci,
        scheduler,
        connection_id,
        &group.repository_urls,
        TriggerType::ReporterPush,
        branch_key::branch(&group.queue_branch),
        EventCommit::Known(group.commit_hash.clone()),
        group.commit_message.clone(),
        group.author_name.clone(),
        |cfg| match cfg {
            TriggerConfig::ReporterPush {
                branches,
                releases_only: false,
                ..
            } if glob_matches(branches, &group.base_branch) => FilterResult::Fire,
            TriggerConfig::ReporterPush {
                releases_only: false,
                ..
            } => FilterResult::SkipFilter(TaskEvaluationNotStartedReason::Filter),
            _ => FilterResult::Skip,
        },
        None,
        None,
        false,
        false,
        None,
        None,
        None,
    )
    .await
}

pub(super) async fn cancel_deleted_merge_group_evaluations(
    ci: &CiContext,
    scheduler: &Arc<Scheduler>,
    connection_id: GitHostConnectionId,
    repository_urls: &[String],
    queue_branch: &str,
) -> WebResult<()> {
    let triggers =
        gradient_db::triggers::list_active_triggers_of_type_on_tasks_using_git_host_connection(
            &ci.db.web_db,
            connection_id,
            TriggerType::ReporterPush,
        )
        .await?;
    let mut task_ids = Vec::new();
    for trigger in triggers {
        if let Some(task) = load_trigger_task(&ci.db.web_db, &trigger).await?
            && event_repo_matches_task(repository_urls, &task.repository)
        {
            task_ids.push(task.id);
        }
    }
    let branch = branch_key::branch(queue_branch);
    abort_branch_evaluations(ci, scheduler, &task_ids, &branch, None).await?;
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "arg-heavy; refactor tracked in #503"
)]
pub(super) async fn trigger_pr_for_connection(
    ci: &CiContext,
    scheduler: &Arc<Scheduler>,
    connection_id: GitHostConnectionId,
    event_repo_urls: &[String],
    base_branch: Option<&str>,
    action: &str,
    commit_hash: Vec<u8>,
    commit_message: Option<String>,
    author_name: Option<String>,
    approval_ctx: PullRequestApprovalContext,
    head_repo_clone_url: Option<RepositoryUrl>,
    manual: bool,
    wildcard_override: Option<String>,
    source_comment: Option<serde_json::Value>,
) -> WebResult<WebhookTriggerOutcome> {
    let action_owned = action.to_string();
    let pull_request_key = approval_ctx.pr_number.map_or_else(
        || branch_key::NO_BRANCH.to_owned(),
        branch_key::pull_request,
    );
    let path_filter_base_commit_description = base_branch
        .filter(|_| !manual)
        .map(|base| PathFilterBaseCommit::TargetBranchTip(base.to_owned()));
    fan_out_triggers(
        ci,
        scheduler,
        connection_id,
        event_repo_urls,
        TriggerType::ReporterPullRequest,
        pull_request_key,
        EventCommit::Known(commit_hash),
        commit_message,
        author_name,
        |cfg| match cfg {
            TriggerConfig::ReporterPullRequest {
                branches,
                actions,
                require_approval,
                ..
            } => {
                if !pr_action_matches(actions, &action_owned) {
                    return FilterResult::SkipFilter(
                        TaskEvaluationNotStartedReason::PullRequestActionNotInTrigger,
                    );
                }
                if !pr_target_matches_branch_patterns(branches, base_branch) {
                    return FilterResult::SkipFilter(TaskEvaluationNotStartedReason::Filter);
                }
                FilterResult::FirePr {
                    require_approval: *require_approval,
                }
            }
            _ => FilterResult::Skip,
        },
        Some(approval_ctx),
        head_repo_clone_url,
        manual,
        false,
        wildcard_override,
        source_comment,
        path_filter_base_commit_description,
    )
    .await
}

#[allow(
    clippy::too_many_arguments,
    reason = "arg-heavy; refactor tracked in #503"
)]
pub(super) async fn trigger_comment_for_connection(
    ci: &CiContext,
    scheduler: &Arc<Scheduler>,
    connection_id: GitHostConnectionId,
    event_repo_urls: &[String],
    comment_word: &str,
    snapshot: &gradient_ci::PullRequestSnapshot,
    commit_hash: Vec<u8>,
    commenter: &str,
    approval_ctx: PullRequestApprovalContext,
    source_comment: Option<serde_json::Value>,
) -> WebResult<WebhookTriggerOutcome> {
    let pull_request_key = approval_ctx.pr_number.map_or_else(
        || branch_key::NO_BRANCH.to_owned(),
        branch_key::pull_request,
    );
    fan_out_triggers(
        ci,
        scheduler,
        connection_id,
        event_repo_urls,
        TriggerType::ReporterPullRequestComment,
        pull_request_key,
        EventCommit::Known(commit_hash),
        snapshot.title.clone(),
        Some(commenter.to_owned()),
        |cfg| match cfg {
            TriggerConfig::ReporterPullRequestComment { word, branches }
                if word.eq_ignore_ascii_case(comment_word) =>
            {
                if pr_target_matches_branch_patterns(branches, snapshot.base_branch.as_deref()) {
                    FilterResult::FirePr {
                        require_approval: true,
                    }
                } else {
                    FilterResult::SkipFilter(TaskEvaluationNotStartedReason::Filter)
                }
            }
            _ => FilterResult::Skip,
        },
        Some(approval_ctx),
        snapshot.head_clone_url.clone(),
        true,
        false,
        None,
        source_comment,
        None,
    )
    .await
}

pub(super) async fn trigger_release_for_connection(
    ci: &CiContext,
    scheduler: &Arc<Scheduler>,
    connection_id: GitHostConnectionId,
    release: &ParsedReleaseEvent,
) -> WebResult<WebhookTriggerOutcome> {
    let (urls, tag) = (&release.repository_urls, &release.tag);
    if let Err(error) = queue_sbom_upload_after_release_created(ci, connection_id, urls, tag).await
    {
        warn!(error = format!("{error:#}"), connection = %connection_id, tag, "Failed to queue the upload of published SBOMs to the release on the Git host. The evaluations for the release start anyway.");
    }
    fan_out_triggers(
        ci,
        scheduler,
        connection_id,
        &release.repository_urls,
        TriggerType::ReporterPush,
        branch_key::tag(&release.tag),
        EventCommit::TipOfTag(release.tag.clone()),
        None,
        None,
        |cfg| match cfg {
            TriggerConfig::ReporterPush {
                tags,
                releases_only,
                ..
            } => {
                if !releases_only {
                    return FilterResult::Skip;
                }
                if glob_matches(tags, &release.tag) {
                    FilterResult::Fire
                } else {
                    FilterResult::SkipFilter(TaskEvaluationNotStartedReason::Filter)
                }
            }
            _ => FilterResult::Skip,
        },
        None,
        None,
        false,
        false,
        None,
        None,
        None,
    )
    .await
}

enum EventCommit {
    Known(Vec<u8>),
    TipOfTag(String),
}

impl EventCommit {
    async fn for_task(&self, db: &DbContext, task: &MTask) -> Option<Vec<u8>> {
        let tag = match self {
            Self::Known(hash) => return Some(hash.clone()),
            Self::TipOfTag(tag) => tag,
        };
        let lookup = gradient_sources::remote_tag_commit(db, task, tag);
        match tokio::time::timeout(COMMIT_LOOKUP_TIMEOUT, lookup).await {
            Ok(commit) => commit
                .inspect_err(|e| warn!(error = %e, task_id = %task.id, tag, "Resolve release tags for the task repository"))
                .ok(),
            Err(_) => {
                warn!(task_id = %task.id, tag, "The Git server didn't answer the request for the commit of the release tag in time.");
                None
            }
        }
    }
}

enum FilterResult {
    Fire,
    FirePr { require_approval: bool },
    SkipFilter(TaskEvaluationNotStartedReason),
    Skip,
}

pub(super) async fn no_active_evaluator_reason(
    db: &DbContext,
    task: &MTask,
    outcome: &mut WebhookTriggerOutcome,
) -> Option<TaskEvaluationNotStartedReason> {
    match can_start_project_work(&db.web_db, &db.config.trust, task.project).await {
        Ok(true) => None,
        Ok(false) => Some(TaskEvaluationNotStartedReason::NoActiveAccountCanStart),
        Err(e) => {
            warn!(error = %e, task_id = %task.id, "Failed to check for active accounts in the project");
            outcome.evaluation_start_failed = true;
            Some(TaskEvaluationNotStartedReason::Error)
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "arg-heavy; refactor tracked in #503"
)]
async fn fan_out_triggers<F>(
    ci: &CiContext,
    scheduler: &Arc<Scheduler>,
    connection_id: GitHostConnectionId,
    event_repo_urls: &[String],
    trigger_type: TriggerType,
    branch: String,
    commit: EventCommit,
    commit_message: Option<String>,
    author_name: Option<String>,
    filter: F,
    approval_ctx: Option<PullRequestApprovalContext>,
    repository_override: Option<RepositoryUrl>,
    manual: bool,
    honors_skip_marker: bool,
    wildcard_override: Option<String>,
    source_comment: Option<serde_json::Value>,
    path_filter_base_commit_description: Option<PathFilterBaseCommit>,
) -> WebResult<WebhookTriggerOutcome>
where
    F: Fn(&TriggerConfig) -> FilterResult,
{
    let path_filter_check_deadline = Instant::now() + CHANGED_PATHS_CHECK_TIMEOUT;
    let pr_base_branch_name = match &path_filter_base_commit_description {
        Some(PathFilterBaseCommit::TargetBranchTip(branch)) => Some(branch.clone()),
        _ => None,
    };
    let triggers =
        gradient_db::triggers::list_active_triggers_of_type_on_tasks_using_git_host_connection(
            &ci.db.web_db,
            connection_id,
            trigger_type,
        )
        .await
        .context("Load triggers for connections to Git hosts.")?;

    let source_comment = source_comment.or_else(|| {
        approval_ctx.as_ref().and_then(|c| {
            c.pr_number
                .map(|n| serde_json::json!({ "pr_number": n, "pr_author": c.pr_author }))
        })
    });

    let pr_number = approval_ctx.as_ref().and_then(|c| c.pr_number);
    let mut outcome = WebhookTriggerOutcome::default();
    for trig in triggers {
        let Some(cfg) = parse_trigger_config(&trig) else {
            continue;
        };
        let Some(task) = load_trigger_task(&ci.db.web_db, &trig).await? else {
            continue;
        };

        if !event_repo_matches_task(event_repo_urls, &task.repository) {
            continue;
        }

        let filter_result = filter(&cfg);
        if matches!(&filter_result, FilterResult::Skip) {
            continue;
        }

        let project_name = project_name_for(&ci.db.web_db, task.project)
            .await
            .unwrap_or_default();

        let pr_require_approval = match filter_result {
            FilterResult::SkipFilter(reason) => {
                push_skipped(&mut outcome, &task, project_name, reason);
                continue;
            }
            FilterResult::Fire => None,
            FilterResult::FirePr { require_approval } => Some(require_approval),
            FilterResult::Skip => continue,
        };
        outcome.tasks_scanned += 1;

        if let Some(reason) = no_active_evaluator_reason(&ci.db, &task, &mut outcome).await {
            push_skipped(&mut outcome, &task, project_name, reason);
            continue;
        }

        let Some(commit_hash) = commit.for_task(&ci.db, &task).await else {
            push_skipped(
                &mut outcome,
                &task,
                project_name,
                TaskEvaluationNotStartedReason::TagNotFound,
            );
            continue;
        };

        let head_repository = repository_override
            .as_ref()
            .map(|url| url.git_connection_url().to_owned());
        let start_decision = match pr_require_approval {
            None => PullRequestCommitEvaluationStartDecision::StartWithEvaluationCodeTrust(
                EvaluationCodeTrust::CodeWithProjectCredentials,
            ),
            Some(require_approval) => {
                decide_evaluation_code_trust_from_approval_context_repository_and_push_rights(
                    approval_ctx.as_ref(),
                    &task.repository,
                    &commit_hash,
                    require_approval,
                    ci.db.config.pull_requests.skip_fork_approval,
                    |owner: String, repo: String, login: String| {
                        let (task_id, commit_hash) = (task.id, commit_hash.as_slice());
                        async move {
                            login_can_push_to_repository(ci, task_id, &owner, &repo, &login).await
                                && !commit_waits_for_approval(ci, task_id, pr_number, commit_hash)
                                    .await
                        }
                    },
                )
                .await
            }
        };
        let code_trust = match start_decision {
            PullRequestCommitEvaluationStartDecision::StartWithEvaluationCodeTrust(code_trust) => {
                code_trust
            }
            PullRequestCommitEvaluationStartDecision::ForkPullRequestAwaitingMaintainerApproval {
                pr_number: None,
                ..
            } => {
                warn!(
                    task_id = %task.id,
                    "Pull request event with no pull request number -> skip commits for fork pull requests that wait for maintainer approval."
                );
                push_skipped(
                    &mut outcome,
                    &task,
                    project_name,
                    TaskEvaluationNotStartedReason::Error,
                );
                continue;
            }
            PullRequestCommitEvaluationStartDecision::ForkPullRequestAwaitingMaintainerApproval {
                pr_number: Some(pr_number),
                pr_author,
            } => {
                if let Some(reason) =
                    require_maintainer_approval_for_untrusted_fork_pull_request_commit(
                        ci,
                        &task,
                        &trig,
                        pr_number,
                        pr_author,
                        &commit_hash,
                        head_repository.clone(),
                        pr_base_branch_name.clone(),
                        commit_message.clone(),
                        author_name.clone(),
                    )
                    .await
                {
                    push_skipped(&mut outcome, &task, project_name, reason);
                    continue;
                }
                EvaluationCodeTrust::ForkPullRequestCodeApprovedForHeadCommit
            }
        };

        if code_trust == EvaluationCodeTrust::UntrustedForkPullRequestCodeWithoutApproval
            && let Some(pr_number) = pr_number
            && let Err(e) = gradient_db::fork_pull_request_approvals::delete_stale_commit_approvals(
                &ci.db.web_db,
                task.id,
                pr_number,
                &commit_hash,
                gradient_types::now(),
            )
            .await
        {
            warn!(error = %e, task_id = %task.id, "Delete outdated approvals of the pull request");
        }

        if let (Some(base), Some(filter)) = (
            path_filter_base_commit_description.as_ref(),
            cfg.path_filter(),
        ) && !should_fire_trigger_for_path_filter(
            &ci.db.web_db,
            &ci.db,
            &task,
            filter,
            PathFilterCommitComparison {
                base,
                head: &commit_hash,
                head_repository: head_repository.as_deref(),
            },
            path_filter_check_deadline.saturating_duration_since(Instant::now()),
        )
        .await
        {
            push_skipped(
                &mut outcome,
                &task,
                project_name,
                TaskEvaluationNotStartedReason::NoChangedFileMatchesPathFilter,
            );
            continue;
        }

        let skipped_attributes = match pr_base_branch_name.as_deref() {
            Some(base_branch_name) if !manual && wildcard_override.is_none() => {
                skipped_attributes_for_pull_request(
                    &ci.db.web_db,
                    &ci.db,
                    &task,
                    PullRequestBranches {
                        base_branch_name,
                        pull_request_branch_key: &branch,
                    },
                    &commit_hash,
                    head_repository.as_deref(),
                    path_filter_check_deadline.saturating_duration_since(Instant::now()),
                )
                .await
            }
            _ => Vec::new(),
        };
        let input = ApplyInput {
            trigger_id: Some(trig.id),
            trigger_type,
            branch: branch.clone(),
            commit_hash,
            commit_message: commit_message.clone(),
            author_name: author_name.clone(),
            manual,
            honors_skip_marker: honors_skip_marker
                && !tag_creates_product_release(&ci.db.web_db, &task, &branch).await?,
            code_trust,
            pull_request: PullRequestContext {
                is_from_fork: pr_require_approval.is_some()
                    && approval_ctx.as_ref().and_then(|ctx| ctx.is_fork) != Some(false),
                base_branch_name: pr_base_branch_name.clone(),
                skipped_attributes,
            },
            repository_override: repository_override.clone(),
            wildcard_override: wildcard_override.clone(),
            source_comment: source_comment.clone(),
            started_by: None,
            walk_mode: WalkMode::Pruned,
        };

        apply_and_record(
            &ci.db,
            scheduler,
            &task,
            &trig,
            input,
            project_name,
            &mut outcome,
        )
        .await;
    }
    Ok(outcome)
}

async fn tag_creates_product_release(db: &WebDb, task: &MTask, branch: &str) -> WebResult<bool> {
    let Some(tag) = branch_key::tag_name(branch) else {
        return Ok(false);
    };
    let products = load_task_products(db, task.id).await?;
    Ok(products
        .iter()
        .any(|product| tag_matches_patterns(tag, &product.tag_patterns)))
}

pub(super) fn parse_trigger_config(trig: &ept::Model) -> Option<TriggerConfig> {
    match TriggerConfig::parse_row(trig.trigger_type, &trig.config) {
        Ok(c) => Some(c),
        Err(e) => {
            warn!(trigger_id = %trig.id, error = %e, "skip trigger with invalid config");
            None
        }
    }
}

pub(super) async fn load_trigger_task(db: &WebDb, trig: &ept::Model) -> WebResult<Option<MTask>> {
    let task = by_id::<ETask, _>(db, trig.task).await?;
    if task.is_none() {
        warn!(trigger_id = %trig.id, task_id = %trig.task, "task not found for trigger");
    }
    Ok(task)
}

async fn apply_and_record(
    db: &DbContext,
    scheduler: &Arc<Scheduler>,
    task: &MTask,
    trig: &ept::Model,
    input: ApplyInput,
    project_name: String,
    outcome: &mut WebhookTriggerOutcome,
) {
    let apply_result = apply_trigger(&db.web_db, &db.events, task, input).await;
    touch_trigger_last_fired(&db.web_db, trig).await;
    record_trigger_apply_outcome(db, scheduler, task, apply_result, project_name, outcome).await;
}

pub(super) async fn record_trigger_apply_outcome(
    db: &DbContext,
    scheduler: &Arc<Scheduler>,
    task: &MTask,
    apply_result: Result<ApplyOutcome, ApplyError>,
    project_name: String,
    outcome: &mut WebhookTriggerOutcome,
) {
    match apply_result {
        Ok(ApplyOutcome::Created {
            evaluation: eval,
            aborted_evaluations,
        }) => {
            for (aborted_id, hard_abort) in aborted_evaluations {
                scheduler
                    .stop_aborted_evaluation(aborted_id, hard_abort)
                    .await;
            }
            info!(
                task_id = %task.id,
                evaluation_id = %eval.id,
                "Git host webhook trigger fired"
            );
            db.record_evaluation_created(&eval).await;
            outcome
                .queued
                .push(QueuedEvaluation::new(task, project_name, eval.id));
        }
        Ok(ApplyOutcome::SkippedSameCommit) => push_skipped(
            outcome,
            task,
            project_name,
            TaskEvaluationNotStartedReason::SameCommit,
        ),
        Ok(ApplyOutcome::SkippedConcurrency) => push_skipped(
            outcome,
            task,
            project_name,
            TaskEvaluationNotStartedReason::Concurrency,
        ),
        Ok(ApplyOutcome::SkippedByCommitMessage) => push_skipped(
            outcome,
            task,
            project_name,
            TaskEvaluationNotStartedReason::CommitMessage,
        ),
        Err(ApplyError::Trigger(TriggerError::AlreadyInProgress)) => push_skipped(
            outcome,
            task,
            project_name,
            TaskEvaluationNotStartedReason::Concurrency,
        ),
        Err(e) => {
            warn!(error = %e, task_id = %task.id, "apply_trigger failed in webhook fan-out");
            outcome.evaluation_start_failed = true;
            push_skipped(
                outcome,
                task,
                project_name,
                TaskEvaluationNotStartedReason::Error,
            );
        }
    }
}

pub(super) fn push_skipped(
    outcome: &mut WebhookTriggerOutcome,
    task: &MTask,
    project_name: String,
    reason: TaskEvaluationNotStartedReason,
) {
    outcome
        .skipped
        .push(SkippedTask::new(task, project_name, reason));
}

async fn decide_evaluation_code_trust_from_approval_context_repository_and_push_rights<
    CanPushToRepoLookupFuture,
>(
    ctx: Option<&PullRequestApprovalContext>,
    repository: &str,
    commit_hash: &[u8],
    require_approval: bool,
    skip_fork_approval: bool,
    login_can_push_to_repo_lookup: impl Fn(String, String, String) -> CanPushToRepoLookupFuture,
) -> PullRequestCommitEvaluationStartDecision
where
    CanPushToRepoLookupFuture: Future<Output = bool>,
{
    let unknown = PullRequestApprovalContext::default();
    let ctx = ctx.unwrap_or(&unknown);
    let author_owning_head_repo = match (
        ctx.is_fork,
        ctx.pr_author.as_deref(),
        ctx.head_repo_owner_login.as_deref(),
    ) {
        (Some(true), Some(author), Some(owner)) if author.eq_ignore_ascii_case(owner) => {
            Some(author)
        }
        _ => None,
    };
    let author_and_sender_can_push = match (
        author_owning_head_repo,
        ctx.sender_login.as_deref(),
        parse_owner_repo(repository),
    ) {
        (Some(author), Some(sender), Some((owner, repo))) => {
            login_can_push_to_repo_lookup(owner.clone(), repo.clone(), author.to_owned()).await
                && (sender.eq_ignore_ascii_case(author)
                    || login_can_push_to_repo_lookup(owner, repo, sender.to_owned()).await)
        }
        _ => false,
    };
    decide_evaluation_code_trust_for_pull_request_commit(
        ctx,
        commit_hash,
        require_approval,
        skip_fork_approval,
        author_and_sender_can_push,
    )
}

async fn commit_waits_for_approval(
    ci: &CiContext,
    task: TaskId,
    pr_number: Option<u64>,
    commit_hash: &[u8],
) -> bool {
    let Some(pr_number) = pr_number else {
        return false;
    };
    gradient_db::fork_pull_request_approvals::is_commit_waiting_for_approval_for_task(
        &ci.db.web_db,
        task,
        pr_number,
        commit_hash,
    )
    .await
    .unwrap_or_else(|e| {
        warn!(error = %e, task_id = %task, "Check whether the pull request commit waits for approval");
        true
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PullRequestCommitEvaluationStartDecision {
    StartWithEvaluationCodeTrust(EvaluationCodeTrust),
    ForkPullRequestAwaitingMaintainerApproval {
        pr_number: Option<u64>,
        pr_author: String,
    },
}

fn decide_evaluation_code_trust_for_pull_request_commit(
    ctx: &PullRequestApprovalContext,
    commit_hash: &[u8],
    require_approval: bool,
    skip_fork_approval: bool,
    author_and_sender_can_push: bool,
) -> PullRequestCommitEvaluationStartDecision {
    let code_trust = if matches!(ctx.is_fork, Some(false)) || author_and_sender_can_push {
        EvaluationCodeTrust::CodeWithProjectCredentials
    } else if ctx.approved_head_commit_sha.as_deref() == Some(commit_hash) {
        EvaluationCodeTrust::ForkPullRequestCodeApprovedForHeadCommit
    } else if skip_fork_approval || (!require_approval && !ctx.unknown_author_requires_approval) {
        EvaluationCodeTrust::UntrustedForkPullRequestCodeWithoutApproval
    } else {
        return PullRequestCommitEvaluationStartDecision::ForkPullRequestAwaitingMaintainerApproval {
            pr_number: ctx.pr_number,
            pr_author: ctx.pr_author.clone().unwrap_or_default(),
        };
    };
    PullRequestCommitEvaluationStartDecision::StartWithEvaluationCodeTrust(code_trust)
}

async fn commit_event_arrived_late(
    ci: &CiContext,
    task: &MTask,
    pr_number: u64,
    commit_hash: &[u8],
) -> bool {
    let waiting =
        gradient_db::fork_pull_request_approvals::get_newest_pending_pull_request_approval_for_task(
            &ci.db.web_db,
            task.id,
            pr_number,
        )
        .await
        .unwrap_or_else(|e| {
            warn!(error = %e, task_id = %task.id, "Failed to load commits of pull requests that wait for approval");
            None
        });
    let Some(waiting) = waiting.filter(|waiting| waiting.commit_hash != commit_hash) else {
        return false;
    };
    let Some((owner, repo)) = parse_owner_repo(&task.repository) else {
        return false;
    };
    tokio::time::timeout(
        PULL_REQUEST_HEAD_LOOKUP_TIMEOUT,
        fetch_pr_snapshot(ci, &[task.id], &owner, &repo, pr_number),
    )
    .await
    .ok()
    .flatten()
    .and_then(|snapshot| hex::decode(snapshot.head_sha).ok())
    .is_some_and(|head| head == waiting.commit_hash)
}

#[allow(
    clippy::too_many_arguments,
    reason = "arg-heavy; refactor tracked in #503"
)]
async fn require_maintainer_approval_for_untrusted_fork_pull_request_commit(
    ci: &CiContext,
    task: &MTask,
    trig: &ept::Model,
    pr_number: u64,
    pr_author: String,
    commit_hash: &[u8],
    head_repo_clone_url: Option<String>,
    pr_base_branch_name: Option<String>,
    commit_message: Option<String>,
    author_name: Option<String>,
) -> Option<TaskEvaluationNotStartedReason> {
    let approved = gradient_db::fork_pull_request_approvals::is_commit_approved_by_maintainer_for_task(
        &ci.db.web_db,
        task.id,
        pr_number,
        commit_hash,
    )
    .await
    .unwrap_or_else(|e| {
        warn!(error = %e, task_id = %task.id, "Check whether a maintainer approved the commit of a fork pull request");
        false
    });
    if approved {
        return None;
    }
    if trig.trigger_type == TriggerType::ReporterPullRequestComment {
        return Some(
            TaskEvaluationNotStartedReason::ForkPullRequestCommitWaitsForMaintainerApproval,
        );
    }
    let created_at = gradient_types::now();
    if commit_event_arrived_late(ci, task, pr_number, commit_hash).await {
        return Some(TaskEvaluationNotStartedReason::CommitIsNotCurrentHead);
    }

    let pending = MForkPullRequestApproval {
        id: PullRequestApprovalId::now_v7(),
        task: task.id,
        trigger: trig.id,
        pr_number: pr_number as i64,
        pr_author,
        commit_hash: commit_hash.to_vec(),
        head_repo_clone_url,
        pr_base_branch_name,
        commit_message,
        author_name,
        check_run_id: None,
        approving_maintainer_login: None,
        approved_at: None,
        created_at,
    };
    let stored =
        store_pending_approval_for_untrusted_fork_pull_request_commit_and_post_approval_check(
            &ci.db,
            task.project,
            pending,
        )
        .await;
    touch_trigger_last_fired(&ci.db.web_db, trig).await;
    Some(match stored {
        Ok(()) => TaskEvaluationNotStartedReason::ForkPullRequestCommitWaitsForMaintainerApproval,
        Err(e) => {
            warn!(error = %e, task_id = %task.id, "Save pending fork pull request approval");
            TaskEvaluationNotStartedReason::Error
        }
    })
}

pub(super) async fn touch_trigger_last_fired(db: &WebDb, trig: &ept::Model) {
    let now = gradient_types::now();
    if let Err(e) = gradient_db::triggers::set_last_fired(db, trig.clone(), now).await {
        warn!(error = %e, trigger_id = %trig.id, "failed to stamp trigger last_fired_at");
    }
}

fn pr_action_matches(actions: &[String], action: &str) -> bool {
    if actions.is_empty() {
        !matches!(action, "closed" | "merged")
    } else {
        actions.iter().any(|a| a == action)
    }
}

fn pr_target_matches_branch_patterns(branches: &[String], target_branch: Option<&str>) -> bool {
    target_branch.map_or(branches.is_empty(), |branch| glob_matches(branches, branch))
}

pub(super) async fn project_name_for(db: &WebDb, project_id: ProjectId) -> Option<String> {
    by_id::<EProject, _>(db, project_id)
        .await
        .ok()
        .flatten()
        .map(|o| o.name)
}

#[cfg(test)]
mod tests {
    use super::super::approval::PullRequestApprovalContext;
    use super::super::commands::{
        CommitSpecifiedInCommentCommand, build_approval_context_for_gradient_run_comment,
    };
    use super::{
        PullRequestCommitEvaluationStartDecision,
        decide_evaluation_code_trust_for_pull_request_commit,
        decide_evaluation_code_trust_from_approval_context_repository_and_push_rights,
        pr_action_matches,
    };
    use gradient_ci::EvaluationCodeTrust;
    use gradient_git_host::ParsedPullRequestEvent;
    use std::sync::Mutex;

    #[test]
    fn an_empty_action_list_fires_on_any_pull_request_action_except_closing() {
        assert!(pr_action_matches(&[], "edited"));
        assert!(!pr_action_matches(&[], "closed"));
        assert!(!pr_action_matches(&[], "merged"));
        assert!(pr_action_matches(&["closed".to_owned()], "closed"));
        let listed = vec!["opened".to_owned()];
        assert!(pr_action_matches(&listed, "opened"));
        assert!(!pr_action_matches(&listed, "closed"));
    }

    const HEAD: [u8; 20] = [0xab; 20];

    fn fork_ctx() -> PullRequestApprovalContext {
        PullRequestApprovalContext {
            pr_number: Some(7),
            pr_author: Some("external".into()),
            is_fork: Some(true),
            head_repo_owner_login: Some("external".into()),
            ..PullRequestApprovalContext::default()
        }
    }

    fn fork_pull_request_awaiting_maintainer_approval_for_author(
        pr_author: &str,
    ) -> PullRequestCommitEvaluationStartDecision {
        PullRequestCommitEvaluationStartDecision::ForkPullRequestAwaitingMaintainerApproval {
            pr_number: Some(7),
            pr_author: pr_author.into(),
        }
    }

    fn awaiting_approval() -> PullRequestCommitEvaluationStartDecision {
        fork_pull_request_awaiting_maintainer_approval_for_author("external")
    }

    fn start_with_evaluation_code_trust_decision(
        code_trust: EvaluationCodeTrust,
    ) -> PullRequestCommitEvaluationStartDecision {
        PullRequestCommitEvaluationStartDecision::StartWithEvaluationCodeTrust(code_trust)
    }

    #[test]
    fn same_repository_pull_request_runs_with_project_credentials() {
        let ctx = PullRequestApprovalContext {
            is_fork: Some(false),
            ..fork_ctx()
        };
        assert_eq!(
            decide_evaluation_code_trust_for_pull_request_commit(&ctx, &HEAD, true, false, false),
            start_with_evaluation_code_trust_decision(
                EvaluationCodeTrust::CodeWithProjectCredentials
            )
        );
    }

    #[test]
    fn fork_pull_request_commit_without_pr_number_is_awaiting_maintainer_approval() {
        let ctx = PullRequestApprovalContext {
            pr_number: None,
            ..fork_ctx()
        };
        assert_eq!(
            decide_evaluation_code_trust_for_pull_request_commit(&ctx, &HEAD, true, false, false),
            PullRequestCommitEvaluationStartDecision::ForkPullRequestAwaitingMaintainerApproval {
                pr_number: None,
                pr_author: "external".into(),
            }
        );
    }

    #[test]
    fn fork_pull_request_author_without_push_rights_waits_for_maintainer_approval_even_when_maintainer_sends_update_branch_event()
     {
        assert_eq!(
            decide_evaluation_code_trust_for_pull_request_commit(
                &fork_ctx(),
                &HEAD,
                true,
                false,
                false
            ),
            awaiting_approval()
        );
    }

    #[test]
    fn fork_pull_request_author_with_push_rights_runs_with_project_credentials() {
        assert_eq!(
            decide_evaluation_code_trust_for_pull_request_commit(
                &fork_ctx(),
                &HEAD,
                true,
                false,
                true
            ),
            start_with_evaluation_code_trust_decision(
                EvaluationCodeTrust::CodeWithProjectCredentials
            )
        );
    }

    #[test]
    fn untrusted_fork_pull_request_runs_without_project_credentials_when_approval_is_not_required()
    {
        let PullRequestCommitEvaluationStartDecision::StartWithEvaluationCodeTrust(trust) =
            decide_evaluation_code_trust_for_pull_request_commit(
                &fork_ctx(),
                &HEAD,
                false,
                false,
                false,
            )
        else {
            panic!("expected an evaluation start");
        };
        assert_eq!(
            trust,
            EvaluationCodeTrust::UntrustedForkPullRequestCodeWithoutApproval
        );
        assert!(!trust.allows_project_credentials_and_privileged_actions());
    }

    #[test]
    fn skip_fork_approval_starts_forks_untrusted_and_keeps_the_trust_of_other_commits() {
        let gitlab_fork = PullRequestApprovalContext {
            unknown_author_requires_approval: true,
            ..fork_ctx()
        };
        let same_repository = PullRequestApprovalContext {
            is_fork: Some(false),
            ..fork_ctx()
        };
        let approved = PullRequestApprovalContext {
            approved_head_commit_sha: Some(HEAD.to_vec()),
            ..fork_ctx()
        };
        for (ctx, trust) in [
            (
                fork_ctx(),
                EvaluationCodeTrust::UntrustedForkPullRequestCodeWithoutApproval,
            ),
            (
                gitlab_fork,
                EvaluationCodeTrust::UntrustedForkPullRequestCodeWithoutApproval,
            ),
            (
                same_repository,
                EvaluationCodeTrust::CodeWithProjectCredentials,
            ),
            (
                approved,
                EvaluationCodeTrust::ForkPullRequestCodeApprovedForHeadCommit,
            ),
        ] {
            assert_eq!(
                decide_evaluation_code_trust_for_pull_request_commit(
                    &ctx, &HEAD, true, true, false
                ),
                start_with_evaluation_code_trust_decision(trust)
            );
        }
    }

    #[test]
    fn maintainer_approval_counts_only_for_given_head_commit() {
        let approved = PullRequestApprovalContext {
            approved_head_commit_sha: Some(HEAD.to_vec()),
            ..fork_ctx()
        };
        assert_eq!(
            decide_evaluation_code_trust_for_pull_request_commit(
                &approved, &HEAD, true, false, false
            ),
            start_with_evaluation_code_trust_decision(
                EvaluationCodeTrust::ForkPullRequestCodeApprovedForHeadCommit
            )
        );
        assert_eq!(
            decide_evaluation_code_trust_for_pull_request_commit(
                &approved,
                &[0xcd; 20],
                true,
                false,
                false
            ),
            awaiting_approval()
        );
    }

    #[test]
    fn test_unknown_is_fork_waits_for_maintainer_approval() {
        let ctx = PullRequestApprovalContext {
            is_fork: None,
            ..fork_ctx()
        };
        assert_eq!(
            decide_evaluation_code_trust_for_pull_request_commit(&ctx, &HEAD, true, false, false),
            awaiting_approval()
        );
    }

    async fn decide_bare_gradient_run_trust_for_member_with_push_rights_and_snapshot_is_fork(
        is_fork: Option<bool>,
        require_approval: bool,
    ) -> (PullRequestCommitEvaluationStartDecision, Vec<String>) {
        let snapshot = gradient_ci::PullRequestSnapshot {
            head_sha: hex::encode(HEAD),
            base_branch: Some("main".into()),
            head_clone_url: None,
            is_fork,
            title: None,
            is_open: true,
        };
        let ctx = build_approval_context_for_gradient_run_comment(
            7,
            &snapshot,
            &CommitSpecifiedInCommentCommand::NoCommitHashSpecified,
            &HEAD,
        );
        let looked_up = Mutex::new(Vec::new());
        let trust = decide_evaluation_code_trust_from_approval_context_repository_and_push_rights(
            Some(&ctx),
            "https://github.com/org/repo",
            &HEAD,
            require_approval,
            false,
            |owner: String, repo: String, login: String| {
                looked_up
                    .lock()
                    .unwrap()
                    .push(format!("{owner}/{repo}:{login}"));
                std::future::ready(true)
            },
        )
        .await;
        (trust, looked_up.into_inner().unwrap())
    }

    #[tokio::test]
    async fn gradient_run_on_pull_request_with_deleted_fork_waits_for_maintainer_approval() {
        assert_eq!(
            decide_bare_gradient_run_trust_for_member_with_push_rights_and_snapshot_is_fork(
                None, true
            )
            .await,
            (
                fork_pull_request_awaiting_maintainer_approval_for_author(""),
                Vec::new()
            )
        );
        let (decision, looked_up) =
            decide_bare_gradient_run_trust_for_member_with_push_rights_and_snapshot_is_fork(
                None, false,
            )
            .await;
        assert_eq!(
            decision,
            start_with_evaluation_code_trust_decision(
                EvaluationCodeTrust::UntrustedForkPullRequestCodeWithoutApproval
            )
        );
        assert!(looked_up.is_empty());
    }

    #[tokio::test]
    async fn gradient_run_on_same_repository_pull_request_uses_project_credentials() {
        assert_eq!(
            decide_bare_gradient_run_trust_for_member_with_push_rights_and_snapshot_is_fork(
                Some(false),
                true
            )
            .await,
            (
                start_with_evaluation_code_trust_decision(
                    EvaluationCodeTrust::CodeWithProjectCredentials
                ),
                Vec::new()
            )
        );
    }

    fn build_pull_request_webhook_json_body_for_sender_author_and_repositories(
        sender: &str,
        author: &str,
        head_repository: &str,
    ) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "action": "synchronize",
            "sender": { "login": sender },
            "pull_request": {
                "number": 7,
                "user": { "login": author },
                "head": {
                    "sha": hex::encode(HEAD),
                    "ref": "patch-1",
                    "repo": {
                        "full_name": head_repository,
                        "clone_url": format!("https://github.com/{head_repository}.git"),
                    },
                },
                "base": { "sha": "0".repeat(40), "ref": "main", "repo": { "full_name": "org/repo" } },
            },
            "repository": {
                "clone_url": "https://github.com/org/repo.git",
                "ssh_url": "git@github.com:org/repo.git",
                "full_name": "org/repo",
            },
        }))
        .unwrap()
    }

    async fn parse_webhook_decide_trust_and_record_push_rights_lookups_for_allowed_logins(
        body: Vec<u8>,
        parse: fn(&[u8]) -> Option<ParsedPullRequestEvent>,
        require_approval: bool,
        writers: &[&str],
    ) -> (PullRequestCommitEvaluationStartDecision, Vec<String>) {
        let parsed = parse(&body).unwrap();
        let ctx = PullRequestApprovalContext::from(&parsed);
        let looked_up = Mutex::new(Vec::new());
        let trust = decide_evaluation_code_trust_from_approval_context_repository_and_push_rights(
            Some(&ctx),
            "https://github.com/org/repo",
            &HEAD,
            require_approval,
            false,
            |owner: String, repo: String, login: String| {
                looked_up
                    .lock()
                    .unwrap()
                    .push(format!("{owner}/{repo}:{login}"));
                std::future::ready(writers.contains(&login.as_str()))
            },
        )
        .await;
        (trust, looked_up.into_inner().unwrap())
    }

    #[tokio::test]
    async fn maintainer_sent_fork_pull_request_for_external_author_uses_author_login_for_push_rights_lookup_and_waits_for_approval_without_project_credentials()
     {
        let body = build_pull_request_webhook_json_body_for_sender_author_and_repositories(
            "maintainer",
            "external",
            "external/repo",
        );

        let (trust, looked_up) =
            parse_webhook_decide_trust_and_record_push_rights_lookups_for_allowed_logins(
                body,
                ParsedPullRequestEvent::from_github,
                true,
                &["maintainer"],
            )
            .await;

        assert_eq!(looked_up, vec!["org/repo:external".to_owned()]);
        assert_eq!(trust, awaiting_approval());
    }

    #[tokio::test]
    async fn github_pull_request_by_maintainer_with_head_repository_owned_by_another_user_waits_for_approval_and_does_not_look_up_push_rights()
     {
        let body = build_pull_request_webhook_json_body_for_sender_author_and_repositories(
            "attacker",
            "maintainer",
            "attacker/repo",
        );

        let (trust, looked_up) =
            parse_webhook_decide_trust_and_record_push_rights_lookups_for_allowed_logins(
                body,
                ParsedPullRequestEvent::from_github,
                true,
                &["maintainer"],
            )
            .await;

        assert!(looked_up.is_empty(), "{looked_up:?}");
        assert_eq!(
            trust,
            fork_pull_request_awaiting_maintainer_approval_for_author("maintainer")
        );
    }

    #[tokio::test]
    async fn a_commit_in_the_fork_of_a_maintainer_starts_only_when_the_pusher_can_push_to_the_base()
    {
        for (sender, looked_up_logins, starts) in [
            ("maintainer", vec!["Maintainer"], true),
            ("colleague", vec!["Maintainer", "colleague"], true),
            ("outsider", vec!["Maintainer", "outsider"], false),
        ] {
            let body = build_pull_request_webhook_json_body_for_sender_author_and_repositories(
                sender,
                "Maintainer",
                "maintainer/repo",
            );

            let (trust, looked_up) =
                parse_webhook_decide_trust_and_record_push_rights_lookups_for_allowed_logins(
                    body,
                    ParsedPullRequestEvent::from_github,
                    true,
                    &["Maintainer", "colleague"],
                )
                .await;

            let expected_lookups: Vec<String> = looked_up_logins
                .into_iter()
                .map(|login| format!("org/repo:{login}"))
                .collect();
            assert_eq!(looked_up, expected_lookups);
            assert_eq!(
                trust,
                if starts {
                    start_with_evaluation_code_trust_decision(
                        EvaluationCodeTrust::CodeWithProjectCredentials,
                    )
                } else {
                    fork_pull_request_awaiting_maintainer_approval_for_author("Maintainer")
                },
                "{sender}"
            );
        }
    }

    #[tokio::test]
    async fn test_gitea_fork_pull_request_without_push_rights_waits_for_maintainer_approval_without_project_credentials()
     {
        let body = serde_json::to_vec(&serde_json::json!({
            "action": "synchronized",
            "sender": { "username": "maintainer" },
            "pull_request": {
                "number": 7,
                "user": { "username": "external" },
                "head": {
                    "sha": hex::encode(HEAD),
                    "ref": "patch-1",
                    "label": "patch-1",
                    "repo": {
                        "full_name": "external/repo",
                        "clone_url": "https://gitea.example.com/external/repo.git",
                    },
                },
                "base": { "sha": "0".repeat(40), "ref": "main", "repo": { "full_name": "org/repo" } },
            },
            "repository": {
                "clone_url": "https://gitea.example.com/org/repo.git",
                "ssh_url": "git@gitea.example.com:org/repo.git",
                "full_name": "org/repo",
            },
        }))
        .unwrap();

        let (trust, looked_up) =
            parse_webhook_decide_trust_and_record_push_rights_lookups_for_allowed_logins(
                body,
                ParsedPullRequestEvent::from_gitea,
                true,
                &["maintainer"],
            )
            .await;

        assert_eq!(looked_up, vec!["org/repo:external".to_owned()]);
        assert_eq!(trust, awaiting_approval());
    }

    #[tokio::test]
    async fn gitlab_fork_merge_request_waits_for_maintainer_approval_when_require_approval_is_false()
     {
        let body = serde_json::to_vec(&serde_json::json!({
            "object_attributes": {
                "action": "update",
                "iid": 7,
                "source_branch": "feat",
                "source_project_id": 99,
                "target_project_id": 1,
                "last_commit": { "id": hex::encode(HEAD) },
            },
            "project": { "http_url": "https://gitlab.example.com/org/repo.git" },
            "user": { "username": "maintainer" },
        }))
        .unwrap();

        let (trust, looked_up) =
            parse_webhook_decide_trust_and_record_push_rights_lookups_for_allowed_logins(
                body,
                ParsedPullRequestEvent::from_gitlab,
                false,
                &["maintainer"],
            )
            .await;

        assert!(looked_up.is_empty(), "{looked_up:?}");
        assert_eq!(
            trust,
            fork_pull_request_awaiting_maintainer_approval_for_author("")
        );
    }
}
