<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Queueing and Counters

A shared build (`derivation_build`) moves from `Created` to `Queued` once its queue conditions hold. Counters tell an evaluation to keep waiting. Every queue condition reads maintained columns, so the event that changes a fact must update the column as well. A consistency check acts as the only backstop against missed updates.

```mermaid
flowchart LR
    C[Created] -- conditions holding --> Q[Queued]
    Q -- condition regressing --> C
    Q -- claim --> B[Building]
    C -- not needed, no entry point --> S[Skipped]
    S -- needed again --> C
    A[Aborted] -- needed again --> C
```

## Start Condition Columns

All on `derivation_build`, moved by transitions and never derived by a per-row walk.

| Column | Meaning | Moved by |
|---|---|---|
| `missing_runtime_deps` | Outputs outside `unneeded_outputs` with a store path referencing a missing path ([Complete Closure](cache-closure.md#complete-closure)) | `runtime_can_start`: seeded on a NAR commit, then updated through the SQL function `recompute_missing_runtime_deps` |
| `fetchable` | Terminal success (`Completed`, `Substituted`) with a complete closure | `can_start::became_fetchable`, `can_start::lost_fetchability` |
| `blocking_deps` | Direct build dependencies (rows of `derivation_dependency`) that are not `fetchable` or whose `unneeded_outputs` include an output the edge names. A stored copy in any cache counts, with no trust or subscription term ([Trusted Build Outputs](../../reference/upgrade-notes.md#trusted-build-outputs)). Later steps still count the `fetchable` dependency for parents with an ID above its `last_unblocked_parent_id` until those later steps reach them. | One-hop spread from the shared builds a `fetchable` change returned |
| `wanted` | Shared build still wanted by some open entry point, unless its evaluation or the build was aborted there. An aborted build on an edge where failure doesn't spread can stay unwanted until an admin starts a retry | `can_start::update_need` |

- **Complete closure** (`graph_sql::shared_build_complete_predicate`): a shared build counts as complete when every output outside `unneeded_outputs` is present in the cache and `missing_runtime_deps = 0`. The `EXISTS` over `derivation_output` must stay readable for shared builds without output rows.
- An upstream copy never counts as `fetchable`. A build that needs a shared build held in an upstream cache must wait for the passthrough, because every build must draw its inputs from the Gradient cache.
- A flag change must write the flag with a `RETURNING` clause that reports exactly the changed rows, and only those rows may spread further. A spread driven by a state instead of a transition pushed a counter below zero, and `= 0` never held for that counter again.
- The flag change and the spread ran in one transaction under `can_start::lock_shared_builds`, which took `derivation`-ordered `FOR NO KEY UPDATE` locks. The lock must return the `SharedBuildLock` proof required by both functions.
- Complete closures propagate transitively, one level at a time. `blocking_deps` moved a single hop and then halted. Reaching zero queued the waiting build, and it never made that build `fetchable`.
- A transitive spread ran as one SQL function call (current bodies in `m20270113_000000_baseline.sql`). The function can count, lock in order and advance every level on its own. A chain of 163 levels cost one round trip instead of three per level. Unit tests in `graph/runtime_can_start.rs` and `graph/walk_completeness.rs` verified that the function bodies match the module predicates. A predicate change demanded a migration.

## Queue Conditions

`graph_sql::gates_predicate` act as the single source of truth for these conditions. `graph_sql::promotable_predicate` can layer `status = Created` on top.

| Condition | Build | Passthrough (`cache_available`) |
|---|---|---|
| `derivation.inputs_recorded` | Required | - |
| A `build_job` naming the derivation | Required | Required |
| `wanted` | Required | Required |
| `probed` (upstream probe answered) | Required | - |
| `blocking_deps = 0` | Required | - |
| Own `.drv` text in the database or `.drv` NAR in the cache (`drv_present_predicate`) | Required | - |
| A `derivation_output` row | - | Required |

Passthroughs need no recorded inputs. No job can build their input closure. A known output row is enough for the substitute job. A stale twin without recorded inputs can therefore still queue as a passthrough.

### Queueing Events

Queue every touched shared build through `can_start::promote`. The call embeds the queue condition, and the candidate list acts only as a bound.

- An imported batch: run `seed_blocking_deps`, then `promote` over the batch and over whatever the needs-build update of the batch gained.
- A dependency can become `fetchable`. `became_fetchable` can queue each build with that dependency once the counter of that build is zero. The first 250 parent edges are the scope of this change. The graph writer can process the rest in a later step (see [Counter Locking](shared-builds.md#counter-locking)).
- A new `.drv` text or a `.drv` NAR arrival: `gradient-graph/src/record.rs` or `gradient-graph/src/nar.rs` can queue the `.drv` owners.
- Any newly needed build, through `update_and_settle_need` (see [Skipped and Thaw](#skipped-and-thaw)).
- Stream completion and the graph-stuck heal: `can_start::promote_closure` over the evaluation's closure (see the [repair pass](repair-pass.md)).

## Queued Invariant

- The assigner can read the status column alone. It cannot re-check the queue conditions. A `Queued` mark must therefore mean the conditions held at write time.
- Every writer of `Queued` must either embed `promotable_predicate` or settle its rows with `can_start::unpromote_ungated` in the same call.
- `unpromote_ungated` can move only `Queued` rows with no open assignment. A `Building` shared build can finish undisturbed.
- `lost_fetchability` must raise `blocking_deps` on the builds that need the changed ones. The same statement (`RIPPLE_UP`) will move the `Queued` rows without an open assignment back to `Created`. After that, update the needs-build marks from the changed shared builds.
- `assignment_record::claim_assignment` can insert an assignment row only while the shared build is still `Queued` with the expected `cache_available` value. The claim will drop a regressed job instead of handing it out.
- `can_start::recount_blocking_deps_for_derivation_ids` act as the consistency check's backstop for a lost move.

## Needs Build

A shared build is **open** (`graph_sql::open_predicate`) when `fetchable` is false and its status is not `BuildStatus::TERMINAL_FAILURE`. Builders, `Skipped`, `Aborted`, and `Completed` shared builds with a missing dependency in the closure all qualify as open.

- `graph_sql::open_closure_cte_body` defines one walk behind both the needs-build mark and its naming. Seeds step over references to missing paths, to the chosen producer of each path. A **builder** (`builder_predicate`: inputs recorded, probed, absent from a cache, in `BUILDER_STATUSES`) can step over build dependencies too. The need walk alone (`need_closure_cte_body_until`) can also step through `Skipped` and `Aborted` builds (`BUILDS_ONCE_WANTED`). One walk can reach everything a thaw would build. Naming walks stop at them until the thaw. The need walk can enter an `Aborted` build only over an edge where a failure can spread (``failure_spreads_predicate``). The build can stay aborted on other edges. Only an admin retry can start it again.
- Only open shared builds are reachable. A `fetchable` or failed shared build ends the walk.
- The walk can reach a passthrough but cannot step through it on a build dependency. No job ever builds the input closure of a passthrough output.
- The needs-build mark lives in a column. The mark flows down from the entry points, while the can-start counters flow up from the leaves. A one-hop predicate cannot carry the downward direction.
- `update_need` walks the region below the given roots (roots included) in one statement. `WRITE_NEED` then writes the answer as a bound `unnest` array. Recursive CTEs carry no usable row estimate, and a membership subquery degrades into a sequential scan.
- The write returns each changed row with its new value, split into gained and lost sets for the caller.

### Partial Substitution

An upstream cache filled with `nix copy` can hold just the outputs referenced by a closure. A shared build can still become a passthrough when its wanted parents need no missing output.

| Parent | Needed outputs of the dependency |
|---|---|
| Builder | The names in `derivation_dependency.dependency_outputs` (the `inputDrvs` outputs), every output when unknown |
| Passthrough | The outputs that its own outputs reference in `store_path_reference` |
| Entry point of a live evaluation | Every output |

- `apply_upstream_hits` can set `cache_available` when caches contain every needed output. Outputs absent from every cache land in `derivation_build.unneeded_outputs`.
- The substitute job can fetch just the outputs outside `unneeded_outputs`. A build job can require only the outputs on its edge.
- Edges that reference an unneeded output count toward `blocking_deps`. The spread on a `fetchable` change can skip those edges.
- The `needed-output-requeue` pass can find unneeded outputs that parents want (`UNNEEDED_OUTPUTS_NOW_NEEDED`). `needed_outputs::forget_unneeded_outputs` can then clear `cache_available` and `unneeded_outputs` and turn the shared build into a real build. That function can also recount `blocking_deps` of the builds above.
- An exhausted substitution and a demote clear `unneeded_outputs` through the same function.

### Callers of `update_need`

Follow each call with a `settle_need` call.

- **Status transitions:** each entry into and exit from `BUILDS_ONCE_WANTED`, plus every move into `Aborted`, trigger the transition-effects emitter (`status/effects.rs`). An aborted job mark can change what an entry point wants. Retries leave `Aborted` inside `BUILDS_ONCE_WANTED` and call `update_and_settle_need` directly.
- **Unchanged status:** `update_and_settle_need`, for events that move the needs-build mark without a status change.
    - Batch import (new builder, new entry point, adopted references, upstream hit)
    - `demote_cached_output` and `lost_fetchability`
    - An exhausted substitution
    - Store paths with a changed missing state (`settle_store_paths`)
    - The evaluation GC and every adoption

## Skipped and Thaw

Apply each needs-build move in `can_start::settle_need` in a fixed order.

| Side | Steps |
|---|---|
| Gained | `thaw_wanted` (`Skipped`/`Aborted` -> `Created`, `attempt = 0`), then `adopt_unnamed_below`, then `promote` |
| Lost | `unpromote_ungated`, then `skip_unwanted` (`Created`, not needed, no `entry_point` -> `Skipped`) |

- `Skipped` counts as settled work. Queue conditions cannot affect a skipped build, and no evaluation waits for one.
- A thaw can end at `Created`, never at `Queued`. Read the queue conditions in the `promote` call after the thaw.
- An `Aborted` shared build can thaw the same way. An abort is no verdict.
- An entry point with `build_job.aborted` set needs nothing until a retry removes the mark.
- Entry points of an `Aborted` evaluation need nothing. Otherwise the aborted evaluation keeps its own builds wanted, and the next check thaws them.
- Entry points of a `Completed` or `Failed` evaluation still need the closure below them. The retire step builds a retired output under such an entry point again.
- Call `status::release_evaluation_need` to update the need below the entry points of an aborted evaluation, inside the abort transition. Every abort sends it: hard aborts after aborting the unshared builds, soft aborts and the stuck-evaluation recovery without touching builds.
- `update_need` and `settle_need` are crate-private. Other crates call `update_and_settle_need` and every needs-build move can skip and thaw inline. The consistency check's `settle_skipped` acts as the table-wide backstop and reports `skipped_moves`.
- The batch writer can call `gain_and_settle_need` instead. That walk can check only the roots and descend only from wanted roots. It can stop at a shared build that is already wanted. The naming walk (`adopt_unnamed_below`) can stop at a shared build the evaluation already named. Both walks now cost about the row count of the batch itself, not the whole closure.
- Probe responses (`mark_probed`) call `gain_and_update_and_settle_need`. Misses take `gain_need` because misses only add the mark below the build. Builds that become newly available in the cache take `update_need` because they can drop the mark. Both walks end with one `settle_need` call.
- Writers of `Created` call `can_start::settle_created` on the rows they wrote. Unwanted rows go to `Skipped`, startable rows to `Queued`. The retire step, the batch writer, the thaws and the retries count as such writers.

## Evaluation Verdict

- `graph_sql::blocks_evaluation` blocks an evaluation in two cases. Either the status sits in `NEED_BUILD_STATUSES` while the shared build is `wanted`, or the status is `Queued` or `Building` (the assigner hands those out regardless of need).
- `evaluation_unfinished_predicate` can also block evaluation for wanted shared builds that ended in `Completed` or `Substituted` while `missing_runtime_deps` is greater than 0. Their outputs reference store paths not yet in any cache. The producers of those paths must build them before anyone can use that build.
- A pending shared build with no wanters can never block anything. No code path can queue such a build.
- `Aborted` does not appear in `NEED_BUILD_STATUSES`. So no evaluation can wait for an aborted shared build, and a later need can still thaw it.
- Once no blocking shared build remains, `check_evaluation_done` can write a verdict. Any named shared build in `BuildStatus::REQUEUEABLE` (`Aborted` included) or a present error message yields `Failed`. Everything else yields `Completed`.
- A lost needs-build mark leaves every status unchanged. Finalize, in the emitter, the evaluations that name the shared builds which lost the mark.

## Evaluation Counters

The `evaluation` table holds five counter columns. They cover the shared builds named through its `build_job` rows.

| Column | Counts |
|---|---|
| `named_shared_builds` | Every named shared build |
| `active_shared_builds` | `evaluation_unfinished_predicate` |
| `failed_shared_builds` | `BuildStatus::REQUEUEABLE` |
| `queued_shared_builds` | `Queued` |
| `building_shared_builds` | `Building` |

- **Triggers** (current bodies in `m20270307_000000_count_incomplete_runtime_shared_builds.rs`): `evaluation_shared_build_moved`, `evaluation_shared_build_named` and `evaluation_shared_build_unnamed` fire once per statement. Those statements cover `derivation_build` update, `build_job` insert and `build_job` delete. These triggers sum their transition tables per evaluation, then write one delta row per evaluation. Raw SQL and ORM changes both pass through these triggers.
- Triggers append signed rows to `evaluation_shared_build_delta`, for live evaluations only, and take no lock.
- **Membership:** the SQL function `evaluation_shared_build_counts(status, wanted, missing_runtime_deps)` (current body in `m20270307_000000_count_incomplete_runtime_shared_builds.rs`). Keep its body in sync with `graph/predicates.rs` through a unit test in `evaluations/counters.rs`. A predicate change will require a migration.
- **Fold:** `fold_shared_build_deltas` can run at the start of every waiting-state pass. One fold is a single `DELETE ... RETURNING` under advisory lock `640`. An instance that sees the lock taken can skip the fold. Rows held by another transaction (`SKIP LOCKED`) get skipped as well, and their deltas wait for the next pass. The fold never blocks on an evaluation row, so it cannot deadlock with the graph writer.
- **Read:** `eval_counters` should return the folded columns plus the unfolded deltas.
- **Counters answer only "not yet":** a naming and a transition in flight together can miss each other. Confirm a zero with `reachability::eval_blocked`. `recount_evaluations` can recount a contradicted value under the fold lock. The recount, like the fold, will skip an evaluation held by another transaction. The next contradicting read will recount that evaluation.
- The graph writer can recompute the counters at the end of the derivation stream. All build jobs are committed by then. Later status changes reach the counters through triggers.
- The consistency check can recount every in-flight evaluation. `eval_counter_drift` reports only the evaluations where folded columns plus pending deltas disagree with the recount.

## Naming and Adoption

- Always name every walked derivation plus the direct inputs in a batch. Stop descending at `inputs_recorded AND unrecorded_input_closure_count = 0`. Only the evaluation that walked a cut-off subtree names its interior.
- Deleting that evaluation cascades those names away. `reachability::adopt_pending_closures` can start one step below every `build_job` of a live evaluation. The walk can cover the whole open closure from there, down to derivations the evaluation already names. It inserts the missing `(evaluation, derivation)` rows with `ON CONFLICT DO NOTHING`.
- Use `reachability::adopt_unnamed_below` to name the build once builds get the needs-build mark. All live evaluations that name a wanted open parent then name that build and the open closures below that build. The naming can go down to builds the evaluation already names. So builds below a cut-off subtree can enter the queue during the evaluation. The search can first list live evaluations that don't name that build yet. The search can read the build's parents only if that list isn't empty.
- The writer can start this naming for three groups of builds. These groups are builds that just got a needs-build mark, builds that the batch just named, and builds with a new probe miss. The last two groups cover known builds with an existing need from another evaluation. Such builds don't get a new mark. Otherwise the evaluation can miss builds under them.
- Further callers: the evaluation GC, the [repair pass](repair-pass.md) and the consistency check. The GC can call through `settle_after_delete`, but only when a cascaded name belonged to an open shared build. The repair pass can call `adopt_pending_closure` for one evaluation. The consistency check can scan unfinished shared builds in windows of 20,000. The consistency check can also name each build with no `build_job` row under an unfinished parent that running evaluations already name.

## Walk Completeness

- `derivation.inputs_recorded`: the derivation carries its own walk record, covering outputs, all edges and the sources of every input. The inserting transaction must add unknown inputs as stubs in the same transaction. The queue never picks up a stub and workers never receive one.
- `derivation.unrecorded_input_closure_count`: direct build inputs in `derivation_dependency` with no recorded subtree. The import step seeds these rows. As inputs finish, the SQL function `adjust_unrecorded_input_counts` spreads updates. The consistency check (`walk_drift`) recounts the set.
- Two events can clear `inputs_recorded`: the missing-input self-heal and the demote path (`can_start::clear_inputs_recorded_of_derivations`). The orphan derivation GC also clears `inputs_recorded` for derivations that survive a deleted dependency they require. `unpromote_ungated` runs afterwards.

## Dependency Failure

- A fresh terminal-failure transition lets `cascade_dependency_failed` mark every `Created`, `Queued` and `FailedTransient` derivation that wants the failed build as `DependencyFailed`.
- `repair_dependency_failed` can repeat that walk inside the closure of an evaluation, at stream completion and during the graph-stuck heal. A shared build thawed after its dependency failed gets caught by this repeat.
- The repeat can also take each shared build the evaluation aborted (`build_job.aborted`) as a starting point. Derivations wanting such a build end as `DependencyFailed`.
- Both walks share one edge rule (`failure_spreads_predicate`). A shared build built here can fail with any dependency.
- A passthrough can fail only on a dependency output its own outputs reference. That output must also be missing from our cache and from every upstream cache. Every other producer of the same hash must have a terminal failure.
- A passthrough without known references can't fail through a dependency.
- Failure can also spread over a reference outside the build dependencies (`failure_spreads_via_reference_predicate`). The same rule for the referenced output must hold. The dependency must not be `fetchable`.
- Both walks can also mark a wanted shared build in `Completed` or `Substituted` as `DependencyFailed`. There is one condition. The output of that build points at a store path that doesn't exist. The producer of the path is inside the walk. That producer either already ended in a terminal failure, or the same walk can move that producer to `DependencyFailed`. Nothing can complete the runtime closure of that build in that case. The reactive cascade can continue from every build marked this way.
- Both walks skip a shared build with an open dispatch. The worker report of that dispatch must settle the status, as with an unqueue.

## Build Abort and Retry

Two endpoints, `POST /builds/{id}/abort` and `POST /builds/{id}/retry`, act on a build of an evaluation. Both run inside the graph writer (`status::evaluation_build`).

| Action | Allowed Status | Effect |
|---|---|---|
| Abort | `Created`, `Queued`, `Building` | Set `build_job.aborted`, mark the shared build `Aborted`, mark dependents in the closure `DependencyFailed`, send `AbortJob` to the worker |
| Retry | `FailedPermanent`, `FailedTimeout`, `Aborted`, `DependencyFailed` | Move failed builds back to `Created` and clear their `build_job.aborted`, move dependents failed through them back to `Created` (`RETRY_BUILD_CLOSURE`), repeat the dependency-failure walk, queue the closure |

Rules for aborts:

- The evaluation need to run.
- Shared builds wanted by another evaluation are not abortable. `Completed` and `Failed` evaluations count, as in the need recount (`wanted_by_its_evaluation`).
- A build is not abortable when a dependent build that's already in progress or completed still needs it. The walk for dependency failures can't mark that dependent build as failed. Aborts would leave the build still wanted.
- A superuser can abort a build from the board without any evaluation running. The abort can set `build_job.aborted` on each finished evaluation wanting the build.
- Such builds stay `Aborted`. The need recount and the consistency check leave them `Aborted`.

Rules for retries:

- A retry of a `DependencyFailed` build can also retry each failed dependency below the build. The walk can only pass `DependencyFailed` dependencies.
- Retries never reopen a finished evaluation. Build retries for an evaluation in `Completed`, `Failed`, or `Aborted` receive `EvaluationFinished`. Evaluation retries create a new evaluation of kind `Retry` with `previous` set. The graph can reuse finished builds.
- Retries wait until the worker confirmed the earlier abort. A late abort report can move a retried build back to `Aborted`.
- The `Eval` and `Unstick` thaws of the [repair pass](repair-pass.md) skip the aborted build and everything above the build in the closure.
- The repairs for `Eval`, `RepairAfterContinuation` and `RestartRequested` leave an aborted evaluation unchanged. The repair steps check the evaluation status.
- Retry thaws skip the block on repeated failures (builder exit and full cache). The user asked for the rebuild.
- Automatic requeues (`Unstick`, imports, producers of a missing cached output) skip a failed build out of attempts and add one attempt to the rest.

## Consistency Check

The `consistency::graph_consistency_report` gets built through a sequence of recounts. Each step depends on the previous one.

| Step | Reports |
|---|---|
| `unrecorded_input_closure_count` | `walk_drift` |
| `missing_runtime_deps` | `runtime_drift` |
| `fetchable` (`repair_fetchable`) | `counter_drift` (with `blocking_deps`) |
| `wanted` (`recount_wanted`) | `need_drift` |
| `settle_skipped` | `skipped_moves` |
| `blocking_deps` + queue (`recount_blocking_deps_for_derivation_ids`) | `counter_drift`, `unpromoted_startable` |
| Adoption | `adopted` |
| Evaluation counters | `eval_counter_drift`, `wedged_building_evals` |
