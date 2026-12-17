<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Cache Closure

One invariant governs the cache: an output served from the cache must include its full runtime closure, stored alongside it. Per-shared-build counters enforce this invariant across the graph, and every start condition checks those counters. A self-heal can then fix anything a failed build exposed.

```mermaid
flowchart LR
    C[CommitNar] -- seed --> W[missing_runtime_deps]
    R[retire_outputs] -- reverse spread --> W
    W -- "complete + terminal success" --> F[fetchable]
    F --> U["blocking_deps of waiting builds"]
    U -- 0 --> Q[Queued]
```

## Complete Closure

Runtime dependencies live in `derivation_dependency` alongside build dependencies, with `EdgeKind::Runtime` = 1 and `Both` = 2. The predicates live in `gradient-db/src/graph/predicates.rs`.

| Term | Definition |
|---|---|
| Present (`present_predicate`) | The shared build has output rows, and each one links to a `cached_path` row with a set `file_hash` |
| `missing_runtime_deps` | Runtime dependencies of the shared build that lack a complete closure |
| Complete closure (`shared_build_complete_predicate`) | Present, and `missing_runtime_deps = 0` |
| `fetchable` (`fetchable_predicate`) | Terminal success plus a complete closure. A copy from upstream does not count |
| `.drv` present (`drv_present_predicate`) | The build's own `.drv` NAR exists with a backed `cached_path` row. This marks presence only, not a complete closure |

- **Build start condition:** `blocking_deps = 0` and `.drv` present. `blocking_deps` counts direct dependencies without a set `fetchable` flag. The counter also includes direct dependencies whose `unneeded_outputs` hold an output the edge names. A stored copy in any cache counts, with no trust or subscription term ([Trusted Build Outputs](../../reference/upgrade-notes.md#trusted-build-outputs)). The `fetchable` flags of those dependencies already cover their own closures, so the condition needs no recursion.
- **Passthrough start condition:** shared builds available in a cache can start without either term. Those jobs don't list any direct inputs (`gradient-scheduler/src/loops/build.rs`).
- **Push:** jobs upload only their own outputs. Everything below them held a complete closure before assignment. A worker therefore need not push a closure for the invariant to hold.

## NAR Commit

`commit` (`gradient-graph/src/nar.rs`) runs inside the graph writer's transaction for each `CommitNar`. A pooled handle cannot be used here.

1. Take the shared build keys of the builds with the path as an output (`lock_producers_of_hashes`). The keys come before the `cached_path` lock ([Counter Locking](shared-builds.md#counter-locking)).
2. Upsert the `cached_path` row under `FOR NO KEY UPDATE` and read `was_backed` while holding that lock. No later statement can recover this endpoint.
3. Overwrite `references` with the line the worker reported, in order. From that line alone, `references_for_hash` can rebuild the narinfo `References:` line and the signature fingerprint byte for byte.
4. Insert an add-only runtime dependency for each path in `references`, then update `wanted` for the producers. Skip a reference that points to a twin or to a derivation with a direct edge back to the referrer. Real Nix references never form either and such an edge can block both closures.
5. `lock_seed_shared_builds`: take the keys of the producers, of the `freshly_present` builds and of their dependencies, then the `derivation_build` rows.
6. `seed_runtime_deps` (`gradient-db/src/graph/runtime_can_start.rs`): recount the producers from scratch. Paths with no earlier NAR become `freshly_present`. A second push of a backed path only triggers a recount.
7. Spread the newly complete closures to the shared builds that need them at runtime. `ripple_shared_builds_complete` can count down their missing dependencies level by level in one call of `ripple_missing_runtime_deps`, a SQL function. Then `became_fetchable` sets `fetchable` and moves the `blocking_deps` counter.
8. Run `ripple_shared_builds_incomplete`, then `lost_fetchability`, on shared builds that a new dependency on a missing path left incomplete.
9. Write a `cached_path_signature` row per target cache and sign each row with the cache's key. These cases leave the row unsigned. No key is in the cache, `sign_outputs` is off in the subscription, or all producing tasks keep the path private. Mark matching `derivation_output` rows cached.

- **Transitions only:** Start the spread only from rows with a state change reported by the seed. Spreading from a state can drive a counter below zero, and a negative counter can never read `= 0` again.
- **Deadlocks:** the graph writer can retry a transaction that hits `40P01`, `40001`, `25P02` or `55P03` up to `GRAPH_TX_ATTEMPTS` (5) times (`gradient-graph/src/writer.rs`).

## Twins

The repair pass can also move runtime dependencies to a twin. A twin is a separate derivation with the same output hash.

- Runtime dependencies to a twin without recorded inputs remain incomplete forever.
- Only derivations with recorded inputs can build.
- The graph-stuck heal can move such edges to a twin with recorded inputs.
- This pass can set the needs-build mark and a complete closure for affected builds.
- New runtime dependencies skip a twin without recorded inputs while recorded inputs exist on another twin.
- Twins count only when they have every output hash of their derivation. Twins with only some outputs leave the edge untouched.
- Twins whose build did not fail come first in the heal.

## Retire

`retire_outputs` in `gradient-db/src/graph/runtime_can_start.rs` is the only path that removes `cached_path` rows. The steps:

1. Lock the hashes `FOR NO KEY UPDATE` in a single hash-ordered statement, with the producers' advisory keys held exclusive.
2. Read the producers with a complete closure (`complete_among`) before the delete can remove that endpoint.
3. Remove the rows, with a cascade to `cached_path_signature`.
4. Call `ripple_shared_builds_incomplete` from the shared builds that had a complete closure.
5. Apply `lost_fetchability` over the producers and every build left incomplete. Reset only the producers of deleted paths to `Created`.

| Caller | Trigger |
|---|---|
| `demote_cached_output` (`gradient-db/src/caches/demotion.rs`) | Self-heal, operator invalidation, a cache dropping its last claim, a NAR missing from storage |
| `GcRequest::UnusedCacheClaims` (`gradient-graph/src/gc.rs`) | Stale-path eviction |
| `GcRequest::Paths` (`gradient-graph/src/gc.rs`) | Zombie purge |
| `end_cache_hold` (`gradient-db/src/caches/demotion.rs`) | Deletion, deactivation, re-copy setting, or new URL, public key, or credentials on a never-copy upstream cache. |

- **One cache's claim:** `Demotion::CacheClaim` can remove only the `cached_path_signature` row of that cache. The retire can follow only after the last signing cache is gone.
- **Graph writer only:** All callers run inside the graph writer. `end_cache_hold` is the exception. The Web API and state provisioning reach `end_cache_hold` through `invalidate_upstream_narinfo` in the same transaction that can modify or delete the upstream cache. GC scans run on the pool and hand removal work to the graph writer.
- **Lock order:** `cached_path` rows (hash order), then `derivation_build` rows (`derivation` order) and finally `derivation_output` rows. Advisory keys come before rows. Always write the flag for cache availability (`cache_available`) before the retirement of `demote_cached_output`. Always acquire both lock passes first. Details are in [Shared Builds](shared-builds.md#counter-locking).

## Consistency Check

A lost move has one backstop: `graph_consistency_report` in `gradient-db/src/graph/consistency.rs`.

- `recount_missing_runtime_deps`: Trigger on `derivation_build`, `derivation_output`, `derivation_dependency`, and `cached_path`. Enqueue each shared build with counter inputs that changed in `derivation_build_pending_missing_runtime_deps_recheck`. The check can only read queued builds and their runtime dependents. Recompute `missing_runtime_deps` across the full table when drift occurs.
- `repair_fetchable` and `recount_blocking_deps_for_derivation_ids`: rewrite `fetchable` and `blocking_deps` over the start-condition scope. That scope covers pending shared builds and the rows they wait on.
- `recount_walk_completeness` and `recount_wanted`: recount the walk bit and the needs-build mark across the whole table. `settle_skipped` then settles the queue against that mark.

## Self-Heal

When a build reports `InputsUnavailable`, the error names the missing paths. `repair_missing_inputs` (`gradient-graph/src/self_heal.rs`) can resolve each case in the table.

| Case | Action |
|---|---|
| Reported missing, object gone | `demote_cached_output`: retire the row, delete the object, clear `cache_available`. Builds that need the path block again until the producer can push anew |
| Reported missing, object present | Kept. Storage acts as the judge, and a worker with an outdated view of the cache deletes nothing. The failed build retries |
| Producer without a `build_job` (orphan) | Also `clear_inputs_recorded_of_parents`: the parents keep their cached outputs, the next evaluation walks them again and names the orphan |
| No producer (`.drv` or source) | A purge can only happen after the object is truly gone. A failed derivation can lose the recorded inputs. A later evaluation can walk those inputs again and push the sources. |

- **Corrupt NAR:** Always check every fetched input against its `nar_size` and `nar_hash` (`verify_nar`, `gradient-worker/src/proto/nar_daemon_import.rs`). A mismatch is a `CorruptCachedNar`, classified `InputsUnavailable` in prefetch and Substitute alike. The same self-heal can rebuild the producer with consistent metadata.
- **Requeue:** `requeue_failed_shared_builds` can thaw demoted producers in a terminal failure all at once.
- **Circuit breaker:** Without the self-heal, the build failed after `build.inputsUnavailableMaxLoops` (`GRADIENT_BUILD_INPUTS_UNAVAILABLE_MAX_LOOPS`, default 3) prior `InputsUnavailable` attempts (`inputs_unavailable_attempt_count`).
- **Failure text:** All failures store the worker's error, capped, on `build_attempt.failure_message`.

## Garbage Collection

The `cache-maintenance` pass in `gradient-cache/src/schedule.rs` can run every `gc.intervalSecs` (3600 seconds). A root is a derivation with a row in `entry_point` or `build_job`. The pass can check candidates only, never the whole graph. The CTEs in `build_gc_root_reachability_cte_bodies` first walk upward from each candidate that is not a root and stop at a root. A second walk can start at derivations directly below a root and move downward only inside the set from the first walk. Candidates outside the second walk have no path from any root. Proof: on any path from a root to a candidate, each derivation after the last root is a non-root. The upward walk can visit all of them. The first of those derivations is directly below the root, so the downward walk can start there and reach the candidate. Each derivation the downward walk can reach lies below a root. Almost all recorded derivations have a `build_job` row. Most candidates are then roots or one edge below a root, so both walks stay short.

| Pass | Reclaimed | Bound |
|---|---|---|
| Evaluation GC | Finished evaluations past task `keep_evaluations`. Cancelled first, then oldest | The latest evaluation of the task and the latest successful evaluation remain. Active evaluations remain and don't count toward the limit |
| Derivation GC | `derivation` rows with no path from `entry_point` or `build_job` roots and their attempt logs | Created before `gc.orphanDerivationHours` (24) |
| Stale-path eviction | Per-cache `cached_path_signature` rows for paths other than `.drv` files, input sources or outputs of root-reachable derivations, then unclaimed `cached_path` rows and their objects | That cache's last fetch (or the claim's creation) older than `max(gc.narTtlHours, gc.narUploadGraceHours)` (336 h). Claims with `pinned_at` set don't expire, so pinned paths stay valid. |
| Zombie purge | Rows with no object in storage | Storage probe per row. A probe error will preserve the row |
| Orphan NAR files | Objects without any referencing row | Older than `gc.narUploadGraceHours` (24 h) |

- **Derivation re-check:** the graph writer can delete a listed derivation only if the current rows still leave it unreachable. Any job, entry point or dependent outside the list will keep the derivation and its listed closure alive.
- **Path re-check:** The graph writer can split enumerated paths into chunks of 64 and process each chunk in one transaction. Paths stay when the path is a `.drv` file or an input source for any derivation. A walk can start at a derivation with that output and follow dependents. Paths also stay when that walk can reach a job, an entry point, or a derivation or output that came after the scan (`scanned_at`). Paths stay when a walk can cover more than 5000 derivations. Object deletion can happen only for rows that the graph writer can report as retired.
- **Live paths:** outputs of root-reachable derivations, plus the `.drv` NAR and `inputSrcs` of all recorded derivations.
- **Fetch time:** every NAR download bumps `cached_path_signature.last_fetched_at` and `fetch_count` (`gradient-web/src/endpoints/caches/nar.rs`).
- **Per-cache storage use:** a cache's use is the sum over its own claims. Evicting a cache's unused claim lowers that cache's use, even while another cache keeps the path.

## Access

| Endpoint | Rule |
|---|---|
| `GET /builds/{build}`, `/log`, `/graph`, `/closure`, `/downloads` | The project must be public, the requester must belong to the build's project, or the requester must belong to any project with a `build_job` for the same derivation (`BuildAccessContext::load`, `gradient-web/src/endpoints/builds/mod.rs`) |
| `GET /builds/{build}/download/{filename}` | The same rule as above, or a download token for the derivation |
| Narinfo, NAR, `ls` and `serve` on `/cache/{cache}` | The active cache must hold a signed `cached_path_signature` row for the path. `cache_can_sign_content_variant_sql_condition` must also hold for that row (`cached_path_by_store_hash_subquery_sql`, `gradient-db/src/store_path_content_variant_reader_choice.rs`) |
| `GET /cache/{cache}/log/{drv}` | The cache can serve the log only if the cache can hand out an output of that derivation under the same rule (`build_attempt_that_produced_derivation_output_served_by_cache` in `gradient-db/src/cached_paths.rs`). Requests fall through to the upstream caches (`caches/build_log.rs`) otherwise |

## Related

- [Shared Builds](shared-builds.md)
- [Upstream Substitution](upstream-substitution.md)
- [Waiting and Recovery](waiting-and-recovery.md)
- [Jobs](../proto/jobs.md#failures)
