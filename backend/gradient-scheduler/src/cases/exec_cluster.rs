/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use gradient_db::exec_jobs::reads::latest_running_of_task;
use gradient_db::scheduling::cluster::TakeOverOutcome;
use gradient_entity::cluster_job::ClusterJobStatus;
use gradient_entity::exec_job::{self, ExecJobStatus};
use gradient_entity::ids::{ClusterJobId, DispatchedJobId, EvaluationId};
use gradient_entity::{cluster_job, dispatched_job, exec_job_attempt, exec_job_token};
use gradient_pool::ProjectAccess;
use gradient_pool::guest_channels::GuestChannelSignal;
use gradient_pool::session_port::SessionSignal;
use gradient_types::WaitingReason;
use gradient_types::exec::{ExecInventory, ExecSpec, Phase, hash_job_token};
use gradient_types::ids::ClusterAttemptId;
use gradient_wire::types::GuestChannelKind;
use gradient_wire::types::{BuildFailureKind, ClusterPeer, ExecJob, Job, JobKind};

use super::exec::{W1, W2, exec_shape, inventory, pre_warms, spec};
use super::{SchedulerCase, SlotKind, failure, w_exec, x86_64_linux_vm_kind};
use crate::GuestChannelRefusal;
use crate::cluster::ReconnectedWorkerNode;
use crate::jobs::{Assignment, PendingJob, exec_job_key};
use crate::test_jobs::allow_all;

const ZONE: &str = "lab";

fn pair_spec(retries: u32, keep_running: bool) -> ExecSpec {
    ExecSpec {
        nodes: 2,
        network: Some(true),
        retries,
        keep_running,
        ..spec()
    }
}

fn pair_inventory() -> ExecInventory {
    ExecInventory {
        allow: gradient_types::exec::ExecAllow {
            nodes: 2,
            ..allow_all()
        },
        ..inventory()
    }
}

async fn seed_queued_cluster(case: &SchedulerCase, spec: &ExecSpec, cluster: ClusterJobId) {
    let (retries, last) = (spec.retries, spec.nodes - 1);
    let spec = serde_json::to_string(spec).expect("the spec encodes");
    case.db.execute("UPDATE task SET exec_enabled = true").await;
    case.db
        .execute(&format!(
            "UPDATE entry_point SET exec = '{spec}'::jsonb WHERE eval = '{}'",
            super::exec::ATTR
        ))
        .await;
    case.db
        .execute(&format!(
            "INSERT INTO exec_job (id, evaluation, entry_point, program_derivation, requirement, \
             spec, retries_left, status, created_at, node_index) \
             SELECT gen_random_uuid(), e.evaluation, e.id, e.derivation, jsonb_build_object('architecture', 'x86_64-linux'), e.exec, \
             {retries}, 0, now() AT TIME ZONE 'UTC', n \
             FROM entry_point e, generate_series(0, {last}) n WHERE e.exec IS NOT NULL"
        ))
        .await;
    case.db
        .execute(&format!(
            "INSERT INTO cluster_job (id, status, same_zone, attempts, retry_budget, created_at, \
             updated_at) VALUES ('{cluster}', 0, true, 0, 3, now() AT TIME ZONE 'UTC', \
             now() AT TIME ZONE 'UTC')"
        ))
        .await;
    case.db
        .execute(&format!(
            "INSERT INTO cluster_member (id, cluster_job, role, \"primary\", exec_job) \
             SELECT gen_random_uuid(), '{cluster}', 'node', false, id FROM exec_job"
        ))
        .await;
}

pub(super) async fn with_queued_cluster(spec: ExecSpec) -> (SchedulerCase, ClusterJobId) {
    let (evaluation, cluster) = (EvaluationId::now_v7(), ClusterJobId::now_v7());
    let case = SchedulerCase::start_then(exec_shape(evaluation), async |case| {
        seed_queued_cluster(case, &spec, cluster).await;
    })
    .await;
    (case, cluster)
}

pub(super) async fn node_rows(case: &SchedulerCase) -> Vec<exec_job::Model> {
    let mut rows = case.db.rows::<exec_job::Entity>().await;
    rows.sort_by_key(|row| row.node_index);
    rows
}

pub(super) async fn connect_pair(case: &SchedulerCase) {
    case.connect(W1, w_exec(pair_inventory()).zone(ZONE)).await;
    case.connect(W2, w_exec(pair_inventory()).zone(ZONE)).await;
}

pub(super) async fn place_pair(case: &SchedulerCase) {
    case.assign_exec_jobs().await;
    case.limit_above_used_returns_none(W1, JobKind::Exec).await;
    case.limit_above_used_returns_none(W2, JobKind::Exec).await;
    case.plan_clusters().await;
}

pub(super) fn assigned_key(case: &SchedulerCase, worker: &str) -> String {
    let assigned: Vec<String> = case
        .signals(worker)
        .into_iter()
        .filter_map(|signal| match signal {
            SessionSignal::ClusterAssign { job_id } => Some(job_id),
            _ => None,
        })
        .collect();
    let [key] = assigned.as_slice() else {
        panic!("{worker} got one cluster member, got {assigned:?}");
    };
    key.clone()
}

const GUEST_ADDRESSES: [&str; 2] = ["10.233.0.2", "10.234.0.2"];

pub(super) struct StartedNode {
    pub node: usize,
    pub worker: &'static str,
    pub key: String,
    pub assignment: DispatchedJobId,
    pub job: Box<ExecJob>,
}

pub(super) async fn start_pair(case: &SchedulerCase) -> Vec<StartedNode> {
    place_pair(case).await;
    let rows = node_rows(case).await;
    let mut started = Vec::new();
    for worker in [W1, W2] {
        let key = assigned_key(case, worker);
        let (membership, job) = case.take_cluster_job(worker, &key).await;
        let Job::Exec(job) = job else {
            panic!("{key} is an exec job")
        };
        let node = rows
            .iter()
            .position(|row| exec_job_key(row.id) == key)
            .expect("a node key");
        started.push(StartedNode {
            node,
            worker,
            key,
            assignment: membership.assignment_id,
            job,
        });
    }
    started.sort_by_key(|started| started.node);
    for node in &started {
        case.accept_at(node.worker, &node.key, GUEST_ADDRESSES[node.node])
            .await;
    }
    started
}

fn started_roster(signals: Vec<SessionSignal>) -> Option<Vec<ClusterPeer>> {
    signals.into_iter().find_map(|signal| match signal {
        SessionSignal::StartCluster { roster, .. } => Some(roster),
        _ => None,
    })
}

fn aborts_cluster(signals: Vec<SessionSignal>) -> bool {
    signals
        .iter()
        .any(|signal| matches!(signal, SessionSignal::AbortCluster { .. }))
}

async fn statuses(case: &SchedulerCase) -> Vec<(ExecJobStatus, i32)> {
    node_rows(case)
        .await
        .iter()
        .map(|row| (row.status, row.retries_left))
        .collect()
}

#[tokio::test]
async fn queued_two_node_job_starts_one_guest_per_worker() {
    let (case, _) = with_queued_cluster(pair_spec(0, false)).await;

    connect_pair(&case).await;

    assert_eq!(pre_warms(&case.signals(W1)), vec![1], "after 1: W1");
    assert_eq!(pre_warms(&case.signals(W2)), vec![1], "after 1: W2");
    case.finish().await;
}

#[tokio::test]
async fn the_roster_names_each_guest_address() {
    let (case, _) = with_queued_cluster(pair_spec(1, false)).await;
    connect_pair(&case).await;

    let started = start_pair(&case).await;

    let roster = started_roster(case.signals(started[0].worker)).expect("after 1: StartCluster");
    assert_eq!(
        roster
            .iter()
            .map(|peer| (peer.index, peer.endpoint.as_deref()))
            .collect::<Vec<_>>(),
        vec![(0, Some(GUEST_ADDRESSES[0])), (1, Some(GUEST_ADDRESSES[1]))],
        "after 1: the roster"
    );
    let mut addresses: Vec<Option<String>> = case
        .db
        .rows::<exec_job_attempt::Entity>()
        .await
        .into_iter()
        .map(|attempt| attempt.guest_address)
        .collect();
    addresses.sort();
    assert_eq!(
        addresses,
        vec![
            Some(GUEST_ADDRESSES[0].to_owned()),
            Some(GUEST_ADDRESSES[1].to_owned())
        ],
        "after 1: the attempts"
    );
    case.finish().await;
}

#[tokio::test]
async fn one_failed_node_restarts_both_from_their_last_phase() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    connect_pair(&case).await;
    let started = start_pair(&case).await;
    for node in &started {
        let name = format!("epoch-{}", node.node);
        case.scheduler
            .handle_exec_phase(node.worker, &node.key, name, vec![1], false)
            .await;
    }
    case.signals(started[0].worker);

    let failed = &started[1];
    case.fail(
        failed.worker,
        &failed.key,
        failed.assignment,
        failure(BuildFailureKind::Permanent),
    )
    .await;

    assert!(
        aborts_cluster(case.signals(started[0].worker)),
        "after 1: node 0's worker got AbortCluster"
    );
    assert_eq!(
        statuses(&case).await,
        vec![(ExecJobStatus::Queued, 0), (ExecJobStatus::Queued, 0)],
        "after 1: both nodes queued with the retry spent"
    );
    let row = case.cluster(cluster).await;
    assert_eq!(
        (row.status, row.attempts_outside_budget),
        (ClusterJobStatus::Queued, 1),
        "after 1: the cluster job"
    );

    let restarted = start_pair(&case).await;
    for node in &restarted {
        assert_eq!(
            node.job.context.last_phase,
            Some(Phase {
                name: format!("epoch-{}", node.node),
                payload: vec![1]
            }),
            "after 2: node {} starts from its phase",
            node.node
        );
    }
    case.finish().await;
}

#[tokio::test]
async fn a_node_whose_worker_lost_the_project_restarts_both() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    connect_pair(&case).await;
    let started = start_pair(&case).await;
    case.signals(started[0].worker);

    case.replace_authorization(
        started[1].worker,
        ProjectAccess::no_project_access(),
        w_exec(pair_inventory()).caps,
    )
    .await;

    assert!(
        aborts_cluster(case.signals(started[0].worker)),
        "after 2: the other node stops too"
    );
    assert_eq!(
        case.cluster(cluster).await.status,
        ClusterJobStatus::Queued,
        "after 2: the cluster waits for new workers"
    );
    let open = case
        .db
        .rows::<dispatched_job::Entity>()
        .await
        .into_iter()
        .filter(|row| row.finished_at.is_none())
        .count();
    assert_eq!(open, 0, "after 2: no dispatch row stays open");
    case.finish().await;
}

#[tokio::test]
async fn keep_running_lets_node_0_finish_and_the_job_fails() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, true)).await;
    connect_pair(&case).await;
    let started = start_pair(&case).await;
    case.signals(started[0].worker);

    let (master, failed) = (&started[0], &started[1]);
    case.fail(
        failed.worker,
        &failed.key,
        failed.assignment,
        failure(BuildFailureKind::Permanent),
    )
    .await;
    assert!(
        !aborts_cluster(case.signals(master.worker)),
        "after 1: node 0 keeps running"
    );
    assert_eq!(
        node_rows(&case).await[0].status,
        ExecJobStatus::Starting,
        "after 1: node 0"
    );

    case.complete(master.worker, &master.key, master.assignment, Vec::new(), 0)
        .await;

    assert_eq!(
        statuses(&case)
            .await
            .into_iter()
            .map(|(status, _)| status)
            .collect::<Vec<_>>(),
        vec![ExecJobStatus::Completed, ExecJobStatus::Failed],
        "after 2: the nodes"
    );
    assert_eq!(
        case.cluster(cluster).await.status,
        ClusterJobStatus::Failed,
        "after 2: the cluster job"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_lost_node_restarts_until_the_budget_is_spent() {
    let (case, _) = with_queued_cluster(pair_spec(1, false)).await;
    connect_pair(&case).await;

    for loss in 1..=4 {
        let started = start_pair(&case).await;
        let lost = started[1].worker;
        case.disconnect(lost).await;
        let expected = if loss < 4 {
            vec![(ExecJobStatus::Queued, 1), (ExecJobStatus::Queued, 1)]
        } else {
            vec![(ExecJobStatus::Failed, 1), (ExecJobStatus::Failed, 1)]
        };
        assert_eq!(statuses(&case).await, expected, "after loss {loss}");
        case.connect(lost, w_exec(pair_inventory()).zone(ZONE))
            .await;
    }
    case.finish().await;
}

#[tokio::test]
async fn aborting_a_running_cluster_aborts_both_nodes() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    connect_pair(&case).await;
    let started = start_pair(&case).await;
    for node in &started {
        case.signals(node.worker);
    }

    let aborted = case
        .scheduler
        .abort_exec_job(node_rows(&case).await[0].id, false)
        .await
        .expect("the abort runs");

    assert!(aborted, "after 1: the job was open");
    for node in &started {
        assert!(
            case.signals(node.worker).iter().any(
                |signal| matches!(signal, SessionSignal::Abort { job_id, .. } if *job_id == node.key)
            ),
            "after 1: {} was told to abort {}",
            node.worker,
            node.key
        );
    }
    assert!(
        statuses(&case)
            .await
            .iter()
            .all(|(status, _)| *status == ExecJobStatus::Aborted),
        "after 1: both nodes are aborted"
    );

    for node in &started {
        case.fail(
            node.worker,
            &node.key,
            node.assignment,
            failure(BuildFailureKind::Aborted),
        )
        .await;
    }
    assert_eq!(
        case.cluster(cluster).await.status,
        ClusterJobStatus::Aborted,
        "after 2: the cluster job"
    );
    assert!(
        statuses(&case)
            .await
            .iter()
            .all(|(status, _)| *status == ExecJobStatus::Aborted),
        "after 2: no restart"
    );
    case.finish().await;
}

#[tokio::test]
async fn an_aborted_pair_runs_again_in_a_fresh_cluster_job() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    let first = node_rows(&case).await;
    let aborted = case
        .scheduler
        .abort_exec_job(first[0].id, false)
        .await
        .expect("the abort runs");
    assert!(aborted, "after 1: aborted before placement");

    let ran = case
        .scheduler
        .run_exec_job(first[1].id)
        .await
        .expect("the run");
    assert_eq!(ran, Ok(()), "after 2: a node id is accepted");
    assert_eq!(
        statuses(&case).await,
        vec![(ExecJobStatus::Queued, 1), (ExecJobStatus::Queued, 1)],
        "after 2: both nodes"
    );
    let clusters = case.db.rows::<cluster_job::Entity>().await;
    assert_eq!(
        clusters
            .iter()
            .map(|c| (
                c.id == cluster,
                c.status,
                c.attempts,
                c.attempts_outside_budget
            ))
            .collect::<Vec<_>>(),
        vec![(false, ClusterJobStatus::Queued, 0, 0)],
        "after 2: one fresh cluster job"
    );

    connect_pair(&case).await;
    place_pair(&case).await;
    for worker in [W1, W2] {
        assigned_key(&case, worker);
    }
    case.finish().await;
}

async fn running_pair(case: &SchedulerCase) -> Vec<StartedNode> {
    let started = start_pair(case).await;
    for node in &started {
        case.scheduler
            .handle_exec_started(node.worker, &node.key)
            .await;
        case.signals(node.worker);
    }
    started
}

fn opened_on(signals: Vec<SessionSignal>) -> Vec<String> {
    signals
        .into_iter()
        .filter_map(|signal| match signal {
            SessionSignal::GuestChannel(GuestChannelSignal::Open { job_id, .. }) => Some(job_id),
            _ => None,
        })
        .collect()
}

fn attached_shell() -> GuestChannelKind {
    GuestChannelKind::Shell {
        pty: true,
        attach: true,
    }
}

#[tokio::test]
async fn a_node_index_selects_that_nodes_attempt() {
    let (case, _) = with_queued_cluster(pair_spec(1, false)).await;
    connect_pair(&case).await;
    let started = running_pair(&case).await;
    let rows = node_rows(&case).await;
    let (master, second) = (&started[0], &started[1]);

    for (job, node, expected) in [
        (rows[0].id, 1, second),
        (rows[0].id, 0, master),
        (rows[1].id, 0, master),
    ] {
        let opened = case
            .scheduler
            .open_guest_channel(job, node, attached_shell())
            .await
            .expect("the channel request runs");
        assert!(opened.is_ok(), "node {node} of {job} opens: {opened:?}");
        assert_eq!(
            opened_on(case.signals(expected.worker)),
            vec![expected.key.clone()],
            "node {node} of {job} reaches {}",
            expected.worker
        );
    }
    case.finish().await;
}

#[tokio::test]
async fn a_terminal_names_the_server_that_holds_the_worker() {
    let (case, _) = with_queued_cluster(pair_spec(1, false)).await;
    connect_pair(&case).await;
    running_pair(&case).await;
    let master = node_rows(&case).await[0].id;
    let second = case.second_instance().await;
    let open = async || {
        second
            .scheduler
            .open_guest_channel(master, 0, attached_shell())
            .await
            .expect("the channel request runs")
            .expect_err("the worker is not on this instance")
    };

    assert_eq!(open().await, GuestChannelRefusal::WorkerOffline);
    case.write_stopped_instance_unlocked().await;
    assert_eq!(
        open().await,
        GuestChannelRefusal::WorkerOnOtherServer("stopped".into())
    );
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn nodes_spread_over_two_servers_wait_with_the_cause() {
    let (case, _) = with_queued_cluster(pair_spec(1, false)).await;
    let second = case.second_instance().await;
    case.connect(W1, w_exec(pair_inventory()).zone(ZONE)).await;
    let project = case
        .db
        .project_of(node_rows(&case).await[0].evaluation)
        .await;
    second
        .connect_for_projects(W2, w_exec(pair_inventory()).zone(ZONE), &[project])
        .await;
    second
        .scheduler
        .publish_changed_worker_states()
        .await
        .expect("the second instance writes its worker state");

    case.assign_exec_jobs().await;

    let reason = node_rows(&case).await[0]
        .waiting_reason
        .clone()
        .expect("the job waits");
    assert_eq!(
        reason["unmet"]["zone_workers_across_servers"], true,
        "{reason}"
    );
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_multi_node_exec_job_ignores_added_workers() {
    let (case, _) = with_queued_cluster(pair_spec(1, false)).await;
    let mut vm_kind = x86_64_linux_vm_kind();
    vm_kind.capabilities.exec = true;
    vm_kind.exec = Some(pair_inventory());
    case.connect_proxy_with_vm_kinds("proxy", vec![vm_kind])
        .await;
    case.connect(W1, w_exec(pair_inventory()).zone(ZONE)).await;
    case.connect_added_worker(W2, "proxy", w_exec(pair_inventory()).zone(ZONE))
        .await;

    place_pair(&case).await;
    let reason = node_rows(&case).await[0]
        .waiting_reason
        .as_ref()
        .and_then(WaitingReason::from_json);
    assert!(
        matches!(
            &reason,
            Some(WaitingReason::ExecWorkers { unmet, connected_workers: 1, .. }) if unmet.nodes == 2
        ),
        "after 1: the job waits for a second worker: {reason:?}"
    );
    assert!(!is_assigned_a_node(case.signals(W1)), "after 1: W1");
    assert!(!is_assigned_a_node(case.signals(W2)), "after 1: W2");

    case.connect(W3, w_exec(pair_inventory()).zone(ZONE)).await;
    case.limit_above_used_returns_none(W3, JobKind::Exec).await;
    case.assign_exec_jobs().await;
    case.plan_clusters().await;
    assert_eq!(node_rows(&case).await[0].waiting_reason, None);
    for worker in [W1, W3] {
        let key = assigned_key(&case, worker);
        case.take_cluster_job(worker, &key).await;
    }
    assert!(!is_assigned_a_node(case.signals(W2)), "after 2: W2");
    case.finish().await;
}

fn is_assigned_a_node(signals: Vec<SessionSignal>) -> bool {
    signals
        .iter()
        .any(|signal| matches!(signal, SessionSignal::ClusterAssign { .. }))
}

#[tokio::test]
async fn an_unknown_node_is_refused_with_its_index() {
    let (case, _) = with_queued_cluster(pair_spec(1, false)).await;
    connect_pair(&case).await;
    running_pair(&case).await;
    let master = node_rows(&case).await[0].id;

    let opened = case
        .scheduler
        .open_guest_channel(master, 2, attached_shell())
        .await
        .expect("the channel request runs");

    assert!(
        matches!(opened, Err(GuestChannelRefusal::NoSuchNode(2))),
        "after 1: {opened:?}"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_task_login_reaches_node_0() {
    let (case, _) = with_queued_cluster(pair_spec(1, false)).await;
    connect_pair(&case).await;
    running_pair(&case).await;
    let rows = node_rows(&case).await;
    let task = case.db.task_of(rows[0].evaluation).await;

    let login = latest_running_of_task(&case.db.connection(), task)
        .await
        .expect("the task login reads");

    assert_eq!(login, Some(rows[0].id), "after 1: node 0 answers the task");
    case.finish().await;
}

#[tokio::test]
async fn a_two_node_job_is_placed_on_two_workers_with_one_master_port() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    connect_pair(&case).await;

    place_pair(&case).await;

    assert_eq!(
        case.cluster_attempts(cluster).await.len(),
        1,
        "after 1: one cluster attempt"
    );
    let rows = case.db.rows::<dispatched_job::Entity>().await;
    assert!(
        rows.len() == 2 && rows.iter().all(|row| row.cluster_attempt.is_some()),
        "after 1: two dispatched rows of the attempt: {rows:?}"
    );
    let ports: Vec<Option<i32>> = case
        .db
        .rows::<exec_job_attempt::Entity>()
        .await
        .iter()
        .map(|attempt| attempt.master_port)
        .collect();
    assert_eq!(
        ports,
        vec![Some(29500), Some(29500)],
        "after 1: both attempts carry the master port"
    );

    let nodes = node_rows(&case).await;
    let keys = [exec_job_key(nodes[0].id), exec_job_key(nodes[1].id)];
    let (on_w1, on_w2) = (assigned_key(&case, W1), assigned_key(&case, W2));
    let mut assigned = vec![on_w1.clone(), on_w2.clone()];
    assigned.sort();
    let mut expected = keys.to_vec();
    expected.sort();
    assert_eq!(assigned, expected, "after 1: each worker holds one node");

    let mut tokens = Vec::new();
    for (worker, key) in [(W1, &on_w1), (W2, &on_w2)] {
        let (membership, job) = case.take_cluster_job(worker, key).await;
        let Job::Exec(job) = job else {
            panic!("after 1: {key} is an exec job")
        };
        let node = u32::from(key == &keys[1]);
        assert_eq!(membership.index, node, "after 1: member index of {key}");
        assert_eq!(
            job.context.master_port,
            Some(29500),
            "after 1: master port of {key}"
        );
        tokens.push((job.context.attempt.clone(), job.context.token.clone()));
    }
    assert_ne!(tokens[0].1, tokens[1].1, "after 1: one token per node");
    let stored = case.db.rows::<exec_job_token::Entity>().await;
    for (attempt, token) in &tokens {
        let hashes: Vec<&str> = stored
            .iter()
            .filter(|row| row.attempt.to_string() == *attempt)
            .map(|row| row.token_hash.as_str())
            .collect();
        assert_eq!(
            hashes,
            vec![hash_job_token(token).as_str()],
            "after 1: the token of attempt {attempt}"
        );
    }
    case.finish().await;
}

#[tokio::test]
async fn a_two_node_job_never_runs_as_single_jobs() {
    let (case, _) = with_queued_cluster(pair_spec(1, false)).await;
    case.connect(W1, w_exec(pair_inventory()).zone(ZONE)).await;

    case.assign_exec_jobs().await;
    case.limit_above_used_returns_none(W1, JobKind::Exec).await;
    case.plan_clusters().await;

    assert!(
        case.db.rows::<dispatched_job::Entity>().await.is_empty(),
        "after 1: no dispatch"
    );
    for row in node_rows(&case).await {
        assert_eq!(row.status, ExecJobStatus::Queued, "after 1: the node");
        let reason = row
            .waiting_reason
            .as_ref()
            .and_then(WaitingReason::from_json);
        assert!(
            matches!(
                &reason,
                Some(WaitingReason::ExecWorkers { unmet, .. }) if unmet.nodes == 2
            ),
            "after 1: node {} waits for two workers: {reason:?}",
            row.node_index
        );
    }
    case.finish().await;
}

#[tokio::test]
async fn a_two_node_job_that_waits_long_reserves_two_exec_workers() {
    let (evaluation, cluster) = (EvaluationId::now_v7(), ClusterJobId::now_v7());
    let spec = pair_spec(1, false);
    let case = SchedulerCase::start_with_then(
        exec_shape(evaluation),
        |config| {
            config.scheduler.cluster_reserve_after_secs =
                NonZeroU64::new(1).expect("a positive number of seconds");
        },
        async |case| seed_queued_cluster(case, &spec, cluster).await,
    )
    .await;
    connect_pair(&case).await;

    case.assign_exec_jobs().await;
    case.plan_clusters().await;
    assert!(
        case.reservation().await.is_none(),
        "after 1: cluster_snapshot.reservation == none"
    );

    tokio::time::sleep(Duration::from_secs_f64(1.2)).await;
    case.plan_clusters().await;
    let reservation = case.reservation().await.expect("after 2: a reservation");
    let mut seats: Vec<(String, SlotKind)> = reservation
        .seats()
        .map(|(worker, kind)| (worker.to_owned(), kind))
        .collect();
    seats.sort();
    assert_eq!(
        (reservation.cluster(), seats),
        (
            cluster,
            vec![
                (W1.to_owned(), SlotKind::Exec),
                (W2.to_owned(), SlotKind::Exec)
            ]
        ),
        "after 2: cluster_snapshot.reservation == C on W1 and W2"
    );
    case.finish().await;
}

const W3: &str = "w3";

async fn cluster_reserved_on_w1_and_w2() -> (SchedulerCase, EvaluationId, ClusterJobId) {
    let (evaluation, cluster) = (EvaluationId::now_v7(), ClusterJobId::now_v7());
    let spec = pair_spec(1, false);
    let case = SchedulerCase::start_with_then(
        exec_shape(evaluation),
        |config| {
            config.scheduler.cluster_reserve_after_secs =
                NonZeroU64::new(1).expect("a positive number of seconds");
        },
        async |case| seed_queued_cluster(case, &spec, cluster).await,
    )
    .await;
    connect_pair(&case).await;
    case.assign_exec_jobs().await;
    tokio::time::sleep(Duration::from_secs_f64(1.2)).await;
    case.plan_clusters().await;
    assert_eq!(
        case.reservation().await.map(|r| r.cluster()),
        Some(cluster),
        "after 1: cluster_snapshot.reservation == C on W1 and W2"
    );
    (case, evaluation, cluster)
}

async fn assert_w2_and_w3_take_the_cluster_and_w1_gets_nothing(case: &SchedulerCase) {
    case.connect(W3, w_exec(pair_inventory()).zone(ZONE)).await;
    case.assign_exec_jobs().await;
    case.limit_above_used_returns_none(W1, JobKind::Exec).await;
    case.limit_above_used_returns_none(W2, JobKind::Exec).await;
    case.limit_above_used_returns_none(W3, JobKind::Exec).await;
    case.plan_clusters().await;
    let on_w1: Vec<SessionSignal> = case
        .signals(W1)
        .into_iter()
        .filter(|signal| matches!(signal, SessionSignal::ClusterAssign { .. }))
        .collect();
    assert!(on_w1.is_empty(), "after 3: W1 gets no member: {on_w1:?}");
    assigned_key(case, W2);
    assigned_key(case, W3);
}

#[tokio::test]
async fn a_worker_that_loses_the_project_gives_up_its_planned_cluster_seat() {
    let (case, _, _) = cluster_reserved_on_w1_and_w2().await;

    case.replace_authorization(
        W1,
        ProjectAccess::OnlyListedProjects(Default::default()),
        w_exec(pair_inventory()).caps,
    )
    .await;
    assert!(
        case.reservation().await.is_none(),
        "after 2: cluster_snapshot.reservation == none"
    );

    assert_w2_and_w3_take_the_cluster_and_w1_gets_nothing(&case).await;
    case.finish().await;
}

#[tokio::test]
async fn a_worker_that_loses_exec_gives_up_its_planned_cluster_seat() {
    let (case, _, _) = cluster_reserved_on_w1_and_w2().await;

    let mut without_exec = w_exec(pair_inventory()).caps;
    without_exec.exec = false;
    case.replace_authorization(W1, ProjectAccess::AllProjects, without_exec)
        .await;
    assert!(
        case.reservation().await.is_none(),
        "after 2: cluster_snapshot.reservation == none"
    );

    assert_w2_and_w3_take_the_cluster_and_w1_gets_nothing(&case).await;
    case.finish().await;
}

#[tokio::test]
async fn a_planned_cluster_seat_never_starts_on_a_worker_that_lost_the_project() {
    let (case, _, _) = cluster_reserved_on_w1_and_w2().await;
    let planned = case
        .reservation()
        .await
        .expect("after 1: a reservation")
        .placement;

    case.replace_authorization(
        W1,
        ProjectAccess::OnlyListedProjects(Default::default()),
        w_exec(pair_inventory()).caps,
    )
    .await;
    case.limit_above_used_returns_none(W1, JobKind::Exec).await;
    case.limit_above_used_returns_none(W2, JobKind::Exec).await;
    let taken = case
        .scheduler
        .take_placement(planned, ClusterAttemptId::now_v7())
        .await;
    assert!(
        taken.is_none(),
        "after 2: the placement planned before the replace does not start"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_reservation_planned_before_the_project_was_removed_does_not_seat_the_worker() {
    let (case, _, _) = cluster_reserved_on_w1_and_w2().await;
    let planned_before_the_replace = case.reservation().await.expect("after 1: a reservation");

    case.replace_authorization(
        W1,
        ProjectAccess::OnlyListedProjects(Default::default()),
        w_exec(pair_inventory()).caps,
    )
    .await;
    let reserved = case.scheduler.reserve(planned_before_the_replace).await;
    assert!(
        !reserved && case.reservation().await.is_none(),
        "after 2: the reservation planned before the replace does not seat W1"
    );

    assert_w2_and_w3_take_the_cluster_and_w1_gets_nothing(&case).await;
    case.finish().await;
}

#[tokio::test]
async fn a_disconnect_that_ends_the_reservation_hands_the_held_idle_worker_its_job() {
    let (case, _, _) = cluster_reserved_on_w1_and_w2().await;
    let single = serde_json::to_string(&spec()).expect("the spec encodes");
    case.db
        .execute(&format!(
            "INSERT INTO entry_point SELECT (jsonb_populate_record(NULL::entry_point, to_jsonb(e) \
             || jsonb_build_object('id', gen_random_uuid(), 'eval', 'apps.x86_64-linux.single', \
             'exec', '{single}'::jsonb))).* FROM entry_point e WHERE e.exec IS NOT NULL"
        ))
        .await;
    case.db
        .execute(
            "INSERT INTO exec_job (id, evaluation, entry_point, program_derivation, requirement, \
             spec, retries_left, status, created_at) \
             SELECT gen_random_uuid(), e.evaluation, e.id, e.derivation, '{}'::jsonb, e.exec, \
             0, 0, now() AT TIME ZONE 'UTC' FROM entry_point e \
             WHERE e.eval = 'apps.x86_64-linux.single'",
        )
        .await;
    case.assign_exec_jobs().await;
    case.limit_above_used_returns_none(W2, JobKind::Exec).await;
    case.signals(W2);
    case.check("step 1").await;

    case.disconnect(W1).await;
    assert!(
        case.reservation().await.is_none(),
        "after 2: cluster_snapshot.reservation == none"
    );
    let execs = case.claim_waiting_assignments(W2).await;
    assert!(
        matches!(
            execs.as_slice(),
            [Assignment {
                pending: PendingJob::Exec(_),
                ..
            }]
        ),
        "after 2: W2 takes the single exec job"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn a_worker_that_keeps_the_project_keeps_its_planned_cluster_seat() {
    let (case, evaluation, cluster) = cluster_reserved_on_w1_and_w2().await;
    let project = case.db.project_of(evaluation).await;

    case.replace_authorization(
        W1,
        ProjectAccess::OnlyListedProjects([project].into_iter().collect()),
        w_exec(pair_inventory()).caps,
    )
    .await;
    assert_eq!(
        case.reservation().await.map(|r| r.cluster()),
        Some(cluster),
        "after 2: cluster_snapshot.reservation == C on W1 and W2"
    );
    case.finish().await;
}

async fn running_reclaiming_pair(case: &SchedulerCase) -> Vec<StartedNode> {
    for worker in [W1, W2] {
        case.connect_reclaiming(worker, w_exec(pair_inventory()).zone(ZONE))
            .await;
    }
    running_pair(case).await
}

async fn reclaim_node(case: &SchedulerCase, node: &StartedNode) -> Option<ClusterAttemptId> {
    case.connect_reclaiming(node.worker, w_exec(pair_inventory()).zone(ZONE))
        .await;
    let reclaimed = case.reclaim(node.worker, &[node.assignment]).await;
    assert!(
        reclaimed.unknown.is_empty(),
        "{} reclaims its node",
        node.worker
    );
    let [reattached] = reclaimed.reattached.as_slice() else {
        panic!(
            "{} reattached one node, got {:?}",
            node.worker, reclaimed.reattached
        );
    };
    assert_eq!(reattached.job_id, node.key);
    reattached.cluster
}

#[tokio::test]
async fn a_reconnect_within_the_grace_keeps_both_nodes_running() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    let started = running_reclaiming_pair(&case).await;
    let running = statuses(&case).await;
    let attempt = case
        .scheduler
        .cluster
        .book
        .attempt_of(&started[1].key)
        .await;

    case.disconnect(started[1].worker).await;
    assert_eq!(
        statuses(&case).await,
        running,
        "the nodes wait for the worker"
    );
    assert_eq!(reclaim_node(&case, &started[1]).await, attempt);
    case.requeue_unreclaimed_after(Duration::from_secs(3600))
        .await;

    assert!(!aborts_cluster(case.signals(started[0].worker)));
    assert_eq!(statuses(&case).await, running);
    let row = case.cluster(cluster).await;
    assert_eq!(
        (row.status, row.attempts_outside_budget),
        (ClusterJobStatus::Running, 0)
    );
    case.finish().await;
}

#[tokio::test]
async fn a_node_not_reclaimed_within_the_grace_restarts_the_pair() {
    let (case, _) = with_queued_cluster(pair_spec(1, false)).await;
    let started = running_reclaiming_pair(&case).await;

    case.disconnect(started[1].worker).await;
    case.requeue_unreclaimed_after(Duration::from_secs(3600))
        .await;

    assert!(aborts_cluster(case.signals(started[0].worker)));
    assert_eq!(
        statuses(&case).await,
        vec![(ExecJobStatus::Queued, 1), (ExecJobStatus::Queued, 1)]
    );
    case.finish().await;
}

async fn reclaim_waiting_node(case: &SchedulerCase, node: &StartedNode) {
    case.connect_reclaiming(node.worker, w_exec(pair_inventory()).zone(ZONE))
        .await;
    let reclaimed = case.reclaim(node.worker, &[node.assignment]).await;
    assert!(
        reclaimed.reattached.is_empty() && reclaimed.unknown.is_empty(),
        "{} keeps its node until the other node reconnects, got {reclaimed:?}",
        node.worker
    );
    assert_eq!(
        reclaimed
            .jobs_waiting_for_nodes
            .iter()
            .map(|waiting| &waiting.job_id)
            .collect::<Vec<_>>(),
        vec![&node.key]
    );
}

async fn open_rows_on(case: &SchedulerCase, started: &[StartedNode]) -> Vec<bool> {
    let mut on_instance = Vec::new();
    for node in started {
        let connection = case.scheduler.current_worker_connection_id(node.worker);
        let rows = case.assignments(&node.key).await;
        on_instance.push(
            rows.iter()
                .any(|row| row.finished_at.is_none() && row.worker_connection == connection),
        );
    }
    on_instance
}

#[tokio::test]
async fn a_running_pair_survives_a_server_restart() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    let started = running_reclaiming_pair(&case).await;
    let running = statuses(&case).await;
    let attempt = case
        .scheduler
        .cluster
        .book
        .attempt_of(&started[0].key)
        .await;
    let second = case.second_instance().await;
    case.write_stopped_instance_unlocked().await;

    reclaim_waiting_node(&second, &started[0]).await;
    second.run_dead_instance_pass().await;
    assert_eq!(statuses(&case).await, running, "the pair waits for W2");
    assert_eq!(reclaim_node(&second, &started[1]).await, attempt);

    assert!(
        second
            .signals(started[0].worker)
            .contains(&SessionSignal::TakeOverCluster {
                job_id: started[0].key.clone()
            }),
        "W1's session takes its node back"
    );
    assert_eq!(statuses(&case).await, running);
    let row = case.cluster(cluster).await;
    assert_eq!(
        (row.status, row.attempts_outside_budget),
        (ClusterJobStatus::Running, 0)
    );
    assert_eq!(open_rows_on(&second, &started).await, vec![true, true]);

    let failed = &started[1];
    second
        .fail(
            failed.worker,
            &failed.key,
            failed.assignment,
            failure(BuildFailureKind::Permanent),
        )
        .await;
    assert!(
        aborts_cluster(second.signals(started[0].worker)),
        "the restored attempt aborts W1's node"
    );
    assert_eq!(
        statuses(&case).await,
        vec![(ExecJobStatus::Queued, 0), (ExecJobStatus::Queued, 0)]
    );
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_node_report_held_until_the_take_over_settles_the_restarted_pair_completed() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    let started = running_reclaiming_pair(&case).await;
    let second = case.second_instance().await;
    case.write_stopped_instance_unlocked().await;
    reclaim_waiting_node(&second, &started[0]).await;
    second.run_dead_instance_pass().await;
    reclaim_node(&second, &started[1]).await;
    assert!(
        second
            .signals(started[0].worker)
            .contains(&SessionSignal::TakeOverCluster {
                job_id: started[0].key.clone()
            }),
        "W1's session replays its held report after this signal"
    );

    for node in &started {
        second
            .complete(node.worker, &node.key, node.assignment, Vec::new(), 0)
            .await;
    }

    assert_eq!(
        statuses(&case)
            .await
            .into_iter()
            .map(|(status, _)| status)
            .collect::<Vec<_>>(),
        vec![ExecJobStatus::Completed, ExecJobStatus::Completed]
    );
    let row = case.cluster(cluster).await;
    assert_eq!(
        (row.status, row.attempts_outside_budget),
        (ClusterJobStatus::Completed, 0)
    );
    for node in &started {
        let rows = second.assignments(&node.key).await;
        assert!(rows.iter().all(|row| row.finished_at.is_some()), "{rows:?}");
    }
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn nodes_aborted_during_the_take_over_restart_the_pair_instead_of_aborting_it() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    let started = running_reclaiming_pair(&case).await;
    let attempt = case
        .scheduler
        .cluster
        .book
        .attempt_of(&started[0].key)
        .await
        .expect("the pair runs in an attempt");
    let second = case.second_instance().await;
    case.write_stopped_instance_unlocked().await;
    reclaim_waiting_node(&second, &started[0]).await;
    second.run_dead_instance_pass().await;
    let late = &started[1];
    second
        .connect_reclaiming(late.worker, w_exec(pair_inventory()).zone(ZONE))
        .await;
    let connection = second
        .scheduler
        .current_worker_connection_id(late.worker)
        .expect("W2 is connected");
    second.scheduler.cluster.held_attempts.record_attempt_row(
        attempt,
        late.assignment,
        ReconnectedWorkerNode {
            worker: late.worker.to_owned(),
            connection,
            job_key: late.key.clone(),
        },
        Instant::now(),
    );

    let moved = second
        .scheduler
        .move_reconnected_attempt(attempt)
        .await
        .expect("the move runs");
    assert!(matches!(moved, TakeOverOutcome::Moved(_)), "{moved:?}");
    second
        .scheduler
        .retry_take_overs_abort_expired_nodes(Instant::now() + Duration::from_secs(3600))
        .await;
    assert!(
        second
            .scheduler
            .apply_attempt_move(attempt, moved, None)
            .await
            .is_empty()
    );

    for node in &started {
        let signals = second.signals(node.worker);
        assert!(
            aborts_cluster_job(signals.clone(), &node.key),
            "{signals:?}"
        );
        assert!(
            !signals.contains(&SessionSignal::TakeOverCluster {
                job_id: node.key.clone()
            }),
            "{signals:?}"
        );
        second
            .fail(
                node.worker,
                &node.key,
                node.assignment,
                failure(BuildFailureKind::Aborted),
            )
            .await;
    }
    assert_eq!(
        statuses(&case).await,
        vec![(ExecJobStatus::Queued, 1), (ExecJobStatus::Queued, 1)]
    );
    for node in &started {
        let rows = second.assignments(&node.key).await;
        assert!(rows.iter().all(|row| row.finished_at.is_some()), "{rows:?}");
    }
    let row = case.cluster(cluster).await;
    assert_eq!(
        (row.status, row.attempts_outside_budget),
        (ClusterJobStatus::Queued, 0)
    );
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_taken_over_node_released_as_lost_restarts_the_pair() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    let started = running_reclaiming_pair(&case).await;
    let second = case.second_instance().await;
    case.write_stopped_instance_unlocked().await;
    reclaim_waiting_node(&second, &started[0]).await;
    second.run_dead_instance_pass().await;
    let attempt = reclaim_node(&second, &started[1]).await;
    let taken_over = second
        .scheduler
        .cluster
        .taken_over
        .take(&started[0].key)
        .await
        .expect("W1's node waits for its session");
    assert_eq!(taken_over.cluster, attempt);
    second.signals(started[1].worker);

    second
        .scheduler
        .release_lost_member(started[0].worker, taken_over)
        .await;

    assert!(
        aborts_cluster(second.signals(started[1].worker)),
        "the surviving node on W2 is aborted"
    );
    assert_eq!(
        statuses(&case).await,
        vec![(ExecJobStatus::Queued, 1), (ExecJobStatus::Queued, 1)]
    );
    for node in &started {
        let rows = second.assignments(&node.key).await;
        assert!(rows.iter().all(|row| row.finished_at.is_some()), "{rows:?}");
    }
    let row = case.cluster(cluster).await;
    assert_eq!(row.status, ClusterJobStatus::Queued);
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_running_pair_is_aborted_when_nodes_reconnect_to_different_servers() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    let started = running_reclaiming_pair(&case).await;
    let second = case.second_instance().await;
    let third = case.second_instance().await;
    case.write_stopped_instance_unlocked().await;
    second.run_dead_instance_pass().await;

    reclaim_waiting_node(&second, &started[0]).await;
    reclaim_waiting_node(&third, &started[1]).await;

    assert!(
        aborts_cluster_job(third.signals(started[1].worker), &started[1].key),
        "the third instance aborts W2's node"
    );
    assert_eq!(
        statuses(&case).await,
        vec![(ExecJobStatus::Queued, 1), (ExecJobStatus::Queued, 1)]
    );
    let row = case.cluster(cluster).await;
    assert_eq!(
        (row.status, row.attempts_outside_budget),
        (ClusterJobStatus::Queued, 1)
    );
    second.requeue_unreclaimed_after(Duration::ZERO).await;
    assert!(
        aborts_cluster_job(second.signals(started[0].worker), &started[0].key),
        "the second instance aborts W1's node"
    );
    third.finish().await;
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_waiting_node_over_its_message_budget_requeues_the_restarted_pair() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    let started = running_reclaiming_pair(&case).await;
    let attempt = case
        .scheduler
        .cluster
        .book
        .attempt_of(&started[0].key)
        .await
        .expect("the pair runs in an attempt");
    let second = case.second_instance().await;
    case.write_stopped_instance_unlocked().await;
    reclaim_waiting_node(&second, &started[0]).await;
    second.run_dead_instance_pass().await;

    second.scheduler.abort_reconnecting_attempt(attempt).await;

    assert!(
        aborts_cluster_job(second.signals(started[0].worker), &started[0].key),
        "W1's waiting node is aborted"
    );
    assert_eq!(
        statuses(&case).await,
        vec![(ExecJobStatus::Queued, 1), (ExecJobStatus::Queued, 1)]
    );
    for node in &started {
        let rows = second.assignments(&node.key).await;
        assert!(rows.iter().all(|row| row.finished_at.is_some()), "{rows:?}");
    }
    let row = case.cluster(cluster).await;
    assert_eq!(
        (row.status, row.attempts_outside_budget),
        (ClusterJobStatus::Queued, 1)
    );
    second.finish().await;
    case.finish().await;
}

fn aborts_cluster_job(signals: Vec<SessionSignal>, key: &str) -> bool {
    signals
        .iter()
        .any(|signal| matches!(signal, SessionSignal::Abort { job_id, .. } if job_id == key))
}

#[tokio::test]
async fn a_take_over_with_an_unloadable_node_job_closes_every_dispatch_row() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    let started = running_reclaiming_pair(&case).await;
    let second = case.second_instance().await;
    case.write_stopped_instance_unlocked().await;
    reclaim_waiting_node(&second, &started[0]).await;
    second.run_dead_instance_pass().await;
    case.db
        .execute(&format!(
            "UPDATE exec_job SET status = 0 WHERE id = '{}'",
            node_rows(&case).await[started[1].node].id
        ))
        .await;

    second
        .connect_reclaiming(started[1].worker, w_exec(pair_inventory()).zone(ZONE))
        .await;
    let reclaimed = second
        .reclaim(started[1].worker, &[started[1].assignment])
        .await;

    assert!(reclaimed.reattached.is_empty(), "got {reclaimed:?}");
    for node in &started {
        assert!(
            aborts_cluster_job(second.signals(node.worker), &node.key),
            "{} is aborted",
            node.worker
        );
        let rows = second.assignments(&node.key).await;
        assert!(
            rows.iter().all(|row| row.finished_at.is_some()),
            "no open dispatch row blocks {}: {rows:?}",
            node.key
        );
    }
    let row = case.cluster(cluster).await;
    assert_eq!(
        (row.status, row.attempts_outside_budget),
        (ClusterJobStatus::Queued, 1)
    );
    second.finish().await;
    case.finish().await;
}

async fn reclaim_dropped_node(case: &SchedulerCase, node: &StartedNode) {
    case.connect_reclaiming(node.worker, w_exec(pair_inventory()).zone(ZONE))
        .await;
    let reclaimed = case.reclaim(node.worker, &[node.assignment]).await;
    assert!(
        reclaimed.reattached.is_empty(),
        "{} gets no node back, got {:?}",
        node.worker,
        reclaimed.reattached
    );
    assert_eq!(
        reclaimed
            .unknown
            .iter()
            .map(|(assignment, _)| *assignment)
            .collect::<Vec<_>>(),
        vec![node.assignment]
    );
}

#[tokio::test]
async fn an_abort_drops_the_held_node_and_aborts_the_other_worker() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    let started = running_reclaiming_pair(&case).await;
    let evaluation = node_rows(&case).await[0].evaluation;

    case.disconnect(started[1].worker).await;
    case.abort_evaluation(evaluation).await;

    let signals = case.signals(started[0].worker);
    assert!(
        signals.iter().any(|signal| matches!(
            signal,
            SessionSignal::Abort { job_id, .. } if *job_id == started[0].key
        )),
        "the running node is stopped: {signals:?}"
    );
    assert_eq!(
        case.scheduler
            .cluster
            .book
            .attempt_of(&started[1].key)
            .await,
        None,
        "the attempt is settled"
    );
    reclaim_dropped_node(&case, &started[1]).await;
    assert_ne!(
        case.cluster(cluster).await.status,
        ClusterJobStatus::Running
    );
    case.finish().await;
}

#[tokio::test]
async fn both_nodes_not_reclaimed_within_the_grace_requeue_without_retry() {
    let (case, cluster) = with_queued_cluster(pair_spec(1, false)).await;
    let started = running_reclaiming_pair(&case).await;

    for node in &started {
        case.disconnect(node.worker).await;
    }
    case.requeue_unreclaimed_after(Duration::from_secs(3600))
        .await;

    assert_eq!(
        statuses(&case).await,
        vec![(ExecJobStatus::Queued, 1), (ExecJobStatus::Queued, 1)]
    );
    let row = case.cluster(cluster).await;
    assert_eq!(
        (row.status, row.attempts_outside_budget),
        (ClusterJobStatus::Queued, 0)
    );
    for node in &started {
        reclaim_dropped_node(&case, node).await;
    }
    case.finish().await;
}

#[tokio::test]
async fn a_held_node_and_a_failed_node_restart_the_pair_with_no_retry_left() {
    let (case, _) = with_queued_cluster(pair_spec(1, false)).await;
    let started = running_reclaiming_pair(&case).await;
    let (failed, held) = (&started[0], &started[1]);

    case.disconnect(held.worker).await;
    case.fail(
        failed.worker,
        &failed.key,
        failed.assignment,
        failure(BuildFailureKind::Permanent),
    )
    .await;

    assert_eq!(
        statuses(&case).await,
        vec![(ExecJobStatus::Queued, 0), (ExecJobStatus::Queued, 0)]
    );
    reclaim_dropped_node(&case, held).await;
    case.finish().await;
}
