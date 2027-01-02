<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Repair Pass

Some graph state sits beyond the reach of any event. The `repair_build_graph` function heals that state. Background loops in the scheduler re-drive what a lost message left behind.

Every status move on a shared build carries consequences. One emitter, `emit_transition_effects`, covers all of them. Both functions live inside the graph writer.

```mermaid
flowchart LR
    T[Transition] --> A[Graph writer]
    A --> R[repair_build_graph]
    A --> E[emit_transition_effects]
    R --> E
    E --> O[(pending deliveries)]
    O --> F[Effects actor]
    E --> Q[StartableSet] --> D[Build assigner]
```

## Repair Scopes

Run `gradient_db::graph::repair::repair_build_graph(ctx, scope)` (`backend/gradient-db/src/graph/repair.rs`) as `Transition::Repair` in the graph writer. A repair pass and a batch import cannot interleave. Each scope targets one evaluation. The pass bounds every statement to that evaluation's dependency closure.

| Scope | Sent by | Thaw |
|---|---|---|
| `Eval(id)` | `EvalStreamCompleted` | Every `REQUEUEABLE` shared build in the closure, a reproducible builder exit included, minus the `kept_failed` subtree. Nothing for an aborted evaluation. |
| `Unstick(id)` | A `Building` evaluation judged graph-stuck (`waiting_state::attempt_graph_unstick`), and the `graph-stuck-reheal` pass | Exclude the `build_failure_repeats` subtree too (builder exit, a build over its time limit, or outputs that did not fit in the writable cache). Also exclude failed builds over the attempt limit (`attempt + 1 >= build.maxAttempts`). Each requeue of a `FailedPermanent` or `FailedTimeout` build is one attempt. |
| `Retry(id)` | An evaluation retry starting `Building` (`POST /evals/{id}/retry`) | Every `REQUEUEABLE` shared build in the closure, without exception |

- A recorded failure counts only for the evaluation that recorded it. A fresh evaluation rebuilds the shared build once. An unstick of the same evaluation leaves the shared build alone.
- Base the `kept_failed` set on the shared builds a user aborted in the evaluation (`build_job.aborted`). Turn on the task's `retry_failed_builds` or the `FailedPermanent` shared builds of the closure also join the start set.
- An evaluation retry never walks. `inherit_names` copies the `build_job` rows of the retried evaluation, and the `Retry` heal operates on those copied rows.
- Never start a repair pass from a tick, and never iterate a step to a fixpoint.

## Repair Steps

All steps share the transaction of the graph writer. Failures stop the pass at the first failed step and fail the transition. The graph writer can roll back the transaction and retry after a deadlock, serialization failure, or lock wait timeout.

| # | Function | Effect |
|---|---|---|
| 1 | `promotion::requeue_failed_closure` | Reset the shared build of `FailedPermanent`, `Aborted`, `DependencyFailed` and `FailedTimeout` to `Created`. `Eval` and `Retry` set `attempt = 0`. `Unstick` added one attempt to the build of `FailedPermanent` and `FailedTimeout`. |
| 2 | `promotion::repair_cached_shared_builds_for_eval`, then `can_start::advance_fetchable` | Shared builds with every output in the cache turn `Completed`. The counters of the builds needing them advance |
| 3 | `promotion::repair_dependency_failed` | Fail every non-terminal shared build reachable from a permanent failure. Fail a wanted finished shared build too when the failed build was the only producer of a store path that its output references |
| 4 | `reachability::adopt_pending_closure` | Inserting `build_job` rows for open shared builds reachable by the evaluation and named by nobody. Updating and settling the needs-build marks. Bumping `graph_version`. Traversal can stop at a shared build that the evaluation already names, because that build can start its own traversal. |
| 5 | `can_start::promote_closure` | Moving the closure to `Queued` |

- Cache presence is the ground truth for "built" in step 2.
- All steps feed their `TransitionChange` values to `emit_transition_effects`.

## Transition Effects

Every status change reports a `(derivation, from, to)` move to `emit_transition_effects` (`backend/gradient-db/src/status/effects.rs`). Two kinds of callers exist: the single-row path `update_derivation_build_status`, and the bulk passes for queueing, cascades, repairs, abort and GC. Each move of a shared build carries its consequences.

| Effect | Condition |
|---|---|
| `StartableSet::record` | A shared build entered or left `Queued`. `StartableSet::enter` can also add a build that stays `Queued`, for example after a withdrawn assignment |
| `bump_graph_version` | Once per emit, for each evaluation with a `build_job` on a moved shared build (`from != to`) |
| Board `build::StatusChanged` | Every `build_job` of a moved shared build |
| `build::Reported` event, written as an `Event` pending-delivery row | An entry-point `build_job` that reached `Queued`, `Building` or a terminal status |
| `cache::Changed` | Any move into `Completed` or `Substituted` |
| `check_evaluation_done` | Each evaluation of a shared build that turned terminal |
| `LogFinalize` pending-delivery row | The latest attempt of each shared build that really finished |
| Needs-build update, queue settle, upstream probe request | A shared build crossed the `BUILDER_STATUSES` boundary. A second round will announce shared builds with re-checked queue conditions |

- Write the `pending_delivery` rows in the same transaction as the shared build move. The `gradient-effects` actor can expand `Event` rows into Git host, action and webhook deliveries, and send them with retries.
- Stage `StartableSet` moves inside a graph transaction and publish them after the commit. The assigner can read on its own connection.
- `collapse_transitions` can reduce two moves of one shared build in one transaction to the net move.

## Task Page Histogram

Changes to `evaluation.graph_version` can invalidate the per-entry-point status histogram (`backend/gradient-db/src/task_board/dep_counts.rs`).

| Bumped by | Scope |
|---|---|
| `emit_transition_effects` | Evaluations of every moved shared build |
| Imported batch | Its own evaluation, plus every evaluation holding a derivation whose edge set grew |
| Adoption (repair pass, consistency check, evaluation GC) | The adopting evaluations |

- `task_board::entry_point_dep_counts` can walk one page of entry points. Each walk stores rows in `entry_point_dep_count` with the `dep_counts_computed_at` timestamp and the `entry_point.dep_counts_version` value.
- A read can trigger a refresh only when the version has moved and the stored rows predate `DEP_COUNTS_REFRESH_SECS` (120 s).
- A read can claim the refresh before the walk starts. Concurrent reads keep the stored rows until the walk has finished.
- A walk that never stored its rows can leave the claim to expire after `DEP_COUNTS_REFRESH_SECS`.
- Rows older than `DEP_COUNTS_MAX_AGE_SECS` (600 s) refresh regardless. This forced refresh can heal a bump that the emitter logged and swallowed.

## Consistency Check

`Graph::run_consistency_checks` (`backend/gradient-graph/src/lib.rs`) can start at every interval set in `metrics.graphConsistencyIntervalSecs` (300 seconds, `GRADIENT_METRICS_GRAPH_CONSISTENCY_INTERVAL_SECS`). Events move the counters, and no other code can derive them. This check is their only backstop. Each step must complete before the step reading its column.

| # | Step | Report field |
|---|---|---|
| 1 | Repair `derivation_runtime_dependency` for the source of each hash of a store path in `store_path_pending_runtime_dependency_recheck`. Add missing pairs of derivations. Delete pairs with no reference on either side. A transaction can process at most 2000 queued hashes. Repeat this step until the queue is empty. | `reference_edge_changes` |
| 2 | Recount `unrecorded_input_closure_count` | `walk_drift` |
| 3 | If `missing_runtime_deps` > 0 in a shared build, mark outputs that point to unneeded sibling outputs absent from the cache as unneeded. Cached dev outputs that point to missing bin outputs leave the build unfetchable otherwise. | `unneeded_output_extension_count` |
| 4 | Recheck `missing_runtime_deps` and the path rows for shared builds queued in `derivation_build_pending_missing_runtime_deps_recheck`. The check can also cover their output paths and the paths referencing them. Recount both tables in full on drift | `runtime_drift` |
| 5 | Correct `fetchable` over the repair scope, moving each parent's `blocking_deps` along | `counter_drift` |
| 6 | Recount `wanted`, table-wide | `need_drift` |
| 7 | `settle_skipped`: settle shared builds wanted by no evaluation to `Skipped`, thaw needed ones | `skipped_moves` |
| 8 | Recount `blocking_deps` over the repair scope, then un-queue and queue | `counter_drift`, `unpromoted_startable` |
| 9 | Adopt open shared builds that no evaluation names, below an open parent that a live evaluation names. Find them among builds without a `build_job` row | `adopted` |
| 10 | Count unbacked outputs of terminal-success producers, without `unneeded_outputs` (read-only) | `unbacked_trusted_outputs` |
| 11 | Recount evaluation shared-build counters | `eval_counter_drift` |
| 12 | Tally `Building` evaluations where `active_shared_builds = 0`. These evaluations lack an open exec job and a queued continue file. Keep the tally read-only. | `wedged_building_evals` |

- **Repair scope:** pending shared builds, their direct dependencies, `fetchable` rows with `missing_runtime_deps > 0`, and terminal-success rows without a set `fetchable` flag. Every pass must log the scope size under the `scope` field.
- Steps 2 and 4 first compare each counter with its direct inputs. The full recount can only start on a mismatch.
- Agreeing counters already equal the recount result on the acyclic dependency graph.
- Each step is a separate transaction by the graph writer. Steps 5 and 8 process up to 8,000 derivations in one transaction. Step 9 can scan up to 20,000 open builds in one transaction. Step 9 can then update the wanted flag for adopted builds at 8,000 per transaction. Steps 5 and 8 first use `try_lock_shared_builds` to lock each slice of 1,000 derivations. They recount that slice. Failed or canceled checks put only the in-progress transaction at risk. Committed steps stay intact.
- A recount can read one snapshot and spread nothing. A chain of drifted rows will converge one level per interval.
- Drift counts are rows already repaired. A warning naming only those rows is a successful self-repair.
- Interval `0` will disable the check. The `graph-stuck-reheal` pass and step 1 can then start every 300 seconds. The queue of step 4 clears without a recheck.

## Watchdogs

Scheduler loops live in `backend/gradient-scheduler/src/loops/background.rs`. A pass never touches a job that the scheduler tracker still holds.

| Pass | Every | Target | Action |
|---|---|---|---|
| `eval-completion-watchdog` | 60 s | Evaluation in `Fetching`, `EvaluatingFlake` or `EvaluatingDerivation` whose newest eval assignment closed over 900 s ago. The evaluation stayed unwritten for 900 s | Re-sending `EvalStreamCompleted` after `Completed`, or back to `Queued` if the evaluation is still `Fetching`. `EvalFailed` after `Failed`. Requeuing the evaluation after `Abandoned`: parked in `Waiting` only without an open eval assignment, or failed once out of attempts |
| `orphaned-dispatch-requeue` | 60 s | A shared build in `Building` or a running exec job with open attempts where the latest assignment closed `Abandoned` at least 900 seconds ago. There are also no writes to the shared build for 900 seconds. | Sending `OrphanedBuilds` for shared builds, moving only rows still `Building`. Ending the open exec attempt `Lost` and requeuing its job |
| `closed-worker-job-requeuer` | 10 s | Open `dispatched_job` row outside a cluster attempt whose worker connection closed, with the hold over and no reconnect | Closing the row `Abandoned`, then requeuing the job as a lost worker |
| `unreclaimed-job-sweep` | 10 s | Job of an abort that the worker did not confirm within 300 s | Closing the row `Abandoned` and dropping the job |
| `graph-stuck-reheal` | Consistency check interval, or 300 s with interval `0` | `Waiting` evaluations with reason `GraphStuck` | Sending `Repair { Unstick }` |

- The graph writer can hold a queued transition for up to 900 s. A re-send that races such a transition does no harm.
- Both re-sent transitions can run repeatedly with the same result.
- The server can close the row as `Abandoned` and stop before the requeue of that job. The `orphaned-dispatch-requeue` pass and the evaluation watchdog, after a grace period, requeue such jobs from the Postgres state.

## Closers of Assignment Rows

A `dispatched_job` row records that a job went out. `claim_assignment` writes the row as part of a claim. The index `idx-dispatched_job-open-job` allows at most one open row per job key (`build:<shared_build>`, `eval:<evaluation>`).

| Closer | Outcome |
|---|---|
| Terminal report from the worker, matched on the assignment ID | `Completed` / `Failed` |
| Worker `JobFailed` of kind `Aborted` (confirmed server abort) or `Canceled` (worker stopped), with `failed_job_outcome` | `Abandoned` |
| Claim whose `Assigned` transition failed or exceeded its budget (`assignment.rs`) | `Abandoned` |
| Failures before build jobs reach a worker (missing input paths, job rejection, assignment that cannot be sent) | `Failed`, or `Abandoned` after an abort |
| Worker rejection of the assignment (`withdraw_assignment`) | `Abandoned` |
| Reclaim grace over (`unreclaimed-job-sweep`), or the job missing from `RunningJobs` | `Abandoned` |
| Session end without reclaim (cluster members other than multi-node exec nodes, server-dialed sessions, protocol below 42, grace `0`) | `Abandoned` |
| Revoked project access for a worker (`abort_project_jobs_on_worker`), limited to that worker's jobs in the project | `Abandoned` |
| Registration without reclaim (server-dialed session, protocol below 42): rows assigned before the process started | `Abandoned` |
| End of a cluster attempt of a stopped server instance (`close_ended_server_attempts` and `close_expired_attempts_and_requeue_cluster` in `dead-instance-termination`), or nodes back on different server instances (`reassign_held_dispatches`) | `Abandoned` |
| Worker connection closed past its hold without a reconnect (`closed-worker-job-requeuer`) | `Abandoned` |
| Overdue abort reap (`unreclaimed-job-sweep`) | `Abandoned` |

- The graph writer can close the row of a failed build inside the build state transaction. An open row can leave a queued build in the queue even when that build doesn't meet its start condition.
- `Abandoned` and `Failed` differ. The build can have succeeded before the server lost contact. These rows stay out of the board's failure rates and of history-based scoring.

## Missing Inputs

A build that reports `InputsUnavailable` must call `self_heal::repair_missing_inputs` (`backend/gradient-graph/src/self_heal.rs`) once for every missing path. Four cases can apply:

1. `demote_cached_output`: clear `external_url`, clear `cache_available`, retire the `cached_path` row, and delete the NAR.
2. Producerless path (`.drv`, source): the path can stay with a stored NAR or a valid `.drv` text. A failed build can only affect a text that its own project can read. Only delete such a text with a failed hash check. The next evaluation can store the text again. Call `demote_parents_of` to demote the rebuildable outputs that reference it.
3. Unreachable producer: demote the outputs that reference the path and clear their recorded inputs. When no such output exists, call `demote_output_only_cached_deps` to demote the output-only-cached direct deps of the failing build.
4. Terminal-failed producer: re-queue it on the spot with `requeue_failed_shared_builds`.

- The failed build itself retries in-eval as `FailedTransient` with the transient backoff. A raised `blocking_deps` counter keeps it out of the queue until the input returns.
- After `build.inputsUnavailableMaxLoops` (3) prior `InputsUnavailable` attempts, skip the self-heal. The build then fails with `Permanent` status.

## Cache Deletions

A `cached_path` row can be removed by exactly one code path: `runtime_can_start::retire_outputs`, which run inside the deleting transaction.

The function work through these steps:

- Lock the `cached_path` rows in hash order, then lock the shared builds. A concurrent signature insert can delay the lock, so the DELETE cannot open its snapshot before that insert finish.
- Update the path rows of the deleted paths and of every path referencing them. Shared builds with an output on such a path gain `missing_runtime_deps` and lose `fetchable`.
- Reset producers to `Created` only if their artifact has actually vanished. A referencing build that merely lost its complete closure keep its terminal status.
- Un-queue the owners of a retired `.drv` file.

| Caller | Path |
|---|---|
| Stale-path eviction | `GcRequest::UnusedCacheClaims` -> `delete_unused_claims` in the graph writer |
| Zombie purge | `GcRequest::RetireCachedPathsWithMissingNarFiles` -> `retire_outputs_in_savepoint_and_report_unreferenced_object_storage_keys` in the graph writer |
| Missing inputs, path invalidation | `demote_cached_output` |

Gradient prevent an unbacked terminal-success output instead of repairing one. On a failed NAR commit, the build answer `Retry` and fail. `JobCompleted` wait for every `UploadCommitted` message. A substitution can succeed only with a complete closure for every output. Every retire reset the producers of the deleted paths. A non-zero `unbacked_trusted_outputs` count as a bug report.

## Garbage Collection

| Pass | Reclaimed |
|---|---|
| Evaluation GC (`cleanup_old_evaluations`, if tasks go over `keep_evaluations`, or if completed SBOM evaluations have no source evaluation) | Old evaluations. Live evaluations first adopt pending shared builds via `adopt_pending_closures` |
| Derivation GC (`collect_orphan_derivations`) | Derivations outside the dependency closure of every `entry_point` and `build_job` once they exceed `gc.orphanDerivationHours` (24). This pass also removes their attempt logs from log storage |
| Stale-path eviction (`evict_expired_cached_paths`) | Each cache's claims on unreachable paths with no fetch from that cache in `gc.narTtlHours` (336), then paths left without a claim |
| Orphan NAR files | Stored NARs referenced by no row, probed in batches of 64 and older than `gc.narUploadGraceHours` (24) |

- Keep the `.drv` and input-source NARs of any derivation with a shared build, regardless of status. Only an evaluation can re-push them.
- Active evaluations never block GC for the task that owns them. The GC pass can never delete them. These evaluations never count toward `keep_evaluations`. The first GC step is deletion of `Aborted` evaluations. The second GC step is deletion of the oldest terminal evaluations. The latest evaluation of a task and its latest `Completed` evaluation remain even if they exceed `keep_evaluations`.
- SBOM evaluations don't count towards `keep_evaluations`. Evaluations that a release uses stay out of the count too. GC passes never delete those evaluations. GC passes delete completed SBOM evaluations together with their source evaluation, or once a newer SBOM evaluation for the same source evaluation can replace them. An SBOM evaluation can still run while GC passes delete the source evaluation. GC passes delete that evaluation on the first pass after completion. Tasks with no new evaluations or `keep_evaluations` set to 0 follow the same rule.
- Inside the graph writer, always re-check roots created since the Derivation GC scan. Un-walk surviving derivations that need a deleted derivation.
