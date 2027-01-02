<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Eval Worker Setup

Flake evaluations take place in a pool of `--eval-subprocess` processes driving the embedded Nix C API. The pool can split one evaluation into shards. The pool can spread those shards across its subprocesses. The pool can size itself to the host's memory. Results land in a local eval cache per locked flake. Workers share new cache rows with the fleet through the server. See [Shared Eval Cache](#shared-eval-cache). Repeat evaluations of the same locked flake hit the cache on most runs.

```mermaid
flowchart LR
    worker[gradient-worker] -->|rkyv over stdin/stdout| p1[eval subprocess]
    worker --> p2[eval subprocess]
    p1 --> cache[(eval cache)]
    p2 --> cache
    cache <-->|upload / download| server[Server]
```

## Subprocess IPC

- **Frames:** each frame start with a `u32` little-endian length prefix, followed by an rkyv payload (`gradient-eval/src/ipc.rs`).
- **Version byte:** before the first frame, subprocesses write `EVAL_IPC_VERSION`. A binary swapped mid-evaluation then fail the handshake instead of sending undecodable frames.
- **Fetch byte:** parents reply with one byte. Subprocesses given `1` ask the parent for [missing inputs](#missing-inputs). Subprocesses given `0` let Nix download them.
- **Start:** subprocesses send `Ready` after the setup of the Nix evaluator, or the error of a failed setup. The parent can retry a failed start after 1 and 5 seconds.
- **Responses:** each request pair with one response. `Stats` ticks and [build requests](#import-from-derivation) can arrive before that response. `List` responses carry the derivation path of every attribute found, resolved in the subprocess that forced the attribute.
- **Shards:** `Plan` can split each include at its first wildcard.
    - The pattern doesn't change. Child names (`only`) come from a read without any child evaluation.
    - The parent can list those names in batches of `names / (pool * 4)` (at most 64).
    - `List` can restrict the first wildcard to one batch.
- **Deferred sets:** `List` can return names to the parent instead of evaluating them. The rule is the same for `**` and for each wildcard after the first one (all checks of a system under `checks.*.*`).
    - Sets with more names than the batch appear in `deferred` at once, as shards with the rest of the pattern (`checks.x86_64-linux.*`).
    - Each batch can spend 500 ms per attribute on lookup and evaluation. The subprocess can evaluate an attribute right after lookup. Fast batches always complete. Names that remain after that time appear in `deferred`. A batch with at least one attribute must evaluate at least one attribute, even after the time limit. One heavy attribute can take longer.
    - The parent can queue the returned names in new batches. The minimum size of a new batch is the number of names that the subprocess evaluated from that set in time.
    - Subprocesses prefer batches of sets that they already loaded. Other subprocesses can take returned names in two cases. The waiting attributes need more subprocesses than are active, or one batch used 1.5 s of CPU time.
    - Members of a split evaluation can evaluate returned sets with fewer names than their own shard. Larger sets go back to the server.
    - One heavy set then spread across the pool instead of keeping one subprocess busy while the rest sit idle.
- **Number of subprocesses:** Evaluations start with 4 subprocesses, or with all idle subprocesses if more than 4 are idle. Less work or a low `worker.eval.forkWorkers` lead to fewer subprocesses. Two cases increase the number of subprocesses.
    - The waiting attributes need more time per subprocess than twice the startup time of a subprocess. The startup time includes the load of the flake and the first evaluated attribute. The pool can assume 5 ms per attribute until two batches completed on subprocesses that already loaded the flake. Names in `deferred` don't count as evaluated.
    - One batch used 1.5 seconds of CPU time. No batch completed in the last 1.5 seconds. All waiting batches can start after that. Flake loading, waiting for a build and waiting for free memory don't count.
    - Subprocesses that wait at least 750 ms for an [import from derivation](#import-from-derivation) don't count. One more subprocess can start for each of them.
    - `worker.eval.forkWorkers` is the total limit.
    - The memory limit can reduce the number of subprocesses. The pool can count the largest subprocess at its own size and all other subprocesses at the typical size. The typical size is the size of the largest subprocess, but at most twice the size of the second-largest subprocess. The pool's estimates count, until 8 further batches complete, the maximum memory usage in a completed batch as the size of that subprocess, even if that subprocess exited or freed memory afterward. The pool's estimates use only the last completed batch of each subprocess. The pool's estimates count only the current size of running subprocesses after that and whenever no active or queued batches exist. The typical size before the first evaluated attribute is the larger of two values, `worker.eval.maxRss` and the size of the second-largest subprocess. The typical size can't exceed this value while only one subprocess has evaluated an attribute. At least one subprocess can always run.
    - Concurrent evaluations share subprocesses and the memory limit. The evaluation with the fewest active subprocesses can start the next subprocess when all `worker.eval.forkWorkers` subprocesses are in use or memory can't support more subprocesses. Evaluations take turns when memory can support only one subprocess. An evaluation can start more batches for 10 seconds from the end of the first batch of its turn. An evaluation can end, but idle subprocesses that other evaluations last used stay open.
    - Idle subprocesses close first under low memory. The pool can then force-kill the largest subprocess and re-evaluate that batch. The first 5 forced kills of an attribute don't count as failed attempts if other subprocesses are active. Retries start without a pause. Another 5 forced kills don't count when monitoring of free memory on the host is active. These 5 retries wait 10, 20, 40, 80, 150 seconds. Other batches run during the pauses. New pauses don't start past 5 minutes of total pause time. Concurrent pauses count as one. Evaluation time doesn't count. Batch completions reset the total. Evaluation plans follow the same rules with a separate total.
- **Warm walker:** The subprocess can keep one walker (a locked flake and an open evaluation cache) over consecutive requests for the same evaluation target (repository, input overrides, fetch URL access). A Plan / List sequence can then pay the cost to lock and open the cache once.

## Restricted Evaluation

One pooled subprocess can handle evaluations for many projects. `restrict-eval` and `allowed-uris` change per request, not once at startup.

- `NixEvaluator::set_restrict_eval_and_allowed_uris` can set both settings on the running evaluator through `EvalState::set_evaluator_setting` (nix-bindings shim `nix_eval_state_set_setting`). `None` can disable restrictions.
- `WalkerCache` can form the cache key for warm walkers across all of `FlakeEvalTarget` - repository, input overrides, access to fetch URLs.
- Only the extra prefixes apply before the lock. They cover fetches in `flake.nix` during the lock.
- `FlakeWalker::input_fetch_urls` can add the exact fetch URLs of all locked inputs after the lock. Later requests against a cached walker apply the saved list again.
- `Fingerprint` can apply the extra prefixes before the lock.
- `FetchInput` can run without restrictions. The evaluator that requested the input already checked that URL.

## Import From Derivation

An import from a derivation (IFD) requires a build in the middle of an evaluation. Subprocesses cannot build through the local daemon. The parent has to request a Gradient build from the server instead.

| Frame | Direction | Content |
|---|---|---|
| `NeedsBuild` | subprocess -> parent | `derived_paths`: `.drv` paths with their outputs (`/nix/store/<hash>-x.drv^out`). `attribute_path`: the attribute that Nix needs to read at that point |
| `BuildDone` | parent -> subprocess | `error`: empty after a successful build |

- The patched Nix of Gradient can hand an import to a realise hook instead of the local daemon.
- The hook in the subprocess must send `NeedsBuild` and block until `BuildDone` arrives.
- A different request during the wait counts as a protocol error. Subprocesses then stop reading and exit.
- Nix can raise the `error` of `BuildDone` as the error of the import. Later attributes with the same import receive the same error.

### Import Builder (`gradient-worker/src/executor/dependencies.rs`)

1. Record the closure, with the imported derivation as an entry point and `ifd` set. The server can build the name `other.<system>.<name>` from the recorded derivation. Two imports can have the same name. The import with the smaller hash can keep this name. The other import can use a name with `-<first 8 hash characters>` at the end.
2. Send [`ImportRequest`](proto/messages.md) and wait for `ImportResult`.
3. Pull the outputs and their closure from the Gradient cache.
4. Answer `BuildDone`, with `import from derivation '<name>' failed: build <id> <status>` after a failure.

- Requests for the same `.drv` from different subprocesses share the wait and the answer.
- Fingerprint calls, input fetches and `--eval-driver` calls all reject imports. The error message is `import from derivation is not available during <call>`.

## Missing Inputs

Evaluation subprocesses of the worker never download an input. The patched Nix of Gradient hands every missing non-`path` input to a fetch hook instead.

| Frame | Direction | Content |
|---|---|---|
| `NeedsInput` | subprocess -> parent | `request`: JSON with `builtin` (`fetchTree`, `fetchTarball` or `fetchurl`), `args` and the expected `storePath` where known |
| `InputDone` | parent -> subprocess | `response`: JSON with `storePath` and, for `fetchTree`, the locked `attrs`. Or `error` |

Workers answer from the first source holding the input.

1. The Gradient cache, for a request with a known `storePath`.
2. An [`InputRequest`](proto/messages.md) to the server, followed by a pull of the fetched path.

- The server can hand the download to a worker with `network`, plus `secrets` for an SSH URL. That worker can start one subprocess with fetch byte `0`, outside the eval pool. Downloads hold one build slot of that worker until `InputFetched`.
- Requests of one job for the same input share the wait and the answer. Failed inputs keep their error for the rest of the evaluation.
- The fetch step can request every locked input of `flake.lock` up front. Failures there remain warnings. The evaluation can retry such an input through the hook.
- `gradient eval` and the `--eval-driver` mode use fetch byte `0`.
- The Nix channels for the project use the same hook. The fetch step can request the tarball for each channel with `fetchTree` and type `tarball`. The worker for the tarball download can follow the `Link: <...>; rel="immutable"` header and lock that URL instead of the channel URL.

## Derivation Files

The evaluation subprocesses of workers write `.drv` files to a folder in RAM. Only builds and uploads by store path need `.drv` files in the Nix store.

- **Place:** `/dev/shm/gradient-derivations-<random>`. The folder can go to a temporary directory if no writable `/dev/shm` is available. The files and all their inputs go to the Nix store instead during a write failure, for example when `/dev/shm` is full.
- **Reads:** The worker can look in the folders of the current evaluation first, then in `/nix/store`. One evaluation can have files in both places.
- **Upload:** most `.drv` files travel inside the evaluation results and never enter the store. An upload by store path needs the file in the store. The worker can write the file and all its inputs there first, with the inputs before the file. Such uploads happen for servers before `JOB_LIMITS_SINCE` and for files above `worker.eval.chunkBytes`.
- **Import From Derivation:** Patched Nix can copy the imported `.drv` file and its inputs to the store before the build request.
- **Garbage Collection:** The worker can create garbage collector roots for every store path listed in the folder's `.drv` file. The roots exist before the subprocess can exit successfully. The roots last as long as the folder. A killed subprocess can leave a short window without roots. The garbage collector can remove source files during that window. Evaluation can then fail with a retryable error.
- **Lifetime:** All subprocesses in a pool share one folder. New subprocesses get a new folder after 10 minutes, or after an evaluation with a retryable failure. An evaluation can keep subprocesses with the old folder until the end of the evaluation. Other evaluations never take such a subprocess, and the subprocess can end. The worker can delete a folder once no subprocess and no evaluation need that folder.
- **Killed Worker:** a file lock can mark every folder in use. The kernel can release the lock after the death of the worker. The next worker start on the same host can delete all folders without a lock.

## Parent Side

The pool code sits in `gradient-eval/src/pool/`. Both `gradient eval` and the worker drive it.

| File | Role |
|---|---|
| `transport.rs` | Subprocess handle, frame wire, typed requests. Setting `oom_score_adj` |
| `workers.rs` | Checkout and return with test-on-borrow |
| `derivation_folder.rs` | The folder in RAM for `.drv` files, its file lock and the removal of unused folders |
| `memory.rs` | The memory guard, its victim choice and its reaper |
| `fan_out.rs` | Shard batching and crash isolation |
| `mod.rs` | The `EvalPool` facade: plan, list, fingerprint |
| `live_thunks.rs` | Live thunk counters |
| `dependencies.rs` | The seam for imports and missing inputs, with `RefuseDependencies` as the refusal |
| `download.rs` | The `@nix` log parser and the download progress seam |
| `driver.rs` | The hidden `--eval-driver <file>` mode: JSONL requests through the real transport, JSON responses out. The NixOS VM test can drive both sides of the wire through this mode from Python |

The worker adapter sits in `gradient-worker/src/worker_pool/`.

| File | Role |
|---|---|
| `resolver.rs` | `WorkerPoolResolver`, the `gradient_sources::DerivationResolver` over `EvalPool` |
| `eval_stats.rs` | Per-attribute evaluation statistics |

## Memory Safety

Evaluation memory is guarded at three layers.

| Layer | Option | Behavior |
|---|---|---|
| Recycling | `worker.eval.maxRss` (2 GiB) | Subprocesses above the limit restart **between** calls. The limit is also the expected size of a subprocess before its first evaluated attribute. |
| Free-RAM reaper | `worker.system.minFreeRamMb` (`0` = 10% of RAM, clamped to 128 MiB - 1 GiB) | Sample `MemAvailable` every 500 ms. If free RAM drops below the margin, SIGKILL the largest evaluation subprocess, chosen so its resident memory covers the whole shortfall. Wait 5 s afterwards. SIGKILLs of the reaper only count as failed attempts after the retries described above. |
| Pool ceiling | `worker.eval.maxMemory` (MiB) | Sample every subprocess every 500 ms. If the sum exceeds the ceiling, kill the largest subprocess. Wait 5 s afterwards |

- The recycle check happen after a call. A single unit (a large aggregate, IFD chains, runaway recursion) can grow the Boehm heap past the cap within one call. The reaper guard against that peak.
- No evaluation large enough to cover the shortfall means nothing is killed. The pressure then originate elsewhere.
- A fixed 1 GiB floor on a 2 GiB host killed evaluations that were never the cause (#579).
- Killed subprocesses close their pipes. The parent process can rerun the batch in a new subprocess. An attribute can fail after two failed attempts. Other attributes continue.
- One bounded failure replace a host OOM that could kill the worker and strand the job. The server only register a clean disconnect.
- Idle subprocesses shut down once discovery is over. Their heaps do not sit through the rest of the closure walk.
- The next evaluation start fresh subprocesses.
- `acquire` serialise evaluations under sustained pressure and always allow one to proceed.
- `worker.system.minFreeRamMb` and `worker.eval.maxMemory` are alternatives. A worker with both set fail at startup.
- The `worker.eval.maxMemory` total does not include the folder for `.drv` files. About 60 MiB per 10,000 files is small next to the evaluation heap. Killing the subprocess cannot free that folder. The free-RAM reaper can recognize the folder inside `MemAvailable`.
- Evaluation subprocesses run with `oom_score_adj = 600` as the kernel's last resort.
- Transparent huge pages remain disabled for the whole evaluation subprocess (`PR_SET_THP_DISABLE`). Nix can request these pages for its heap. Memory on a fragmented host can force the kernel to compact memory for each huge page during an evaluation wait.

## Time Limit and Retries

- `worker.eval.requestTimeout` can limit the time of one request. Build and input download time doesn't count toward the limit.
- The parent can kill a subprocess over the limit and split the batch. A single attribute over the limit fail without a retry.
- Subprocesses exit after a failed import or a failed input download. Nix can hold such a failure in memory.
- Subprocesses over 1 hour of age exit between two calls, even in the middle of an evaluation. Idle subprocesses exit after 5 minutes without requests.
- Attributes with names over 1024 bytes or settings over 4 MiB become attribute errors. One evaluation can report at most 200 warnings of 8 KiB.
- A flake with a load error get one retry in a fresh subprocess. The whole evaluation then fail with one error.

## Shared Eval Cache

Workers place one SQLite file per flake fingerprint in the eval cache directory. The file name is `eval-cache-v6/<fp>.sqlite`. Rows move between workers as segments. Segments hold zstd-compressed batches of rows. Segments become separate objects on the server (`gradient-worker/src/executor/eval_cache_sharing.rs`).

```mermaid
flowchart LR
    nix[Nix writes] -->|triggers| log[(change log)]
    log -->|every 30 s and at the end| unsent[(unsent segments)]
    unsent -->|upload| store[(eval-cache-segments)]
    store -->|pull of new segments| other[other workers]
```

| Step | Worker side |
|---|---|
| Pull | Before discovery: `EvalCachePull` with the keys of the segments already applied. The answer holds only the missing segments |
| Apply | One immediate transaction per segment. A placeholder never replaces a value or a failure. Applied rows stay out of the change log |
| Change log | Triggers on the Nix `Attributes` table: every inserted or updated row noted in `gradient_changed_attribute` |
| Export | Every 30 s and after a successful evaluation: the change log turned into segments of at most 8 MiB. Complete attribute sets hold a list of their child names. `Missing` rows stay absent from that list. Export and log clear in one transaction |
| Attribute Sets | A complete set on apply: a placeholder for every listed child without a row, then removal of the `Missing` children. A `Missing` row outside the listing of a complete parent stays out |
| Upload | Each segment kept in `gradient_unsent_segment` until the server committed the upload. A failed upload: another attempt at the next flush, also in a later job of the same fingerprint |

- **Bad Segments:** the worker can skip a segment without a valid decode and leave the segment unapplied. The next pull can offer that segment again.
- **Busy File:** a lock longer than the busy timeout (30 s) can end the apply early. Evaluations then go on with the local rows only.
- **Killed Subprocess:** Killed subprocesses lose only the rows that they haven't written yet. These are the rows of the last second before the kill or of the attribute in evaluation. The next evaluation can recompute those rows.
- **Replaced Parents:** the export can skip a row whose parent Nix replaced in the meantime. Nix can write the row again under the new parent.
- **Split Evaluations:** each member can pull new segments before a shard and upload its rows after the shard. The 30 s export timer is for standalone evaluations only.

| Step | Server side |
|---|---|
| Store | A new key `eval-cache-segments/<cache>/<fp>/<uuidv7>` per upload, in the first writable cache of the project |
| Record | One `eval_cache_store` row per cache and fingerprint, plus one `EvalCacheCompact` pending delivery, delayed by 15 min |
| Compact | All listed segments merged into new segments of at most 8 MiB, without `Missing` rows under a complete attribute set. Then removal of only the listed keys. The other writable caches of the project each receive a copy of every new segment |
| Pull | A listing of every readable cache. Segments sent as presigned URLs, or inline as `EvalCacheChunk` streams |
| Heal | `CorruptEvalCache`: removal of the fingerprint's segments, `purged_at` set. A second corruption within one hour: evaluation `Failed`. A fingerprint without segments: up to `build.maxAttempts` attempts |

### Imports in the Eval Cache

Nix can skip an import when the result for that attribute is already present in the evaluation cache. The worker can keep a list of earlier imports for such attributes.

- **Storage:** table `gradient_imported_build` in the SQLite file of the evaluation cache. Rows store the attribute path and the derivation path of one successful import. Workers write new rows together with the next upload, or at the end of the evaluation. The answer to the subprocess doesn't wait for this.
- **Report:** Workers send stored imports that match the wildcards for this evaluation at evaluation start. Workers send them as entry points with `ifd` and `already_stored`. Workers send them during planning in a split evaluation.
- **Server Check:** The server can list such entry points only for fully recorded derivations from earlier imports that have stored outputs. Isolated projects need access to that derivation as well. The server doesn't add build jobs for dependencies of those derivations. Incomplete dependencies can't change the evaluation result.
- **Limit:** Nix can reuse the value of one import for a second attribute in the same subprocess. The list can contain only the first attribute. Evaluating only the second attribute later doesn't show the import. The list can't contain imports of derivations that another build produced (dynamic derivations).

## Compared to nix-eval-jobs

| | Gradient | nix-eval-jobs |
|---|---|---|
| Parallelism | Long-lived worker pool. One evaluation can be sharded across it | Short-lived children forked from a warm parent |
| Warmth across evaluations | A persistent eval cache keyed by flake fingerprint | None. Copy-on-write warmth lasts for a single evaluation |
| Across machines | A local `<fp>.sqlite` per worker. New rows reach the server as segments every 30 s and at the end. Pulls fetch only the segments not applied yet | None |
| Concurrent writers | Shards write to one shared file. Evaluator processes collect rows in memory. They write them as a batch in one immediate transaction. Writes happen every 1000 rows, at the first new row more than one second after the last batch and at the end of each `Plan` or `List` request. Segment application and export also use immediate transactions. They wait up to 30 seconds if the file is busy. | Not applicable |
| Memory | The pool can size itself. A flake with many systems can degrade to a single shard and still complete | Manual `--workers` and `--max-memory-size` |
| Pipeline | Discovery writes rows, and build assignment can start mid-evaluation. The closure walk will skip derivations already known to the server | A JSON job stream for consumers such as Hydra |
| Failure isolation | A bad attribute turn into an error while the evaluation continue. A crashed batch come back attribute by attribute, down to the one that sank the subprocess | Per-job errors across the fork boundary |
| Compute across machines | A split evaluation, opt-in per task: eval workers take shards from a server queue, see [Split Evaluations](scheduler/clusters.md#split-evaluations) | Single host |

## Related

- [Evaluation Metrics](eval-metrics.md): per-evaluation records kept by the pool
- [Transfer](proto/transfer.md): the upload of eval cache segments (`UploadObject::EvalCacheSegment`)
- [Configuration](../reference/configuration.md#worker): a list of all worker options
