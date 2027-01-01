<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Cache Closure

Every output in the cache must come with its full runtime closure, stored alongside it. Counters per store path and per shared build hold this rule across the graph. Every start condition must check those counters. A self-heal can fix anything a failed build exposed.

```mermaid
flowchart LR
    C[CommitNar] -- references --> P[store_path_reference]
    P --> K[path_closure_completeness]
    R[retire_outputs] -- "remove paths" --> K
    K -- "count per build" --> W[missing_runtime_deps]
    W -- "complete + terminal success" --> F[fetchable]
    F --> U["blocking_deps of waiting builds"]
    U -- 0 --> Q[Queued]
```

## Complete Closure

Runtime dependencies live per store path, not per derivation. The references that Nix reported for a path are `store_path_reference` rows, one per reference. Every known path has one `path_closure_completeness` row with its counters. The predicates live in `gradient-db/src/graph/predicates.rs`.

`derivation_runtime_dependency` can hold one row for each pair of derivations. A reference can go from the output of one derivation to the output of the other in each pair. A walk over derivations for scheduling can read this table instead of joining a path to its producer. Triggers on `store_path_reference` and `derivation_output` add and remove pairs. Those triggers also queue the hash of each store path they touch in `store_path_pending_runtime_dependency_recheck`. Two concurrent transactions can miss each other's rows. A consistency check can repair pairs for all derivations that produce a queued hash. Garbage collection does not read this table. Garbage collection can join a store path to its producer. A missed pair can never remove a live path.

| Term | Definition |
|---|---|
| Stored path | A `cached_path` row, or a `derivation_output` row with an `external_url` from an active never-copy upstream cache |
| Produced path | Some `derivation_output` row with the hash |
| `missing_references` | Referenced paths with `is_missing` set |
| `is_missing` | Stored or produced, but not both stored and `missing_references = 0`. Paths with no cache copy and no producer are not missing |
| Present (`present_predicate`) | The shared build has output rows. Each output outside `unneeded_outputs` is a stored path |
| `missing_runtime_deps` | Outputs of the shared build outside `unneeded_outputs` whose path has `missing_references > 0` |
| Complete closure (`shared_build_complete_predicate`) | Present, and `missing_runtime_deps = 0` |
| `fetchable` (`fetchable_predicate`) | Terminal success plus a complete closure. A copy from upstream does not count |
| `.drv` present (`drv_present_predicate`) | `derivation_text` has the text of the build's own `.drv` file, or the `.drv` NAR exists with a backed `cached_path` row. This marks presence only, not a complete closure |

- **Build start condition:** `blocking_deps = 0` and `.drv` present. `blocking_deps` counts direct dependencies without a set `fetchable` flag. The counter also includes direct dependencies whose `unneeded_outputs` hold an output the edge names. A stored copy in any cache counts, with no trust or subscription term ([Trusted Build Outputs](../../reference/upgrade-notes.md#trusted-build-outputs)). The `fetchable` flags of those dependencies already cover their own closures, so the condition needs no recursion. The start condition is identical with `trust.isolateProjects = true`. Reads of the inputs are then checked against the project of the job (`store_path_content_variant_reader_for_job` in `gradient-proto/src/handler/inbound.rs`).
- **Passthrough start condition:** shared builds available in a cache can start without either term. Those jobs don't list any direct inputs (`gradient-scheduler/src/loops/build.rs`).
- **Updates:** The SQL function `recompute_missing_runtime_deps(text[])` can update the path rows in waves. Each wave can lock the producers, then recount all paths of the wave in one statement. Paths of one wave can reference each other. A changed `is_missing` can add the referencing paths outside the wave to the next wave. The function can return the shared builds whose complete closure changed. `settle_store_paths` then updates the needs-build marks of the producers wanting a changed path.
- **Need walk:** `select_runtime_needed_derivations` can follow only references to missing paths. The walk can start at the outputs outside `unneeded_outputs` and want the chosen producer of each missing path ([Shared Output Paths](#shared-output-paths)).
- **Cycles:** Insertion can skip a reference that closes a cycle. In such a cycle, producers of referenced paths have direct build dependencies on producers of referencing paths. Uploaders and upstream caches declare references that can form other cycles. `recompute_missing_runtime_deps` computes the paths in such a cycle together. As soon as all paths in the cycle and all paths they reference land in the cache, they count as complete. The first consistency check after server startup and every 72nd check after that count all missing references again.
- **Push:** jobs upload only their own outputs. Everything below them held a complete closure before assignment. A worker therefore need not push a closure for the invariant to hold.

## NAR Commit

`commit` (`gradient-graph/src/nar.rs`) runs inside the graph writer's transaction for each `CommitNar`. A pooled handle cannot be used here.

1. Take the shared build keys of the builds with the path as an output (`lock_producers_of_hashes`). The keys come before the `cached_path` lock ([Counter Locking](shared-builds.md#counter-locking)).
2. Upsert the `cached_path` row under `FOR NO KEY UPDATE` and read `was_backed` while holding that lock. No later statement can recover this endpoint.
3. Overwrite `references` with the line the worker reported, in order. From that line alone, `references_for_hash` can rebuild the narinfo `References:` line and the signature fingerprint byte for byte.
4. `lock_seed_shared_builds`: take the keys of the producers, of the `freshly_present` builds and of their dependencies, then the `derivation_build` rows.
5. `commit_runtime_dependencies`: Insert one `store_path_reference` row for each path in `references`. Skip references that close a cycle. Then take a share lock on the path row of each newly referenced path.
6. `seed_runtime_deps` (`gradient-db/src/graph/runtime_can_start.rs`): update the path rows of the new path and its references, then recount the producers. Paths with no earlier NAR become `freshly_present`. A second push of a backed path can only cause a recount.
7. `update_referrer_need`: settle the needs-build marks of the new path's producers when the path has references. The producers now want the missing paths behind those references.
8. `advance_shared_builds`: `became_fetchable` can set `fetchable` on the newly complete shared builds and move the `blocking_deps` counter.
9. `retract_shared_builds`: `lost_fetchability` can clear `fetchable` on shared builds that a new reference to a missing path left incomplete.
10. Write one `cached_path_signature` row per target cache. Sign the row with the key of the cache only with the permission `signing_allowed_at` ([Signing](../internals/cache-serving.md#signing)). A row also stays unsigned in a cache without a key. Mark matching `derivation_output` rows cached.

- **Transitions only:** Start the spread only from rows with a state change reported by the seed. Spreading from a state can drive a counter below zero, and a negative counter can never read `= 0` again.
- **Deadlocks:** the graph writer can retry a transaction that hits `40P01`, `40001`, `25P02` or `55P03` up to `GRAPH_TX_ATTEMPTS` (5) times (`gradient-graph/src/writer.rs`).

## Shared Output Paths

Two derivations can produce the same output hash. Both share one path row and one set of references. A reference can therefore point only at a path, never at a single derivation.

- **Chosen producer:** `pick_derivation_for_output_hash` can pick one producer per query. The choice lives in no table.
- **Order:** `fetchable` first, then available in a cache, then recorded inputs without a terminal failure, then the lowest derivation id.
- **No moves:** Producers without recorded inputs come after producers with recorded inputs. No repair step needs to move a dependency between derivations.

## Retire

Only `retire_outputs` in `gradient-db/src/graph/runtime_can_start.rs` can remove `cached_path` rows. The steps follow.

1. Lock the hashes `FOR NO KEY UPDATE` in a single hash-ordered statement, with the producers' advisory keys held exclusive.
2. Read the producers with a complete closure (`complete_among`) before the delete can remove that endpoint.
3. Remove the rows, with a cascade to `cached_path_signature`.
4. Delete the references of retired paths without a cache copy and without a producer (`delete_unowned_referrer_references`).
5. Update the path rows of the retired paths and of the outputs of their producers. Collect the shared builds that lost a complete closure.
6. Delete the path rows without a cache copy, a producer or a path referencing them (`delete_unreferenced_closure_completeness`).
7. Apply `lost_fetchability` over the producers and every build left incomplete. Reset only the producers of deleted paths to `Created`.

| Caller | Trigger |
|---|---|
| `demote_cached_output` (`gradient-db/src/caches/demotion.rs`) | Self-heal, admin invalidation, a cache dropping its last claim, a NAR missing from storage |
| `GcRequest::UnusedCacheClaims` (`gradient-graph/src/gc.rs`) | Stale-path eviction |
| `GcRequest::RetireCachedPathsWithMissingNarFiles` (`gradient-graph/src/gc.rs`) | Zombie purge |
| `end_cache_hold` (`gradient-db/src/caches/demotion.rs`) | Deletion, deactivation, re-copy setting, or new URL, public key, or credentials on a never-copy upstream cache. |

- **One cache's claim:** `Demotion::CacheClaim` can remove only the `cached_path_signature` row of that cache. The retire can follow only after the last signing cache is gone.
- **Graph writer only:** All callers run inside the graph writer. `end_cache_hold` is the exception. The Web API and state provisioning reach `end_cache_hold` through `invalidate_upstream_narinfo` in the same transaction that can modify or delete the upstream cache. `write_never_copy_outputs` can also run outside the graph writer. A push `CacheQuery` can start it directly. GC scans run on the pool and hand removal work to the graph writer.
- **Lock order:** `cached_path` rows (hash order), then `derivation_build` rows (`derivation` order) and finally `derivation_output` rows. Advisory keys come before rows. Always write the flag for cache availability (`cache_available`) before the retirement of `demote_cached_output`. Always acquire both lock passes first. Details are in [Shared Builds](shared-builds.md#counter-locking).

## Consistency Check

A lost move has one backstop: `graph_consistency_report` in `gradient-db/src/graph/consistency.rs`.

- `recount_missing_runtime_deps`: Triggers on `derivation_build`, `derivation_output`, `cached_path` and `store_path_reference` queue shared builds in `derivation_build_pending_missing_runtime_deps_recheck`. The check can read the queued builds, their output paths and the paths referencing them. Drift in a path row or a build counter can cause a full recount of both.
- `repair_fetchable` and `recount_blocking_deps_for_derivation_ids`: rewrite `fetchable` and `blocking_deps` over the start-condition scope. That scope covers pending shared builds and the rows they wait on.
- `recount_walk_completeness` and `recount_wanted`: recount the walk bit and the needs-build mark across the whole table. `settle_skipped` then settles the queue against that mark.

## Self-Heal

When a build reports `InputsUnavailable`, the error names the missing paths. `repair_missing_inputs` (`gradient-graph/src/self_heal.rs`) can resolve each case in the table.

| Case | Action |
|---|---|
| Reported missing, object gone | `demote_cached_output`: retire the row, delete the object, clear `cache_available`. Builds that need the path block again until the producer can push anew |
| Reported missing, object present | Kept. Storage acts as the judge, and a worker with an outdated view of the cache deletes nothing. The failed build retries |
| Producer without a `build_job` (orphan) | Also `clear_inputs_recorded_of_parents`: the parents keep their cached outputs, the next evaluation walks them again and names the orphan |
| No producer (`.drv` or source) | A purge can only happen after the object is truly gone. Stored `.drv` texts disappear only after a failed hash check. A failed derivation can lose the recorded inputs. A later evaluation can walk those inputs again and push the sources. |

- **Corrupt NAR:** Always check every fetched input against its `nar_size` and `nar_hash` (`verify_nar`, `gradient-worker/src/proto/nar_daemon_import.rs`). A mismatch is a `CorruptCachedNar` in prefetch and a `NarSizeOrHashMismatch` in Substitute jobs, both classified `InputsUnavailable`. The same self-heal can rebuild the producer with consistent metadata.
- **Requeue:** `requeue_failed_shared_builds` can thaw demoted producers in a terminal failure all at once.
- **Circuit breaker:** Without the self-heal, the build failed after `build.inputsUnavailableMaxLoops` (`GRADIENT_BUILD_INPUTS_UNAVAILABLE_MAX_LOOPS`, default 3) prior `InputsUnavailable` attempts (`inputs_unavailable_attempt_count`).
- **Failure text:** All failures store the worker's error, capped, on `build_attempt.failure_message`.

## Garbage Collection

The `cache-maintenance` pass in `gradient-cache/src/schedule.rs` can run every `gc.intervalSecs` (3600 seconds). A root is a derivation with a row in `entry_point` or `build_job`. The pass can check candidates only, never the whole graph. The CTEs in `build_gc_root_reachability_cte_bodies` first walk upward from each candidate that is not a root and stop at a root. A second walk can start at derivations directly below a root and move downward only inside the set from the first walk. Candidates outside the second walk have no path from any root. Proof: on any path from a root to a candidate, each derivation after the last root is a non-root. The upward walk can visit all of them. The first of those derivations is directly below the root, so the downward walk can start there and reach the candidate. Each derivation the downward walk can reach lies below a root. Almost all recorded derivations have a `build_job` row. Most candidates are then roots or one edge below a root, so both walks stay short.

| Pass | Reclaimed | Bound |
|---|---|---|
| Evaluation GC | Finished evaluations past task `keep_evaluations`. Cancelled first, then oldest | The latest evaluation of the task and the latest successful evaluation remain. Active evaluations remain and don't count toward the limit |
| Derivation GC | `derivation` rows with no path from `entry_point` or `build_job` roots and their attempt logs | Created before `gc.orphanDerivationHours` (24) |
| Stale-path eviction | Per-cache `cached_path_signature` rows for paths other than `.drv` files, input sources or outputs of root-reachable derivations, then unclaimed `cached_path` rows and their objects | That cache's last fetch (or the claim's creation) older than `max(gc.narTtlHours, gc.narUploadGraceHours)` (336 h). Claims with `pinned_at` set don't expire. A claim also stays while a pinned or recently read claim of the same cache can reach its path through references. |
| Zombie purge | Rows with no object in storage | Storage probe per row. A probe error will preserve the row |
| Orphan NAR files | Objects without any referencing row | Older than `gc.narUploadGraceHours` (24 h) |

- **Derivation re-check:** the graph writer can delete a listed derivation only if the current rows still leave it unreachable. Any job, entry point or dependent outside the list will keep the derivation and its listed closure alive.
- **Path re-check:** Paths stay when the path is a `.drv` file or an input source for any derivation. A walk can start at a derivation with that output and follow dependents. Paths also stay when that walk can reach a job, an entry point, or a derivation or output that came after the scan (`scanned_at`). Paths stay when a walk can cover more than 5000 derivations. Object deletion can happen only for rows that the graph writer can report as retired.
- **Unowned paths:** Derivation GC can remove references to output paths that lose their last producer and lack a `cached_path` row. Shared builds that reference one of these paths then update their complete closure and `fetchable`. GC can eventually remove path rows with no cache copy, no producer and no path with a reference to them.
- **Parts:** `Graph::gc` can split each request into chunks of 64 paths, 64 claims, 64 object keys, 16 evaluations, or 1024 orphan derivations. Candidates can arrive in an order with each derivation before its dependencies. One run can delete a whole orphan chain across chunks. A chunk can start while the record writer has no unfinished work, or during a pause between two evaluation batches after 10 seconds of waiting. The record writer can process NAR commits and record batches before the next chunk can start. A cleanup step outside the graph writer can delete build logs, run outputs and commit records for removed rows from storage after each chunk.
- **Live paths:** outputs of root-reachable derivations, plus the `.drv` text or NAR and `inputSrcs` of all recorded derivations.
- **Fetch time:** reads by HTTP clients, SSH, gRPC, cache clients and workers all count. Each signed download link for a worker or a cache client also counts. The server can collect reads in memory and write them to `cached_path_signature.last_fetched_at` and `fetch_count` at each `metrics.cacheFlushIntervalSecs` interval (`gradient-db/src/metrics/cache_traffic.rs`). Reads by a project count toward every cache that the project can read.
- **Per-cache storage use:** a cache's use is the sum over its own claims. Evicting a cache's unused claim lowers that cache's use, even while another cache keeps the path.

## Access

| Endpoint | Rule |
|---|---|
| `GET /builds/{build}`, `/log`, `/graph`, `/closure`, `/downloads` | The project must be public, the requester must belong to the build's project, or the requester must belong to any project with a `build_job` for the same derivation (`BuildAccessContext::load`, `gradient-web/src/endpoints/builds/mod.rs`). The last case is not available in `trust.isolateProjects = true` |
| `GET /builds/{build}/download/{filename}` | The same rule as above, or a download token whose creator still meets that rule. Files of a task with `sign_outputs = false` need a role in the project (`downloadable_outputs`, `gradient-web/src/endpoints/builds/downloads.rs`) |
| Narinfo, NAR, `ls` and `serve` on `/cache/{cache}` | The active cache must hold a signed `cached_path_signature` row for the path (`cached_path_by_store_hash_subquery_sql`, `gradient-db/src/store_path_content_variant_reader_choice.rs`) |
| `GET /cache/{cache}/log/{drv}` | The cache can serve the log only if the cache can hand out an output of that derivation under the same rule (`build_attempt_that_produced_derivation_output_served_by_cache` in `gradient-db/src/cached_paths.rs`). Requests fall through to the upstream caches (`caches/build_log.rs`) otherwise. A public cache can only hand out logs of public projects in `trust.isolateProjects = true` |

The `unapproved_fork_store_paths` table lists, per project, the store paths that evaluations of unapproved forks upload or fetch. Such evaluations can read only those paths, their own flake source, the outputs of their own imports and signed paths in public caches.

## Related

- [Shared Builds](shared-builds.md)
- [Upstream Substitution](upstream-substitution.md)
- [Waiting and Recovery](waiting-and-recovery.md)
- [Jobs](../proto/jobs.md#failures)
