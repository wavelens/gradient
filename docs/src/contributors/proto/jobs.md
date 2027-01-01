<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Jobs

Workers process two job kinds: flake jobs and build jobs. The sections below document the messages, the reports, and failed, aborted and lost jobs.

- The server delivers work as `AssignJob { job_id, assignment_id, job, cluster }` messages.
- Echo the `assignment_id` in `JobUpdate`, `JobCompleted`, `JobFailed`, `BuildProgress` and `EvalProgress`. Reports with a stale `assignment_id` will be rejected by the server.
- Workers accept a re-sent `AssignJob` for a job already in progress. Reports for that job then echo the new `assignment_id`.
- Only [cluster members](../scheduler/clusters.md) receive a `cluster` field.
- Each worker session can hold up to 64 reports across queued reports and reports that apply now. Those reports run off the session read loop with one queue per job. Reports for one job apply in arrival order. A job's updates and build output finish before its completion. Reports for different jobs apply in parallel. A slow write or log flush on one job won't block another. A session close can return only after all queued reports across jobs apply.

## Flake Jobs

Flake jobs fetch and evaluate a flake. The server can pick the steps at queue time.

| Situation | Steps |
|---|---|
| An idle evaluation-only worker is available, and the evaluation is no cluster member | `[FetchFlake]`, then a follow-up job `[EvaluateFlake, EvaluateDerivations]` on the `Cached` source |
| Otherwise | All three steps in a combined job |

| Field | Meaning |
|---|---|
| `steps` | `FetchFlake`, `EvaluateFlake`, `EvaluateDerivations` |
| `source` | `Repository { url, commit }`, or `Cached { store_path }` for a follow-up job or a `gradient build` upload |
| `wildcards` | Attribute patterns to evaluate |
| `timeout_secs` | Optional limit, sent as `None` by the server today |
| `input_overrides` | Flake input overrides of the task |
| `input_update` | Set for a [flake update](../../guides/flake-updates.md) |
| `nix_channels` | Channels for projects that enable Nix channels from protocol 71 on. Each entry can hold a name, a URL and an optional pin from an evaluation for a retry to repeat. `None` for all other projects. Only workers from protocol 71 on get these jobs |
| `project_id` | Project of the evaluation from protocol 80 on. Workers keep pack files of Git repositories per project, see [Fetch](#fetch). `None` from older servers |

### Fetch

1. Fetch the pinned commit with depth 1. HTTP servers with version 2 of the Git protocol send no list of all branches and tags. Skip the fetch for a `Cached` source.
    - Workers keep pack files of recent `http` and `https` repositories in `<baseDir>/repositories`, up to 2 GiB. The next commit of the same project and URL downloads only the changed files. Jobs still query the Git server for a commit with their own credentials. Worker restarts delete the kept files.
    - Kept files belong to one project. Jobs without `project_id` and evaluations of unapproved pull requests don't use kept files and don't add any. Failed jobs delete only the kept files that the job used.
2. Run the flake update generator for a job with `input_update`.
3. Serialise the tree at the pinned commit as a NAR, without a nix process. Add the NAR to the store as `<narHash>-source`, the path of `nix flake prefetch` for the same tree.
4. Leave out inputs with an override. Overrides apply at evaluation. Override names without a matching input end up as `EvalMessage` warnings.
5. Fetch missing locked inputs from the Gradient cache. Download the remaining archives directly from the host, at most 8 at a time. Send the other inputs to the server via `InputRequest`. See [Missing Inputs](#evaluate).
    - The added store path has to match the path of `flake.lock`. Otherwise, the server receives `InputRequest`.
    - The server needs to record that input path. Unapproved pull requests always evaluate with `InputRequest`.
    - Failed inputs drop out with a warning.
6. Report `FetchResult { flake_source }`.
7. Upload the source and the inputs with a `Push` cache query. Upload and evaluation steps of the same job run side by side.

- Upload failures fail the whole flake job.
- Fetch-only jobs send `JobCompleted` after the upload, with `EvalProgress` resent meanwhile.
- The server can then queue the follow-up job. Evaluations without a `flake_source` fail instead.

#### Generated Flake

- **Condition**: A job with `nix_channels` and a repository without `flake.nix` but with `default.nix`, `shell.nix` or `release.nix`.
- Unpinned channels use the `fetchTree` input hook to get a lock. Workers that download the tarball read the `Link: <...>; rel="immutable"` header and lock its URL.
- `gradient_sources::legacy_flake` can write `flake.nix` and `flake.lock` to the source path in place of steps 2 and 5. Those files stay out of the Git checkout.
- Jobs with `input_update` fail.
- `FetchResult` can store `flake_generated` and channel pins.

### Evaluate

| Step | Worker action |
|---|---|
| `EvaluateFlake` | Status `EvaluatingFlake` only, no work |
| `EvaluateDerivations` | Eval cache pull, attribute discovery, closure walk, eval cache push |

- **Eval Cache:** Before discovery, workers pull the evaluation cache segments they lack. New rows travel up as segments every 30 s, plus once after a successful evaluation. See [Shared Eval Cache](../eval-worker.md#shared-eval-cache).
- **Eval Cache Segments:** Segments each belong to one cache. Pulls read segments from every readable cache of the project. Pushes write into the first writable cache. Compaction can then copy the result into the other writable caches.
- **Attribute Failures:** Workers send them as `EvalMessage { level: Error, source: "nix-eval:<attr>" }` before the last `EvalResult`.
- **Import From Derivation:** Workers send `ImportRequest { drv_paths }` during discovery and wait for `ImportResult`.
- **Missing Inputs:** Workers send `InputRequest { request }` for an input in neither the store nor the cache, and wait for `InputResult`. The server can send the download as `FetchInput` to a worker with `network`. That worker can push the input under the `fetch_id` and answer with `InputFetched`.
- **Walk:** Workers walk an entry point as soon as discovery returned it.
- **Waves:** Waves hold up to 256 of the most recently found derivations. Leaf derivations then come early in the walk and their builds can start mid-evaluation.
- **Known Entry Points:** Workers ask about entry points and dependencies in the same `QueryKnownDerivations` message. Workers report a known entry point as a short record (since version 80) that includes `already_stored`, attributes, `.drv` path, license, executable name. Workers don't read or send the `.drv` file.
- **Second Check:** Servers check every short record again before the save: recorded, complete and visible to the project. Records that fail the check stay out of the graph, without an error for the evaluation.
- **Missing Entry Points:** The worker can wait for all acknowledgements at the end of the walk and ask for the short records that the server stored. This query is `QueryKnownDerivations` with `entry_point_attributes`. The worker can report unsaved entry points in full after that. A reconnect during the query can lead to a full report of all of them.

```mermaid
sequenceDiagram
    participant W as Worker
    participant S as Server
    loop each wave with new entry points or unvisited dependencies
        W->>S: QueryKnownDerivations { drv_paths }
        S->>W: KnownDerivations { known }
    end
    loop every 500 derivations, 512 KiB or 5 s of derivations with reported or known inputs
        W->>S: CacheQuery { Push } + uploads (.drv files, sources)
        W->>S: JobUpdate { EvalResult { derivations } }
    end
    W->>S: JobUpdate { EvalResult { derivations, warnings } }
    opt short records sent
        W->>S: QueryKnownDerivations { drv_paths, entry_point_attributes }
        S->>W: KnownDerivations { known }
    end
    W->>S: JobUpdate { EvalStats }
    W->>S: JobCompleted
```

- Derivations in `known` have complete closures in the graph. Workers skip their subtrees.
- Workers treat a failed `QueryKnownDerivations` as an empty `known`. **Full rewalks** get an empty `known` too.
- Batches upload their `.drv` files and input sources before their `EvalResult` message. Builds can start during the walk.
- Input `.drv` files travel with the batch walking the input.
- Walk and batch uploads run side by side. Uploads of consecutive batches overlap.
- Batch uploads come before the `EvalResult` message for each batch. Batches go out when they reach 500 derivations or 512 KiB (default of `worker.eval.chunkBytes`) during traversal. A derivation can only join a batch, if each input derivation is in that batch, in an earlier batch of the job, or in `known`.
- Batches also go out 5 s after their first derivation (`EVAL_RESULT_BATCH_MAX_AGE`). Builds can then start while discovery of other attributes is still active.
- Batches that close by age arrive at least 5 seconds after the previous batch. The stream of a slow derivation can then send at most one batch every 5 seconds. That job's report queue on the server can stay short.
- The batch still open at the end of the walk travels with the last `EvalResult` and its warnings. That message follows the walk at once.
- Workers query and upload each path no more than once per evaluation, apart from the input upload of the fetch step.
- The server can store each batch in the graph and move each startable build to `Queued` right away.
- Consecutive `EvalResult` batches of a job, already waiting in the session queue, reach the graph writer together. Limits of the merge: 5000 derivations, and no other event in between.
- The server can check waiting `EvalResult` batches ahead of their turn, at most 4 at a time. The check can compare each `.drv` text with the hash in the store path. Rows stay unchanged. The batch transaction can store the texts later. Batches with separately uploaded `.drv` files keep the check in message order.
- Workers can have at most 128 unsaved `EvalResult` updates per job (since 80) and at most 256 MiB of them per server. The server can answer each update with `JobUpdateAcknowledged` and its `update_number` after the save. Evaluation queries and uploads continue while the graph writer is busy.
- Workers number each job update that can change the result of an evaluation (since 80). Workers keep these updates until `JobUpdateAcknowledged`. Workers resend the rest in their original order after a [reconnect](connection.md#server-restart) and before `JobCompleted`. A second save of the same update changes nothing.
- The kept updates are `Fetching`, `FetchResult`, `EvaluatingFlake`, `EvaluatingDerivations`, `InputSources`, `InputUpdateResult`, `InputUpdateExpansion` and `EvalResult`. A connection drop or a server crash can lose job messages outside this list, except the final report. Examples are `EvalMessage`, `EvalStats`, `EvalProgress` and build updates.
- Evaluations fail with a reason when the server can't save one of the kept updates. The server can retry updates other than `EvalResult` once after 2 seconds. Acknowledgements arrive after the failure. The server can close the session without an acknowledgement when it can't store that failure either.
- The exception is `InputSources`. The server can only record a warning in the server log after a failed second attempt. The evaluation can continue. Input sources appear again in the next evaluation.
- Final reports (`JobCompleted` or `JobFailed`) only become valid after the server can save all earlier kept updates or can mark the evaluation as failed. The job can remain with the worker until then. The next session can reclaim the job after a save failure, receive the updates again and apply the final report last.
- Final reports from sessions that don't hold the job get no processing from the server.
- A kept update of a job that the session does not hold leads to `AbortJob` instead.
- Evaluations in `EvaluatingFlake` or `EvaluatingDerivation` turn `Building` on `JobCompleted`.
- `EvalResult` errors (no derivation matched, a failed listing) become error messages. Error messages fail the evaluation at the end.

## Build Jobs

Each build job contains a single `BuildSpec` and maps to one shared build (a `derivation_build`).

| `kind` | Condition | Work performed |
|---|---|---|
| `Build` | Default | Prefetch the inputs, then build the derivation with the Nix daemon |
| `Substitute` | Outputs exist in an upstream cache | Fetch the outputs without a Nix store |
| `Download` | Fixed-output derivation on the `builtin` system | Download the file without a Nix store |

- `Substitute` and `Download` jobs can run on any worker, since these use the `builtin` system.
- Build jobs also receive `drv_path`, `outputs`, `is_fixed_output`, `timeout_secs` and `max_silent_secs` from the spec.
- Defaults: `build.defaultTimeoutSecs` (14400) and `build.defaultMaxSilentSecs` (3600).

1. Check for an abort request first. Then report `Building`, before anything that can fail.
2. If all outputs already exist in the local store, skip prefetch and build. Report `BuildOutput { substituted: true }` and upload the outputs anyway.
3. **Prefetch:** Read the `.drv`, drop inputs already present in the store, and fetch the remaining ones over the [transfer](transfer.md) protocol.
4. Run the build through the daemon. Stream the log as `LogChunk` messages.
5. Report `BuildOutput` with the outputs, `hydra-build-products` and metrics.
6. Upload the outputs, then send `JobCompleted`. An upload failure marks the job as `Transient`.

### Builds Before the Commit of Their Inputs

Chain of dependent builds: a build can start on the worker that built its inputs before the server has stored these inputs. Applies to workers with protocol 80 and later.

- **Assignment:** The server can pick the next build in the chain once a build reports its output. Up to 4 builds go to the same worker in advance (`DEPENDENCY_CHAIN_BUILDS_IN_ADVANCE`). Every input the server doesn't have yet must exist on that worker or be assigned to it. Each unfinished build can have only one next build in advance, since only one build can take over its slot. Other builds that need the same input stay in the queue.
- **Build Slot:** Waiting builds consume no slot, RAM, or CPU cores. The next build in the chain can take over that slot once its input builds finish and only uploads remain. The uploads of the preceding builds continue in the background.
- **Priority:** The server can compare the next build's score with scores of builds in the queue once all inputs of the next build start. The server can take back the next build and every later build in its chain when higher-scoring builds sit in the queue. These builds enter the queue after their inputs are committed. The server won't take back builds that have already started for score reasons. Higher-scoring builds that enter the queue later can wait for at most one more build in the chain.
- **Reports:** These messages from the worker arrive before the server commits all inputs, with `EarlyBuildOutput` for a finished build and `EarlyBuildFailed` for a failed build. Both messages carry `update_number` 0. The contents of `EarlyBuildOutput` enumerate the outputs, metrics, and NAR hashes of each uncommitted input that the build used. Failed builds release CPU cores and RAM immediately. Later builds in that chain can't start. `Building`, `BuildOutput`, and the error message follow `InputsCommitted`. On the server, inputs go to storage before results.
- **Combined Save:** The server can store up to 32 completed builds of a chain in one database transaction. A build can join when its `EarlyBuildOutput` report and all objects arrive. All inputs already exist in storage or in the same transaction. The server can compare the NAR hash in the report with stored inputs. A mismatch can send that build and later builds of the chain back to the queue. The server doesn't count this as a failed attempt. Signatures, notifications, and `InputsCommitted` happen after the transaction. Later reports from workers for a stored build change nothing.
- **Early Uploads:** A worker can upload the outputs of a completed build before `InputsCommitted`. The server can inspect and store the object right away. The database record, signature, and `UploadCommitted` response follow only after the `BuildOutput` report for that job. No other job, cache, or user can see that path until then. Input failure, cancellation, or loss can end the job. The server can then delete objects without a record. Limits: [Transfer](transfer.md#upload).
- **Time Limit:** The clock for the job's time limit can start only at `InputsCommitted`, not at assignment. All wait periods before that message fall outside the limit. The server `AbortJob` message or a closed connection can stop a waiting job.
- **Content Check:** The `InputsCommitted` values give the NAR hash of each stored input. Workers compare that hash against their local copy. On a mismatch, workers reject the job and never use the local copy again. The build can go back to the queue and this doesn't count as a failed attempt.
- **Failures:** The server takes back all later builds in the chain after an input failure, cancellation, or loss. These builds don't have `dispatched_job` rows yet. The server does not count any attempt.
- **Reuse:** The outputs of a build that the server took back remain in the worker's Nix store. No job can use them yet. Follow-up jobs for the same build query the server for the hashes of the stored inputs. The worker can reuse the outputs when all hashes match, even after a worker restart. Hash differences cause the worker to delete the outputs and rebuild.
- **Deletion:** The worker can delete those outputs together with other unconfirmed outputs that reference them. The worker can never delete confirmed paths. The worker can reject the assignment after a failed deletion. The server can return the build to the queue and not count a failed attempt.
- **Compile Cache:** Builds that use the compile cache start only after `InputsCommitted`. Compiler files never come from an input that the server hasn't stored. Workers without `compile_cache_dir` ignore this setting and can start such builds early.

### Early Download of Inputs

Workers can download the stored inputs of later builds while they build an input of these builds. Applies to workers with protocol 80 and later.

- **Request:** A server can search every 5 seconds for builds that wait for a build in progress for at least 2 seconds. The search can cover up to 4 levels and up to 8 waiting builds per build in progress. Up to 4 of these builds that workers can build receive requests. A worker of a build in progress can receive one `DownloadPendingInputs` per waiting build. One server can never send two requests for the same build. Two servers can in rare cases each send a request for the same build to one of their own workers. A worker can hold up to 16 unfinished requests. A failed search can retry after 60 seconds.
- **Scheduling:** The request does not reserve anything. Any worker can still get a waiting build. The server can count the downloaded inputs as present on the worker after `EarlyInputsDownloaded`.
- **Access:** Download IDs grant the same read access as the assignment of a pending build for the duration of the request. They never allow uploads or reports.
- **Priority:** Jobs on workers that download their own inputs get priority. A worker can end a running early transfer with `CancelNarTransfer` and continue it later from the same byte with `NarRequestResume`. The server must recheck read access on each continuation. Paths that the job itself must access can continue at normal speed.
- **Disk Space:** Garbage collection cannot delete inputs after import until the end of the request. Early download on workers can use up to 20 GiB in total. Workers reserve that capacity before downloading each path. Downloads can only start, when all reserved downloads still leave 10% of the disk (up to 20 GiB) free.
- **End:** The server can end a request with `AbortJob` on completion, failure, or loss of need of a pending build. A start of that build on another worker can also end the request. Loss of access to the project, a change in worker features, or a restart of the scheduler can end a request too. Workers can drop a request on a nearly full disk or before shutdown and report this with `EarlyInputsDropped`. All requests end with connection loss. Early download failures don't cause build failures. The build downloads its inputs at start.

## Reports

| `JobUpdate` kind | Effect on the server |
|---|---|
| `Fetching`, `EvaluatingFlake`, `EvaluatingDerivations` | Evaluation status |
| `FetchResult { flake_source, flake_generated, nix_channel_pins }` | Store the fetched source in `evaluation.flake_source`, the flag in `evaluation.flake_generated` and the pins in `evaluation_channel_pin` |
| `EvalResult` | Store a batch of derivations in the graph |
| `EvalStats` | Evaluation metrics |
| `InputUpdateResult` | Flake update candidate lock and bumped inputs |
| `InputSources` | Repository and branch of each tracked flake input (protocol 56 and later). These details match a push to the input repository. |
| `InputUpdateExpansion` | Input names matched by a glob in a `discover_only` pass. A new evaluation per name |
| `Building { build_id }` | Build turned `Building`. Already aborted builds get `AbortJob` instead |
| `BuildOutput` | Output sizes, build products, metrics, the `substituted` flag |
| `Stage(Prefetch / Build / Upload)` | Live stage of the job in the worker pool, used for the [estimated time](../../reference/scheduler-policies.md#estimated-time). `Prefetch` and `Build` apply to the `Build` kind only |
| `EarlyBuildFailed` | CPU cores and RAM of a failed build become free before the commit of its inputs (protocol 80 and later). The `JobFailed` message can only follow after that commit. |
| `EarlyBuildOutput` | Outputs, metrics and used input hashes of a build that completed before the commit of its inputs (protocol 80 and later). The server can save the build together with its inputs. |
| `Compressing` | No change. Workers no longer send it |

- `EvalProgress` messages hold one download row per flake input during fetch, and the live thunk count during evaluation.
- Download rows appear only with a missing input. Eval workers download the inputs themselves, with at most 1 download per second-level domain.
- `JobCompleted` and `JobFailed` hold the phase timeline shown on the [Job Board](../../ui/job-board.md#job-inspection).
- Build metrics also hold the number of concurrent builds on the worker, the cores of the build and the worker's CPU score.

## Failures

| `BuildFailureKind` | Result |
|---|---|
| `Transient` | Retried up to `build.maxAttempts` (3), backoff `build.retryBackoffSecs` (30 s) doubling. Builds available in a cache take the substitution miss path after the last attempt |
| `Permanent` | Failed. Builds needing the failed build turn `DependencyFailed` |
| `Timeout` | Timed out. Builds needing the timed-out build turn `DependencyFailed` |
| `SubstituteUnavailable` | Re-queued. Built normally after `build.substituteMissEscalationThreshold` (2) misses |
| `InputsUnavailable` | Self-heal, see below |
| `CorruptEvalCache` | Purging the evaluation cache segments and re-queuing the evaluation. A repeat within one hour of the purge: evaluation `Failed`. Nothing to purge: retried as `Transient`. For builds: `Permanent` |
| `Aborted` | Aborted by the server. No cascade |
| `Canceled` | Stopped by the worker. Re-queued without using an attempt, see [Worker Stop](#worker-stop) |

- **InputsUnavailable:** An input listed by the cache was missing. Causes are an uncached path, `404`/`410` on the URL, `NarUnavailable` or a NAR hash mismatch.
    - The server can delete the outdated cache row and object, reset the producing build and retry.
    - Inputs still present but without a producer stay in place.
    - Builds fail permanently after `build.inputsUnavailableMaxLoops` (3) loops. `InputsUnavailable` failures also use up attempts. Attempts and loops both default to 3. Attempts run out first.
- **DependencyFailed** can spread upward over the dependency graph from `Permanent` and `Timeout` failures, across evaluations.
- **Eval Job Outage:** Eval jobs failing `Transient` re-queue the evaluation, up to `build.maxAttempts` (3) attempts. Abandoned dispatches stay out of this count.
    - Typical causes are a dropped server connection, or an object PUT or `CacheQuery` without an answer.
- **Out of Memory:** Builds killed by the kernel for memory count as `Transient`, whatever kind the worker sent. The attempts close with the reason `Oom`.
    - Every kill leads to a retry on a larger worker or to a retry with fewer cores. Such retries return to `FailedTransient` and consume no `build.maxAttempts`.
    - The build can wait for a worker with at least 10 percent more memory than the workers of all kills. The build can then use all cores on that worker. Workers that disconnected in the last 10 minutes count too. The build can proceed with one third fewer cores and up to twice the memory without such a worker.
    - The last retry has 1 core and almost all memory of the worker with the most memory. A kill of that retry can end the build as `FailedPermanent`. Such kills consume one attempt instead when other builds ran on that worker at the same time.
    - The attempt message can show the next step, and the end of the build log can too. Example: `out of memory at 1936 MB on 8 cores, waiting for a worker with at least 3300 MB of free memory`.
    - Out-of-memory builds from workers without a core count use up attempts like other `Transient` failures.
- **Builds Larger Than Every Worker:** Builds wait for a larger connected worker available to the project when they exceed the total RAM of the worker at the largest core step. They run there at that step. A smaller worker can take such builds with fewer cores. The core count must be at least the smallest core count of an earlier successful build of the package. Free memory must exceed measured memory by at least 47 percent. Builds wait for that largest worker when predicted RAM is above the capacity of all workers. They wait for that worker even with 1 core and RAM proportional to the core count. Smaller workers never accept builds above the capacity of all workers. Such builds can fail only through an out-of-memory kill. Only attempts from releases before 2.1 have reason `NotEnoughResources`.
- Evaluations end `Completed`, or `Failed` with a build in `Failed`, `Aborted` or `DependencyFailed`, or with an error message present.

## Cluster Members

[Cluster members](../scheduler/clusters.md) reach workers in an `AssignJob` with `cluster = { attempt, role, index, hold_secs }`.

| Event | Worker |
|---|---|
| `AssignJob` with `cluster` | The worker reserves the slot without running the job, then accepts it. A second member of the same attempt gets rejected |
| `StartCluster { attempt, roster }` | The worker starts the held member. The roster opens the member's signal route |
| `ClusterSignal` from the server | The worker delivers the signal to the inbox of the running member of that attempt. After that member finished, the worker drops signals. No executor reads the inbox yet |
| `ClusterSignal` to the server | The worker forwards signals on the wire only. The server handles routing. No executor sends signals yet. `to = None` reaches all other started members |
| `AbortCluster { attempt }` | The worker drops a held member without a report and aborts a running member with `JobFailed { Aborted }` |
| `AbortJob` for a held member | The worker releases the slot and reports `JobFailed { Aborted }` with `aborted by server` |
| No `StartCluster` within `hold_secs` | The worker releases the slot and reports `JobFailed { Aborted }` with `cluster start timed out`. The check runs on the 10 s heartbeat, so detection can lag by up to 10 s |
| Worker stop | The worker releases all held members the same way, with `worker draining` |

- Held members count against `eval.maxConcurrent` / `build.maxConcurrent` like running jobs.
- Held exec members lease a guest address first and accept with `AssignJobResponse.endpoint` set to that address. Workers reject the member with ``No free guest addresses in `exec.subnet.v4` `` on a full subnet.
- Versions 11 and later of the guest protocol include ``GuestNetworkIpv6`` in ``RunJob.network.ipv6_configuration``, with an address, a prefix length and a gateway. Workers fill this field only when worker configs set option ``exec.subnet.v6``. Agents below protocol 11 receive no IPv6 configuration and use IPv4 only.
- Exec job executors get the roster and the lease from the worker on `StartCluster`. The executor can build the cluster context from the roster endpoints and `JobContext.master_port`.
- Duplicate roster addresses fail the node with `Two nodes have guest address <address>. Assign a unique exec.subnet.v4 to each exec worker.`
- `hold_secs`: the server's `scheduler.clusterPrepareTimeoutSecs` (30 s) plus a 10 s margin.

### Split Evaluation Members

A cluster member with the role `split-evaluation-primary` or `split-evaluation-companion` can evaluate part of one flake (`gradient-worker/src/executor/eval_split.rs`).

| Member | Steps |
|---|---|
| Primary | Fetch the flake as usual. Push the inputs during planning, then send `EvalSourceReady`. Ask with `EvalShardRequest { have_source = true }`. On `Plan`: plan the shards, report the plan errors, upload the new eval cache rows, send `EvalShardsPlanned`. Then take shards |
| Companion | Ask with `have_source = false` until `Source` arrives. Fetch that store path from the cache. Then take shards |
| Taker loop | Per shard: pull new eval cache segments, pull `drv_paths` in one batch, list the shard across the local subprocesses, stream `EvalResult` batches. The next request can carry `finished` with the deferred sets |
| End | `Finished`: send `EvalStats`, then `JobCompleted` |

- A `Wait` response can pause a member for `retry_after_ms` (1000 ms). A member with a running shard can poll again after the pause. That member can also poll sooner when the shard completes.
- The server can answer a waiting companion as soon as the primary announced the source.
- Only the primary can report `EvaluatingFlake` and `EvaluatingDerivations`.
- A 30 s flush timer uploads new eval cache rows while shards are running, up to 4 segments at a time. One final upload follows the last shard.
- Message shapes: [Split Evaluation Messages](messages.md#split-evaluation-messages).

## Abort and Lost Workers

- **API Abort:** The evaluation receive the status `Aborted`. Pending jobs of the evaluation leave the queue.
- `AbortJob` messages arrive at the evaluation job. A running build with no other evaluation behind it can also get one.
- All evaluations that wanted the build take part in the decision, `Completed` and `Failed` ones included. Dispatching evaluations don't take part.
- **Newer Evaluation:** A task with `hard_abort` concurrency abort the older evaluation of the branch in the same way as an API abort. A task with `soft_abort` cancel only its eval job.
    - A task with `auto` concurrency act like `hard_abort`. The abort take place after the newer evaluation moved to `Building`.
- **Unbuildable Evaluation:** An evaluation with no worker for its systems also finish `Aborted`.
- Workers stop the daemon build at once and answer with `JobFailed { Aborted }`.
- Assignments of an unconfirmed abort close as abandoned after 5 min.
- **Reclaim Grace:** A disconnected worker keeps its open assignments for `proto.assignmentReclaimGraceSecs` (600 s). A grace can't outlast the remaining `maxLifetime` of a worker that disconnected from a running server. The grace of a [worker of a proxy](federation.md#lost-connections-and-removal) is at most 2 minutes.
    - Workers list their running jobs in `RunningJobs` after the reconnect. The server reattaches each listed assignment, and the job continues.
    - The `unreclaimed-job-sweep` pass checks every 10 s on every server instance. A job can outlast the grace by up to 10 s.
    - Open assignments left by a server restart get the full grace.
    - Server instances set a job hold on the closed worker connection immediately. Reports sent before the disconnect can still wait for application. Server instances renew that hold every third of the configured reclaim grace. Server instances use a 10 s renewal interval and a 30 s hold when the configured reclaim grace is `0`. An expired `maxLifetime` cannot shorten this hold.
    - Nodes of a multi-node exec job wait like single jobs. Other cluster members, server-dialed sessions without a proxy and a grace of `0` skip the reclaim wait.
    - A worker back after the grace receive `AbortJob` for its listed jobs. That loss can increase the lost-worker streak by one at most.
- **Lost Worker:** A job without a reclaim within the grace has a lost worker. A job missing from `RunningJobs` has one at once. Open assignments close as abandoned.
    - Each build in `Building` return to `Queued`. Its running attempt close as `Aborted` with the reason `WorkerLost`.
    - A build with 10 lost workers in a row finish `FailedPermanent`. An attempt closed in any other way reset the row. A requeue after an ended cluster attempt do not count as a lost worker.
    - Running evaluations move to `Waiting` and back into the queue.
    - An evaluation with 10 recorded eval dispatches fail on the next lost worker. Dispatches of all outcomes count, fetch-only and canceled jobs included.

## Worker Stop

```mermaid
sequenceDiagram
    participant W as Worker
    participant S as Server
    Note left of W: SIGTERM
    W->>S: JobFailed with Aborted (held cluster members)
    W->>S: Draining
    Note left of W: aborting all running jobs
    W->>S: JobFailed with Canceled
    W-xS: close
```

- Workers first release the cluster members that they hold. They then send `Draining` and abort all running jobs. Exec jobs keep running with `stopGuestsWithWorker = false` and resume after a restart.
- Canceled jobs report `JobFailed { Canceled }` together with the phase timeline. Transient failures during shutdown (a lost nix-daemon connection, for example) also report as `Canceled`. All other failures keep their kind.
- Workers wait up to 5 s for these reports.
- Jobs without a report within the 5 s re-queue with the closed session, as for a lost worker.
- Canceled builds return to `Queued`. Their attempts close as `Aborted` and stay out of `build.maxAttempts` and the substitution miss count.
- Canceled eval jobs return their evaluation straight to `Queued`.
- Their assignments close as abandoned. These stay out of `build.maxAttempts`, but still count toward the 10 eval dispatches above.
