<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Waiting and Recovery

Four recovery cases exist for the scheduler. The scheduler can split a flake job across multiple workers. Evaluations that make no progress go to the Waiting state. Jobs that workers return go back to the queue. The scheduler can clean up leftover state after a server instance stopped.

```mermaid
flowchart LR
    P[Queued / Fetching / Evaluating*] -- no capable worker --> W[Waiting]
    B[Building] -- no worker fitting / graph stuck --> W
    W -- eval_workers, draining cleared --> P
    W -- workers fit / heal freeing a shared build --> B
```

## Fetch and Eval Split

`assign_queued_evals` (`gradient-scheduler/src/loops/eval.rs`) can ask the pool once per pass for an idle evaluation-only worker (`WorkerPool::has_idle_eval_only_worker`). Such workers are active, with `eval`, without `network` and without a job.

| Pool at assignment | Job steps |
|---|---|
| An idle evaluation-only worker present | `[FetchFlake]`, then a follow-up `[EvaluateFlake, EvaluateDerivations]` |
| Otherwise | `[FetchFlake, EvaluateFlake, EvaluateDerivations]` in one job |

- **Decision per pass:** one idle worker will split every evaluation queued in that pass.
- **Source:** a repository evaluation must carry `FlakeSource::Repository` as source. A `/nix/store/...` source (`gradient build` upload) must carry `FlakeSource::Cached` as source. That source will still run `FetchFlake` to resolve inputs with the project SSH key (`flake_job_for_eval_source`).
- **Routing:** `WorkerCaps::can_eval` (`gradient-pool/src/worker_caps.rs`) will require `network` for a `FetchFlake` step and `eval` for an evaluation step. Repositories behind an SSH URL also need `secrets` (`WorkerCaps::can_fetch`).
- **Follow-up:** `handle_job_completed` (`job_handlers/build_status.rs`) can return the evaluation to `Queued` after `JobCompleted` of a fetch-only job. The dispatch pass can then find `evaluation.flake_source` and the latest dispatch `Completed` and enqueue `PendingEvalJob::cached_followup` under the same `eval:{id}` key. Follow-ups survive server restarts. Any server instance can assign a follow-up. Follow-ups carry the source as a required path in addition to `FlakeSource::Cached`. Evaluations fail permanently without `flake_source`.
- **Worker side:** Evaluation workers fetch the source from the cache instead and evaluate `path:<store path>?rev=<commit>`. `self.rev` can keep the commit (`gradient-worker/src/executor/eval.rs`) from the source fetch.
- **Steering:** `ReserveFetchWorkersRule` (`gradient-pool/src/score/rules/builtin.rs`) will score a worker with `network` at `-300 * (1 - idle / total)` for a job without `FetchFlake`. The penalty will fade as workers go idle. The rule will never refuse the job. See [Scoring](scoring.md).

## Waiting Reasons

The waiting pass `refresh_waiting_state` (`gradient-scheduler/src/waiting_state.rs`) can run in the 5 s timer pass of the build dispatch. Kicks skip the waiting pass. Waiting reasons can lag up to 5 s behind. The pass can scan all in-flight evaluations. It can write a reason into `evaluation.waiting_reason` only on a change of the JSON. The first pass after a fleet change can take longer. A worker that connects or leaves can change the reason of every waiting evaluation and that pass writes each changed reason. A kick that arrives during such a pass waits for its end.

| `WaitingReason` | Parked from | Unparked | Owner |
|---|---|---|---|
| `eval_workers { capability, connected_workers }` | `Fetching` with no `network` worker, or no worker with `network` and `secrets` for an SSH repository (capability `secrets`). `Queued`, `EvaluatingFlake`, `EvaluatingDerivation` with no `eval` worker. A `Queued` evaluation with a fetched source needs only an `eval` worker. Evaluations stay out of `Waiting` while the eval job has a live dispatch, or after the latest dispatch of a started evaluation is complete. | To `Queued` once the capability can connect | Waiting pass |
| `workers { unmet, connected_workers, available_architectures }` | `Building` with no worker that can fit the `(architecture, required_features)` of any blocking shared build | To `Building` once one worker can fit. To `Aborted` after 300 s on the same `unmet` set, unless `wait_for_workers` can be set on the task | Waiting pass |
| `graph_stuck { pending_shared_builds }` | `Building` with a fitting worker for every blocking shared build, yet none can be handed out | To `Building` once the heal can free a shared build | Waiting pass |
| `upstream_caches { pending_shared_builds, failing_upstream_caches }` | `Building` with a fitting worker, but a blocking shared build without an [upstream answer](upstream-substitution.md#no-answer). The list holds every upstream cache with errors in the last 5 minutes | To `Building` once every upstream cache can answer | Waiting pass |
| `more_memory_workers { builds_waiting_for_memory, needed_free_memory_mb }` | Stays in `Building`. No build of the evaluation is running and at least one build that ran out of memory waits for a worker with more free memory | Reason removed once a build of the evaluation starts, or once no larger worker is connected | Waiting pass |
| `draining` | Every in-flight evaluation during a fleet drain | End of drain (`set_draining`): completed walks lead to `Building` (`status_after_draining`). Other cases lead to `Queued`. The server can keep the waiting state at server start while the stored `fleet_settings.draining` flag is on. | Waiting pass |
| `approval`, `no_cache` | Trigger conditions | Webhook and cache hooks (`gradient-ci/src/unpark.rs`) | Never touched by the waiting pass |
| `cache_storage_full` | `Queued` with every writable project cache full, before the job enters the queue | To `Queued` by cache maintenance (`unpark_storage_full_all`) once one cache has room | Eval dispatch pass (`gradient-scheduler/src/full_caches.rs`) |

- **VM Kinds:** The [VM kinds](../proto/federation.md#vm-kinds) of connected proxies count as workers here. Evaluations with a matching VM kind can stay out of `Waiting` before a VM connection.
- **Pre-build parks** can skip each shared build the evaluation already batched. A stall mid-walk can still park.
- **Blocking builds** name the shared builds kept by `blocks_evaluation`, in a status that can still be wanted. The pass can leave out a shared build that nothing wants.
- **Counters first:** `phase_from_counters` can decide without reading a shared build. `named = 0` can hand the evaluation to the pre-build rules. `active = 0` can let `check_evaluation_done` finalize the evaluation. `building > 0` can keep the `Building` status.
- **Unbuildable abort:** `unbuildable` (`gradient-scheduler/src/unbuildable.rs`) can hand a `workers` park with a non-empty `unmet` set back to the scheduler. Two conditions apply: the park is older than 300 s, and the task can have `wait_for_workers = false` set. `abort_unbuildable_evaluation` can mark the evaluation `Aborted` and abort its shared builds. The function can also record a warning naming each missing architecture and feature set. The grace period can keep a server restart or worker redeploy from aborting work before the pool is back.
- **Shared build read:** otherwise `BuildabilityChecker` can read every blocking shared build. `AssessmentMemo` can reuse the verdict for up to 60 s while the counters and the pool fingerprint stay equal. An empty read can recount the drifted counters and finalize.
- **Own Pool:** Two Postgres connections in a separate pool serve the waiting pass. Those connections get session limits `statement_timeout` 5 seconds and `lock_timeout` 2 seconds (`waiting_state.rs`). No configuration option can change these values.
- **Time Budget:** Passes refresh evaluations for up to 30 s (`WAITING_REFRESH_TIME_BUDGET`). Evaluations that passes skip come first in the next pass. Logs record the message `waiting refresh exhausted time budget` at INFO on the first pass of a streak of passes that use up the budget. Later passes in that streak log it at DEBUG. Passes within the budget end the streak.
- **Failures:** Failed refreshes of one evaluation produce a warning with the log fields `evaluation_id`, `error_kind`, `sqlstate` (`55P03` lock timeout, `57014` statement timeout). The pass continues with the next evaluation. Consecutive failures of that evaluation with the same error log only at DEBUG after the first warning. A successful refresh or a different error ends that streak.

## Graph-Stuck Heal

A `workers` verdict with an empty `unmet` set triggers the heal. `attempt_graph_unstick` then sends `Transition::Repair { scope: RepairScope::Unstick }` to the [graph writer](shared-builds.md#graph-writer) and re-assesses without the memo. The [repair pass](repair-pass.md) `repair_build_graph` (`gradient-db/src/graph/repair.rs`) performs the steps below. The first failed step fails the transition.

1. `requeue_failed_closure`: thaw failed shared builds in the closure back to `Created`. Under `Unstick`, a deterministic build failure and its subtree stay untouched.
2. `repair_cached_shared_builds_for_eval`: complete shared builds whose outputs all sit in the cache, then run `advance_fetchable` for the builds that need it.
3. `repair_dependency_failed`: mark builds as failed when they depend on a build with a lasting failure.
4. `adopt_pending_closure`: name orphaned pending shared builds for the evaluation, then update their needs-build marks.
5. `promote_closure`: queue every build that now meets the queue conditions.

| Driver | When |
|---|---|
| Waiting pass | On entry to `graph_stuck` and on every change of `pending_shared_builds` (`unstick_due`) |
| `graph-stuck-reheal` pass | Every `metrics.graphConsistencyIntervalSecs` (300 s, also with value `0`) for each `graph_stuck` evaluation |
| Counters | Queueing the set the moment its queue conditions hold |

- **Lost `.drv`:** `recover_drv_stuck_evals` checks evaluations stuck in `graph_stuck` for over 120 s. The target is a shared build with recorded inputs that needs a build and is not available in a cache. Such a build has every dependency done and neither a `.drv` text nor a `.drv` NAR. `trigger_drv_recovery` starts a `DrvRecovery` evaluation of the same commit for it. A `DrvRecovery` evaluation stuck the same way fails.
- **Builds without recorded inputs:** `recover_drv_stuck_evals` can also check wanted `Created` builds that have no recorded inputs. The check can include evaluations with worker wait, upstream cache wait or `graph_stuck` for over 120 seconds. Such builds are either jobs of the evaluation or runtime dependencies of a job without a complete closure. Builds available in a cache don't count. Only the evaluation walk can record inputs. No probe can reach those builds. `trigger_drv_recovery` can start `DrvRecovery` evaluations of the same commit for those builds. This check can repeat at most every 10 minutes per evaluation. The check can also clear the recorded inputs of builds with an input source missing from the cache. The next evaluation walk can then push that source again.

## Returned Jobs

Returned jobs go back to the pending jobs. The server can score such a job again at the next request of any worker. Workers keep no job list of their own.

| Event | Mechanism |
|---|---|
| Enqueue | `SchedulerMsg::Enqueue` can add the job to pending jobs and signal workers with live idle slots. Cached follow-ups that reuse `eval:{id}` take the same path |
| Reject | `SchedulerMsg::Rejected` can return a job to the pending jobs. `JobTracker::record_rejection` can keep a build or evaluation away from the worker that rejected it for 30 minutes, while another capable worker has not rejected it. Reject can also signal workers with free capacity and a live idle slot |
| Disconnect | Jobs of a worker gone without reclaim, or not reclaimed within its grace, return to pending jobs and signal workers with free capacity and a live idle slot. Jobs whose worker reported their end before it left stay active until the server applied that report. |
| Removal by a proxy | Jobs of a [worker that its proxy removed](../proto/federation.md#lost-connections-and-removal) return to pending jobs at once. The removal does not count as a lost worker |
| Lost claim | `SchedulerMsg::ReturnUnclaimedAssignment` drops the job from the tracker without a signal. The worker keeps its idle slot while it has free capacity. After 3 lost claims in one request, `SchedulerMsg::ReOffer` wakes workers with live idle slots |
| Failed claim | `SchedulerMsg::ReturnUnclaimedAssignment` returns the job to pending jobs without a signal. The worker keeps its idle slot while it has free capacity. The next 5 s `ReOffer` wakes workers again, so a failing database cannot bounce the job between idle workers |
| Timer pass | The 5 s timer pass of the build dispatch sends `SchedulerMsg::ReOffer` to wake workers with live idle slots while a job is pending |

## Recovery After a Server Stop

Running a pass at startup won't restore the work of a stopped server. Background passes on the remaining server instances take over that work. Each of these passes can run on one server instance per period (`FleetPass`).

| Pass | Period | Effect |
|---|---|---|
| `dead-instance-termination` (`end_dead_instances` in `gradient-db/src/maintenance/recovery.rs`) | 5 s and once at startup | End of each server instance whose liveness lock stayed free for 6 s. Close of its worker connections with `ServerEnded`, with their jobs held for `proto.assignmentReclaimGraceSecs`. Close of its open [cluster attempts](clusters.md) that can't wait for their node workers and a requeue of their member jobs. Close of held attempts after the hold ended. Release of its pending deliveries, event batches and evaluation holds |
| `closed-worker-job-requeuer` (`abandon_open_assignments_for_inactive_workers`) | 10 s | Close of open dispatch rows outside cluster attempts after their worker connection closed and the hold ended without a reconnect. Requeue of their jobs as a lost worker |
| `orphaned-dispatch-requeue` (`orphaned_dispatch_pass`) | 60 s | Backstop for a lost requeue. Requeue of shared builds still in `Building` state whose latest dispatch row closed as `Abandoned` over 900 s ago. Requeue of exec jobs with stale open attempts |

- Open dispatch rows outside cluster attempts stay open through the hold. A worker can [reclaim](../proto/jobs.md#abort-and-lost-workers) those rows on any server instance. The build can keep `Building` state and attempts.
- `gradient-web/src/lib.rs` can read the saved draining flag (`Draining::reload_from_postgres`) at startup.
