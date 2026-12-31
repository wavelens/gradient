<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Shared Builds

The system builds each derivation once, globally. That build lives in a single `derivation_build` row, the *shared build*. Every evaluation of the derivation points at this one row. Route all writes to shared builds and to the surrounding graph through the graph writer (`backend/gradient-graph`). Server instances each get their own graph writer. See [Multiple Server Instances](#multiple-server-instances).

```mermaid
flowchart LR
    E1[evaluation A] --> J1[build_job]
    E2[evaluation B] --> J2[build_job]
    J1 --> A[derivation_build]
    J2 --> A
    A --> D[derivation]
    A --> T[build_attempt]
    T --> L[build_log_chunk]
```

## Tables

| Table | Key | Role |
|---|---|---|
| `derivation` | UNIQUE `(hash, name)` | A node in the global graph. `inputs_recorded` and `unrecorded_input_closure_count` track whether the subtree has been explored |
| `derivation_build` | UNIQUE `derivation` | The shared build itself: `status`, `attempt`, `cache_available`, `probed`, `fetchable`, `wanted`, `blocking_deps`, `last_unblocked_parent_id`, `missing_runtime_deps` and limits |
| `build_job` | `evaluation`, `derivation_build` | Ties a single evaluation to a shared build and stores the assignment `score` |
| `build_attempt` | `derivation_build`, `dispatched_job` | A single execution, with `outcome`, `reason`, timings, and `build_context` |
| `build_log_chunk` | `build_attempt` | Holds the log output of an attempt |

| Foreign key | On delete | Effect |
|---|---|---|
| `derivation_build.derivation` | `CASCADE` | A shared build gets removed together with its derivation |
| `build_job.evaluation` | `CASCADE` | Garbage collection of an evaluation also removes its links |
| `build_attempt.build_job` | No key | An attempt and its log can outlive the evaluation that drove them. The column keeps the id of the deleted job and readers join `build_job`, so such an attempt counts for no evaluation |
| `build_attempt.derivation_build` | `CASCADE` | Attempts get removed together with their shared build |

## Sharing

- One derivation can serve several evaluations, even across projects. They all share the same build. No leader, follower or link row exists. The global graph itself handles sharing.
- `BatchWriter::resolve_shared_builds` (`record.rs`) inserts new shared builds with `ON CONFLICT (derivation) DO NOTHING` semantics. A shared build from an earlier evaluation stay untouched.
- The first assignment triggers the build. Every other evaluation see the result once the shared build reach `Completed` or `Substituted` (`BuildStatus::TERMINAL_SUCCESS`).
- A `Completed` shared build reused later keep its attempts and logs until garbage collection of the derivation.

## Graph Writer

`GraphWriter` lives in `gradient-graph/src/writer.rs`. As a root child of the supervision tree, it stop after every sibling. Callers reach it through the `Graph` handle in `lib.rs`. One message can count as one transaction. Queued messages of one kind share one transaction for each flush instead. `BuildStarted` messages share a single transaction.

| `GraphMsg` | Written |
|---|---|
| `Record` | One worker batch: derivations, stubs, edges, outputs, input sources, shared builds, `build_job` rows, features, messages, entry points, the can-start counters and the needs-build marks |
| `UpstreamHits` | Probe results: narinfo on `derivation_output`, the narinfo references as `store_path_reference` rows, `cache_available`, the needs-build marks moved |
| `UpstreamProbed` | `probed = true` on answered shared builds, and the needs-build marks set below them by a miss |
| `CommitNar` | The `cached_path` row, its references, signed `cached_path_signature` rows, the backed outputs |
| `Transition` | Evaluation and shared build state: stream completed, eval failed, build started/output/completed/failed, assigned, orphaned, can start, repair, abort, prioritize |
| `Requeue` | `FailedTransient` shared builds whose backoff elapsed, back to `Created`, queued once they can start |
| `Demote` | `MissingNar`, operator `Path` invalidation, one cache dropping its `CacheClaim` |
| `Gc` | Bounded deletes of derivations, stale paths and evaluations, re-checked against the current rows |

Three writers share one graph. `GraphWriter` can start two linked children. `EvaluationRecordWriter` (`record_writer.rs`) can share the 4-connection pool of the graph writer. `BuildDispatchWriter` (`build_dispatch_writer.rs`) can use a separate 2-connection pool. A failure in any writer can stop all three. The record writer can commit evaluation results. The writer for build dispatch can commit the ready time (`MarkReadyBuilds`) of a queued build in one transaction per flush. The same transaction can include worker claims (`ClaimBuildBatch`). Claims never wait behind the mailbox of the graph writer. The graph writer can commit the remaining build work next to evaluation results.

| Message | Writer |
|---|---|
| `Record`, `UpstreamProbed` | Record writer |
| `Transition` for a failed evaluation, an evaluation abort or a repair | Record writer |
| `UpstreamHits` for a path in a queued batch | Record writer, behind that batch |
| Other `UpstreamHits` | Record writer, ahead of the queue |
| `CommitNar`, `CachedNarAddedToStore` for a path in a queued batch | Record writer, behind that batch |
| Build outputs, job completions, other NAR commits and other transitions | Graph writer |
| Claims (`ClaimBuildBatch`) and ready times (`MarkReadyBuilds`) | Writer for build dispatch |

All other messages of the graph writer first write queued build work. Three types of queued build work exist. The three types are build outputs, NAR uploads and job completion. Claims queue in the writer for build dispatch instead. `Gc`, `Demote`, repair chunks and consistency check steps start only with no unfinished work in the record writer. These steps can delete rows and objects that open record groups still reference. The record writer can pause between two evaluation batches once any of these steps wait 10 seconds or more. During the pause, the graph writer can execute one pending step. Pauses never split a batch. `Requeue` can start next to an open record group.

`Gc`, `Demote`, `Requeue`, and the consistency check steps wait in the maintenance queue behind foreground messages. The writer can run one maintenance transaction per mailbox turn. Callers keep each `Gc` request small. Cache expiry and shard repair send at most 64 cached path hashes per request.

`Graph::known_derivations` bypass the message path. The call read straight from the pool to find which `drv_hashes` hold a recorded subtree (`inputs_recorded` and `unrecorded_input_closure_count = 0`). The next wave of a walk can then start before the writer record the previous batch. A recorded subtree only ever gain its record. A read that skip a queued write skip less, never wrongly.

Entry points from a short record fetch the derivation from the database with a row lock on `FOR SHARE`. Two things don't happen to these rows before the commit. Garbage collection can't delete them. A transaction can't mark them incomplete during removal of `.drv` files. All later steps of the batch treat them like fully reported derivations.

## Multiple Server Instances

Each server instance can start its own graph writer and record writer. All writers commit to the shared database at the same time. There is no lock for a single active writer.

| Protection | Where |
|---|---|
| Row locks (`FOR NO KEY UPDATE`) and `ON CONFLICT` inserts | Graph transactions on the same rows |
| Advisory lock per shared build, exclusive on the build and shared on its counted dependencies | `gradient-db/src/graph/shared_build_guard.rs` |
| Retry after a deadlock, a serialization failure or a lock timeout | `transact` in `writer.rs` |

All instances also hold graph state in memory. Writes from the same instance are the only input to that state.

| Memory | Writes of other instances |
|---|---|
| Startable set | Other instances publish their moves through `instance_event_batch`. A missed batch or the timer pass every 60 seconds reloads the set from the database. |
| Dependency graph | Every maintenance pass (at most every 60 seconds) loads the evaluations in `Building` or `Waiting` that the graph does not hold yet. Builds of an evaluation outside the graph read their closure from the database. |
| Output sizes in the dependency graph | Sizes written or cleared by another instance can stay stale until the evaluation leaves the graph. They only feed scoring estimates. |

## Batching

- Batch groups in the record queue form separate transactions (`write_record_batch_group_in_own_transaction`). A group can hold queued batches with the same evaluation, task and continuation triple. Groups can save up to the row budget of the record writer. The starting budget is 250 derivations. The budget can range from 100 to 5000 derivations to keep the record transaction around 1 second (`next_row_budget`). Each step can double or halve the budget according to the measured time per derivation. Batches that exceed the budget split into multiple transactions. Callers get one response after the commit of the last part of their batch. Callers get reports for all parts in one place. Failures from batch content can affect only that group. Failed groups count toward `pass_errors` of the `graph` loop, like failures of other message types.
- The record writer can write one unit per mailbox turn. All probe responses in the queue commit first in one transaction. Upstream hits ahead of the queue head follow. The single unit taken from the queue head is last. This is a record group, a run of up to 128 NAR commits, or one other item. A record group can take batches only from a consecutive run at the front. A group can never overtake other work types.
- Transitions for a failed evaluation or an evaluation abort move to the front of the record queue, behind prior transitions of the same kind. A transition can start immediately after the open record group. Batches queued for that evaluation leave the queue before the transaction. Callers receive a skipped report, as do batches of an evaluation that stopped accepting batches.
- The graph writer can execute the queued `CommitNar` messages set-based in one step (`nar::commit_batch`). Each step is one statement for the whole batch instead of a dozen per NAR. The cost of a commit is round trips. A failed batch will commit its NARs one by one (`commit_one`), each under its own savepoint. A bad NAR will fail only its uploader.
- The steps of a flush write directly to the transaction without savepoints. A failed step can abort the whole transaction. Retries of that transaction open one savepoint for each step.
- A flush can happen on the next mailbox turn. The queue can hit `NAR_COMMIT_BUDGET` (128 NAR commits, build outputs, or job completions). An immediate flush can follow. NAR commits for paths inside a queued batch go to the record queue behind that batch. A job completion doesn't wait for the record group. Claim batches skip the wait for a flush. They commit on the next mailbox turn, or at once at 128 claim batches, together with any queued build context and ready time. After `NAR_FLUSH_TIME` (100 ms) a flush will take no more NAR commits and leave the rest to the next mailbox turn. Flushes write in this order. Build context, ready time and claims commit in one transaction. Build outputs, NAR uploads and job completions follow. Transactions split by kind, one per kind. Each transaction can reply immediately after commit. A content failure at a step in the first transaction can affect only the response for that step. Failed claims can fall back to one savepoint per worker. The NAR commits of a flush share one transaction. That transaction must hold the shared build lock for all commits until completion.
- Workers resend unacknowledged results (protocol 80 and later) only after a lost session. A failed batch will fail its evaluation (`fail_evaluation`) instead of leaving the graph incomplete.
- The batch transaction also stores the `.drv` texts of the batch (`persist_derivation_texts`). Rows of `derivation_text` hold one compressed text per derivation. A new text can replace a different stored text.
- Rows of `derivation_text_producer` hold the worker and the caches with write access for its project at that time. A later report by the same worker can add caches. An admin can remove a `.drv` path from a cache. These rows then lose that cache as well. Other projects can read a text through their own workers or through one of these caches. All projects can read every text with `trust.isolateProjects = false`.
- The graph writer can look up the stored derivations of a batch in the batch transaction itself (`stored_derivations`). Stored derivations have every output in our cache, with a complete closure. New and `Created` shared builds of stored derivations go to `Substituted`. Ids come from the transaction alone.
- Upstream availability is not part of a batch. The probe can answer through `UpstreamHits` for shared builds needing a build. A batch can write `cache_available = false` on new shared builds only.
- Post-commit (`record::after_commit`): entry point statuses, probe requests, the `evaluation::Progress` event.

## Timeouts and Retries

| Constant | Value | Meaning |
|---|---|---|
| `CALL_TIMEOUT` | 30 s | Wait for the graph writer to exist after a restart |
| `GRAPH_TX_BUDGET` | 120 s | Per transaction. Past this budget, the transaction will roll back and the caller will receive `graph transaction exceeded 120s` as an error. Also set as the transaction's `statement_timeout`. The rollback must wait for the running statement, and only Postgres can end that statement |
| `GRAPH_TX_ATTEMPTS` | 5 | Number of attempts for a transaction aborted with `SQLSTATE` `40P01`, `40001`, `25P02` or `55P03`. The writer can wait attempts × 250 ms before the next attempt |
| `DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS` lock wait | 10 s | The `lock_timeout` for all messages from the graph writer in this table that don't have their own limit. Statements that wait longer than this for a row lock or table lock fail with `55P03`. The writer can retry the transaction. |
| `for_maintenance_unit` | 30 s, 2 s lock wait, 2 attempts | The `Gc`, `Demote`, and `Requeue` transactions each get a 30-second budget, a 2-second `lock_timeout`, and 2 attempts. Failed transactions send their errors to the caller. |
| `for_consistency_check_step` lock wait | 2 s | One attempt with this `lock_timeout` for each step of the consistency check. The check skips a failed step and starts the next one. A check stopped after 600 s continues at the same step at the next interval. Failures other than lock waits add to `pass_errors` for the `graph` loop and the `graph-consistency` loop |

- Callers wait for replies with no deadline. The graph writer can still apply a message from a caller that gave up. A caller-side timeout would report a write that later lands as failed. The worker can pause evaluation at 128 unacknowledged results (protocol 80 and later). The server can still read all other messages in that worker session. A session whose unsaved results exceed 256 MiB can apply backpressure to the reader. A session with 64 other unsaved reports can also apply backpressure to the reader. Results from workers below protocol 80 count as other reports.
- A deadlock can trigger a retry of only the transaction for that batch group. A deadlock on one NAR during NAR commits can fail the entire transaction (`escalate_retryable`). `transact` can retry that transaction.
- Status updates and their effects return all database errors to the `transact` function. The writer can run the `build_job` staging query as a probe before `COMMIT`. This query is for the build jobs that the transaction created. This probe can fail with `25P02` in a transaction aborted by an error that only got logged. Otherwise Postgres would silently roll back at its `COMMIT`.
- A retry can re-send board events and probe requests already sent in an aborted attempt.
- The graph writer can read `pg_stat_activity` and log a warning for every other session where the transaction stayed open longer than the lock wait. The graph writer can write this log after a transaction failure with `55P03` or `57014`, or a budget overrun. Graph transactions use `gradient graph: <message kind>` as the application name.
- Graph transactions set `plan_cache_mode = force_generic_plan` with `SET LOCAL`. Each prepared statement then runs on one cached plan instead of 5 freshly planned runs on every pooled connection. A status in a filter for a partial index must be a literal in the statement text, not a bound parameter. A filter `column = ANY($n)` without an index can compare every row with every array element. A statement with a large array can join the unnested array instead.
- Connections in pool `cache_db` set `plan_cache_mode = force_generic_plan` for the whole session. Worker cache lookup queries receive an array of store hashes. PostgreSQL assumed every array had 10 entries and judged reusable plans too expensive. PostgreSQL replanned the query on every call without that setting and spent more CPU time on planning than on execution.
- `STATS` can record `graph.transaction_ms`, `graph.transaction_attempts`, `graph.transaction_retries`, `graph.lock_timeouts` for each message type. Batch groups use key `record`. NAR commits use key `commit_nar`. Steps in a claim transaction hold the message type as key, for example `claim_build_batch`. Key `claim_transaction_overhead` can fetch the remaining time for that transaction outside the step.
- `Transition::Repair` (`gradient_db::graph::repair::repair_build_graph`) can run inside the record writer. Consistency checks and cache demotion run inside the graph writer. Consistency checks send one `Transition::RunConsistencyCheckStep` per step and use one transaction per step.
- No batch can block the consistency check and a deadlock between the two is impossible. Its chunk locks still never wait, for a second instance of the writer.
- The graph writer can keep no state between messages. A restart will lose only batches still queued, and their callers will get an error.

## Concurrent Walks

- Two walks of overlapping graphs converge on one `derivation` row per `(hash, name)` pair. `WALKED_UPSERT` and `STUB_INSERT` use `ON CONFLICT (hash, name)`.
- Edge inserts (`derivation_dependency`) use `ON CONFLICT DO NOTHING`. Two walks of one node record the same set.
- `accepts_batches` can take batches only while the evaluation is `Fetching`, `EvaluatingFlake` or `EvaluatingDerivation`. Other batches get dropped as stale (`RecordReport.skipped`).
- Two walks of an evaluation differ in the assignment id minted at dispatch. Workers echo the id on every report. Sessions forward a report once the scheduler core confirmed the id as the live dispatch of the job on that worker (`Scheduler::owns_dispatch`). Sessions drop reports of any other dispatch.

## Cache Availability Flag

`cache_available` can mark a shared build with outputs available in an upstream cache.

- Set only by the `FLIP_CACHE_AVAILABLE` statement (`UpstreamHits`, `record.rs`), only on shared builds not in `TERMINAL_SUCCESS`.
- One project's probe can add a substitution for another project's walk.
- Cleared by `exhaust_substitution` (`transition.rs`) once substitute misses escalate. The shared build will return to `Created` as an ordinary build.
- Cleared by `CLEAR_CACHE_AVAILABLE_TRUST` (`gradient-db/src/caches/demotion.rs`) for an output proven unfetchable.

## Counter Locking

The counters stay correct even without serialisation by the graph writer. Multiple writers can operate on shared builds at the same time (`gradient-db/src/graph/shared_build_guard.rs`).

- Advisory keys live in the namespace `SHARED_BUILD_LOCK_NAMESPACE` (643). The key value is `hashtext(derivation id)`. Take the keys sorted and before any `derivation_build` row lock.
- A NAR commit needs two passes. The producers' keys come before the `cached_path` rows, the dependency keys before the seed.
- Take the dependency keys in shared mode for a seed that has `blocking_deps` or `missing_runtime_deps`.
- Hold the shared build key exclusively for a change to the complete-closure state or to `fetchable`. Place this exclusive hold before the spread reads edges into the shared build.
- Two transactions of this kind can collide: a seed and a concurrent state change. The second one waits for the first to commit and then reads its rows.
- Writers that add stored outputs take the producers' keys before the read of the previous state. A NAR commit must take them before its `cached_path` read. A substitution must take them before `FLIP_CACHE_AVAILABLE`.
- Only a shared build without a complete closure before that write can pass its new state to the builds that want it. A second server instance with the same store path must wait for the first commit and can then find the path already stored.
- New references take a share lock on the row for the path they point to after the seed keys. Concurrent changes wait for the commit. Later walks over paths that refer to that path then find the new reference. Two new references to one path never wait for each other.
- Shared keys never block each other. A dependency referenced by every `.drv` (`source-stdenv.sh`) therefore causes no queueing.
- A dependency with many parents can unblock those parents in stages. One transaction can unblock up to 250 parent edges (`MAX_PARENT_EDGES_PER_UNBLOCK`). The order is dependency, then parent ID. One step can complete a small dependency entirely. That step can continue a wide dependency from its position. The `last_unblocked_parent_id` value is the ID of the last unblocked parent. Use a nil UUID for a dependency with no unblocked parents yet. Use NULL for a dependency with all parents unblocked.
- Dependencies still count toward `blocking_deps` for every parent with an ID above `last_unblocked_parent_id`. Only the parent ID can affect the rule. Record time cannot. A parent with an ID above the position can mark the dependency as blocked until a later step reaches that parent. A parent with a lower ID can mark the dependency as fetchable right away.
- The graph writer can run each subsequent step as a separate message (`UnblockMoreParents`). Other messages can run between two steps. Each step can lock the keys of its dependencies. Transactions that commit outside the graph writer can also leave parents blocked. Such transactions wake the graph writer for the next step. The graph writer can also search for unfinished steps at startup. A consistency check can also wake the graph writer for the next step, if its slice found a fetchable dependency with parents still blocked. A stopped server or a failed step can leave such a dependency behind.
- One exception is `wanted`. `update_need` can lock only its own `roots`. A second writer in the same server can miss lost needs and record a new parent at the same time. Each writer transaction can therefore collect every build that lost needs (`run_and_track_lost_need`). The collected builds include those that became `Skipped`, plus queued and running builds. The writer can pass these builds to the other writer after the commit. This handoff can happen only when the other writer's transaction was open at the same time. The other writer can then check the need of these builds in its own transaction (`need_recheck`). Up to 500 builds per transaction. Checks start from these builds and stop at dependencies that are already `wanted`. The check can find the parent that the other writer recorded at the same time.
- Database transactions outside the graph writer and the record writer never pass such builds to a writer. Examples are the removal of an upstream cache link and the import of outputs from an upstream cache without copies. Builds that lost their need in another server instance also never arrive. The `recount_wanted` step of the consistency check can fix both cases. A shared build can stay not wanted until that check. A later temporary build failure can then leave that build in the `Skipped` state.

## Related

- [Jobs](../proto/jobs.md) - how job reports trigger `Transition`
- [Architecture](../architecture.md)
