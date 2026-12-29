/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use anyhow::Result;
use gradient_db::eval_costs::TaskEvalCosts;
use gradient_db::scheduling::cluster::SPLIT_PLACE_TIMEOUT;
use gradient_entity::cluster_job::{ClusterJobStatus, Entity as EClusterJob, Model as MClusterJob};
use gradient_entity::cluster_member::{
    ActiveModel as AClusterMember, Entity as EClusterMember, Model as MClusterMember,
};
use gradient_entity::dispatched_job::{
    Column as CDispatchedJob, DispatchedJobKind, Entity as EDispatchedJob,
};
use gradient_entity::eval_split::{Entity as EEvalSplit, Model as MEvalSplit};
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
use tracing::info;

use super::planner::{choose_members, forecast_wall_ms};
use super::split_params;
use crate::Scheduler;
use crate::cluster::{Slot, SlotKind};

pub const MAX_SPLIT_MEMBERS: usize = 4;
pub const SPLIT_RETRY_BUDGET: i32 = 2;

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

pub fn split_members(costs: &TaskEvalCosts, seats: usize) -> usize {
    if seats < 2 {
        return 1;
    }

    choose_members(costs, &split_params(seats))
}

impl Scheduler {
    pub async fn decide_split(&self, evaluation: &MEvaluation) -> Result<Option<ClusterJobId>> {
        if self.split_decisions.has_final_split_decision(evaluation.id) {
            return Ok(None);
        }

        let Some(task) = evaluation.task else {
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

        let costs = gradient_db::eval_costs::load_eval_costs(&self.db.worker_db, task).await?;
        let forecast = forecast_wall_ms(&costs, &split_params(seats));
        let members = split_members(&costs, seats);
        if members < 2 {
            self.split_decisions
                .record_final_split_decision(evaluation.id);
            let message = if costs.single_worker_mean_ms.is_none() {
                "evaluation kept on one worker: the time of this task on one worker is not known yet"
            } else {
                "evaluation kept on one worker: a split is not predicted to be faster"
            };
            info!(
                evaluation_id = %evaluation.id,
                seats,
                cost_sets = costs.sets.len(),
                cost_subtrees = costs.subtrees.len(),
                forecast_ms = %format!("{forecast:.0?}"),
                "{message}"
            );
            return Ok(None);
        }

        let created = create_split(
            &self.db.worker_db,
            self.db.server_instance_id,
            evaluation.id,
            members,
            min_free_ram_mb(&costs),
        )
        .await?;
        self.split_decisions
            .record_final_split_decision(evaluation.id);
        if let Some(cluster) = created {
            info!(
                evaluation_id = %evaluation.id,
                %cluster,
                members,
                forecast_ms = %format!("{forecast:.0?}"),
                "evaluation split into a cluster job"
            );
        }

        Ok(created)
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
    members: usize,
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

    let cluster = cluster_row(creator);
    let id = cluster.id;
    EClusterJob::insert(cluster.into_active_model())
        .exec_without_returning(&txn)
        .await?;
    EClusterMember::insert_many(member_rows(id, evaluation, members, min_free_ram_mb)?)
        .exec_without_returning(&txn)
        .await?;
    let split = MEvalSplit {
        evaluation,
        cluster_job: id,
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

fn cluster_row(creator: ServerInstanceId) -> MClusterJob {
    let now = gradient_types::now();
    let dissolve_after = chrono::TimeDelta::from_std(SPLIT_PLACE_TIMEOUT)
        .ok()
        .map(|timeout| now + timeout);

    MClusterJob {
        id: ClusterJobId::now_v7(),
        status: ClusterJobStatus::Queued,
        retry_budget: SPLIT_RETRY_BUDGET,
        created_at: now,
        updated_at: now,
        dissolve_after,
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
    use gradient_db::eval_costs::{SetCost, SubtreeCost, load_eval_costs};
    use gradient_db::eval_reports::{fold_eval_reports, stage_eval_report};
    use gradient_entity::eval_shard::{
        ActiveModel as AEvalShard, Entity as EEvalShard, EvalShardState, Model as MEvalShard,
    };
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
            single_worker_mean_ms: Some(103_000.0),
            ..Default::default()
        }
    }

    #[test]
    fn no_split_without_history_or_with_one_idle_worker() {
        assert_eq!(split_members(&TaskEvalCosts::default(), 4), 1);
        assert_eq!(split_members(&large_flake(), 1), 1);
        assert_eq!(split_members(&large_flake(), 4), 4);
    }

    struct EvaluationTimes {
        child_ms: Vec<u64>,
        one_worker_ms: u64,
        three_workers_ms: i64,
        repeated_by_members: u64,
    }

    impl EvaluationTimes {
        fn report(&self, times_evaluated: u64, total_eval_ms: u64) -> EvalStatsReport {
            let path = vec!["hydraJobs".to_owned()];
            EvalStatsReport {
                total_eval_ms,
                sets: vec![EvalSetCost {
                    path: path.clone(),
                    startup_ms: Some(300 * times_evaluated),
                    peak_rss_mb: 1024,
                }],
                subtrees: (0..)
                    .zip(&self.child_ms)
                    .map(|(index, ms): (usize, &u64)| EvalSubtreeCost {
                        path: [path.clone(), vec![format!("p{index}")]].concat(),
                        attrs: 1,
                        eval_ms: ms * times_evaluated,
                    })
                    .collect(),
                ..Default::default()
            }
        }

        fn shards(&self, evaluation: EvaluationId) -> Vec<AEvalShard> {
            let start = gradient_types::now();
            (0..3)
                .map(|member| {
                    MEvalShard {
                        id: EvalShardId::now_v7(),
                        evaluation,
                        seq: member,
                        pattern: "hydraJobs.*".into(),
                        state: EvalShardState::Done,
                        taken_job: Some(format!("eval:{evaluation}:{member}")),
                        created_at: start,
                        taken_at: Some(start),
                        finished_at: Some(
                            start + chrono::TimeDelta::milliseconds(self.three_workers_ms),
                        ),
                        ..Default::default()
                    }
                    .into_active_model()
                })
                .collect()
        }

        async fn members_after_each_evaluation(&self) -> Vec<usize> {
            let (alone, split, cluster) = (
                EvaluationId::now_v7(),
                EvaluationId::now_v7(),
                ClusterJobId::now_v7(),
            );
            let db = gradient_fixtures::shape::shape()
                .evaluation(alone)
                .evaluation(split)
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
            let (conn, task) = (db.connection(), db.task_of(alone).await);
            EEvalShard::insert_many(self.shards(split))
                .exec_without_returning(&conn)
                .await
                .expect("the shards insert");

            let on_one_worker = (alone, self.report(1, self.one_worker_ms));
            let on_three_workers = (split, self.report(self.repeated_by_members, 1));
            let mut members = Vec::new();
            for (evaluation, report) in [
                &on_one_worker,
                &on_three_workers,
                &on_three_workers,
                &on_one_worker,
                &on_three_workers,
                &on_one_worker,
                &on_one_worker,
            ] {
                stage_eval_report(&conn, *evaluation, "eval:job", report)
                    .await
                    .expect("stage");
                fold_eval_reports(&conn, *evaluation, Some(task), true)
                    .await
                    .expect("fold");
                let costs = load_eval_costs(&conn, task).await.expect("costs");
                members.push(split_members(&costs, 3));
            }
            db.finish().await;

            members
        }
    }

    #[tokio::test]
    async fn repeated_evaluations_of_unchanged_work_keep_the_same_member_count() {
        let independent = EvaluationTimes {
            child_ms: vec![8300; 24],
            one_worker_ms: 50_100,
            three_workers_ms: 24_500,
            repeated_by_members: 1,
        };
        let shared = EvaluationTimes {
            child_ms: std::iter::successors(Some(2000), |ms| Some(ms * 976 / 1000))
                .take(300)
                .collect(),
            one_worker_ms: 33_700,
            three_workers_ms: 43_300,
            repeated_by_members: 2,
        };

        assert_eq!(independent.members_after_each_evaluation().await, [3; 7]);
        assert_eq!(shared.members_after_each_evaluation().await, [1; 7]);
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
            3,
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
            3,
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

    fn exec(rows_affected: u64) -> sea_orm::MockExecResult {
        sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected,
        }
    }
}
