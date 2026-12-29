/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use anyhow::Result;
use gradient_db::eval_costs::TaskEvalCosts;
use gradient_db::eval_shards::{self, NewShard};
use gradient_db::scheduling::assignment_record::lock_assignment_if_open;
use gradient_entity::cluster_member::{Column as CClusterMember, Entity as EClusterMember};
use gradient_entity::eval_shard::Model as MEvalShard;
use gradient_entity::eval_split::{
    Column as CEvalSplit, Entity as EEvalSplit, Model as MEvalSplit,
};
use gradient_entity::evaluation::Entity as EEvaluation;
use gradient_types::ids::{DispatchedJobId, EvalShardId, EvaluationId};
use gradient_wire::types::{
    BuildFailureKind, EvalShard, EvalShardOutcome, EvalShardSpec, FinishedShard,
};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, PaginatorTrait, QueryFilter,
    TransactionTrait,
};
use tokio::time::{Instant, sleep_until};
use tracing::{Instrument as _, debug_span, info, warn};

use super::planner::{CostIndex, ListedSet, plan_shards};
use super::split_params;
use crate::cluster::Failure;
use crate::jobs::parse_eval_job_key;
use crate::{ReportedTimeline, Scheduler};

pub const RETRY_AFTER_MS: u32 = 1000;
const MAX_SHARD_WAIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemberView {
    pub have_source: bool,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SplitView {
    pub source: Option<(String, String)>,
    pub planned: bool,
}

impl From<&MEvalSplit> for SplitView {
    fn from(split: &MEvalSplit) -> Self {
        Self {
            source: split
                .source_store_path
                .clone()
                .zip(split.fingerprint.clone()),
            planned: split.planned_at.is_some(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextStep {
    Wait,
    Source(String, String),
    Plan,
    Take,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceRecord {
    Stored,
    Skipped,
    FailPrimary(String),
}

pub fn next_step(split: &SplitView, member: &MemberView) -> NextStep {
    match (&split.source, member.have_source) {
        (None, false) => NextStep::Wait,
        (Some((store_path, fingerprint)), false) => {
            NextStep::Source(store_path.clone(), fingerprint.clone())
        }
        _ if !split.planned && member.is_primary => NextStep::Plan,
        _ if !split.planned => NextStep::Wait,
        _ => NextStep::Take,
    }
}

impl Scheduler {
    pub async fn reply_when_work_ready(
        &self,
        worker_id: &str,
        job_id: &str,
        assignment: DispatchedJobId,
        have_source: bool,
        held: &[String],
        list_unsaved_finished_shards: impl Fn() -> Vec<String>,
    ) -> Result<Option<EvalShardOutcome>> {
        let connection = self.current_worker_connection_id(worker_id);
        let request = self.waiting_requests_by_job.insert(job_id);
        let is_current = || {
            !request.was_replaced()
                && connection.is_some()
                && self.current_worker_connection_id(worker_id) == connection
        };
        let wait_ends = Instant::now() + MAX_SHARD_WAIT;
        loop {
            let unfinished = [held.to_vec(), list_unsaved_finished_shards()].concat();
            let outcome = self
                .eval_shard_request(job_id, assignment, have_source, &unfinished, &is_current)
                .instrument(debug_span!("shard_queue_poll", %job_id))
                .await?;
            let Some(outcome) = outcome else {
                return Ok((!request.was_replaced()).then(wait));
            };
            let is_waiting = matches!(outcome, EvalShardOutcome::Wait { .. });
            if !is_waiting || !held.is_empty() || Instant::now() >= wait_ends {
                return Ok(Some(outcome));
            }

            let recheck = Instant::now() + self.waiting_requests_by_job.max_recheck_wait;
            tokio::select! {
                biased;
                () = self.db.shutdown.cancelled() => return Ok(Some(outcome)),
                () = request.wakeup.notified() => {}
                () = sleep_until(recheck.min(wait_ends)) => {}
            }
        }
    }

    async fn eval_shard_request(
        &self,
        job_id: &str,
        assignment: DispatchedJobId,
        have_source: bool,
        held: &[String],
        is_current: impl Fn() -> bool,
    ) -> Result<Option<EvalShardOutcome>> {
        let txn = self.db.worker_db.begin().await?;
        if !lock_assignment_if_open(&txn, assignment).await? || !is_current() {
            return Ok(None);
        }
        let Some((split, index)) = split_of(&txn, job_id).await? else {
            info!(%job_id, "shard request from a job that is not a split evaluation member");
            return Ok(Some(EvalShardOutcome::Finished));
        };
        let evaluation_is_active = EEvaluation::find_by_id(split.evaluation)
            .one(&txn)
            .await?
            .is_some_and(|evaluation| evaluation.status.is_active());
        if !evaluation_is_active {
            info!(%job_id, evaluation = %split.evaluation, "shard request for an evaluation that has ended");
            return Ok(Some(EvalShardOutcome::Finished));
        }

        let member = MemberView {
            have_source,
            is_primary: index == 0,
        };
        match next_step(&SplitView::from(&split), &member) {
            NextStep::Wait => Ok(Some(wait())),
            NextStep::Source(store_path, fingerprint) => Ok(Some(EvalShardOutcome::Source {
                store_path,
                fingerprint,
            })),
            NextStep::Plan => Ok(Some(EvalShardOutcome::Plan)),
            NextStep::Take => {
                self.requeue_lost_shards_and_take_next_shard(
                    txn,
                    split.evaluation,
                    job_id,
                    held,
                    is_current,
                )
                .await
            }
        }
    }

    pub async fn mark_shard_done_and_insert_deferred_shards(
        &self,
        worker_id: &str,
        job_id: &str,
        finished: FinishedShard,
    ) -> Result<()> {
        if !self
            .reporting_worker_holds_job(worker_id, job_id, "finished shard")
            .await?
        {
            return Ok(());
        }
        if self
            .shards_taken_after_drop
            .has_dropped_for_shard(worker_id, job_id, &finished.id)
        {
            warn!(%worker_id, %job_id, shard = %finished.id, "The server rejected the completed shard report because the previous evaluation result of the job disappeared. The shard went back into the queue.");
            return Ok(());
        }
        let deferred = if finished.deferred.is_empty() {
            Vec::new()
        } else {
            let Some((split, _)) = split_of(&self.db.worker_db, job_id).await? else {
                return Ok(());
            };
            self.planned_shards(&split, finished.deferred).await?
        };
        let txn = self.db.worker_db.begin().await?;
        finish(&txn, job_id, &finished.id, deferred).await?;
        txn.commit().await?;
        if let Some((evaluation, _)) = parse_eval_job_key(job_id) {
            self.waiting_requests_by_job.wake_for_evaluation(evaluation);
        }

        Ok(())
    }

    async fn requeue_lost_shards_and_take_next_shard(
        &self,
        txn: DatabaseTransaction,
        evaluation: EvaluationId,
        job_id: &str,
        held: &[String],
        is_current: impl Fn() -> bool,
    ) -> Result<Option<EvalShardOutcome>> {
        let held: Vec<EvalShardId> = held.iter().filter_map(|id| id.parse().ok()).collect();
        let own = eval_shards::requeue_shards_of(&txn, evaluation, job_id, &held).await?;
        let unassigned =
            eval_shards::requeue_running_shards_whose_job_has_no_open_assignment(&txn, evaluation)
                .await?;
        let failed = [own.failed, unassigned.failed].concat();

        let outcome = match eval_shards::take_shard(&txn, evaluation, job_id).await? {
            Some(shard) => EvalShardOutcome::Shard(given_shard(&txn, shard).await?),
            None if eval_shards::has_open_shards(&txn, evaluation).await? => wait(),
            None => EvalShardOutcome::Finished,
        };
        if !is_current() {
            return Ok(None);
        }
        txn.commit().await?;
        if own.any_requeued || unassigned.any_requeued || !failed.is_empty() {
            self.waiting_requests_by_job.wake_for_evaluation(evaluation);
        }
        if let EvalShardOutcome::Shard(shard) = &outcome {
            self.shards_taken_after_drop
                .record_taken_shard(job_id, &shard.id);
        }
        self.record_failed_shards(job_id, &failed).await;

        Ok(Some(outcome))
    }

    pub async fn eval_source_ready(
        &self,
        worker_id: &str,
        job_id: &str,
        store_path: String,
        fingerprint: String,
    ) -> Result<()> {
        let recorded = self
            .record_eval_source(job_id, store_path, fingerprint)
            .await?;
        if let SourceRecord::FailPrimary(error) = recorded {
            self.fail_split_primary(worker_id, job_id, &error).await?;
        }

        Ok(())
    }

    pub async fn record_eval_source(
        &self,
        job_id: &str,
        store_path: String,
        fingerprint: String,
    ) -> Result<SourceRecord> {
        let Some((split, 0)) = split_of(&self.db.worker_db, job_id).await? else {
            warn!(%job_id, "eval source report from a job that is not a split primary");
            return Ok(SourceRecord::Skipped);
        };

        let stored = EEvalSplit::update_many()
            .col_expr(CEvalSplit::SourceStorePath, Expr::value(store_path))
            .col_expr(CEvalSplit::Fingerprint, Expr::value(fingerprint))
            .filter(CEvalSplit::Evaluation.eq(split.evaluation))
            .exec(&self.db.worker_db)
            .await;
        let Err(e) = stored else {
            self.waiting_requests_by_job
                .wake_for_evaluation(split.evaluation);
            return Ok(SourceRecord::Stored);
        };
        if split.planned_at.is_some() {
            warn!(%job_id, error = %e, "storing the source of a planned split evaluation failed");
            return Ok(SourceRecord::Skipped);
        }

        Ok(SourceRecord::FailPrimary(format!(
            "storing the split evaluation source failed: {e}"
        )))
    }

    async fn fail_split_primary(&self, worker_id: &str, job_id: &str, error: &str) -> Result<()> {
        warn!(%job_id, %error, "failing the split primary so the attempt retries");
        if let Some((_, assignment)) = self
            .get_job_and_assignment_id_for_reporting_worker(worker_id, job_id, "evaluation source")
            .await?
        {
            let failure = Failure {
                error: error.to_owned(),
                kind: BuildFailureKind::Transient,
                missing_paths: Vec::new(),
            };
            let report = ReportedTimeline::received(Vec::new(), 0);
            self.handle_job_failed(worker_id, job_id, assignment, failure, None, report)
                .await?;
        }
        self.abort_job(worker_id, job_id.to_owned(), error.to_owned())
            .await;

        Ok(())
    }

    pub async fn record_eval_plan(&self, job_id: &str, specs: Vec<EvalShardSpec>) -> Result<()> {
        let Some((split, 0)) = split_of(&self.db.worker_db, job_id).await? else {
            warn!(%job_id, "shard plan from a job that is not a split primary");
            return Ok(());
        };

        let shards = self.planned_shards(&split, specs).await?;
        let txn = self.db.worker_db.begin().await?;
        let first_plan = mark_planned(&txn, split.evaluation).await?;
        if self.cluster.book.is_resolving_job(job_id).await {
            warn!(%job_id, "The server ignored the shard plan because the job attempt is closed.");
            return Ok(());
        }
        if first_plan {
            eval_shards::insert_shards(&txn, split.evaluation, &shards, None).await?;
        }
        txn.commit().await?;
        self.waiting_requests_by_job
            .wake_for_evaluation(split.evaluation);

        Ok(())
    }

    async fn planned_shards(
        &self,
        split: &MEvalSplit,
        specs: Vec<EvalShardSpec>,
    ) -> Result<Vec<NewShard>> {
        let db = &self.db.worker_db;
        let members = EClusterMember::find()
            .filter(CClusterMember::ClusterJob.eq(split.cluster_job))
            .count(db)
            .await?;
        let costs = match gradient_db::evaluations::task_of(db, split.evaluation).await? {
            Some(task) => gradient_db::eval_costs::load_eval_costs(db, task).await?,
            None => Default::default(),
        };

        Ok(packed(&costs, usize::try_from(members).unwrap_or(1), specs))
    }
}

pub(crate) async fn split_of<C: ConnectionTrait>(
    db: &C,
    job_id: &str,
) -> Result<Option<(MEvalSplit, u16)>> {
    let Some((evaluation, index)) = parse_eval_job_key(job_id) else {
        return Ok(None);
    };
    let split = EEvalSplit::find_by_id(evaluation).one(db).await?;

    Ok(split.map(|split| (split, index)))
}

async fn given_shard(txn: &DatabaseTransaction, shard: MEvalShard) -> Result<EvalShard> {
    let drv_paths = if shard.attempts > 0 {
        eval_shards::shard_drv_paths(
            txn,
            shard.evaluation,
            &shard.pattern,
            shard.children.as_deref(),
        )
        .await?
    } else {
        Vec::new()
    };

    Ok(EvalShard {
        id: shard.id.to_string(),
        pattern: shard.pattern,
        children: shard.children,
        drv_paths,
    })
}

fn wait() -> EvalShardOutcome {
    EvalShardOutcome::Wait {
        retry_after_ms: RETRY_AFTER_MS,
    }
}

async fn finish(
    txn: &DatabaseTransaction,
    job_id: &str,
    id: &str,
    deferred: Vec<NewShard>,
) -> Result<()> {
    let (Some((evaluation, _)), Ok(shard)) =
        (parse_eval_job_key(job_id), id.parse::<EvalShardId>())
    else {
        warn!(%job_id, %id, "finished shard with an unparsable id");
        return Ok(());
    };

    if !eval_shards::finish_shard(txn, evaluation, shard, job_id, &deferred).await? {
        warn!(%job_id, %shard, "finished shard is not running for this job");
    }

    Ok(())
}

fn packed(costs: &TaskEvalCosts, members: usize, specs: Vec<EvalShardSpec>) -> Vec<NewShard> {
    PlanInput::from(specs).shards(costs, members.max(1))
}

fn new_shard(spec: EvalShardSpec) -> NewShard {
    NewShard {
        pattern: spec.pattern,
        children: spec.children,
        predicted_ms: 0.0,
    }
}

async fn mark_planned<C: ConnectionTrait>(db: &C, evaluation: EvaluationId) -> Result<bool> {
    let marked = EEvalSplit::update_many()
        .col_expr(CEvalSplit::PlannedAt, Expr::value(gradient_types::now()))
        .filter(CEvalSplit::Evaluation.eq(evaluation))
        .filter(CEvalSplit::PlannedAt.is_null())
        .exec(db)
        .await?;

    Ok(marked.rows_affected == 1)
}

struct PlanInput {
    listed: Vec<(String, ListedSet)>,
    whole: Vec<NewShard>,
}

impl From<Vec<EvalShardSpec>> for PlanInput {
    fn from(specs: Vec<EvalShardSpec>) -> Self {
        let mut children: HashMap<String, (Vec<String>, BTreeSet<String>)> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        let mut whole = Vec::new();
        for spec in specs {
            let Some(names) = spec.children.clone() else {
                whole.push(new_shard(spec));
                continue;
            };

            let (_, listed) = children.entry(spec.pattern.clone()).or_insert_with(|| {
                order.push(spec.pattern.clone());
                (spec.set, BTreeSet::new())
            });
            listed.extend(names);
        }

        let listed = order
            .into_iter()
            .map(|pattern| {
                let (path, names) = children.remove(&pattern).unwrap_or_default();
                let set = ListedSet {
                    path,
                    children: names.into_iter().collect(),
                };
                (pattern, set)
            })
            .collect();

        Self { listed, whole }
    }
}

impl PlanInput {
    fn shards(self, costs: &TaskEvalCosts, members: usize) -> Vec<NewShard> {
        let params = split_params(members);
        let index = CostIndex::new(costs);
        let mut groups: Vec<(f64, Vec<NewShard>)> = self
            .listed
            .into_iter()
            .map(|(pattern, set)| {
                let planned = plan_shards(&index, std::slice::from_ref(&set), members, &params);
                let total_ms = planned.iter().map(|shard| shard.predicted_ms).sum();
                let shards = planned
                    .into_iter()
                    .map(|shard| NewShard {
                        pattern: pattern.clone(),
                        children: Some(shard.children),
                        predicted_ms: shard.predicted_ms,
                    })
                    .collect();
                (total_ms, shards)
            })
            .collect();
        groups.sort_by(|a, b| b.0.total_cmp(&a.0));

        groups
            .into_iter()
            .flat_map(|(_, shards)| shards)
            .chain(self.whole)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::cluster_job::ClusterJobStatus;
    use gradient_entity::eval_shard::{EvalShardState, Model as MEvalShard};
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::mock::mock_db;
    use gradient_fixtures::shape::shape;
    use gradient_test_support::state::TestState;
    use gradient_types::ids::{ClusterJobId, WorkerConnectionId};
    use sea_orm::DatabaseConnection;
    use std::collections::BTreeMap;

    fn scheduler(db: DatabaseConnection) -> Scheduler {
        Scheduler::new(TestState::new().worker_db(db).build())
    }

    fn open_assignment() -> [Vec<BTreeMap<&'static str, sea_orm::Value>>; 1] {
        let id = sea_orm::Value::Uuid(Some(DispatchedJobId::now_v7().into_inner()));
        [vec![BTreeMap::from([("id", id)])]]
    }

    fn split(evaluation: EvaluationId, source: bool, planned: bool) -> MEvalSplit {
        MEvalSplit {
            evaluation,
            cluster_job: ClusterJobId::now_v7(),
            source_store_path: source
                .then(|| "/nix/store/y1ik7kq0aix92zgaf988pnjwxxsfax4n-source".into()),
            fingerprint: source.then(|| "fp".into()),
            planned_at: planned.then(gradient_types::now),
        }
    }

    fn evaluation_with_status(
        id: EvaluationId,
        status: gradient_entity::evaluation::EvaluationStatus,
    ) -> gradient_entity::evaluation::Model {
        gradient_entity::evaluation::Model {
            id,
            status,
            ..Default::default()
        }
    }

    fn evaluating(id: EvaluationId) -> gradient_entity::evaluation::Model {
        evaluation_with_status(
            id,
            gradient_entity::evaluation::EvaluationStatus::EvaluatingDerivation,
        )
    }

    #[tokio::test]
    async fn member_of_failed_evaluation_gets_finished_reply_instead_of_next_shard() {
        let evaluation = EvaluationId::now_v7();
        let db = mock_db()
            .append_query_results(open_assignment())
            .append_query_results([vec![split(evaluation, true, true)]])
            .append_query_results([vec![evaluation_with_status(
                evaluation,
                gradient_entity::evaluation::EvaluationStatus::Failed,
            )]])
            .into_connection();

        let outcome = scheduler(db)
            .eval_shard_request(
                &format!("eval:{evaluation}:1"),
                DispatchedJobId::now_v7(),
                true,
                &[],
                || true,
            )
            .await
            .expect("reply");

        assert_eq!(outcome, Some(EvalShardOutcome::Finished));
    }

    #[test]
    fn the_next_step_follows_source_and_plan() {
        let source = Some(("/nix/store/s".to_owned(), "fp".to_owned()));
        let companion = |have_source| MemberView {
            have_source,
            is_primary: false,
        };
        let primary = MemberView {
            have_source: true,
            is_primary: true,
        };
        let view = |source: Option<(String, String)>, planned| SplitView { source, planned };

        let rows = [
            (view(None, false), companion(false), NextStep::Wait),
            (
                view(source.clone(), false),
                companion(false),
                NextStep::Source("/nix/store/s".into(), "fp".into()),
            ),
            (view(source.clone(), false), primary, NextStep::Plan),
            (view(source.clone(), false), companion(true), NextStep::Wait),
            (view(source, true), companion(true), NextStep::Take),
        ];
        for (split, member, expected) in rows {
            assert_eq!(next_step(&split, &member), expected, "{split:?} {member:?}");
        }
    }

    async fn record_with_a_failing_store(planned: bool) -> SourceRecord {
        let evaluation = EvaluationId::now_v7();
        let db = mock_db()
            .append_query_results([vec![split(evaluation, false, planned)]])
            .append_exec_errors([sea_orm::DbErr::Custom("connection reset".into())])
            .into_connection();

        scheduler(db)
            .record_eval_source(
                &format!("eval:{evaluation}:0"),
                "/nix/store/hp2qck8z9dvkm59ilarq57kc0bppc065-source".into(),
                "fp".into(),
            )
            .await
            .expect("recorded")
    }

    #[tokio::test]
    async fn a_failed_source_store_fails_the_unplanned_primary() {
        let SourceRecord::FailPrimary(error) = record_with_a_failing_store(false).await else {
            panic!("an unplanned primary must fail");
        };

        assert!(error.contains("connection reset"), "{error}");
    }

    #[tokio::test]
    async fn a_planned_primary_is_not_failed_for_its_source() {
        assert_eq!(
            record_with_a_failing_store(true).await,
            SourceRecord::Skipped
        );
    }

    #[tokio::test]
    async fn a_companion_waits_until_the_plan_is_in() {
        let evaluation = EvaluationId::now_v7();
        let db = mock_db()
            .append_query_results(open_assignment())
            .append_query_results([vec![split(evaluation, true, false)]])
            .append_query_results([vec![evaluating(evaluation)]])
            .into_connection();
        let scheduler = scheduler(db);

        let outcome = scheduler
            .eval_shard_request(
                &format!("eval:{evaluation}:1"),
                DispatchedJobId::now_v7(),
                true,
                &[],
                || true,
            )
            .await
            .expect("reply");

        assert_eq!(
            outcome,
            Some(EvalShardOutcome::Wait {
                retry_after_ms: RETRY_AFTER_MS
            })
        );
    }

    struct SplitWithOneShard {
        db: TestDatabase,
        scheduler: Scheduler,
        job: String,
        assignment: DispatchedJobId,
    }

    impl SplitWithOneShard {
        async fn new() -> Self {
            let (evaluation, cluster) = (EvaluationId::now_v7(), ClusterJobId::now_v7());
            let job = crate::jobs::eval_job_key(evaluation, 1);
            let now = gradient_types::now();
            let db = shape()
                .evaluation(evaluation)
                .eval_assignment()
                .assignment_option(|a| a.job_id = Some(job.clone()))
                .cluster(cluster, false, 2, ClusterJobStatus::Running, 1, now)
                .eval_split_of(cluster)
                .into_database()
                .await;
            db.execute("UPDATE evaluation SET status = 1").await;
            db.execute(
                "UPDATE eval_split SET source_store_path = '/nix/store/s', fingerprint = 'f', planned_at = now()",
            )
            .await;
            let shard = NewShard {
                pattern: "packages.*".into(),
                ..Default::default()
            };
            eval_shards::insert_shards(&db.connection(), evaluation, &[shard], None)
                .await
                .expect("planned shard");
            let assignment = db.rows::<gradient_entity::dispatched_job::Entity>().await[0].id;
            let scheduler = scheduler(db.connection());
            scheduler
                .worker_connection_ids
                .lock()
                .insert("w1".into(), WorkerConnectionId::now_v7());

            Self {
                scheduler,
                db,
                job,
                assignment,
            }
        }

        async fn ask(
            &self,
            held: &[String],
            is_current: impl Fn() -> bool,
        ) -> Option<EvalShardOutcome> {
            self.scheduler
                .eval_shard_request(&self.job, self.assignment, true, held, is_current)
                .await
                .expect("reply")
        }

        async fn shard_states(&self) -> Vec<(EvalShardState, i16)> {
            let rows = self.db.rows::<gradient_entity::eval_shard::Entity>().await;
            rows.iter().map(|row| (row.state, row.attempts)).collect()
        }
    }

    #[tokio::test]
    async fn a_queued_finish_keeps_the_unlisted_shard_running_until_applied() {
        let split = SplitWithOneShard::new().await;

        let Some(EvalShardOutcome::Shard(taken)) = split.ask(&[], || true).await else {
            panic!("Scheduled shards receive assignments.");
        };
        assert_eq!(
            split.ask(std::slice::from_ref(&taken.id), || true).await,
            Some(wait()),
            "The job replies Wait until the reported finish is applied."
        );
        assert_eq!(
            split.shard_states().await,
            [(EvalShardState::Running, 0)],
            "Shards with a completion report in the queue never return to the queue."
        );

        let txn = split.db.connection().begin().await.expect("begin");
        finish(&txn, &split.job, &taken.id, Vec::new())
            .await
            .expect("finish");
        txn.commit().await.expect("commit");
        assert_eq!(
            split.ask(&[], || true).await,
            Some(EvalShardOutcome::Finished)
        );
        split.db.finish().await;
    }

    #[tokio::test]
    async fn a_request_with_a_closed_assignment_takes_no_shard() {
        let split = SplitWithOneShard::new().await;
        split
            .db
            .execute("UPDATE dispatched_job SET finished_at = now(), outcome = 0")
            .await;

        assert_eq!(split.ask(&[], || true).await, None);
        assert_eq!(split.shard_states().await, [(EvalShardState::Queued, 0)]);
        split.db.finish().await;
    }

    #[tokio::test]
    async fn a_request_replaced_during_the_take_returns_its_shard() {
        let split = SplitWithOneShard::new().await;
        let checks = std::cell::Cell::new(0);
        let current_only_before_the_take = || checks.replace(checks.get() + 1) == 0;

        assert_eq!(split.ask(&[], current_only_before_the_take).await, None);
        assert_eq!(split.shard_states().await, [(EvalShardState::Queued, 0)]);
        split.db.finish().await;
    }

    #[tokio::test]
    async fn a_request_without_a_worker_connection_takes_no_shard() {
        let split = SplitWithOneShard::new().await;
        split.scheduler.worker_connection_ids.lock().clear();

        let reply = split
            .scheduler
            .reply_when_work_ready("w1", &split.job, split.assignment, true, &[], Vec::new)
            .await
            .expect("reply");

        assert_eq!(reply, Some(wait()));
        assert_eq!(split.shard_states().await, [(EvalShardState::Queued, 0)]);
        split.db.finish().await;
    }

    #[tokio::test]
    async fn a_shard_that_goes_back_into_the_queue_wakes_the_waiting_members() {
        let split = SplitWithOneShard::new().await;
        let (evaluation, _) = parse_eval_job_key(&split.job).expect("a job key");
        split.ask(&[], || true).await;
        let other_member = split
            .scheduler
            .waiting_requests_by_job
            .insert(&crate::jobs::eval_job_key(evaluation, 2));

        split.ask(&[], || true).await;

        assert_eq!(split.shard_states().await, [(EvalShardState::Running, 1)]);
        tokio::time::timeout(Duration::from_secs(1), other_member.wakeup.notified())
            .await
            .expect("the other member is awake");
        split.db.finish().await;
    }

    #[tokio::test]
    async fn a_server_shutdown_ends_the_wait_of_a_request() {
        let mut split = SplitWithOneShard::new().await;
        split
            .db
            .execute("UPDATE eval_split SET planned_at = NULL")
            .await;
        split.scheduler.waiting_requests_by_job.max_recheck_wait = Duration::from_secs(3600);

        let request = split.scheduler.reply_when_work_ready(
            "w1",
            &split.job,
            split.assignment,
            true,
            &[],
            Vec::new,
        );
        let shutdown = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            split.scheduler.db.shutdown.cancel();
        };
        let (reply, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(request, shutdown)
        })
        .await
        .expect("the shutdown ends the wait");

        assert_eq!(reply.expect("reply"), Some(wait()));
        split.db.finish().await;
    }

    #[test]
    fn a_deferred_set_is_packed_into_shards_for_every_member() {
        let names: Vec<String> = (0..400).map(|i| format!("p{i}")).collect();
        let costs = TaskEvalCosts {
            sets: vec![],
            subtrees: names
                .iter()
                .map(|name| gradient_db::eval_costs::SubtreeCost {
                    path: vec!["hydraJobs".into(), "python".into(), name.clone()],
                    attrs: 1.0,
                    ms_per_attr: 1000.0,
                })
                .collect(),
            ..Default::default()
        };
        let deferred = EvalShardSpec {
            set: vec!["hydraJobs".into(), "python".into()],
            pattern: "hydraJobs.python.*".into(),
            children: Some(names),
        };

        let shards = packed(&costs, 4, vec![deferred]);

        assert!(shards.len() >= 8, "{}", shards.len());
        assert!(
            shards
                .iter()
                .all(|shard| shard.pattern == "hydraJobs.python.*")
        );
        assert_eq!(
            shards
                .iter()
                .map(|shard| shard.children.as_ref().map_or(0, Vec::len))
                .sum::<usize>(),
            400
        );
    }

    #[test]
    fn patterns_under_the_same_set_are_packed_apart() {
        let hosts: Vec<String> = (0..40).map(|i| format!("host{i}")).collect();
        let spec = |pattern: &str| EvalShardSpec {
            set: vec!["nixosConfigurations".into()],
            pattern: pattern.into(),
            children: Some(hosts.clone()),
        };
        let toplevel = "nixosConfigurations.*.config.system.build.toplevel";
        let runner = "nixosConfigurations.*.config.microvm.declaredRunner";

        let shards = packed(
            &TaskEvalCosts::default(),
            2,
            vec![spec(toplevel), spec(runner)],
        );

        for pattern in [toplevel, runner] {
            let mut children: Vec<String> = shards
                .iter()
                .filter(|shard| shard.pattern == pattern)
                .flat_map(|shard| shard.children.clone().unwrap_or_default())
                .collect();
            children.sort_by_key(|host| host[4..].parse::<u32>().unwrap_or_default());
            assert_eq!(children, hosts, "{pattern}");
        }
        assert!(
            shards
                .iter()
                .all(|shard| shard.children.as_ref().is_some_and(|c| c.len() > 1)),
            "hosts are packed together: {shards:?}"
        );
    }

    #[tokio::test]
    async fn member_with_all_shards_done_gets_finished_reply() {
        let evaluation = EvaluationId::now_v7();
        let job = format!("eval:{evaluation}:1");
        let db = mock_db()
            .append_query_results(open_assignment())
            .append_query_results([vec![split(evaluation, true, true)]])
            .append_query_results([vec![evaluating(evaluation)]])
            .append_query_results([Vec::<MEvalShard>::new()])
            .append_query_results([Vec::<MEvalShard>::new()])
            .append_query_results([Vec::<MEvalShard>::new()])
            .append_query_results([Vec::<MEvalShard>::new()])
            .append_query_results([Vec::<MEvalShard>::new()])
            .append_query_results([Vec::<BTreeMap<&str, sea_orm::Value>>::new()])
            .into_connection();
        let scheduler = scheduler(db);

        let outcome = scheduler
            .eval_shard_request(&job, DispatchedJobId::now_v7(), true, &[], || true)
            .await
            .expect("reply");

        assert_eq!(outcome, Some(EvalShardOutcome::Finished));
    }
}
