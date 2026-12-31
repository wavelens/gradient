/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use anyhow::Result;
use chrono::TimeDelta;
use gradient_db::eval_costs::{self, TaskEvalCosts, load_eval_costs};
use gradient_entity::cluster_job::{ClusterJobStatus, Entity as EClusterJob, Model as MClusterJob};
use gradient_entity::cluster_member::{
    ActiveModel as AClusterMember, Entity as EClusterMember, Model as MClusterMember,
};
use gradient_entity::dispatched_job::{
    Column as CDispatchedJob, DispatchedJobKind, Entity as EDispatchedJob,
};
use gradient_entity::eval_split::{Entity as EEvalSplit, Model as MEvalSplit};
use gradient_entity::evaluation::EvaluationKind;
use gradient_types::ids::{
    ClusterJobId, ClusterMemberId, DispatchedJobId, EvaluationId, ServerInstanceId, TaskId,
};
use gradient_types::{CTask, ETask, MEvaluation};
use gradient_util::sync::Mutex;
use gradient_wire::types::{SPLIT_COMPANION_ROLE, SPLIT_PRIMARY_ROLE};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, IntoActiveModel, QueryFilter,
    QuerySelect, TransactionTrait,
};
use tracing::{info, warn};

use super::planner::{WorkerCountChoice, choose_worker_count};
use super::split_params;
use crate::Scheduler;
use crate::cluster::{Slot, SlotKind};

pub const MAX_SPLIT_MEMBERS: usize = 4;
pub const SPLIT_RETRY_BUDGET: i32 = 2;
const MIN_SPLIT_WORKER_WAIT_MS: f64 = 5_000.0;
const MAX_SPLIT_WORKER_WAIT_MS: f64 = 30_000.0;

#[derive(Clone, Debug, Default)]
pub struct SplitDecisions(Arc<Mutex<HashSet<EvaluationId>>>);

impl SplitDecisions {
    pub fn has_final_split_decision(&self, evaluation: EvaluationId) -> bool {
        self.0.lock().contains(&evaluation)
    }

    pub fn record_final_split_decision(&self, evaluation: EvaluationId) {
        self.0.lock().insert(evaluation);
    }

    pub fn keep_only(&self, queued: &HashSet<EvaluationId>) {
        self.0
            .lock()
            .retain(|evaluation| queued.contains(evaluation));
    }
}

pub fn split_seats(slots: &[Slot]) -> usize {
    let workers: BTreeSet<&str> = slots
        .iter()
        .filter(|slot| {
            slot.kind == SlotKind::Eval
                && !slot.caps.capabilities.federate
                && slot.caps.proxy_worker_id.is_none()
        })
        .map(|slot| slot.worker.as_str())
        .collect();

    workers.len().min(MAX_SPLIT_MEMBERS)
}

impl Scheduler {
    pub async fn decide_split(&self, evaluation: &MEvaluation) -> Result<Option<ClusterJobId>> {
        if self.split_decisions.has_final_split_decision(evaluation.id) {
            return Ok(None);
        }

        let splittable_task = evaluation
            .task
            .filter(|_| evaluation.kind != EvaluationKind::Sbom);
        let Some(task) = splittable_task else {
            self.split_decisions
                .record_final_split_decision(evaluation.id);
            return Ok(None);
        };
        if !opted_in(&self.db.worker_db, task).await? {
            self.split_decisions
                .record_final_split_decision(evaluation.id);
            return Ok(None);
        }

        let seats = split_seats(&self.cluster_snapshot().await.slots);
        if seats < 2 {
            info!(evaluation_id = %evaluation.id, seats, "evaluation kept on one worker: too few free seats");
            return Ok(None);
        }

        let (costs, choice) =
            load_costs_and_choose_worker_count(&self.db.worker_db, task, seats).await?;
        if choice.members < 2 {
            self.split_decisions
                .record_final_split_decision(evaluation.id);
            record_worker_count_choice(&self.db.worker_db, task, seats, &choice).await;
            let message = if choice.single_worker_lower_median_ms.is_none() {
                "evaluation kept on one worker: the time of this task on one worker is not known yet"
            } else if choice.tries_slower_way {
                "evaluation kept on one worker: another measurement of the time on one worker"
            } else {
                "evaluation kept on one worker: a split is not predicted to be faster"
            };
            info!(
                evaluation_id = %evaluation.id,
                seats,
                cost_sets = costs.sets.len(),
                cost_subtrees = costs.subtrees.len(),
                single_worker_lower_median_ms = choice.single_worker_lower_median_ms,
                split_eval_ms = choice.split_eval_ms,
                "{message}"
            );
            return Ok(None);
        }

        let created = create_split(
            &self.db.worker_db,
            self.db.server_instance_id,
            evaluation.id,
            &choice,
            min_free_ram_mb(&costs),
        )
        .await?;
        self.split_decisions
            .record_final_split_decision(evaluation.id);
        if let Some(cluster) = created {
            record_worker_count_choice(&self.db.worker_db, task, seats, &choice).await;
            info!(
                evaluation_id = %evaluation.id,
                %cluster,
                members = choice.members,
                tries_slower_way = choice.tries_slower_way,
                single_worker_lower_median_ms = choice.single_worker_lower_median_ms,
                split_eval_ms = choice.split_eval_ms,
                "evaluation split into a cluster job"
            );
        }

        Ok(created)
    }
}

async fn load_costs_and_choose_worker_count<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    seats: usize,
) -> Result<(TaskEvalCosts, WorkerCountChoice)> {
    let costs = load_eval_costs(db, task).await?;
    let choice = choose_worker_count(&costs, &split_params(seats));

    Ok((costs, choice))
}

async fn record_worker_count_choice<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    seats: usize,
    choice: &WorkerCountChoice,
) {
    let saved: Result<()> = async {
        let (seats, members) = (i16::try_from(seats)?, i16::try_from(choice.members)?);
        let other = if members == 1 { seats } else { 1 };
        eval_costs::record_worker_count_choice(db, task, members, other).await?;
        Ok(())
    }
    .await;
    if let Err(error) = saved {
        warn!(
            %task,
            error = %format!("{error:#}"),
            "Failed to save the worker count selected for this evaluation. The next evaluation of this task can select the same count again."
        );
    }
}

async fn opted_in<C: ConnectionTrait>(db: &C, task: TaskId) -> Result<bool> {
    let opted_in = ETask::find_by_id(task)
        .select_only()
        .column(CTask::MultiNodeEvaluation)
        .into_tuple::<bool>()
        .one(db)
        .await?;

    Ok(opted_in.unwrap_or(false))
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the value is clamped to the i32 range first"
)]
fn min_free_ram_mb(costs: &TaskEvalCosts) -> Option<i32> {
    costs
        .sets
        .iter()
        .map(|set| set.max_peak_rss_mb)
        .reduce(f64::max)
        .map(|mb| mb.ceil().clamp(0.0, f64::from(i32::MAX)) as i32)
}

pub async fn create_split<C>(
    db: &C,
    creator: ServerInstanceId,
    evaluation: EvaluationId,
    choice: &WorkerCountChoice,
    min_free_ram_mb: Option<i32>,
) -> Result<Option<ClusterJobId>>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    if is_dispatched(&txn, evaluation).await? {
        txn.rollback().await?;
        return Ok(None);
    }

    let cluster = cluster_row(creator, worker_wait_timeout(choice));
    let id = cluster.id;
    EClusterJob::insert(cluster.into_active_model())
        .exec_without_returning(&txn)
        .await?;
    EClusterMember::insert_many(member_rows(
        id,
        evaluation,
        choice.members,
        min_free_ram_mb,
    )?)
    .exec_without_returning(&txn)
    .await?;
    let split = MEvalSplit {
        evaluation,
        cluster_job: id,
        worker_count: Some(i16::try_from(choice.members)?),
        ..Default::default()
    };
    EEvalSplit::insert(split.into_active_model())
        .exec_without_returning(&txn)
        .await?;
    txn.commit().await?;

    Ok(Some(id))
}

async fn is_dispatched(txn: &DatabaseTransaction, evaluation: EvaluationId) -> Result<bool> {
    let open = EDispatchedJob::find()
        .select_only()
        .column(CDispatchedJob::Id)
        .filter(CDispatchedJob::EvaluationId.eq(evaluation))
        .filter(CDispatchedJob::Kind.eq(DispatchedJobKind::Eval))
        .filter(CDispatchedJob::FinishedAt.is_null())
        .into_tuple::<DispatchedJobId>()
        .one(txn)
        .await?;

    Ok(open.is_some())
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the value is clamped to 5 to 30 seconds first"
)]
fn worker_wait_timeout(choice: &WorkerCountChoice) -> TimeDelta {
    let gain_ms =
        choice.single_worker_lower_median_ms.unwrap_or(0.0) - choice.split_eval_ms.unwrap_or(0.0);

    TimeDelta::milliseconds(
        gain_ms.clamp(MIN_SPLIT_WORKER_WAIT_MS, MAX_SPLIT_WORKER_WAIT_MS) as i64,
    )
}

fn cluster_row(creator: ServerInstanceId, wait: TimeDelta) -> MClusterJob {
    let now = gradient_types::now();

    MClusterJob {
        id: ClusterJobId::now_v7(),
        status: ClusterJobStatus::Queued,
        retry_budget: SPLIT_RETRY_BUDGET,
        created_at: now,
        updated_at: now,
        dissolve_after: Some(now + wait),
        creator_server_instance: Some(creator),
        ..Default::default()
    }
}

fn member_rows(
    cluster: ClusterJobId,
    evaluation: EvaluationId,
    members: usize,
    min_free_ram_mb: Option<i32>,
) -> Result<Vec<AClusterMember>> {
    (0..members)
        .map(|index| {
            let role = if index == 0 {
                SPLIT_PRIMARY_ROLE
            } else {
                SPLIT_COMPANION_ROLE
            };
            let member = MClusterMember {
                id: ClusterMemberId::now_v7(),
                cluster_job: cluster,
                evaluation: Some(evaluation),
                role: role.to_owned(),
                primary: index == 0,
                eval_index: Some(i16::try_from(index)?),
                min_free_ram_mb,
                ..Default::default()
            };

            Ok(member.into_active_model())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_db::eval_costs::{SetCost, SubtreeCost, WorkerCountSample};
    use gradient_db::eval_reports::{fold_eval_reports, stage_eval_report};
    use gradient_db::scheduling::cluster::dissolve_unplaced_clusters;
    use gradient_entity::eval_shard::{Entity as EEvalShard, EvalShardState, Model as MEvalShard};
    use gradient_fixtures::mock::{all_statements, mock_db};
    use gradient_pool::WorkerCaps;
    use gradient_types::ids::EvalShardId;
    use gradient_wire::types::{
        EvalSetCost, EvalStatsReport, EvalSubtreeCost, GradientCapabilities,
    };
    use std::collections::BTreeMap;

    fn slot(worker: &str, kind: SlotKind, federate: bool) -> Slot {
        Slot {
            worker: worker.into(),
            kind,
            zone: None,
            caps: WorkerCaps {
                capabilities: GradientCapabilities {
                    eval: true,
                    federate,
                    ..Default::default()
                },
                ..Default::default()
            },
            authorized: gradient_pool::ProjectAccess::AllProjects,
        }
    }

    fn large_flake() -> TaskEvalCosts {
        let set = vec!["legacyPackages".to_owned(), "x86_64-linux".to_owned()];
        TaskEvalCosts {
            sets: vec![SetCost {
                path: set.clone(),
                startup_ms: Some(3000.0),
                peak_rss_mb: 2048.0,
                max_peak_rss_mb: 2048.0,
            }],
            subtrees: (0..400)
                .map(|index| SubtreeCost {
                    path: [set.clone(), vec![format!("p{index}")]].concat(),
                    attrs: 1.0,
                    ms_per_attr: 1000.0,
                })
                .collect(),
            last_times_by_worker_count: BTreeMap::from([(
                1,
                WorkerCountSample {
                    recent_eval_ms: vec![103_000.0],
                    ..Default::default()
                },
            )]),
        }
    }

    #[test]
    fn no_split_without_history_or_with_one_idle_worker() {
        let members =
            |costs: &TaskEvalCosts, seats| choose_worker_count(costs, &split_params(seats)).members;

        assert_eq!(members(&TaskEvalCosts::default(), 4), 1);
        assert_eq!(members(&large_flake(), 1), 1);
        assert_eq!(members(&large_flake(), 4), 4);
    }

    struct EvaluatedTask {
        db: gradient_fixtures::database::TestDatabase,
        task: TaskId,
        alone: EvaluationId,
        split: EvaluationId,
        child_ms: Vec<u64>,
    }

    impl EvaluatedTask {
        async fn start(child_ms: Vec<u64>) -> Self {
            let (alone, split, cluster) = (
                EvaluationId::now_v7(),
                EvaluationId::now_v7(),
                ClusterJobId::now_v7(),
            );
            let db = gradient_fixtures::shape::shape()
                .evaluation(alone)
                .eval_assignment()
                .evaluation(split)
                .split_member_of(cluster, SPLIT_PRIMARY_ROLE, 0)
                .split_member_of(cluster, SPLIT_COMPANION_ROLE, 1)
                .split_member_of(cluster, SPLIT_COMPANION_ROLE, 2)
                .cluster(
                    cluster,
                    false,
                    2,
                    ClusterJobStatus::Running,
                    1,
                    gradient_types::now(),
                )
                .eval_split_of(cluster)
                .into_database()
                .await;
            let shards = (0..2).map(|member| {
                MEvalShard {
                    id: EvalShardId::now_v7(),
                    evaluation: split,
                    seq: member,
                    pattern: "hydraJobs.*".into(),
                    state: EvalShardState::Done,
                    attempts: 1,
                    taken_job: Some(format!("eval:{split}:{member}")),
                    created_at: gradient_types::now(),
                    ..Default::default()
                }
                .into_active_model()
            });
            EEvalShard::insert_many(shards)
                .exec_without_returning(&db.connection())
                .await
                .expect("the shards insert");
            let task = db.task_of(alone).await;

            Self {
                db,
                task,
                alone,
                split,
                child_ms,
            }
        }

        async fn evaluate(&self, workers: usize, eval_ms: i64) {
            let end_time = gradient_fixtures::test_date();
            let start_time = end_time - TimeDelta::milliseconds(eval_ms);
            for (table, column) in [
                ("dispatched_job", "dispatched_at"),
                ("cluster_job", "created_at"),
            ] {
                self.db
                    .execute(&format!("UPDATE {table} SET {column} = '{start_time}'"))
                    .await;
            }
            let evaluation = if workers == 1 { self.alone } else { self.split };
            let path = vec!["hydraJobs".to_owned()];
            let report = EvalStatsReport {
                sets: vec![EvalSetCost {
                    path: path.clone(),
                    startup_ms: Some(300),
                    peak_rss_mb: 1024,
                }],
                subtrees: (0..)
                    .zip(&self.child_ms)
                    .map(|(index, ms): (usize, &u64)| EvalSubtreeCost {
                        path: [path.clone(), vec![format!("p{index}")]].concat(),
                        attrs: 1,
                        eval_ms: *ms,
                    })
                    .collect(),
                ..Default::default()
            };
            let conn = self.db.connection();
            stage_eval_report(&conn, evaluation, "eval:job", &report)
                .await
                .expect("stage");
            fold_eval_reports(&conn, evaluation, Some(self.task), true, end_time)
                .await
                .expect("fold");
        }

        async fn next_members(&self) -> usize {
            let db = self.db.connection();
            let (_, choice) = load_costs_and_choose_worker_count(&db, self.task, 3)
                .await
                .expect("costs");
            record_worker_count_choice(&db, self.task, 3, &choice).await;
            choice.members
        }

        async fn evaluate_as_chosen(
            &self,
            evaluations: usize,
            alone_ms: i64,
            split_ms: i64,
        ) -> Vec<usize> {
            let mut chosen = Vec::new();
            for _ in 0..evaluations {
                let members = self.next_members().await;
                let ms = if members == 1 { alone_ms } else { split_ms };
                self.evaluate(members, ms).await;
                chosen.push(members);
            }
            chosen
        }
    }

    #[tokio::test]
    async fn the_first_split_depends_on_the_forecast_and_later_ones_on_the_measured_time() {
        let independent = EvaluatedTask::start(vec![8300; 24]).await;
        independent.evaluate(1, 50_100).await;
        let independent_members = independent.evaluate_as_chosen(6, 50_100, 24_500).await;
        independent.db.finish().await;

        let shared = std::iter::successors(Some(2000), |ms| Some(ms * 976 / 1000)).take(300);
        let shared = EvaluatedTask::start(shared.collect()).await;
        shared.evaluate(1, 33_700).await;
        let shared_members = shared.evaluate_as_chosen(6, 33_700, 43_300).await;
        shared.db.finish().await;

        assert_eq!(independent_members, [3, 3, 3, 3, 3, 1]);
        assert_eq!(shared_members, [1, 1, 1, 1, 1, 3]);
    }

    #[tokio::test]
    async fn the_slower_splits_of_the_cluster_test_are_not_repeated() {
        for (alone_ms, split_ms, later_members) in [
            (7300, 8800, 1),
            (7700, 13_500, 1),
            (15_800, 14_100, 3),
            (15_800, 23_100, 1),
            (17_300, 29_200, 1),
        ] {
            let task = EvaluatedTask::start(vec![100_000; 12]).await;
            task.evaluate(1, alone_ms).await;
            task.evaluate(1, alone_ms).await;
            task.evaluate(3, split_ms).await;
            let members = task.evaluate_as_chosen(4, alone_ms, split_ms).await;
            task.db.finish().await;

            assert_eq!(members, [later_members; 4], "{alone_ms} {split_ms}");
        }
    }

    #[tokio::test]
    async fn a_slow_first_evaluation_on_one_worker_is_corrected_after_five_splits() {
        for (first_ms, alone_ms, split_ms) in [(60_000, 10_000, 13_000), (100_000, 10_000, 14_000)]
        {
            let task = EvaluatedTask::start(vec![100_000; 12]).await;
            task.evaluate(1, first_ms).await;
            let members = task.evaluate_as_chosen(10, alone_ms, split_ms).await;
            task.db.finish().await;

            assert_eq!(members, [[3; 5], [1; 5]].concat());
        }
    }

    #[tokio::test]
    async fn a_short_task_without_a_predicted_gain_is_split_after_five_evaluations() {
        let task = EvaluatedTask::start(vec![4000; 24]).await;
        task.evaluate(1, 24_300).await;
        let members = task.evaluate_as_chosen(10, 24_300, 12_000).await;
        task.db.finish().await;

        assert_eq!(members, [[1; 5], [3; 5]].concat());
    }

    #[tokio::test]
    async fn slow_splits_with_a_repeated_shard_and_an_idle_worker_are_not_repeated() {
        let task = EvaluatedTask::start(vec![100_000; 12]).await;
        task.evaluate(1, 60_000).await;
        task.evaluate(1, 60_000).await;
        let members = task.evaluate_as_chosen(60, 60_000, 180_000).await;
        task.db.finish().await;

        let splits = members.iter().filter(|count| **count > 1).count();
        assert_eq!(members[..6], [3, 1, 1, 1, 1, 1]);
        assert_eq!(splits, 3, "{members:?}");
    }

    #[tokio::test]
    async fn a_slow_first_split_is_measured_again_after_five_evaluations() {
        for first_split_ms in [100_000, 400_000] {
            let task = EvaluatedTask::start(vec![100_000; 12]).await;
            task.evaluate(1, 60_000).await;
            task.evaluate(1, 60_000).await;
            task.evaluate(3, first_split_ms).await;
            let members = task.evaluate_as_chosen(10, 60_000, 20_000).await;
            task.db.finish().await;

            assert_eq!(members, [[1; 5], [3; 5]].concat(), "{first_split_ms}");
        }
    }

    #[tokio::test]
    async fn one_slow_measurement_does_not_change_the_faster_way() {
        let slow_alone = EvaluatedTask::start(vec![100_000; 12]).await;
        slow_alone.evaluate(1, 10_000).await;
        slow_alone.evaluate(3, 13_000).await;
        slow_alone.evaluate(1, 200_000).await;
        let after_slow_alone = slow_alone.evaluate_as_chosen(8, 10_000, 13_000).await;
        slow_alone.db.finish().await;

        let slow_split = EvaluatedTask::start(vec![100_000; 12]).await;
        slow_split.evaluate(1, 40_000).await;
        slow_split.evaluate(3, 20_000).await;
        slow_split.evaluate(3, 400_000).await;
        let after_slow_split = slow_split.evaluate_as_chosen(8, 40_000, 20_000).await;
        slow_split.db.finish().await;

        assert_eq!(after_slow_alone, [1, 1, 1, 1, 1, 3, 1, 1]);
        assert_eq!(after_slow_split, [3, 3, 3, 3, 3, 1, 3, 3]);
    }

    #[test]
    fn a_split_waits_for_its_workers_at_most_as_long_as_it_can_gain() {
        let wait_ms = |alone_ms, split_ms| {
            let choice = WorkerCountChoice {
                single_worker_lower_median_ms: Some(alone_ms),
                split_eval_ms: Some(split_ms),
                ..Default::default()
            };
            worker_wait_timeout(&choice).num_milliseconds()
        };

        assert_eq!(wait_ms(100_000.0, 20_000.0), 30_000);
        assert_eq!(wait_ms(24_000.0, 12_000.0), 12_000);
        assert_eq!(wait_ms(10_000.0, 30_000.0), 5000);
    }

    #[tokio::test]
    async fn a_worker_that_rejects_every_split_is_asked_again_only_after_some_evaluations() {
        let task = EvaluatedTask::start(vec![100_000; 12]).await;
        task.db
            .execute(&format!(
                "UPDATE evaluation SET task = '{}', concurrent = true",
                task.task
            ))
            .await;
        task.evaluate(1, 60_000).await;
        let mut members = Vec::new();
        for _ in 0..12 {
            let chosen = task.next_members().await;
            members.push(chosen);
            if chosen > 1 {
                task.db
                    .execute(
                        "UPDATE cluster_job SET status = 0, \
                         created_at = now() AT TIME ZONE 'UTC' - interval '10 s', \
                         dissolve_after = now() AT TIME ZONE 'UTC' - interval '1 s'",
                    )
                    .await;
                let conn = task.db.connection();
                let dissolved = dissolve_unplaced_clusters(&conn, ServerInstanceId::now_v7())
                    .await
                    .expect("dissolve");
                assert_eq!(dissolved.len(), 1);
                let cluster = cluster_row(ServerInstanceId::now_v7(), TimeDelta::seconds(5));
                let id = cluster.id;
                EClusterJob::insert(cluster.into_active_model())
                    .exec_without_returning(&conn)
                    .await
                    .expect("cluster");
                EClusterMember::insert_many(member_rows(id, task.split, 3, None).expect("members"))
                    .exec_without_returning(&conn)
                    .await
                    .expect("members");
                let split = MEvalSplit {
                    evaluation: task.split,
                    cluster_job: id,
                    worker_count: Some(3),
                    ..Default::default()
                };
                EEvalSplit::insert(split.into_active_model())
                    .exec_without_returning(&conn)
                    .await
                    .expect("split");
            }
            task.evaluate(1, 60_000).await;
        }
        task.db.finish().await;

        assert_eq!(members, [3, 1, 1, 1, 1, 1, 3, 1, 1, 1, 1, 1]);
    }

    #[test]
    fn the_seat_ram_comes_from_the_largest_peak() {
        let mut costs = large_flake();
        costs.sets[0].peak_rss_mb = 600.0;
        costs.sets[0].max_peak_rss_mb = 900.4;

        assert_eq!(min_free_ram_mb(&costs), Some(901));
        assert_eq!(min_free_ram_mb(&TaskEvalCosts::default()), None);
    }

    #[test]
    fn split_evaluations_ignore_added_workers() {
        let mut added = slot("w3", SlotKind::Eval, false);
        added.caps.proxy_worker_id = Some("proxy".into());
        let slots = [
            slot("w1", SlotKind::Eval, false),
            slot("w2", SlotKind::Eval, false),
            added,
        ];

        assert_eq!(split_seats(&slots), 2);
    }

    #[test]
    fn federating_workers_are_not_counted_as_idle_seats() {
        let slots = [
            slot("w1", SlotKind::Eval, false),
            slot("w1", SlotKind::Build, false),
            slot("w2", SlotKind::Eval, true),
            slot("w3", SlotKind::Build, false),
            slot("w4", SlotKind::Eval, false),
        ];

        assert_eq!(split_seats(&slots), 2);
    }

    #[tokio::test]
    async fn no_split_when_the_task_has_not_opted_in() {
        let opted_out =
            BTreeMap::from([("multi_node_evaluation", sea_orm::Value::Bool(Some(false)))]);
        let db = mock_db()
            .append_query_results([vec![opted_out]])
            .into_connection();
        let scheduler = Scheduler::new(
            gradient_test_support::state::TestState::new()
                .worker_db(db)
                .build(),
        );
        let evaluation = MEvaluation {
            id: EvaluationId::now_v7(),
            task: Some(TaskId::now_v7()),
            ..Default::default()
        };

        let decided = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            scheduler.decide_split(&evaluation),
        )
        .await
        .expect("decided without asking the scheduler core for idle workers");

        assert_eq!(decided.expect("decision"), None);
    }

    #[tokio::test]
    async fn a_split_is_not_created_for_an_evaluation_already_dispatched() {
        let open = BTreeMap::from([(
            "id",
            sea_orm::Value::Uuid(Some(DispatchedJobId::now_v7().into_inner())),
        )]);
        let db = mock_db()
            .append_query_results([vec![open]])
            .into_connection();

        let created = create_split(
            &db,
            ServerInstanceId::now_v7(),
            EvaluationId::now_v7(),
            &three_workers(),
            Some(1024),
        )
        .await
        .expect("decision");

        assert_eq!(created, None);
        let statements = all_statements(db.into_transaction_log());
        assert!(
            !statements.iter().any(|s| s.sql.starts_with("INSERT")),
            "{statements:?}"
        );
        assert!(statements.iter().any(|s| s.sql == "ROLLBACK"));
        let probe = &statements[1].sql;
        assert!(probe.contains("\"evaluation_id\" = $1"), "{probe}");
        assert!(probe.contains("\"finished_at\" IS NULL"), "{probe}");
    }

    #[tokio::test]
    async fn a_split_creates_its_cluster_members_and_split_row_together() {
        let db = mock_db()
            .append_query_results([Vec::<BTreeMap<&str, sea_orm::Value>>::new()])
            .append_exec_results([exec(1), exec(3), exec(1)])
            .into_connection();

        let created = create_split(
            &db,
            ServerInstanceId::now_v7(),
            EvaluationId::now_v7(),
            &three_workers(),
            Some(1024),
        )
        .await
        .expect("decision");

        assert!(created.is_some());
        let statements = all_statements(db.into_transaction_log());
        let inserts: Vec<&str> = statements
            .iter()
            .filter(|s| s.sql.starts_with("INSERT"))
            .map(|s| s.sql.as_str())
            .collect();
        assert_eq!(inserts.len(), 3, "{inserts:?}");
        assert!(inserts[0].starts_with("INSERT INTO \"cluster_job\""));
        assert!(inserts[1].starts_with("INSERT INTO \"cluster_member\""));
        assert!(inserts[2].starts_with("INSERT INTO \"eval_split\""));
        let members = format!(
            "{:?}",
            statements
                .iter()
                .find(|s| s.sql == inserts[1])
                .map(|s| &s.values)
        );
        assert!(members.contains(SPLIT_PRIMARY_ROLE) && members.contains(SPLIT_COMPANION_ROLE));
        assert!(members.contains("SmallInt(Some(2))"), "{members}");
        assert_eq!(statements.last().map(|s| s.sql.as_str()), Some("COMMIT"));
    }

    fn three_workers() -> WorkerCountChoice {
        WorkerCountChoice {
            members: 3,
            ..Default::default()
        }
    }

    fn exec(rows_affected: u64) -> sea_orm::MockExecResult {
        sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected,
        }
    }
}
