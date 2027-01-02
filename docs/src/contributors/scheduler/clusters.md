<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Cluster Jobs

Cluster jobs group existing jobs. Those jobs start together on separate workers. Evaluation jobs, build jobs, and the nodes of an exec job can join as members. Groups start in full or not at all. Members stay regular jobs and carry a reference to their cluster. Every try of the whole group counts as a cluster *attempt*.

```mermaid
flowchart LR
    C[cluster_job] --> M[cluster_member]
    C --> A[cluster_attempt]
    M --> E[evaluation]
    M --> R[exec_job]
    M --> B[derivation_build]
    A --> D[dispatched_job]
```

## Tables

| Table | Links to | Role |
|---|---|---|
| `cluster_job` | - | The group record. Holds `status` (`Queued`, `Running`, `Completed`, `Failed`, `Aborted`), `same_zone`, `attempts`, `attempts_outside_budget` and `retry_budget` |
| `cluster_member` | `cluster_job` | One job in the group. Names exactly one of `evaluation`, `derivation_build` (the shared build) or `exec_job` (one node), plus `role`, `primary` and `pin` |
| `cluster_attempt` | `cluster_job` | One try of the group. Tracks `created_at`, `started_at` (set only after every member accepted), `finished_at`, and `outcome` (`Succeeded`, `Failed`, `PrepareFailed`, `Aborted`) |
| `dispatched_job` | `cluster_attempt` | The assignment row for a single member. Stays `NULL` for a standalone assignment |

| Constraint | Effect |
|---|---|
| `CHECK (num_nonnulls(evaluation, derivation_build, exec_job) = 1)` | A member names exactly one job. Two or none count as invalid |
| `idx-cluster_member-evaluation` (unique on `evaluation, coalesce(eval_index, 0)`), `idx-cluster_member-derivation_build`, `idx-cluster_member-exec_job` (unique, partial) | A job can belong to at most one cluster. A split evaluation can hold one member per `eval_index` |
| `idx-cluster_attempt-open` (unique on `cluster_job WHERE finished_at IS NULL`) | A cluster can hold at most one open attempt |
| `dispatched_job.cluster_attempt` `ON DELETE SET NULL` | Member rows survive their attempt as plain telemetry |
| `cluster_member`, `cluster_attempt` `ON DELETE CASCADE` | The hourly retention pass can remove a finished cluster job past [`retentionDays`](../../reference/configuration.md#general). Once evaluation garbage collection removed the members, deletion happens immediately. Active cluster jobs never get deleted by the pass |

## Claim

The `claim_cluster` function in `backend/gradient-db/src/scheduling/cluster/claim.rs` runs all of its steps inside a single transaction.

1. Insert the `cluster_attempt` row, on the condition `cluster_job.status = Queued`. A conflict on `idx-cluster_attempt-open` will insert nothing (`ON CONFLICT`).
2. Claim each member with `claim_assignment`, the single-assignment claim statement. Claims set `cluster_attempt` and use the start condition of the member.
    - Members retain their own job keys `eval:<evaluation>`, `build:<shared_build>` or `exec:<exec_job>`.
3. The first statement inserting nothing will roll the whole transaction back. The return value of `claim_cluster` is then `false`.

- `idx-cluster_attempt-open` can arbitrate between server instances claiming one cluster. `idx-dispatched_job-open-job` can do the same for a single job.
- A member already open as a single assignment will lose its claim, and the whole attempt will roll back.

## Close

`close_cluster_attempt` can close an attempt with its outcome only while the attempt is open. The same transaction must mark every open member row of the attempt as `Abandoned` too.

- A second close (a prepare timeout racing a member failure) will return `false` without touching anything.

## Tracking

| Stage | Where a member is | Rule |
|---|---|---|
| Can start | Cluster book, under its own key | The eval and build assignment passes fetch each batch's memberships with one query (`cluster_membership`). Members of a `Queued` cluster enter the book. Members of any other cluster wait for that cluster. Non-members queue as before. |
| Waiting | Cluster book | A cluster can start only after every member arrived. A member key in the book count as tracked. A member that can no longer run (resync removal, evaluation cancel) hold its cluster back until the feed bring the member back. |
| Running | Active jobs, marked with its attempt | A reject, a revoked peer or a disconnect can never requeue a member as a single job. |

- Member evaluations always run in one job, never as a split fetch-only job. A split job can place its follow-up outside the cluster. Companions of a [split evaluation](#split-evaluations) evaluate from the source the primary fetched.
- An empty answer to `RequestJob` record an idle slot `(worker, kind)` for the worker. An assignment, a full worker or a disconnect clear the slot. A lost or failed claim keeps it while the worker has free capacity. The planner can ignore entries older than 25 s (two worker heartbeats). Idle slots give the planner the only view of free capacity.
- The placement pass can score members against the [store summary](../proto/capabilities-and-dispatch.md#store-summary) of each connected worker. The function for single-job assignment (`take_best_of_kind`) cannot select a member.

## Placement

The `cluster-dispatch` pass can run every 5 s. The pass can also start right after the member jobs of a split evaluation are queued. Expire overdue prepares first. Then place all clusters that can start, prioritized clusters before the oldest ones. Dissolve split evaluations past their wait limit last. Splits with queued jobs get a placement attempt before that step.

- A worker can seat a member when three conditions hold. It must have an idle slot of the member's kind, match the member's `pin`, and be able to run the job (capabilities, project access).
- Bipartite matching: each member sits on its own worker, one worker per member.
- Workers that a [proxy](../proto/federation.md) added never receive a member of a cluster job.
- Under `same_zone`, all members sit in one zone. Workers without a zone form a zone of their own.
- Use [store summaries](../proto/capabilities-and-dispatch.md#store-summary) to choose the zone where the sum of missing NAR sizes is smallest. Consider only zones that can hold all members.
- Once the pass seats a worker for one cluster, it cannot offer that worker to the next cluster.
- A cluster that cannot fill all seats must wait. Single assignment follow separate rules and remain unchanged.

## Prepare and Start

1. The scheduler can claim the cluster and all its seats in a single step. It refuse the claim when a seat's worker turned busy after the snapshot.
2. `claim_cluster` write the attempt plus a `dispatched_job` row for every member. Each build member get an `Assigned` transition.
3. Every seat session send `AssignJob` with `cluster` (`attempt`, `role`, `index`, `hold_secs`). The worker hold the job and do not start it.
4. Once every member accept, `start_cluster_attempt` mark the attempt started and the cluster `Running`. All member then receive `StartCluster` with the roster.

| Event | Result |
|---|---|
| Every member accepted | `StartCluster` to every member |
| A member rejected | Attempt closed `PrepareFailed`, `AbortCluster` to every member, cluster waiting again after a random time between 10 s and 25 s |
| `scheduler.clusterPrepareTimeoutSecs` passed before the attempt started | Same as a reject |
| A held member reporting `JobFailed` before the start (hold expired, drain, `AbortJob`) | Same as a reject. The report never reach the build or evaluation |
| The claim is lost | Nothing written. The member go back to the assignment pass, and those pass re-read their cluster |

- A failed prepare do not consume the cluster's retry budget.
- Set `hold_secs` to `clusterPrepareTimeoutSecs` plus 10 s. A worker that never receive `StartCluster` release the slot on its own.

## Signals

- A `ClusterSignal` can be forwarded by the server only from a member of a started attempt. In every other case the server discards the signal.
- Set `to` to target a single member by role and index. Omit `to` to deliver the signal to every member.

## Recovery

When a member reports `JobCompleted` or `JobFailed`, its job can be released. The build or evaluation transition has to wait for the attempt verdict. The first deciding report settles the attempt, and that verdict then applies to every member.

| Verdict | When | Attempt | Cluster | Members |
|---|---|---|---|---|
| Complete | Every member succeeded, or the primary succeeded | `Succeeded` | `Completed` | Reported members settle. Still-running ones end `Aborted` |
| Retry | A member failed or was lost, budget left, every member can still start | `Failed` | `Queued` | Every member job going back to the assignment passes |
| Fail | Same as Retry without budget, or a member can no longer start | `Failed` | `Failed` | Members settle with their own outcome. Requeueing failure kinds become `Permanent`. Survivors end `Aborted` |
| Abort | An evaluation abort reached a member | `Aborted` | `Aborted` | Survivors end `Aborted` |

- Reports that arrive while the attempt is being settled follow the decided verdict.
- Members with an open attempt count as tracked. The `closed-worker-job-requeuer` pass and the evaluation watchdog leave their rows to the attempt verdict.
- `cluster_job.retry_budget` can hold the count of automatic retries after the first start. A requeue needs `attempts - attempts_outside_budget <= retry_budget`. This budget is separate from the per-evaluation assignment budget. A user retry of a build disregard it.
- `cluster_job.creator_server_instance` can hold the server instance that split the evaluation. Other running instances leave that split unchanged and never dissolve the split, even past its wait limit. Any instance can shrink or dissolve the split after the end of its creator.
- Members lost with their worker, or reaped after an unconfirmed abort, report into the same verdict.

## Aging Reservations

A cluster can be ready to start while no set of workers remain idle long enough to satisfy `scheduler.clusterReserveAfterSecs` (600 s). In that case, the cluster reserve a placement instead of waiting for idle workers to line up by chance.

- Target: the planner select a match across all connected eligible workers, seating idle workers first.
- Seats: a reserved worker keeps its current jobs, but the scheduler assign no new job of the reserved kind to it.
- Commit: once every seat reach an idle state, the reservation commit like a normal placement.
- One at a time: a single cluster can hold a reservation at any moment. Other clusters plan over the unreserved idle workers.
- Release: Reservations expire after `scheduler.clusterReserveTimeoutSecs` (1800 seconds), when workers with seat assignments disconnect, or when clusters leave the queue. Clusters get one `scheduler.clusterReserveAfterSecs` period after the timeout before a new reservation. Other clusters can reserve during that period. Other releases allow a new reservation at the next planning pass.

## Split Evaluations

One evaluation can run on multiple eval workers as a cluster job. The primary member can fetch the flake and plan the shards. All members then take shards from a Postgres queue. They stop at an empty queue.

```mermaid
flowchart LR
    D[eval-dispatch] -->|decide_split| C[cluster_job]
    C --> P[primary]
    C --> M[companions]
    P -->|plan| Q[(eval_shard)]
    Q -->|take| P
    Q -->|take| M
```

### Creation

`decide_split` in `backend/gradient-scheduler/src/eval_split/create.rs` can run once per queued evaluation, before routing.

| Rule | Effect |
|---|---|
| Task without `multi_node_evaluation` | No split |
| No learned costs for the task, or no measured time on one worker | No split. Keep the task's first evaluation on one worker. |
| Seats | Distinct idle eval workers, at most `MAX_SPLIT_MEMBERS` (4). Workers with the `federate` capability and workers that a proxy added are excluded |
| Member count | The planner can compare the time on one worker with the time on all free workers. See [Split Forecast](#split-forecast). No split below 2 workers. |
| One transaction | No open eval dispatch of the evaluation, then the `cluster_job` row, the members and the `eval_split` row |
| Placement | A worker can seat a member only with free memory of at least `min_free_ram_mb`, the largest `max_peak_rss_mb` of the task. `federate` workers never seat a member |
| Too few free seats | `cluster-dispatch` can delete companions with the highest `eval_index` if 2 or more seats are free. The number of members then drops to the number of free seats at once. Retries shrink the split the same way. The same pass can delete unstarted splits if fewer than 2 seats are free. Splits that started earlier wait for workers until `dissolve_after` |
| Unplaced | Clusters that remain `Queued` after `dissolve_after` get removed by `cluster-dispatch`. Evaluations stay on one worker after that. The cap is the predicted gain, at least 5 seconds and at most 30 seconds. Retries start with a fresh 30-second limit. Server restarts grant a new limit to the split only while `attempts <= retry_budget`. Repeated restarts can't extend the wait indefinitely. The wait time plus the time on one worker counts as a measured split time. Splits that no worker can accept count as slow. Later evaluations stay on one worker. |

- The in-memory set of decided evaluations can only save work. A restart can repeat a decision.
- Splits that wait for workers only get an aging reservation when `scheduler.clusterReserveAfterSecs` is shorter than the 30-second maximum wait time.

### Split Forecast

`choose_worker_count` can compare two ways: one worker, or all free workers. The code is in `backend/gradient-scheduler/src/eval_split/planner.rs`. Both ways follow the same rules.

- The time of a way is the lower median of the last 5 measured times. Single slow or fast measurements have little effect.
- A split can use at most 90% of the single-worker time.
- The server can measure the slower way again after 5 to 40 evaluations. A larger time difference means more evaluations in between. Ways with fewer than 2 measurements get a new one after 5 evaluations.
- `eval_task_cost` can store the times for each worker count. New worker counts start from the times of the nearest measured split.
- Both times come from the server clock and end at report merge. Single-worker times start at dispatch. Split times start at the creation of the cluster job. Worker waits, retries and lost members are part of the time.
- Failed evaluations on one worker store no time. Aborted evaluations store no time.
- A split with an error or with failed shards stores its elapsed time plus the median time on one worker. The time counts for the number of workers chosen at the start (`eval_split.worker_count`), even if a retry ran with fewer members. The same split is then not chosen again and again.
- A split stores no time after a permanent error of its first job before `planned_at`.
- Mostly cached evaluations store no time. They have less than half of the thunks of the largest recent evaluation with the same worker count.
- Up to 10 evaluations per worker count store no time after a project became much smaller, and the old times stay until then.
- The rows in the table below show predictions for tasks without a measured split. The planner can multiply set startup time, shard work and the largest entry point by a ratio. That ratio is the measured time on one worker divided by the predicted time on one worker. The margin and the 250 ms per shard are fixed times that don't get the ratio.

| Members | Predicted Time |
|---|---|
| 1 | One worker: startup of every set + total work / 4 subprocesses, at least the time of the largest entry point |
| 2 or more | Assign each shard to the first free member. Members pay for set startup once. Shards add 250 ms each. Multiply the work of each shard by the repeat factor. The result is at least the time of the largest entry point. Add a safety margin of 10 s. |

- Repeat factor: `1 + 0.4 * (members - 1)`. All members repeat common work, because their attributes use the same Nix values. The share of 0.4 is an assumption. Measured split times replace the forecast.
- Safety margin: Database writes and uneven shard sizes fit inside a fixed 10-second margin. Measurements showed that setting up additional workers took only about 2 seconds.

| Example | Members | Predicted | Measured | Decision |
|---|---|---|---|---|
| 24 independent packages, 50 s on one worker | 3 | 41 s | 24.5 s | Split |
| perl and python package sets of nixpkgs, 24.9 s on one worker | 2 | 29.4 s | 27.6 s | One worker |
| The same package sets | 4 | 25.9 s | 28.2 s | One worker |

[Cost Estimates](../eval-metrics.md#cost-estimates) can explain the measurements behind the forecast.

### Members

| Member | Job key | Role |
|---|---|---|
| Primary (`eval_index` 0) | `eval:<evaluation>` | `split-evaluation-primary` |
| Companion (`eval_index` 1..n-1) | `eval:<evaluation>:<index>` | `split-evaluation-companion` |

- Member keys get one job each from the eval assignment pass.
- A worker that evaluates one part of a split evaluation accepts no other evaluations until that part finishes.
- Open eval `dispatched_job` rows keep an evaluation in the dispatched state.
- Evaluation aborts cancel every possible member key.
- Members attach a root for garbage collection to the source before download and keep it through the end of the evaluation.

### Shard Queue

| Table | Content |
|---|---|
| `eval_split` | One row per split evaluation: `cluster_job`, `worker_count` (chosen at the start), `source_store_path`, `fingerprint`, `planned_at` |
| `eval_shard` | One row per shard: `pattern`, `children`, `predicted_ms`, `state`, `attempts`, `reported_by_job`, `taken_job` |

| `state` | Meaning |
|---|---|
| `Queued` (0) | Waiting for a member |
| `Running` (1) | Taken by `taken_job` |
| `Done` (2) | Listed |
| `Failed` (3) | Lost twice. The evaluation starts again on one worker |
| `Split` (4) | Replaced by two halves |

- A take is one `UPDATE` with `FOR UPDATE SKIP LOCKED`. Two members asking at once get different shards.
- Take order: the member's own deferred sets, planned shards, deferred sets of other members, then lowest `seq`.
- Appends lock the `eval_split` row first. `seq` values stay unique per evaluation.
- The server can only answer `Finished`, when no shard is `Queued` or `Running`.
- A member can have at most two running shards. A worker can request a second shard with the first shard still on the list. The second shard can keep other evaluation subprocesses busy while the slow attribute can finish the first. Servers older than protocol 55 receive one shard at a time.

- Requests from members without a running shard wait on the server for up to 20 seconds until work is available. Sources, plans, returned shards and last completed shards each trigger an immediate response. `Wait` is the response after 20 seconds.
- Waiting requests check the database every second. Another server instance can change the queue.
- All lookups and acquisitions first lock the assignment of the request. A request with a closed assignment can receive only `Wait`. It can never receive a shard. A retry with the same worker and job key can create a new assignment.
- The server can hold at most one waiting request per job key. A new request can end the old request without a response.
- Connection loss and server shutdown also end the wait with `Wait`.
- Requests that contain shards in `held` get an immediate response. Members can use `Wait` to split running shards across free subprocesses.
- Previous evaluation results from the same worker never delay the response to a shard request. Source reports and plan reports go into storage before the server can read the next message on that connection.
- The `Done` marks for reported `finished` shards wait in the job event lane behind those evaluation results. `Done` shards always have a committed result.
- The job take step can treat the shard as held before arrival of the `Done` mark. The server can answer `Finished` only after that mark, because the shard is still `Running`.
- Failed `Done` marks leave the shard as `Running`. Later job takes return the shard to the queue.
- Panics during checks or saves of evaluation results by the server cause the evaluation to fail with an error message. The evaluation does not complete without the derivations of that result.

### Recovery

| Event | Result |
|---|---|
| Primary lost or failed before `planned_at` | Retry of the attempt, as for any cluster |
| Source announcement the server cannot store, before `planned_at` | The server fails the primary. Retry of the attempt |
| Primary lost or failed after `planned_at` without a stored source | Retry of the attempt. Companions cannot evaluate without the source |
| Member lost or failed after `planned_at` | Its running shards go back to the queue. No verdict. The others continue |
| Returned shard with 2 or more children | `Split` into two queued halves |
| Returned shard with 1 child or none | Queued again once (`MAX_SHARD_ATTEMPTS` = 2), then `Failed`. The evaluation starts again on one worker |
| Every member lost after `planned_at` | Retry. The queue survives into the next attempt. Staged `EvalStats` of the failed attempt get deleted |
| Lost `EvalResult` messages of any member | Retry without the old plan, because results of finished shards can be missing |
| Split without retries left | The evaluation starts once more on one worker. The failed `cluster_job` row prevents another split and a second fallback |
| Permanent error of the primary, for example in the Nix code | The evaluation fails at once, without a retry or a fallback. The same error in a companion alone leads to one evaluation on one worker |
| Request with a member key whose running shard is absent from both `finished` and `held` | That shard returns to the queue first |

### Verdict

- Members can only report success, after `Finished`. Members send their `EvalStats` before the success.
- The verdict can only come after a report from every member. One success among those reports can settle the attempt as `Complete`.
- Members still taking shards get `Finished` on the next request. Members of a completed attempt never receive an abort.
- Aborted members end the attempt as `Abort` at once.
- The evaluation completion can happen once, for the first success. The merge of the staged `EvalStats` then covers every member.

## Exec Jobs

Exec apps with `nodes > 1` produce a cluster job at evaluation time. All the writes share one transaction. Those writes are the `cluster_job`, one `exec_job` row per node, and one member per row.

| Field | Value |
|---|---|
| `same_zone` | `true` |
| `retry_budget` | `3` |
| Member | `role = "node"`, `primary = false`, `pin = NULL`, index = `exec_job.node_index` |
| Job key | `exec:<exec_job>`, one per node |

- Exec members with a hold take a guest address lease on the worker. Workers include that address in `AssignJobResponse.endpoint`.
- Entries in the `StartCluster` roster list the address as `ClusterPeer.endpoint` for the member. The server can also write the address to `exec_job_attempt.guest_address`.
- Workers free the address if a hold ended before `StartCluster`.

### Exec Verdict

Exec clusters swap the verdict above for `exec_verdict`. Checks run in table order.

| Verdict | When | Requeue | Nodes |
|---|---|---|---|
| Complete | Every node succeeded | - | `Completed` |
| Abort | A node aborted | - | Every node `Aborted` |
| Retry | A node lost | Inside `retry_budget` | `Queued`, no retry used |
| Fail | A node failed with `keepRunning`, after every node reported | - | Own outcome per node |
| Restart | A node failed or timed out without `keepRunning`, retries left | `attempts_outside_budget + 1` | `Queued`, one retry used on every row |
| Fail | Same as Restart without retries, or Retry without budget | - | Own outcome per node, survivors `Aborted` |

- Nodes of a launched multi-node exec job wait for their worker after connection loss. The wait time is `proto.assignmentReclaimGraceSecs`, the same grace period as for a single job.
- Workers back on the same server instance within the grace period reattach their nodes. The attempt can continue with no requeue and no retry.
- Nodes with no reuse within the grace period count as lost. The server can assign a Retry verdict to a lost node. An interruption of a waiting node can lead to an Abort verdict.
- A stopped server instance can leave started attempts open. The `dead-instance-termination` path can hold those dispatch rows until `worker_connection.jobs_held_until`.
- Node workers keep that attempt when they returned to the same server instance within the grace period. The same instance can move all dispatch rows of the attempt to the new connection in one transaction (`reassign_held_dispatches`). That instance can also rebuild the roster from the database.
- Nodes that returned to a different server instance end that attempt. The instance that detected a split can requeue all nodes of the last phase at `attempts_outside_budget + 1`. That instance can also send `AbortJob` to its nodes.
- Expired holds terminate the attempt in the same way. The `dead-instance-termination` path can close those attempts (`close_expired_attempts_and_requeue_cluster`).
- Attempts that didn't start, attempts with an ended member and attempts with a member without an open VM attempt end immediately (`close_ended_server_attempts`).
- Requeues after a server stop never count toward `retry_budget`.
- Late survivor reports for closed attempts change nothing.

## Related

- [Shared Builds](shared-builds.md)
- [Waiting and Recovery](waiting-and-recovery.md)
- [Workers: Zones](../../concepts/workers.md#zones)
- [Jobs: Cluster Members](../proto/jobs.md#cluster-members)
- [Exec Jobs: Multi-Node Jobs](../exec/index.md#multi-node-jobs)
- Find the `gradient-cluster` VM test in `nix/tests/gradient/cluster/`.
- Find the `gradient-exec` VM test in `nix/tests/gradient/exec/` with a two-node job.
