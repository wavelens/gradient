<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Scoring

The scheduler can score a shortlist of eligible pending jobs with the `ScoringPolicy` implementation and choose the top candidate for the worker. The scoring code is in `backend/gradient-pool/src/score`. The scheduler in `backend/gradient-scheduler` fills in the inputs. For the rule list and weights, see [Scheduler Policies](../../reference/scheduler-policies.md).

```mermaid
flowchart LR
    W[Worker store summary] --> J[JobContext]
    D["Assignment pass: history, closure size"] --> J
    H[Heartbeat metrics] --> K[WorkerContext]
    I[instance-metrics pass] --> C[InstanceContext]
    J & K & C --> P[RulePolicy::score_detailed]
    P --> A{wins}
    A --> X[Assignment]
```

## Traits

| Item | File | Role |
|---|---|---|
| `ScoringPolicy` | `policy.rs` | `name`, `score`, `score_detailed`, `uses_history`, `uses_project_work_share` |
| `RulePolicy` | `policy.rs` | Named `Vec<Box<dyn ScoreRule>>`. `score` can sum the rules. `score_detailed` can also collect per-rule scores and vetoes |
| `ScoreRule` | `rule.rs` | `name` (persisted key), `score`, `veto`, `uses_project_work_share`, `description` |
| `ScoreBreakdown` | `breakdown.rs` | `rules`, `total`, `vetoes`, stored in `dispatched_job.score_breakdown` |
| Weights | `weights.rs` | Every rule magnitude and `ASSIGN_FLOOR` in one file |

- Calls to `policy_for` map `scheduler.scoringPolicy` to `RulePolicy` values.
- Policies are declarative tables (`simple_table`, `resource_aware_table`, `round_robin_table`) of `spec(enabled, rule)` rows. `FairShareRule` is present there with `enabled = false`.
- The enabled rules determine `uses_project_work_share`. `uses_history` is a constructor flag of `RulePolicy::new`. `RulePolicy::without_free_cpu_cap` can disable the limit on build slots by free CPU cores (`uses_free_cpu_cap`).

## Contexts

| Context | Fields | Filled by |
|---|---|---|
| `JobContext` | `ScoredJob` (kind, architecture, `prefer_local_build`, `is_fixed_output`, `pname`, closure size, history), `missing_count`, `missing_nar_size`, `outputs_present`, `substitute_outputs`, `dependency_count`, `queued_at`, `ready_at`, `project_work_share`, `prioritized`, `build_request`, `ifd`, `rescore_count`, `now` | `JobTracker::score_candidates` in `gradient-scheduler/src/jobs.rs` |
| `WorkerContext` | `architectures`, `system_features`, `fetches_flakes`, `metrics`, `rejected_job_ids` | `worker_context_of` from the worker's `WorkerCaps`, `rejected_job_ids` from `JobTracker::rejected_job_ids` |
| `WorkerMetricsView` | `cpu_count`, `cpu_core_score`, `ram_total_mb`, `ram_free_mb`, `cpu_usage_pct`, `disk_speed_mbps`, `upload_speed_mbps`, `download_speed_mbps`, `running_builds`, `ram_reserved_mb`, `ram_reserved_unused_mb`, `ram_reserved_for_waiting_build_mb` | `WorkerCapabilities` (static), the 10 s `WorkerMetrics` heartbeat, the build stages, the assigned jobs and the waiting build (live) |
| `InstanceContext` | 13 `Windowed` averages, `active_builds`, `pending_builds`, `total_workers`, `idle_workers`, `cpu_core_score_mean`, `upload_speed_mean_mbps`, `download_speed_mean_mbps`, `uploads_sharing_storage`, `compression_ratio`, `per_path_secs`, `substitute_cost`, `upload_cost`, `download_cost`, `download_slots`, `upload_slots`, `downloads_in_flight`, `large_downloads_in_flight`, `uploads_in_flight`, `large_uploads_in_flight`, `storage_backlog_limit_secs`, `storage_backlog` | `instance_metrics_pass`, see below. The four in-flight counts and `storage_backlog` come from the build stages at assignment time |

- Three fields `missing_count`, `missing_nar_size`, `outputs_present` are per worker. The server can compare the direct inputs and outputs of each job against the store summary for that worker (see [Store Summary](../proto/capabilities-and-dispatch.md#store-summary)). The server can count every input as missing and every output as absent for a worker with no summary.
- `dependency_count` counts direct input derivations (`derivation_dependency` rows without runtime-only edges), not builds needing the derivation.
- `ready_at` marks the moment the dependencies finished. `WaitTimeRule` measures from that moment, not from `queued_at`.
- `critical_path_seconds` = estimated build time of the longest chain of unfinished builds that wait for builds. The build itself is part of that chain. `PendingBuildJob` can set this field.
- Chain priority (`ChainRank.priority`): the fraction of the longest remaining chain for the evaluation in this build, multiplied by the depth weight. Depth weight: longest chain observed for the evaluation / 120 seconds (`CHAIN_FULL_POINTS_SECONDS`), with a cap of 1. `CriticalPathRule` score: chain priority × 2000 (`CRITICAL_PATH_SCORE_CAP`).
- Timer ticks for assignment run every 5 seconds. Each tick can start a background update of the critical path for evaluations with builds admitted since the previous tick. At most one update can be active at a time. The tick can continue without waiting for the update.
- Build dependencies for the update come from the in-memory dependency graph. Evaluations missing from the graph keep their previous critical path and get another try at the next tick.
- New chain priorities take effect at the first tick after the update finished. Builds admitted between two ticks keep chain priority 0 until then. Resync ticks run every 60 seconds and update the critical path of all evaluations in the cache. Resync ticks during an active update wait for the update and run at the first tick after the update finished.
- Chain step (`ChainRank.is_chain_step`): a build with a fraction of at least 0.9 (`CHAIN_STEP_SHARE`) in an evaluation whose longest observed chain is at least 2 minutes.
- Job requests from each worker first score the 64 pending builds with the highest chain priority (`CHAIN_PRIORITY_BUILDS_PER_REQUEST`). The same requests then score the `ready_at` oldest builds. Builds with chain priority 0 appear only in the second group.
- `ifd` marks a build of an imported derivation and its unfinished dependencies while evaluations wait on the import. `import_lifted_shared_builds` can walk that set from the builds of the open import requests.
- Every 5 s assignment timer tick (`BumpRescore`) adds one to `rescore_count`. Reactive kicks leave the count unchanged.
- Pass `now` in as a caller. Rules never read the wall clock.
- `JobContext::build_estimate` can only give an empty estimate, for a job with `outputs_present`. A worker holding every output has nothing to build.
- `ram_reserved_mb` sums over the jobs assigned to the worker. Per job, count the larger of `RamNeed::reserved_mb` and its observed peak.
- `WorkerMetrics::build_peak_ram_mb` can keep the maximum unreclaimable RAM for each running build, sampled every 2 seconds from `memory.stat` in cgroup `nix-build@<derivation hash>-<build user>`. `anon + shmem + kernel - slab_reclaimable` is unreclaimable RAM, without page cache. The final `peak_ram_mb` for a build can use the same sampled peak. Otherwise, the final value can use `memory.peak` from the daemon. Workers without `worker.build.cgroup` report `None`.
- `ram_reserved_unused_mb` sums reserved minus observed memory per job, on a worker reporting build memory. A build absent from the report has not started and counts as 0.
- `SchedulerCore::unregister` can raise the estimate of a lost build to its observed peak. The graph writer can store that peak as a `derivation_metric` row.
    - `Predicted` is the predicted peak RAM of a build.
    - `Unmeasured` is a build without a prediction, held at `InstanceContext::unmeasured_build_ram_mb`. That value is the 24 h mean of `peak_ram_mb`, or the 1 h mean.
    - `Negligible` is a substitution, a fetch without a prediction or an evaluation. An evaluation can hold the worker while it waits on a build of an imported derivation.
- `WorkerMetricsView::ram_available_mb` takes the lower of `ram_free_mb - ram_reserved_unused_mb` and `ram_total_mb - ram_reserved_mb`, then subtracts `ram_reserved_for_waiting_build_mb`. The measured value alone lags behind a burst of assignments.
- `ResourceSaturationRule` can veto a build that fits `ram_total_mb` but not `ram_available_mb`, while `WorkerMetricsView::will_release_ram` is true.
- `CoreSaturationRule` can veto a derivation build on a worker with an assigned build. A derivation build is a build job of kind `Build` (`is_derivation_build`) with outputs not yet present on the worker. The veto doesn't apply to Substitute jobs, Download jobs (`builtin:fetchurl`), or builds with outputs present. These jobs don't reserve a core and don't count as parallel builds in `assigned_build_job_count`.
    - Core limit: reserved millicores plus the estimated millicores for the build exceed 1000 × the CPU count.
    - Snapshot: the rule can save the result of the core check as `overlap_check` in `score_breakdown`. Entries of kind `phase_overlap` list core counts and RAM on the worker, peaks, build steps and steps of each running build by `dispatched_job` id. Entries of kind `flat_core_check` include `reason` when a check of phase overlap was skipped. The job page can draw this snapshot as the **At dispatch** chart.
    - Throughput limit. Adding one parallel build must add at least `MIN_MARGINAL_THROUGHPUT` (30%) of the throughput of a single build. The added fraction is `(n + 1) / r(n) - n / r(n - 1)` for `n` assigned builds. `r(c)` is the measured relative build time for a build alongside `c` other builds. The worker curve is first. The fleet curve is next. The added fraction is `1 / ((1 + k n)(1 + k (n + 1)))` against the learned slowdown per extra build `k` when no measured curve is available. A slowdown of 8% can allow 10 parallel builds.
    - Slowdown source: `CONCURRENT_BUILD_SLOWDOWN_FIT` over `derivation_metric` rows with `cpu_time_ms` values from the last 24 hours. The scheduler can compute the slowdown per worker first and then across all workers. Worker slopes need at least 20 rows, concurrent build counts that differ by at least 4 (`MIN_CONCURRENT_BUILD_RANGE_FOR_SLOWDOWN_SLOPE`), and a positive intercept. Otherwise, workers use the fleet slope. Workers without build metrics produce rows without `cpu_time_ms`. Only the core limit can apply when there is no learned slowdown and no measured curve.
    - Measured curve. The same rows feed query `CONCURRENT_BUILD_MEAN_LOG_TIME`. The query can group rows per worker. The query can also group rows across all workers, by package, and by the count of other builds at start. A fit `fit_build_time_by_running_builds` with two-way fixed effects on log build time can then remove package size. Only counts with at least `MIN_ROWS_PER_PARALLEL_BUILD_COUNT` (10) rows enter the curve. Each count can move toward a prior with a weight of 100 rows (`PRIOR_WEIGHT_ROWS`): `(rows × measured + 100 × prior) / (rows + 100)`. The fleet prior is `1 + k c`. The worker prior is the fleet curve. The fit can drop packages seen at a single count of other builds, since those packages hold no information on the slowdown. The curve can start at `1 + k c0` for the minimum measured count `c0`. The curve can only rise or stay flat. Values between measured counts come from linear interpolation. The curve can follow the slope as `r(M) + k (c - M)` beyond the highest measured count `M`. The scheduler can then allow builds above the measured count. The limit can rise as new rows arrive.
    - Exception for a step in a chain. A chain step on a worker with all inputs (`missing_count` 0) can pass the throughput limit. The scheduler can compute the slowdown as `estimated_build_seconds × (r(n) / r(0) - 1)`. That slowdown can add up to `MAX_CHAIN_STEP_EXTRA_SECONDS` (10 seconds) of cost to the step. A chain step without an estimate of build time cannot pass. Each worker can accept one such build. The scheduler can flag that build with `AssignedJob::allowed_over_limit` and count it with `WorkerMetricsView::chain_step_builds_over_limit`. Builds that reattach after a scheduler restart can stay outside this number. Core limits can still apply. A worker at capacity only through the throughput limit can receive job offers (`can_take_chain_step_past_limit`) only for pending chain steps that pass this exception. The check for a worker with a higher score can apply this exception to other idle workers too. The worker with the request can only skip the chain step, when the score of the worker with the inputs can be higher for that step.
    - Workers at capacity (`ScoringPolicy::vetoes_all_builds`) exceed the limit even with the smallest build (100 millicores). The scheduler can score only jobs that aren't derivation builds for those workers, such as substitutions. The scheduler can skip scoring when no such pending jobs exist. Those workers then get no signal after release.
- `JobTracker` can keep the reserved RAM of a held build free on a worker, as `ram_reserved_for_waiting_build_mb`.
    - Prioritized builds qualify at once. Other builds qualify `HELD_BUILD_RESERVES_RAM_AFTER_SECS` (60 s) after `ready_at`.
    - Each worker can wait for a single build, and each build on a single worker. Prioritized builds go first, then the oldest `ready_at`.
    - Scoring of the waiting build excludes its own kept memory, so the build wins the round as soon as it fits.
    - The wait ends on an assignment anywhere, on a lost or draining worker, or on a round without a RAM veto for the build.

## Build Stages

A build job passes through `Prefetch`, `Build` and `Upload`. On each entry into one of these stages, workers report `JobUpdateKind::Stage` to the pool. The pool can record the stage with each job assignment.

| Count | Meaning |
|---|---|
| `running_builds` | Jobs of this worker in `Build` |
| `downloads_in_flight` | Jobs of every worker in `Prefetch`, presigned downloads included |
| `large_downloads_in_flight` | Jobs counted in `downloads_in_flight` with more than 1 MiB of missing NAR bytes or an unknown size. Jobs taken over after a reconnect and cluster members have an unknown size |
| `uploads_in_flight` | Jobs of every worker in `Upload`, jobs waiting for their grant included |
| `large_uploads_in_flight` | Jobs counted in `uploads_in_flight` whose expected output is larger than 1 MiB or unknown |

A released job drops out of these counts together with its slot.

`SchedulerCore::storage_backlog` in `actor.rs` can fill `InstanceContext::storage_backlog` before each assignment round. `TransferLimitRule::veto` can read the result.

| Field | Meaning |
|---|---|
| `storage_backlog_limit_secs` | `scheduler.storageBacklogSecs`, copied by the instance metrics pass. `0` switches the backlog off |
| `storage_backlog.download_secs` | Missing NAR bytes over 1 MiB of build jobs with no stage or in `Prefetch`, over `download_cost.shared_storage_mbps`. Substitutions and jobs with `outputs_present` stay out |
| `storage_backlog.expected_uploads` | `ExpectedUpload { starts_in_secs, nar_bytes }` per build job with an output over 1 MiB, sorted by `starts_in_secs`. Not serialized |
| `storage_backlog.upload_secs` | Uploads of `expected_uploads` with `starts_in_secs <= limit`, over `upload_cost.shared_storage_mbps`. Only for the decision record and the metric |

- `upload_expected_at` is the assignment time plus `download_secs + path_secs + build_secs` of the winning `TimeEstimate`. Jobs taken over after a reconnect have no value and enter the list only in `Upload`.
- `starts_in_secs` is `0` in `Upload`, `0` for `upload_expected_at` up to `limit` seconds in the past and `upload_expected_at - now` otherwise. Older values drop out.
- Bytes are stored bytes, NAR bytes times `compression_ratio`. A direction without a learned rate can give 0 seconds only.
- `t_u` is `secs_until_upload` of the candidate. `upload_bytes_starting_near(t_u, limit)` can sum the uploads with `|starts_in_secs - t_u| <= limit`.
- The veto can apply to a build job with a download or an output over 1 MiB (or an unknown output).
- Veto condition: `download_secs > 0 && download_secs + own_download > limit`, or `upload(t_u) > 0 && upload(t_u) + own_upload > limit`, all in seconds.
- `own_download` and `own_upload` are 0 once `waited >= WAITED_LIMITS_UNTIL_OWN_TRANSFER_IS_IGNORED * limit`, with `waited = now - ready_at`. Such a build can start as soon as the transfers due fit the limit and long waiting builds start at the storage rate.
- `prioritized`, `build_request` and `ifd` jobs get no exception.
- The slot hold is still a penalty in `TransferLimitRule::score`. The decision record can tell both apart. A backlog hold can put `TransferLimitRule` into `vetoes`. A slot hold can give the rule `-4000` points.
- A stage change out of `Prefetch` can request the signal to idle workers while the limit is above 0. Released jobs do the same.
- Limit: running transfers stay in the sum with their full size until the end.
- Limit: builds without an output size estimate add 0 to the due uploads.

## Build Estimates and Closure Size

`ScoredJob` can borrow values only. Scoring alone can compute nothing. `BuildAssignMaps::load` in `loops/build.rs` can only attach both values to the pending job, when `policy.uses_history()` is true.

| Value | Source |
|---|---|
| Closure size | `derivation.closure_size`, or one batched `transitive_closure_sizes` walk as fallback. The graph writer can persist computed sizes |
| Build estimate | `BuildHistory::estimate` per pname, input pnames and architecture. Section [Build Estimates](#build-estimates) has the details |
| Output size | The model's output NAR size. Once all of the job's own outputs have a `nar_size`, their sum replaces the estimate. Later refits keep that sum and replace only a learned size |
| Evaluation estimate | `LongWindowFits::eval_history`: per-task p95 of `evaluation_metric.peak_rss_mb` over 24 h and the median run time of the task |

- Only real builds can write a `derivation_metric` row. Substituted outputs write none.
- Failed builds can only write a row, after an out-of-memory kill.
- Each row records `concurrent_builds`, `build_cores`, `cpu_core_score` and the `input_pnames` of the direct build inputs.
- Each row also keeps a copy of the derivation traits: required system features, `prefer_local_build`, the output count and the output hashes.
- Each row keeps the dispatched job that reported the build.
- The successful completion of that job can write the summed output NAR size, the upload time and `completed_at` into the row. The size needs a known size for every output, from the build report or from `cached_path`. The upload time is the top-level `Compress` span of the job.
- A later completed job of the same derivation on the same worker can have no row of its own, for example a retried upload or a download. That job can fill the size of the newest row without `completed_at`. The upload time of such a row stays empty. Failed jobs write nothing.
- Rows stay after garbage collection of their derivation. The `retentionDays` pass and deletion of the project can delete them.

### Build Estimates

```mermaid
flowchart LR
  rows["derivation_metric rows"] --> store["sample store per instance"]
  store --> similar["similar builds per architecture"]
  store --> own["own past builds"]
  similar --> estimate["BuildEstimate"]
  own --> estimate
```

- **Samples:** the build dispatch can read the rows added or completed since the last read. Each read overlaps the previous one by 5 minutes for late commits and clock differences between server instances. Reads take place before an estimate of newly admitted builds and in every 5 s timer pass. Timer passes re-estimate pending builds of changed groups. Rows count once per id, also across instances.
- **Late uploads:** a row read again with new values replaces its sample. An upload that ended long after the build report reaches the estimates at the next read.
- **Window:** the scheduler can read rows of the last `retentionDays`. Instances with `retentionDays = 0` read the last 90 days. Rows without copied derivation values stay out. Servers of the previous version can write such rows during a rolling upgrade.
- **Lower bounds:** out-of-memory rows and rows without a build time set a lower bound for RAM only.
- **Similar builds:** the 10 pnames whose newest build shares the most input pnames, at least 30 %. The weight of each is the square of that overlap. Lower-bound rows stay out.
- **Build groups:** groups hold the rows with the same attributes known before the build. The attributes are architecture, sorted required system features, `prefer_local_build` and the output count up to 3.
- **Group estimate:** the median in log space at 16 cores over the first group with enough rows. Lower-bound rows (out-of-memory kills and rows without a build time) stay out of the medians. The order of the groups:
  - architecture, features, `prefer_local_build`, output count: 5 rows
  - architecture, features, `prefer_local_build`: 5 rows
  - architecture, features: 5 rows
  - features on any architecture, for a non-empty feature set: 1 row
  - architecture: 1 row
- **No similar build:** the group estimate applies.
- **Similar builds and group estimate:** build time can take the larger of the two. RAM and output size keep the similar builds.
- **Source:** `build_time_prior` in the job context estimate can name the source of the build time estimate, `similar_builds` or one of the group levels.
- **Cores:** values move to 16 cores by `log(cores / 16)` times `+0.5` for RAM and `-0.5` for build time.
- **Own builds:** the last 20 rows of the pname and architecture with at least 30 % input overlap, weighted by that overlap. torch and torch-bin share no inputs and stay apart. Only rows with a worker credential trusted by the project count. The trust lookup reads only the credentials of the loaded samples. Rows written before credentials were recorded take the project of the last job dispatched for their build to their worker and the active credential that new rows of that job would record, filled once by a migration.
- **Age and outliers:** for build time, output size and upload time, the weight of an own sample also falls with `exp(-age / 14 days)`, with age counted from the newest own sample. The weights are then scaled back to the summed overlap, so age shifts weight only among own samples. From 3 own samples on, each value is clipped to 0.7 around their median in log space.
- **Targets:** peak RAM, build time at `REFERENCE_CORE_SCORE` without concurrent builds, output NAR size and upload time, all in log space. The output size and the upload time come from the row alone, as written at the completion of its job.
- **Refresh:** `BuildHistoryRefit` can rebuild the similar builds and group medians every 300 s on each instance.
- **Blend:** the estimate is `(W * own + 0.1 * prior) / (W + 0.1)`, with `W` the summed overlap of the own samples, `own` their weighted mean after age weights and clipping and `prior` the build-time prior described above. Own samples keep the core count of their run. Never-measured derivations get the prior alone.
- **RAM reserve:** `BuildEstimate::ram_mb(cores)` can give the 90th percentile at that core count. Core counts at or above an own out-of-memory kill keep at least 1.1 times its killed peak.
- **No samples:** architectures without rows give no estimate. Their builds count as `RamNeed::Unmeasured`.

### Core Choice

`choose_cores` can pick the core count per candidate worker. `score_detailed` computes it once per job and worker; `EstimatedTimeRule`, `ResourceSaturationRule` and the assignment reuse that choice. The steps start at the worker's `build_cores`, else its CPU count, and each step is `min(c - 1, ceil(2c / 3))` down to 1.

Target step: largest where predicted RAM can fit the larger of worker's `ram_total_mb` and `largest_usable_worker_ram_mb`. Build can keep it and wait, not use fewer cores.

| Target step | Result |
|---|---|
| Fits `ram_available_mb` now | The target step |
| Fits once RAM is released | The target step and the build waits for the worker |
| Above the worker's `ram_total_mb` | The target step and the build waits for the larger worker |
| Short on a worker without reservations | The largest smaller step that fits now, else 1 core |
| No target step | RAM proportional to cores picks the step. Kills take the steps down from there |
| Not even 1 proportional core fits | Largest usable worker takes the build with a RAM cap at total RAM. Smaller workers cannot fit the build |

- `EstimatedTimeRule` can score the build time at the chosen cores.
- The assignment can carry the chosen cores in `BuildSpec.build_cores`. The worker can build with the smaller of that value and its own `max_cores`.
- `largest_usable_worker_ram_mb` is the total RAM of the largest connected worker that the project can use. Only workers that still accept new jobs and report RAM above 0 count. Only build jobs fetch that value.
- The next attempt after an out-of-memory kill can get at most `next(c)` cores. Here `c` is the fewest cores among its kills.

## Instance Windows

Every `metrics.instanceIntervalSecs` (30 s), `instance_metrics_pass` can run and publish a snapshot through an `ArcSwap` value. It publishes the instance context first and refreshes the evaluation history afterwards, so a slow evaluation history query can't delay the live counts.

| Source table | Windows |
|---|---|
| `derivation_metric` | `peak_ram_mb`, `cpu_time_ms`, `avg_cpu_pct`, `disk_bytes`, `build_time_ms`, `build_time_median_ms`, `closure_size`, `oom_rate`, `completed` |
| `dispatched_job` (builds with `ready_at`) | `wait_secs`, `nar_size_mb`, `missing_paths`, `dependency_cnt` |

- Uploads and downloads share one storage model. Uploads read `NarPush` spans into `upload_cost`. Downloads read `NarFetch` spans into `download_cost`. One disk limits both directions.
    - Each direction counts only its own transfers in flight. The learned rate holds the mean load of the other direction in the history window only.
- `SMALL_TRANSFER_MEDIAN_SECS`: the median seconds of spans under 1 MB over 7 days give `fixed_secs`, the fixed time of one transfer. The model subtracts this time from the same span type. The value needs 20 spans. An unknown fixed time counts as 0 below.
- `STORAGE_SHARING`: read the spans over 1 MiB on the server clock and count the transfers running at each moment. The query returns plain sums:
    - `n`: the number of transfers and `B`: their stored bytes.
    - `busy`: the seconds with at least one transfer running.
    - `p`: the busy periods, the number of times the count of running transfers rose from 0 to 1.
    - `T`: the transfer seconds, the time integral of the running transfers.
    - The count, seconds and stored bytes of the transfers that ran alone.
- Transfer model: a transfer of `S` stored bytes that shares the storage with `N` transfers, itself included, takes `fixed_secs + S * N / shared rate`. The learned values invert this model:
    - `shared_storage_mbps`, the rate of all transfers together: `B / (busy - p * fixed_secs)`.
    - `most_transfers_at_once`, the largest count of transfers running at one moment. The model keeps it only beside a learned shared rate.
    - The mean sharing weighted by bytes: `(T - n * fixed_secs) / (busy - p * fixed_secs)`. Uploads keep it as `uploads_sharing_storage`.
    - `alone_secs_per_mb`, the alone cost: (alone seconds - alone count * `fixed_secs`) / alone stored MB, a ratio of sums.
    - Each value needs 5 transfers. A value stays unlearned when its transfer seconds (total minus the subtracted fixed time) fall below a tenth of the total. A fixed time close to the whole transfer would otherwise yield an extreme rate.
    - All three values come from one window: the last 24 hours when all three are learned there, else the last 7 days.
- `PREFETCH_TIME_FIT`: fit the `Prefetch` seconds of the last 24 hours over a constant, megabytes and paths. Least squares on these sums yield `per_path_secs` from 100 spans on.
- The same fit on C3D2 gave the fallback of 0.18 s per path. The data were 16938 prefetches in 3 days, with 3.6 s fixed and 29 MB/s.
- `SUBSTITUTE_COST_FIT`: fit the seconds of top-level `SubstituteFetch` spans over 7 days in two steps. The result is `substitute_cost`.
    - The fixed part per output path is the median seconds per path of spans under 1 MB.
    - The slope is the median of (seconds - fixed part) per MB over spans from 10 MB on.
    - Medians ignore the slow outliers that pulled a least squares fit off. The fit needs 20 small and 20 large spans.
- `EstimatedTimeRule` estimates an upload or a download as `fixed_secs + stored MB * max(alone, sharing * shared)`, each part in seconds per stored MB. Stored MB are NAR MB times `compression_ratio`. A build without missing inputs gets no download time.
    - alone: `alone_secs_per_mb`, else the shared rate, else the worker speed of that direction, else the fleet mean, else 400 Mbit/s for uploads and 1200 Mbit/s for downloads.
    - shared: one over `shared_storage_mbps`, else alone.
    - The worker speed is NAR bytes over the whole transfer, fixed time included. On a storage-bound instance the worker speed reflects the past sharing, not the link.
    - Slow link: a worker speed in stored bytes below the slowest sample sharing can explain marks a link-bound worker. That sample takes `fixed_secs / sample MB + most_transfers_at_once * 8 / shared_storage_mbps` seconds per MB.
    - The sample is the smallest transfer a worker measures, 1 MiB of NAR. A link-bound worker gets the larger of the model cost and the cost at its own speed. Faster workers keep the model cost.
    - Limit: the storage sums mix the spans of every worker. Slow-link spans raise the learned cost for fast-link workers too.
    - Limit: the fixed time caps the slow link bound. A link only a little slower than the storage stays unseen. A fixed time of 0.2 s at a shared rate of 800 Mbit/s leaves links from 40 Mbit/s on unseen.
    - Limit: the worker speed is a moving average over whole fetch rounds and substitute fetches. Rounds of many small paths and slow upstream caches can mark a fast link as slow.
    - upload sharing: `large_uploads_in_flight + 1` for a worker that holds the outputs and only uploads. Builds and substitutes upload later and take `uploads_sharing_storage`, else `large_uploads_in_flight + 1`. Sharing times shared then equals `(T - n * fixed_secs) / B` seconds per byte.
    - download sharing: `large_downloads_in_flight + 1`. Prefetches with at most 1 MiB to fetch leave the storage rate alone, as `STORAGE_SHARING` learns from spans over 1 MiB only.
    - Limit: a `NarFetch` span covers one fetch round of up to 8 parallel reads. The per-path read time of a round with many paths stays in the per-MB cost, and `path_secs` adds the same time again. The ignored case `m20` measures an estimate 2.3 times the real time for rounds of 200 paths.
    - An unlearned `substitute_cost` takes the NAR bytes at the worker download speed, else the fleet mean, else 1200 Mbit/s. Substitutes read from upstream caches, not from this storage.
    - The 400 Mbit/s fallback is low on purpose: one hard disk writes 150 to 250 MB/s, the server writes and then reads back every byte while it commits an upload and a disk-backed S3 store can write up to 3 copies.
- A missing upload part records the `upload_cost`, `storage_write_speed` or `upload_speed` fallback. A missing download part records `download_cost`, `storage_read_speed` or `download_speed`. The worker speed fallback counts only when the alone cost and the shared rate are both unlearned.
- Own upload times of a package count only when its output size is estimated, not recorded. The estimate then takes the longer of both. A package without own upload times records the `upload_history` fallback.
- An output of known size that compresses worse than the instance average is underestimated by at most the inverse of the average ratio.
- `EVAL_HISTORY_DURATION`: take the median of the top-level `Fetch` span and of the remaining time of completed eval jobs per task over 7 days. Only jobs with an evaluation span contribute the remaining time. Tasks without runs of a part use the mean over all tasks, weighted by runs.
- `SUBSTITUTE_COST_FIT`, `SMALL_TRANSFER_MEDIAN_SECS`, `STORAGE_SHARING`, `STORED_TO_NAR_RATIO`, `PREFETCH_TIME_FIT`, `EVAL_HISTORY_DURATION` and the 24 h p95 RAM query `EVAL_HISTORY_P95_RAM` read long windows. The pass runs each at most every 5 minutes and reuses the last result in between.
- A failed long-window query keeps its last result and runs again on the next pass.
- Every pass scales the reused eval history with the current mean core score of the workers.
- `STORED_TO_NAR_RATIO`: divide the `NarPush` bytes of the last 24 hours, else 7 days, by the NAR bytes of their parent `Compress` span. Spans record stored bytes. This ratio converts NAR bytes into stored bytes.
- Each `Windowed` value can hold 5 min, 1 h and 24 h averages. `None` means no samples. A measured zero stays zero.
- Rules read `w1h_or(fallback)` or `w24h_or(fallback)` for instance-relative thresholds.
- A failed query leaves its windows empty. The in-memory counts always survive.

## Assignment Floor and Vetoes

- The scheduler can sort the scored candidate list by the value of `total`. Ties resolve to the smaller job ID. Find the cap of the candidate list with [Assignment](../proto/capabilities-and-dispatch.md#assignment).
- The scheduler will assign the first candidate passing `wins` as its check. A passing candidate is unvetoed, with `total >= ASSIGN_FLOOR` (0.0). A vetoed higher candidate will stay pending. The worker will idle this round without a passing candidate.
- Vetoes can keep a job pending regardless of total score. A large bonus cannot override a veto. `ResourceSaturationRule`, `CoreSaturationRule`, `TransferLimitRule` and `RecentRejectionRule` can cast vetoes.
- The scheduler can score each eligible candidate build for the requesting worker, from best to worst, against every other worker with an active idle build slot and free build capacity (`HigherScoringWorker`, `SchedulerCore::other_idle_build_worker_ids`). Idle workers (`ScoringPolicy::vetoes_all_builds`) that reach capacity leave this list. Workers (`worker_can_take_chain_step_past_limit`) remain on the list when they can run a chain step even if they exceed the throughput limit. Other workers at capacity count only as busy workers. A higher score from a different worker can let the requesting worker skip that candidate. Each other worker can take at most one skipped build per free build slot. The first candidate with no better worker is the winner. The requesting worker can keep that candidate on a tie. Builds reserved for the requesting worker during a wait for free RAM never receive a skip.
- Busy workers can count as better workers (`HigherScoringWorker.time_until_free`). Other workers with a build that can finish within 30 seconds (`MAX_BUSY_WORKER_WAIT_SECONDS`) also count. This includes idle workers with free build slots but no free cores. Each busy worker can have at most one skipped build for one freed slot. The score of a busy worker must exceed the score of the requesting worker by more than `ESTIMATED_TIME_POINTS_PER_SEC` points per second of waiting. Waiting time can't exceed the download seconds and path seconds that a busy worker can save. Builds with 600 seconds or more of build time on the longest chain (`NO_WAIT_DOWNSTREAM_BUILD_SECONDS`) never wait. Chain steps never wait for a busy worker. Builds that are ready for 30 seconds or more also don't wait for a busy worker. The scheduler can compute the score from the load after the end of the next build for each busy worker. The scheduler can subtract that build from the builds already assigned and remove the CPU millicores and reserved RAM of that build. The veto on that load can still apply. Builds with a predicted end time in the past don't count as the next build to finish. Workers without a build with a future predicted end time don't become busy candidates.
- Every decision, rejected candidates included, will go into a 200-entry ring for the [Job Board](../../ui/job-board.md#job-inspection).

## Worker Speed Signals

| Signal | Measured in | Formula |
|---|---|---|
| `upload_speed_mbps` | Every NAR upload batch (`upload_all`), for passthrough, presigned PUT and multipart uploads | NAR bits / seconds from the first grant to the end of the batch, packing and compression included / 10^6 |
| `download_speed_mbps` | Every NAR fetch round (`fetch_round`) and every substitution from an upstream cache | NAR bits / transfer seconds / 10^6 |
| `disk_speed_mbps` | `build_metrics.rs` after each build | Daemon `io_read_bytes + io_write_bytes` in MiB / build seconds |
| `cpu_core_score` | Startup micro-benchmark, or `GRADIENT_WORKER_SYSTEM_CPU_CORE_SCORE` | Static, sent with `WorkerCapabilities` |

- Upload, download and disk throughput live in `gradient-worker-client/src/throughput.rs` as EWMAs with `alpha = 0.3`. They hold `None` until the first sample.
- Upload and download speeds exclude batches under 1 MiB. Connection setup dominates their measured time.
- Both upload and download speeds ignore eval cache segments.
- `cpu_core_score_mean`, `upload_speed_mean_mbps` and `download_speed_mean_mbps` average over connected workers with a measured value.
- The wait for the server's upload grant has its own `UploadWait` span. The `NarPush` span can only begin at the first grant.
- Substitutions measure the worker's own link, the same link a cache download uses. `EstimatedTimeRule` models the server side as the storage share.
- For a worker without a measurement, `EstimatedTimeRule` can use the fleet mean speed.

## Adding a Rule

1. Add the magnitudes in `weights.rs`.
2. Implement `ScoreRule` in `rules/<area>.rs`. Give the rule a stable `name` and a `description`. Override `veto` to place a hold, and `uses_project_work_share` when the rule reads that share.
3. Re-export the rule from `rules/mod.rs`. Add a `spec(true, ...)` row to a policy table in `policy.rs`.
4. Add the `ScoringPolicy` variant of a new policy to `backend/gradient-types/src/cli/scheduler.rs`. Add the `policy_for` arm. Regenerate `backend/gradient-types/options.json`. Set `uses_history = true` when a rule can read history.
5. Keep unit tests in a `#[cfg(test)] mod tests` block next to the rule.

`rule_catalog` (`GET /board/scoring/rules`) can list every rule in the `resource-aware` and `round-robin` tables, including disabled ones. The board can use this list to explain any rule named in a recorded breakdown.

## Related

- [Scheduler Policies](../../reference/scheduler-policies.md): all rules with their weights
- [Capabilities and Assignment](../proto/capabilities-and-dispatch.md): store summary, shortlist, and assignment
