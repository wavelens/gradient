/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use gradient_db::DbContext;
use gradient_types::{DerivationId, EvaluationId};
use gradient_util::supervision::SupervisorHealth;
use gradient_util::sync::Mutex;
use ractor::{Actor, ActorProcessingErr, ActorRef};
use tracing::{error, warn};

use crate::messages::{
    CachedNarAddedToStore, EvaluationBatchDerivation, NarCommit, NarCommitted, RecordBatch,
    RecordReport, Transition, TransitionReport, UpstreamHit,
};
use crate::writer::{
    CommitOutcomeUnknown, GraphMsg, GraphWriterTransactionLimits, INITIAL_ROW_BUDGET,
    NAR_COMMIT_BUDGET, RECORD_ROW_COUNT_RANGE, RECORD_TRANSACTION_TIME_TARGET, Reply,
    apply_transition, apply_upstream_cache_hits, ask_probe, commit_queued_nar_uploads,
    compute_builds_needed_again, derivation_save_failure_user_message, graph_transaction_timed_out,
    maintenance_wait_overdue, queue_builds_for_stored_inputs, record_cached_nar_added,
    record_graph_health, run_transaction_with_savepoint_retry, store_path_hash, transact,
};
use crate::{nar, record};

#[derive(Clone, Default)]
pub(crate) struct PendingWork {
    queued_job_counts_by_store_path_hash: Arc<Mutex<HashMap<String, usize>>>,
    unfinished_message_count: Arc<AtomicUsize>,
    oldest_wait_start: Arc<Mutex<Option<Instant>>>,
}

impl PendingWork {
    pub(crate) fn add_queued_message(&self, hashes: &[String]) {
        let mut counts = self.queued_job_counts_by_store_path_hash.lock();
        for hash in hashes {
            *counts.entry(hash.clone()).or_default() += 1;
        }
        self.unfinished_message_count.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn decrement_store_path_hash_counts(&self, hashes: &[String]) {
        let mut counts = self.queued_job_counts_by_store_path_hash.lock();
        for hash in hashes {
            if let Entry::Occupied(mut count) = counts.entry(hash.clone()) {
                *count.get_mut() -= 1;
                if *count.get() == 0 {
                    count.remove();
                }
            }
        }
    }

    pub(crate) fn mark_finished(&self, items: usize) {
        self.unfinished_message_count
            .fetch_sub(items, Ordering::SeqCst);
    }

    pub(crate) fn has_hash(&self, hash: &str) -> bool {
        self.queued_job_counts_by_store_path_hash
            .lock()
            .contains_key(hash)
    }

    pub(crate) fn unfinished_work_count(&self) -> usize {
        self.unfinished_message_count.load(Ordering::SeqCst)
    }

    pub(crate) fn set_oldest_wait_start(&self, wait_start: Option<Instant>) {
        *self.oldest_wait_start.lock() = wait_start;
    }

    fn maintenance_overdue(&self) -> bool {
        self.oldest_wait_start
            .lock()
            .is_some_and(maintenance_wait_overdue)
    }
}

pub(crate) enum RecordWriteJob {
    EvaluationBatch(RecordBatch, Reply<RecordReport>),
    NarCommit(NarCommit, Reply<NarCommitted>),
    CachedNarAdded(CachedNarAddedToStore, Reply<Option<String>>),
    UpstreamCacheOutputs(HashMap<String, UpstreamHit>, Reply<()>),
    EvaluationTransition(Transition, Reply<TransitionReport>),
    RecheckNeed(Vec<DerivationId>),
}

pub(crate) enum RecordWriterMsg {
    Enqueue(Box<RecordWriteJob>),
    UpstreamProbeAnswers(Vec<DerivationId>, Reply<()>),
    HitsBeforeQueue(HashMap<String, UpstreamHit>, Reply<()>),
    WriteNext,
}

pub(crate) fn job_store_path_hashes(job: &RecordWriteJob) -> Vec<String> {
    match job {
        RecordWriteJob::EvaluationBatch(batch, _) => derivation_store_hashes(&batch.derivations),
        RecordWriteJob::NarCommit(commit, _) => {
            store_path_hash(&commit.store_path).into_iter().collect()
        }
        RecordWriteJob::CachedNarAdded(added, _) => {
            store_path_hash(&added.store_path).into_iter().collect()
        }
        RecordWriteJob::UpstreamCacheOutputs(hits, _) => hits.keys().cloned().collect(),
        RecordWriteJob::EvaluationTransition(..) | RecordWriteJob::RecheckNeed(..) => Vec::new(),
    }
}

fn derivation_store_hashes(derivations: &[EvaluationBatchDerivation]) -> Vec<String> {
    derivations
        .iter()
        .flat_map(|derivation| {
            let record = &derivation.store_path_verified_derivation_record;
            std::iter::once(record.derivation_file_store_path())
                .chain(record.outputs().iter().map(|output| output.path.as_str()))
        })
        .filter_map(store_path_hash)
        .collect()
}

pub(crate) struct EvaluationRecordWriterArgs {
    pub(crate) ctx: DbContext,
    pub(crate) health: Option<Arc<SupervisorHealth>>,
    pub(crate) graph_writer: ActorRef<GraphMsg>,
    pub(crate) pending_work: PendingWork,
}

pub(crate) struct RecordWriterState {
    ctx: DbContext,
    health: Option<Arc<SupervisorHealth>>,
    graph_writer: ActorRef<GraphMsg>,
    pending_work: PendingWork,
    queue: VecDeque<RecordWriteJob>,
    committed_parts_report: Option<RecordReport>,
    upstream_probe_answers: Vec<(Vec<DerivationId>, Reply<()>)>,
    hits_before_queue: Vec<(HashMap<String, UpstreamHit>, Reply<()>)>,
    row_budget: usize,
    write_next_queued: bool,
}

impl RecordWriterState {
    fn mark_unit_finished(&self, hashes: &[String], items: usize) {
        self.pending_work.decrement_store_path_hash_counts(hashes);
        self.pending_work.mark_finished(items);
    }

    fn has_records_to_write(&self) -> bool {
        !self.queue.is_empty()
            || !self.upstream_probe_answers.is_empty()
            || !self.hits_before_queue.is_empty()
    }
}

pub(crate) struct EvaluationRecordWriter;

impl Actor for EvaluationRecordWriter {
    type Msg = RecordWriterMsg;
    type State = RecordWriterState;
    type Arguments = EvaluationRecordWriterArgs;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(RecordWriterState {
            ctx: args.ctx,
            health: args.health,
            graph_writer: args.graph_writer,
            pending_work: args.pending_work,
            queue: VecDeque::new(),
            committed_parts_report: None,
            upstream_probe_answers: Vec::new(),
            hits_before_queue: Vec::new(),
            row_budget: INITIAL_ROW_BUDGET,
            write_next_queued: false,
        })
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        st: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        handle_record_writer_message(myself, msg, st).await
    }
}

// Type erasure without inlining. rustc can inline functions across crates. Crates that run this actor compute the layout of the nested future and overflow the limit on query depth.
#[inline(never)]
fn handle_record_writer_message(
    myself: ActorRef<RecordWriterMsg>,
    msg: RecordWriterMsg,
    st: &mut RecordWriterState,
) -> BoxFuture<'_, Result<(), ActorProcessingErr>> {
    async move {
        match msg {
            RecordWriterMsg::Enqueue(job) => enqueue_job(st, *job),
            RecordWriterMsg::UpstreamProbeAnswers(derivations, reply) => {
                st.upstream_probe_answers.push((derivations, reply));
            }
            RecordWriterMsg::HitsBeforeQueue(hits, reply) => {
                st.hits_before_queue.push((hits, reply));
            }
            RecordWriterMsg::WriteNext => {
                st.write_next_queued = false;
                write_next_turn(st).await;
            }
        }
        send_no_longer_needed_builds_to_graph(st)?;
        if st.has_records_to_write() {
            if !st.write_next_queued {
                if st.committed_parts_report.is_none() && st.pending_work.maintenance_overdue() {
                    st.graph_writer
                        .send_message(GraphMsg::RecordWriterPausedForMaintenance)?;
                } else {
                    myself.send_message(RecordWriterMsg::WriteNext)?;
                }
                st.write_next_queued = true;
            }
        } else {
            st.graph_writer.send_message(GraphMsg::RecordWriterIdle)?;
        }
        Ok(())
    }
    .boxed()
}

fn enqueue_job(st: &mut RecordWriterState, job: RecordWriteJob) {
    let Some(evaluation) = evaluation_id_for_stopping_transition(&job) else {
        st.queue.push_back(job);
        return;
    };
    skip_queued_batches(st, evaluation);
    let stopping_prefix_len = st
        .queue
        .iter()
        .take_while(|queued| evaluation_id_for_stopping_transition(queued).is_some())
        .count();
    st.queue.insert(stopping_prefix_len, job);
}

fn evaluation_id_for_stopping_transition(job: &RecordWriteJob) -> Option<EvaluationId> {
    match job {
        RecordWriteJob::EvaluationTransition(
            Transition::EvalFailed { evaluation, .. }
            | Transition::AbortEvaluationSharedBuilds { evaluation, .. }
            | Transition::AbortEvaluationBuildJobs { evaluation },
            _,
        ) => Some(*evaluation),
        _ => None,
    }
}

fn skip_queued_batches(st: &mut RecordWriterState, evaluation: EvaluationId) {
    let remaining_batch_queue_index = st.committed_parts_report.as_ref().and_then(|_| {
        st.queue
            .iter()
            .position(|queued| matches!(queued, RecordWriteJob::EvaluationBatch(..)))
    });
    let mut index = 0;
    while let Some(queued) = st.queue.get(index) {
        if !matches!(queued, RecordWriteJob::EvaluationBatch(batch, _) if batch.evaluation == evaluation)
        {
            index += 1;
            continue;
        }
        let committed_parts_report = if remaining_batch_queue_index == Some(index) {
            st.committed_parts_report.take()
        } else {
            None
        };
        let Some(RecordWriteJob::EvaluationBatch(batch, reply)) = st.queue.remove(index) else {
            continue;
        };
        st.mark_unit_finished(&derivation_store_hashes(&batch.derivations), 1);
        let skipped = RecordReport {
            evaluation,
            task: batch.task,
            skipped: true,
            ..Default::default()
        };
        let _ = reply.send(Ok(merge_record_reports(committed_parts_report, skipped)));
    }
}

fn send_no_longer_needed_builds_to_graph(st: &RecordWriterState) -> Result<(), ActorProcessingErr> {
    let unneeded = st.ctx.memory.builds_to_recheck.take_committed();
    if !unneeded.is_empty() {
        st.graph_writer
            .send_message(GraphMsg::RecheckNeed(unneeded))?;
    }
    Ok(())
}

async fn write_next_turn(st: &mut RecordWriterState) {
    write_queued_probe_answers_and_reply(st).await;
    for (hits, reply) in std::mem::take(&mut st.hits_before_queue) {
        if !reply.is_closed() {
            let _ =
                reply.send(apply_upstream_cache_hits(&st.ctx, st.health.as_deref(), &hits).await);
        }
        st.mark_unit_finished(&[], 1);
    }
    write_next_queue_item(st).await;
}

async fn write_queued_probe_answers_and_reply(st: &mut RecordWriterState) {
    let queued = std::mem::take(&mut st.upstream_probe_answers);
    if queued.is_empty() {
        return;
    }
    let items = queued.len();
    let (answers, replies): (Vec<_>, Vec<_>) = queued.into_iter().unzip();
    let mut shared_builds: Vec<DerivationId> = answers.into_iter().flatten().collect();
    shared_builds.sort_unstable();
    shared_builds.dedup();
    let shared_builds = &shared_builds;
    let limits = GraphWriterTransactionLimits::for_message_kind("upstream_probed");
    let result = transact(&st.ctx, limits, move |scoped| async move {
        record::mark_probed(&scoped, shared_builds).await
    })
    .await;
    record_graph_health(st.health.as_deref(), &result);
    match ask_probe(&st.ctx, result) {
        Ok(()) => {
            for reply in replies {
                let _ = reply.send(Ok(()));
            }
        }
        Err(e) => {
            for reply in replies {
                let _ = reply.send(Err(anyhow!("{e:#}")));
            }
        }
    }
    st.mark_unit_finished(&[], items);
}

async fn write_next_queue_item(st: &mut RecordWriterState) {
    let Some(job) = st.queue.pop_front() else {
        return;
    };
    let hashes = job_store_path_hashes(&job);
    match job {
        RecordWriteJob::EvaluationBatch(batch, reply) => write_record_group(st, batch, reply).await,
        RecordWriteJob::NarCommit(commit, reply) => {
            let mut commits = vec![(commit, reply)];
            commits.extend(take_nar_commit_jobs(&mut st.queue, NAR_COMMIT_BUDGET - 1));
            write_leading_commits(st, commits).await;
        }
        RecordWriteJob::CachedNarAdded(added, reply) => {
            let _ =
                reply.send(record_cached_nar_added(&st.ctx, st.health.as_deref(), &added).await);
            st.mark_unit_finished(&hashes, 1);
        }
        RecordWriteJob::UpstreamCacheOutputs(hits, reply) => {
            if !reply.is_closed() {
                let _ = reply
                    .send(apply_upstream_cache_hits(&st.ctx, st.health.as_deref(), &hits).await);
            }
            st.mark_unit_finished(&hashes, 1);
        }
        RecordWriteJob::EvaluationTransition(transition, reply) => {
            let _ = reply.send(apply_transition(&st.ctx, st.health.as_deref(), transition).await);
            st.mark_unit_finished(&hashes, 1);
        }
        RecordWriteJob::RecheckNeed(unneeded) => {
            let builds_after_limit =
                compute_builds_needed_again(&st.ctx, st.health.as_deref(), unneeded).await;
            if builds_after_limit.is_empty() {
                st.mark_unit_finished(&hashes, 1);
            } else {
                st.queue
                    .push_front(RecordWriteJob::RecheckNeed(builds_after_limit));
            }
        }
    }
}

fn take_nar_commit_jobs(
    queue: &mut VecDeque<RecordWriteJob>,
    limit: usize,
) -> Vec<(NarCommit, Reply<NarCommitted>)> {
    let mut commits = Vec::new();
    while commits.len() < limit {
        match queue.pop_front() {
            Some(RecordWriteJob::NarCommit(commit, reply)) => commits.push((commit, reply)),
            Some(other) => {
                queue.push_front(other);
                break;
            }
            None => break,
        }
    }
    commits
}

async fn write_leading_commits(
    st: &mut RecordWriterState,
    commits: Vec<(NarCommit, Reply<NarCommitted>)>,
) {
    let hashes: Vec<Option<String>> = commits
        .iter()
        .map(|(commit, _)| store_path_hash(&commit.store_path))
        .collect();
    let deferred = commit_queued_nar_uploads(&st.ctx, st.health.as_deref(), commits).await;
    let written = hashes.len() - deferred.len();
    let written_hashes: Vec<String> = hashes.into_iter().take(written).flatten().collect();
    for (commit, reply) in deferred.into_iter().rev() {
        st.queue
            .push_front(RecordWriteJob::NarCommit(commit, reply));
    }
    st.mark_unit_finished(&written_hashes, written);
}

struct RecordGroup {
    batch: RecordBatch,
    replies: Vec<(Reply<RecordReport>, Option<RecordReport>)>,
    first_batch_split: bool,
}

async fn write_record_group(
    st: &mut RecordWriterState,
    first: RecordBatch,
    reply: Reply<RecordReport>,
) {
    let budget = record_group_row_budget(st.row_budget);
    let group = take_record_group_within_budget(
        (first, reply),
        &mut st.queue,
        &mut st.committed_parts_report,
        budget,
    );
    let rows = group.batch.row_count();
    let started = Instant::now();
    write_record_batch_group_in_own_transaction(st, group).await;
    st.row_budget = next_row_budget(st.row_budget, rows, started.elapsed());
}

fn record_group_row_budget(row_budget: usize) -> usize {
    #[cfg(test)]
    if let Some(fixed) = crate::writer::RECORD_ROW_BUDGET_OVERRIDE.get() {
        return fixed;
    }
    row_budget
}

fn next_row_budget(current: usize, rows: usize, elapsed: Duration) -> usize {
    if rows < current && elapsed <= RECORD_TRANSACTION_TIME_TARGET {
        return current;
    }
    let rows_in_time_target =
        rows as u128 * RECORD_TRANSACTION_TIME_TARGET.as_micros() / elapsed.as_micros().max(1);
    let next = usize::try_from(rows_in_time_target).unwrap_or(usize::MAX);
    next.clamp(current / 2, current * 2).clamp(
        *RECORD_ROW_COUNT_RANGE.start(),
        *RECORD_ROW_COUNT_RANGE.end(),
    )
}

async fn write_record_batch_group_in_own_transaction(
    st: &mut RecordWriterState,
    record_group: RecordGroup,
) {
    let RecordGroup {
        batch: mut group,
        replies,
        first_batch_split,
    } = record_group;
    let group_hashes = derivation_store_hashes(&group.derivations);
    group
        .inline_drv_nar_commits
        .sort_unstable_by(|a, b| a.store_path.cmp(&b.store_path));
    group
        .inline_drv_nar_commits
        .dedup_by(|a, b| a.store_path == b.store_path);
    let upload_key_existence =
        &nar::find_object_keys_in_storage_at_batch_start(&st.ctx, &group.inline_drv_nar_commits)
            .await;
    let group_ref = &group;
    let limits = GraphWriterTransactionLimits::for_message_kind("record");
    let write_group = || {
        run_transaction_with_savepoint_retry(&st.ctx, limits, move |scoped| async move {
            record_one(&scoped, group_ref, upload_key_existence).await
        })
    };
    let outcome = match write_group().await {
        Err(e) if graph_transaction_timed_out(&e) || e.is::<CommitOutcomeUnknown>() => {
            warn!(evaluation = %group.evaluation, error = format!("{e:#}"), "The commit of a batch of derivations hit a time limit, or the connection dropped. The server retries that batch.");
            write_group().await
        }
        outcome => outcome,
    };
    record_graph_health(st.health.as_deref(), &outcome);
    let batch_count = replies.len();

    match outcome {
        Ok((report, committed)) => {
            let mut unreferenced = Vec::new();
            for (commit, done) in group.inline_drv_nar_commits.iter().zip(&committed) {
                unreferenced.extend(
                    nar::uploaded_object_key_if_unreferenced_and_same_content_kept(
                        &st.ctx, commit, done,
                    )
                    .await,
                );
            }
            nar::delete_unreferenced_objects(&st.ctx, unreferenced).await;
            record::after_commit(&st.ctx, &group, &report).await;
            if first_batch_split {
                st.committed_parts_report = Some(merge_record_reports(
                    st.committed_parts_report.take(),
                    report.clone(),
                ));
            }
            for (reply, committed_parts_report) in replies {
                let _ = reply.send(Ok(merge_record_reports(
                    committed_parts_report,
                    report.clone(),
                )));
            }
        }
        Err(e) => {
            error!(evaluation = %group.evaluation, error = format!("{e:#}"), "Failed to save a batch of derivations. The evaluation status changes to failed.");
            record::fail_evaluation(
                &st.ctx,
                group.evaluation,
                &derivation_save_failure_user_message(&e),
            )
            .await;
            let mut replies: Vec<Reply<RecordReport>> =
                replies.into_iter().map(|(reply, _)| reply).collect();
            if first_batch_split
                && let Some(RecordWriteJob::EvaluationBatch(rest, reply)) = st.queue.pop_front()
            {
                st.committed_parts_report = None;
                st.mark_unit_finished(&derivation_store_hashes(&rest.derivations), 1);
                replies.push(reply);
            }
            let mut replies = replies.into_iter();
            let first = replies.next();
            for reply in replies {
                let _ = reply.send(Err(anyhow!("{e:#}")));
            }
            if let Some(reply) = first {
                let _ = reply.send(Err(e));
            }
        }
    }
    st.mark_unit_finished(&group_hashes, batch_count);
}

fn take_record_group_within_budget(
    (mut first, reply): (RecordBatch, Reply<RecordReport>),
    queue: &mut VecDeque<RecordWriteJob>,
    committed_parts_report: &mut Option<RecordReport>,
    budget: usize,
) -> RecordGroup {
    if first.row_count() > budget {
        let part = take_first_derivations(&mut first, budget);
        queue.push_front(RecordWriteJob::EvaluationBatch(first, reply));
        return RecordGroup {
            batch: part,
            replies: Vec::new(),
            first_batch_split: true,
        };
    }
    let mut group = RecordGroup {
        batch: first,
        replies: vec![(reply, committed_parts_report.take())],
        first_batch_split: false,
    };
    let mut index = 0;
    while let Some(RecordWriteJob::EvaluationBatch(queued, _)) = queue.get(index) {
        if (queued.evaluation, queued.task, queued.continuation)
            != (
                group.batch.evaluation,
                group.batch.task,
                group.batch.continuation,
            )
        {
            index += 1;
            continue;
        }
        if group.batch.row_count() + queued.row_count() > budget {
            break;
        }
        let Some(RecordWriteJob::EvaluationBatch(joined, reply)) = queue.remove(index) else {
            break;
        };
        group.batch.derivations.extend(joined.derivations);
        group.batch.entry_points.extend(joined.entry_points);
        group.batch.warnings.extend(joined.warnings);
        group.batch.errors.extend(joined.errors);
        group
            .batch
            .inline_drv_nar_commits
            .extend(joined.inline_drv_nar_commits);
        group.replies.push((reply, None));
    }

    group
}

fn take_first_derivations(batch: &mut RecordBatch, rows: usize) -> RecordBatch {
    let rest = batch
        .derivations
        .split_off(rows.min(batch.derivations.len()));
    let derivations = std::mem::replace(&mut batch.derivations, rest);
    let rest = batch.entry_points.split_off(rows - derivations.len());
    let entry_points = std::mem::replace(&mut batch.entry_points, rest);
    let taken_hashes: HashSet<String> = derivations
        .iter()
        .filter_map(|derivation| {
            store_path_hash(
                derivation
                    .store_path_verified_derivation_record
                    .derivation_file_store_path(),
            )
        })
        .collect();
    let (inline_drv_nar_commits, rest_commits) = std::mem::take(&mut batch.inline_drv_nar_commits)
        .into_iter()
        .partition(|commit| {
            store_path_hash(&commit.store_path).is_some_and(|hash| taken_hashes.contains(&hash))
        });
    batch.inline_drv_nar_commits = rest_commits;
    RecordBatch {
        evaluation: batch.evaluation,
        task: batch.task,
        derivations,
        entry_points,
        warnings: Vec::new(),
        errors: Vec::new(),
        continuation: batch.continuation,
        inline_drv_nar_commits,
    }
}

fn merge_record_reports(earlier: Option<RecordReport>, later: RecordReport) -> RecordReport {
    let Some(earlier) = earlier else {
        return later;
    };
    RecordReport {
        skipped: earlier.skipped || later.skipped,
        walked: earlier.walked + later.walked,
        entry_points: [earlier.entry_points, later.entry_points].concat(),
        exec_entry_points: earlier.exec_entry_points + later.exec_entry_points,
        to_probe: [earlier.to_probe, later.to_probe].concat(),
        ..later
    }
}

#[tracing::instrument(level = "debug", skip_all)]
async fn record_one(
    scoped: &DbContext,
    batch: &RecordBatch,
    upload_key_existence: &nar::UploadKeyExistence,
) -> anyhow::Result<(RecordReport, Vec<NarCommitted>)> {
    let committed = if batch.inline_drv_nar_commits.is_empty() {
        Vec::new()
    } else {
        nar::commit_batch(scoped, &batch.inline_drv_nar_commits, upload_key_existence).await?
    };
    let report = record::apply_batch(scoped, batch).await?;
    let hashes: Vec<String> = batch
        .inline_drv_nar_commits
        .iter()
        .filter_map(|commit| store_path_hash(&commit.store_path))
        .collect();
    if !hashes.is_empty() {
        queue_builds_for_stored_inputs(scoped, &hashes).await?;
    }
    Ok((report, committed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(
        evaluation: gradient_types::EvaluationId,
        task: Option<gradient_types::TaskId>,
        continuation: Option<gradient_types::ExecJobId>,
        paths: &[&str],
    ) -> RecordBatch {
        RecordBatch {
            evaluation,
            task,
            continuation,
            inline_drv_nar_commits: Vec::new(),
            entry_points: Vec::new(),
            derivations: paths
                .iter()
                .map(|path| {
                    EvaluationBatchDerivation::test_batch_entry_from_discovered_derivation(
                        gradient_wire::types::DiscoveredDerivation {
                            drv_path: (*path).to_owned(),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            warnings: paths.iter().map(|path| format!("warning {path}")).collect(),
            errors: paths.iter().map(|path| format!("error {path}")).collect(),
        }
    }

    fn reply<T>() -> Reply<T> {
        tokio::sync::oneshot::channel().0.into()
    }

    fn take_record_groups(queue: &mut VecDeque<RecordWriteJob>, budget: usize) -> Vec<RecordGroup> {
        let mut committed_parts_report = None;
        std::iter::from_fn(|| match queue.pop_front() {
            Some(RecordWriteJob::EvaluationBatch(batch, reply)) => {
                Some(take_record_group_within_budget(
                    (batch, reply),
                    queue,
                    &mut committed_parts_report,
                    budget,
                ))
            }
            Some(other) => {
                queue.push_front(other);
                None
            }
            None => None,
        })
        .collect()
    }

    fn record_groups(batches: Vec<RecordBatch>, budget: usize) -> Vec<RecordGroup> {
        let mut queue = batches
            .into_iter()
            .map(|batch| RecordWriteJob::EvaluationBatch(batch, reply()))
            .collect();
        take_record_groups(&mut queue, budget)
    }

    fn paths(batch: &RecordBatch) -> Vec<&str> {
        batch
            .derivations
            .iter()
            .map(|d| {
                d.store_path_verified_derivation_record
                    .derivation_file_store_path()
            })
            .collect()
    }

    #[test]
    fn pending_work_keeps_a_hash_until_its_last_holder_is_finished() {
        let pending = PendingWork::default();
        let held = ["h".to_owned()];

        pending.add_queued_message(&held);
        pending.add_queued_message(&held);
        pending.decrement_store_path_hash_counts(&held);
        pending.mark_finished(1);

        assert!(pending.has_hash("h"));
        assert_eq!(pending.unfinished_work_count(), 1);
        pending.decrement_store_path_hash_counts(&held);
        pending.mark_finished(1);
        assert!(!pending.has_hash("h"));
        assert_eq!(pending.unfinished_work_count(), 0);
    }

    #[test]
    fn a_record_group_stops_at_the_first_queued_item_that_is_no_batch() {
        let e1 = gradient_types::EvaluationId::now_v7();
        let mut queue = VecDeque::from([
            RecordWriteJob::EvaluationBatch(batch(e1, None, None, &["a"]), reply()),
            RecordWriteJob::EvaluationBatch(batch(e1, None, None, &["b"]), reply()),
            RecordWriteJob::NarCommit(crate::cases::nar(&format!("{:032}", 1), "n"), reply()),
            RecordWriteJob::EvaluationBatch(batch(e1, None, None, &["c"]), reply()),
        ]);

        let groups = take_record_groups(&mut queue, 5000);

        let grouped: Vec<_> = groups
            .iter()
            .map(|group| (paths(&group.batch), group.replies.len()))
            .collect();
        assert_eq!(grouped, vec![(vec!["a", "b"], 2)]);
        assert!(matches!(queue.front(), Some(RecordWriteJob::NarCommit(..))));
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn batches_of_one_evaluation_merge_in_arrival_order() {
        let (e1, e2) = (
            gradient_types::EvaluationId::now_v7(),
            gradient_types::EvaluationId::now_v7(),
        );

        let groups = record_groups(
            vec![
                batch(e1, None, None, &["a"]),
                batch(e2, None, None, &["c"]),
                batch(e1, None, None, &["b"]),
            ],
            INITIAL_ROW_BUDGET,
        );

        assert_eq!(groups.len(), 2);
        let first = &groups[0];
        assert_eq!(first.batch.evaluation, e1);
        assert_eq!(paths(&first.batch), vec!["a", "b"]);
        assert_eq!(first.batch.warnings, vec!["warning a", "warning b"]);
        assert_eq!(first.batch.errors, vec!["error a", "error b"]);
        assert_eq!(first.replies.len(), 2);
        let second = &groups[1];
        assert_eq!(second.batch.evaluation, e2);
        assert_eq!(paths(&second.batch), vec!["c"]);
        assert_eq!(second.replies.len(), 1);
    }

    #[test]
    fn known_entry_points_count_for_the_budget_and_follow_their_batch() {
        let evaluation = gradient_types::EvaluationId::now_v7();
        let with_entry_points = |full: &[&str], known: &[&str]| RecordBatch {
            entry_points: known
                .iter()
                .map(|path| gradient_wire::types::DiscoveredDerivation {
                    drv_path: (*path).to_owned(),
                    ..Default::default()
                })
                .collect(),
            ..batch(evaluation, None, None, full)
        };
        let batches = vec![
            with_entry_points(&["a"], &["b", "c", "d"]),
            with_entry_points(&[], &["e"]),
            with_entry_points(&["f"], &["g"]),
        ];

        let groups = record_groups(batches, 3);

        let grouped: Vec<_> = groups
            .iter()
            .map(|group| {
                let known: Vec<_> = group
                    .batch
                    .entry_points
                    .iter()
                    .map(|d| d.drv_path.as_str())
                    .collect();
                (paths(&group.batch), known, group.replies.len())
            })
            .collect();
        assert_eq!(
            grouped,
            vec![
                (vec!["a"], vec!["b", "c"], 0),
                (vec![], vec!["d", "e"], 2),
                (vec!["f"], vec!["g"], 1),
            ]
        );
    }

    #[test]
    fn a_different_task_or_continuation_keeps_its_own_group() {
        let evaluation = gradient_types::EvaluationId::now_v7();
        let task = Some(gradient_types::TaskId::now_v7());
        let continuation = Some(gradient_types::ExecJobId::now_v7());

        let groups = record_groups(
            vec![
                batch(evaluation, task, None, &["a"]),
                batch(evaluation, None, None, &["b"]),
                batch(evaluation, None, continuation, &["c"]),
                batch(evaluation, task, None, &["d"]),
            ],
            INITIAL_ROW_BUDGET,
        );

        let keys: Vec<_> = groups
            .iter()
            .map(|group| {
                (
                    group.batch.task,
                    group.batch.continuation,
                    paths(&group.batch),
                    group.replies.len(),
                )
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                (task, None, vec!["a", "d"], 2),
                (None, None, vec!["b"], 1),
                (None, continuation, vec!["c"], 1),
            ]
        );
    }

    #[test]
    fn a_later_batch_of_the_same_evaluation_waits_behind_one_that_does_not_fit() {
        let evaluation = gradient_types::EvaluationId::now_v7();

        let groups = record_groups(
            vec![
                batch(evaluation, None, None, &["a", "b"]),
                batch(evaluation, None, None, &["c", "d"]),
                batch(evaluation, None, None, &["e"]),
            ],
            3,
        );

        let grouped: Vec<_> = groups.iter().map(|group| paths(&group.batch)).collect();
        assert_eq!(grouped, vec![vec!["a", "b"], vec!["c", "d", "e"]]);
    }

    #[test]
    fn a_batch_over_the_budget_is_split_and_replied_to_with_its_last_part() {
        let evaluation = gradient_types::EvaluationId::now_v7();
        let drv_paths: Vec<String> = (0..5)
            .map(|i| crate::cases::store_path(&format!("{i:032}"), &format!("p{i}.drv")))
            .collect();
        let drv_paths: Vec<&str> = drv_paths.iter().map(String::as_str).collect();
        let mut oversized = batch(evaluation, None, None, &drv_paths);
        oversized.inline_drv_nar_commits = (0..5)
            .rev()
            .map(|i| crate::cases::nar(&format!("{i:032}"), &format!("p{i}.drv")))
            .collect();

        let groups = record_groups(vec![oversized], 2);

        let parts: Vec<_> = groups
            .iter()
            .map(|group| {
                let mut committed: Vec<&str> = group
                    .batch
                    .inline_drv_nar_commits
                    .iter()
                    .map(|commit| commit.store_path.as_str())
                    .collect();
                committed.sort_unstable();
                (
                    paths(&group.batch),
                    committed,
                    group.batch.warnings.len(),
                    group.replies.len(),
                    group.first_batch_split,
                )
            })
            .collect();
        assert_eq!(
            parts,
            vec![
                (drv_paths[..2].to_vec(), drv_paths[..2].to_vec(), 0, 0, true),
                (
                    drv_paths[2..4].to_vec(),
                    drv_paths[2..4].to_vec(),
                    0,
                    0,
                    true
                ),
                (
                    drv_paths[4..].to_vec(),
                    drv_paths[4..].to_vec(),
                    5,
                    1,
                    false
                ),
            ]
        );
    }

    #[test]
    fn the_reply_of_a_split_batch_sums_the_reports_of_its_parts() {
        let evaluation = gradient_types::EvaluationId::now_v7();
        let part = |walked, entry_point: DerivationId| RecordReport {
            evaluation,
            walked,
            entry_points: vec![entry_point],
            exec_entry_points: 1,
            ..Default::default()
        };
        let (first, second) = (DerivationId::now_v7(), DerivationId::now_v7());

        let merged = merge_record_reports(Some(part(3, first)), part(4, second));

        assert_eq!(
            merged,
            RecordReport {
                evaluation,
                walked: 7,
                entry_points: vec![first, second],
                exec_entry_points: 2,
                ..Default::default()
            }
        );
    }

    #[test]
    fn next_record_row_budget_follows_the_record_transaction_time() {
        let ms = Duration::from_millis;
        let cases = [
            ((500, 500, ms(1000)), 500),
            ((500, 500, ms(800)), 625),
            ((500, 500, ms(1250)), 400),
            ((500, 500, ms(50)), 1000),
            ((500, 500, ms(9000)), 250),
            ((500, 120, ms(300)), 500),
            ((500, 120, ms(1500)), 250),
            ((100, 100, ms(2000)), 100),
            ((5000, 5000, ms(10)), 5000),
        ];

        for ((current, rows, elapsed), expected) in cases {
            assert_eq!(
                next_row_budget(current, rows, elapsed),
                expected,
                "budget {current}, rows {rows}, {elapsed:?}"
            );
        }
    }
}
