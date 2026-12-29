/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_ci::{ApplyInput, EvaluationCodeTrust, PullRequestContext};
use gradient_db::WorkerDb;
use gradient_entity::evaluation::WalkMode;
use gradient_entity::ids::DispatchedJobId;
use gradient_entity::ids::TaskTriggerId;
use gradient_entity::task_trigger::TriggerType;
use gradient_wire::types::{ClusterMembership, EvalMessageLevel, EvalStatsReport};

use crate::Scheduler;

pub(super) async fn store_eval_stats(
    scheduler: &Scheduler,
    worker: &str,
    key: &str,
    stats: EvalStatsReport,
) -> anyhow::Result<()> {
    scheduler.record_eval_metrics(worker, key, stats).await
}

pub(super) async fn store_eval_message(
    scheduler: &Scheduler,
    worker: &str,
    key: &str,
    level: EvalMessageLevel,
    source: String,
    message: String,
) -> anyhow::Result<()> {
    scheduler
        .record_eval_message(worker, key, level, source, message)
        .await
}

pub(super) fn prepare_secs(membership: &ClusterMembership) -> u32 {
    membership.hold_secs
}

pub(super) async fn abandon_row(db: &WorkerDb, assignment: DispatchedJobId) {
    gradient_db::scheduling::assignment_record::abandon_open_assignment(db, assignment)
        .await
        .expect("the dispatched_job row closes");
}

pub(super) fn trigger_input(
    trigger: TaskTriggerId,
    trigger_type: TriggerType,
    branch: &str,
    commit: &[u8],
    code_trust: EvaluationCodeTrust,
) -> ApplyInput {
    ApplyInput {
        trigger_id: Some(trigger),
        trigger_type,
        branch: branch.to_owned(),
        commit_hash: commit.to_vec(),
        commit_message: None,
        author_name: None,
        manual: false,
        honors_skip_marker: true,
        code_trust,
        pull_request: PullRequestContext::default(),
        repository_override: None,
        wildcard_override: None,
        source_comment: None,
        started_by: None,
        walk_mode: WalkMode::Pruned,
    }
}
