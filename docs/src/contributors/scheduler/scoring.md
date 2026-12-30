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
| `JobContext` | `ScoredJob` (kind, architecture, `prefer_local_build`, `is_fixed_output`, `pname`, closure size, history), `missing_count`, `missing_nar_size`, `missing_download_size`, `outputs_present`, `substitute_outputs`, `dependency_count`, `queued_at`, `ready_at`, `project_work_share`, `prioritized`, `build_request`, `ifd`, `rescore_count`, `now` | `JobTracker::score_candidates` in `gradient-scheduler/src/jobs.rs` |
| `WorkerContext` | `architectures`, `system_features`, `fetches_flakes`, `metrics`, `rejected_job_ids`, `waiting_build_id` | `worker_context_of` from the worker's `WorkerCaps`, `rejected_job_ids` from `JobTracker::rejected_job_ids`, `waiting_build_id` from `JobTracker::recheck_waiting_build` |
| `WorkerMetricsView` | `cpu_count`, `cpu_core_score`, `ram_total_mb`, `ram_free_mb`, `cpu_usage_pct`, `disk_speed_mbps`, `upload_speed_mbps`, `download_speed_mbps`, `running_builds`, `ram_reserved_mb`, `ram_reserved_unused_mb`, `ram_reserved_for_waiting_build_mb`, `waiting_build_resources_free_seconds`, `waiting_build_reserved_millicores`, `first_assignment_durations` | `WorkerCapabilities` (static), the 10 s `WorkerMetrics` heartbeat, the build stages, the assigned jobs and the waiting build (live) |
| `InstanceContext` | 13 `Windowed` averages, `active_builds`, `pending_builds`, `total_workers`, `idle_workers`, `cpu_core_score_mean`, `compression_ratio`, `storage_download_rate_mbps`, `storage_upload_rate_mbps`, `input_download_costs_by_bytes`, `output_upload_costs`, `substitute_transfer_costs_by_bytes`, `upload_concurrency`, `max_concurrent_nar_downloads`, `storage_backlog`, `starts_after_idle_by_worker` | `instance_metrics_pass`, see below. `storage_backlog` comes from the build stages at assignment time |

- `missing_count`, `missing_nar_size`, `missing_download_size` and `outputs_present` are per worker. The server can compare the inputs and outputs of each job against the store summary for that worker (see [Store Summary](../proto/capabilities-and-dispatch.md#store-summary)). The server can count every input as missing and every output as absent for a worker with no summary.
- `collect_missing_paths` can walk from the direct inputs over all references. The search stops at each path in the worker's store, because a stored path always has its references beside it. Three totals come from that walk: paths, NAR bytes and compressed bytes.
- `dependency_count` counts direct input derivations (`derivation_dependency` rows without runtime-only edges), not builds needing the derivation.
- `ready_at` marks the moment the dependencies finished. `WaitTimeRule` measures from that moment, not from `queued_at`.
- `critical_path_seconds` = estimated build time of the longest chain of unfinished builds that wait for builds. The build itself is part of that chain. `PendingComputeJob` can set this field.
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
    - Parallel builds have no separate cap. Learned slowdowns for additional builds only change estimates of build time (`build_secs`). `EstimatedTimeRule` can evaluate that estimate. Checks for phase overlap use the estimate as a time range. A longer range can reach later heavy phases of running builds and can veto the new build. `TransferLimitRule` can use the estimate to predict the time until upload.
    - Slowdown source: `CONCURRENT_BUILD_SLOWDOWN_FIT` over `derivation_metric` rows with `cpu_time_ms` values from the last 24 hours. The scheduler can learn one slowdown per worker from that worker's own builds. The query can get the median build time for each package at each count of other running builds. Two such numbers for the same package give one slowdown value. A package slowdown is the median of all pairs of those numbers. The worker slowdown is the median across the packages. No single package with a high build count can set the worker slowdown. Values for one worker never apply to another. Packages with a median build time under 1 second (`MIN_MEDIAN_BUILD_TIME_FOR_SLOWDOWN`) don't contribute. A learned slowdown needs at least 5 packages (`MIN_PACKAGES_FOR_SLOWDOWN_SLOPE`), 20 rows of data and parallel build counts (`MIN_CONCURRENT_BUILD_RANGE_FOR_SLOWDOWN_SLOPE`) that differ by at least 4. Otherwise time estimates use 4% (`BUILD_CONTENTION_PER_BUILD`). The maximum is 50% (`MAX_BUILD_CONTENTION_PER_BUILD`), also for build times that grow faster than the number of parallel builds. Workers without build metrics produce rows without `cpu_time_ms`. Build time history converts recorded build times into times without parallel builds, using the same slowdown (`slowdown_per_extra_build`) per worker.
    - Workers at capacity (`ScoringPolicy::vetoes_all_builds`) exceed the core limit even with the smallest build (100 millicores). The scheduler can score only jobs that aren't derivation builds for those workers, such as substitutions. The scheduler can skip scoring when no such pending jobs exist. Those workers then get no signal after release.
- `JobTracker` can keep RAM and CPU cores free on a worker for one waiting build that does not fit yet (`WaitingBuild`).
    - Prioritized builds qualify at once. Other builds qualify `HELD_BUILD_RESERVES_RAM_AFTER_SECS` (60 s) after `ready_at`.
    - Each worker can wait for a single build and each build on a single worker. Prioritized builds go first, then the oldest `ready_at`.
    - Scores for waiting builds leave out the reservation of the build itself. That build can win the round once enough RAM and cores are free.
    - `waiting_build_resources_free_seconds` is the remaining time until the waiting build needs its resources. A build with a predicted build time can ignore the reservation if its estimated total time is at most this value.
    - All other builds can use only the RAM and cores that stay free beside the waiting build. The fields `ram_reserved_for_waiting_build_mb` and `waiting_build_reserved_millicores` hold the reserved amounts.
    - The reservation amount is the need of the waiting build minus the RAM and cores that running jobs release before it can start. The order of releases can stay undetermined if the end of a job is unknown. The scheduler can subtract only the smallest release amount that any order can allow in that case.
    - `WaitingBuild::enough_resources_freed_at` can sum releases from running jobs in order of predicted end time. The waiting build can start after jobs finish and free the needed RAM and cores.
    - Jobs with no end time, or jobs past their end time, can finish at any time. The waiting build needs resources at the later of `short_builds_deadline` and the earliest possible start when no known start exists. Earlier known start times have priority.
    - Short builds that start during a wait have an estimated total time of at most `WAITING_BUILD_DELAY_LIMIT_SECS` (600 seconds). Field `short_job_ids` can hold those job IDs.
    - Each check can set `short_builds_deadline` to 600 seconds from now while reservations of other running jobs block the waiting build. Those jobs with a predicted end before that deadline leave the deadline unchanged. Jobs in `short_job_ids` don't count as other jobs. Reported free RAM doesn't count either. Old reports can still include finished jobs.
    - `short_builds_deadline` can stay fixed while only short builds block the waiting build. New builds can't use the reserved resources after this deadline. The short builds then finish and free their RAM and cores.
    - A short build can still run 600 seconds after its expected end. The scheduler can then clear `short_job_ids` and set a new deadline. New short builds can start again and the worker doesn't stay idle. The limit is 2 new deadlines of this kind per wait (`SHORT_BUILD_OVERRUN_ACCEPT_LIMIT_PER_WAIT`). This limit can keep repeated overruns from delaying the waiting build forever.
    - The reported free RAM can be too low even without blocking jobs. The report can be old. Programs outside jobs can use the RAM. `unblocked_check_time` is the time of the first check after `short_builds_deadline` at which running jobs do not block waiting builds. The scheduler can set a new deadline 30 seconds after that time (`FREE_RAM_REPORT_SETTLE_TIME`). Checks do not run while all cores or build slots of a worker are in use. The deadline alone cannot show when the last job ended.
    - Assignment of the build to any worker can end the wait. A lost or draining worker can end the wait too. A veto by `RecentRejectionRule` can end the wait immediately. A total below `ASSIGN_FLOOR` can end the wait only when the worker has enough free RAM and cores.

## Build Stages

A build job passes through `Prefetch`, `Build` and `Upload`. On each entry into one of these stages, workers report `JobUpdateKind::Stage` to the pool. The pool can record the stage with each job assignment.

| Count | Meaning |
|---|---|
| `running_builds` | Jobs of this worker in `Build` |

A released job drops out of this count together with its slot.

`SchedulerCore::refresh_instance_context` in `actor.rs` can fill `InstanceContext::storage_backlog` before each assignment round and after each assignment. `TransferLimitRule` can read the result.

| Field | Meaning |
|---|---|
| `upload_concurrency` | `upload.concurrency`, copied by the instance metrics pass |
| `max_concurrent_nar_downloads` | `nar.maxConcurrentDownloads`, copied by the instance metrics pass |
| `storage_backlog.download_secs` | Missing NAR bytes over 1 MiB of build jobs with no stage or in `Prefetch`, over `storage_download_rate_mbps`. Substitutions and jobs with `outputs_present` stay out |
| `storage_backlog.expected_downloads` | Build jobs that count in `storage_backlog.download_secs` and are not a chain step |
| `storage_backlog.prioritized_downloads` | Prioritized build jobs in `storage_backlog.expected_downloads` |
| `storage_backlog.expected_uploads` | One entry per build job expected to upload over 1 MiB, no serialization. Fields `starts_in_secs`, `stored_in_secs`, `compressed_bytes`, `is_chain_step`, `prioritized`. List in `starts_in_secs` order |
| `storage_backlog.upload_secs` | Uploads of `expected_uploads` with `starts_in_secs <= UPLOAD_TIME_MARGIN_SECS`, over `storage_upload_rate_mbps`. Only for the decision record and the metric |

- `upload_expected_at` is the assignment time plus `download_secs + path_secs + build_secs` of the winning `TimeEstimate`. Jobs taken over after a reconnect have no value and enter the list only in `Upload`.
- `starts_in_secs` = `0` for jobs in `Upload` and for jobs with an `upload_expected_at` at most `UPLOAD_TIME_MARGIN_SECS` in the past. All later jobs have `upload_expected_at - now`. Jobs with an earlier `upload_expected_at` don't count.
- `stored_in_secs` is the predicted finish time. `compute_upload_end_times` can assume sequential uploads in `starts_in_secs` order at `storage_upload_rate_mbps`. This value and `starts_in_secs` agree with no learned rate.
- `expected_upload_bytes` = `output_nar_bytes * compressed_per_output_byte`. `compression_ratio` can replace missing `compressed_per_output_byte`.
    - `BUILD_SAMPLES_SINCE` can read the ratio of each earlier build from `cached_path.file_size`. The estimate can retain the median of builds for the same package.
    - `uncached_output_compression_ratio` in `loops/build.rs` can set the ratio of substitutions from `derivation_output.file_size`. Outputs that are already stored count as 0 bytes.
- Directions without a learned rate get only 0 seconds.
- `t_u` is the `secs_until_upload` of the candidate. `uploads_active_near(t_u)` can return the uploads with `|starts_in_secs - t_u| <= UPLOAD_TIME_MARGIN_SECS` (20 seconds) and the earlier uploads with `stored_in_secs > t_u`.
- `TransferLimitRule::veto` can reject a build job in two cases. `waited` is the number of full `HELD_BUILD_EXTRA_TRANSFER_WAIT_SECS` periods (600 seconds) since `ready_at`.
    - Uploads: the upload of the job itself is over 1 MiB or has an unknown size. The number of `uploads_active_near(t_u)` entries that aren't chain steps is at least `upload_concurrency.div_ceil(2) + waited`. The storage needs more than `UPLOAD_TIME_MARGIN_SECS` for these entries.
    - Download: the size of the missing input is over 1 MiB and `expected_downloads >= max_concurrent_nar_downloads + waited`. Workers can fetch large files directly from S3. These downloads don't use download slots of the server. Other rules don't limit them across builds.
    - Jobs with `prioritized` only wait for uploads and downloads of other jobs with `prioritized`. The counts use `ExpectedUpload::prioritized` and `prioritized_downloads` instead of all entries. Both hold the value of the flag at the time of assignment.
- Build job score = `-max(min(due_downloads + due_uploads, MAX_TRANSFER_PENALTY) - seconds_since_ready, 0)` at 1 point per second.
    - `due_downloads` = `storage_backlog.download_secs` for a missing input size over 1 MiB, else 0. Substitutions get 0. Jobs with `outputs_present` get 0 too.
    - `due_uploads` = `upload_storage_secs(uploads_active_near(t_u))` for the job's own uploads over 1 MiB or with an unknown size, otherwise 0.
- This rule gives neither cost nor veto to the chain step (`ChainRank::is_chain_step`) and to jobs in `WorkerContext::waiting_build_id`. Those builds hold a RAM reservation on a worker. A veto ends that reservation.
- Jobs with `prioritized`, `build_request` or `ifd` get the same cost. Jobs with `build_request` or `ifd` also get the same limits.
- Upload acceptance on the server can limit storage bandwidth with `upload.concurrency` and `upload.bytesBudget`. Reservations keep build RAM until the end of the upload.
- `builds_held_by_transfer_limit` can count the builds that only this rule blocks. Other rules don't reject those builds and the total without this rule's cost is at least `ASSIGN_FLOOR`.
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
  store --> properties["regression over package properties"]
  store --> own["own past builds"]
  properties --> estimate["BuildEstimate"]
  own --> estimate
```

- **Samples:** the build dispatch can read the rows added or completed since the last read. Each read overlaps the previous one by 5 minutes for late commits and clock differences between server instances. Reads take place before an estimate of newly admitted builds and in every 5 s timer pass. Timer passes re-estimate pending builds of changed groups. Rows count once per id, also across instances.
- **Late uploads:** a row read again with new values replaces its sample. An upload that ended long after the build report reaches the estimates at the next read.
- **Window:** the scheduler can read rows of the last `retentionDays`. Instances with `retentionDays = 0` read the last 90 days. Rows without copied derivation values stay out. Servers of the previous version can write such rows during a rolling upgrade.
- **Lower bounds:** out-of-memory rows and rows without a build time set a lower bound for RAM only.
- **New packages:** a ridge regression in log space can predict the values of a package without own builds.
    - Package properties: architecture, name, words of the name, direct input names, required system features, `prefer_local_build`, output count up to 3 and the number of inputs.
    - Every package counts once per value, with its newest build. Lower-bound rows stay out.
    - Predictions stay between the smallest and the largest measured value.
    - The spread is the error on unseen packages. A split of the packages by name into two halves can measure that error.
    - Few measured packages give predictions close to the mean of all packages.
- **Cores:** values move to 16 cores by `log(cores / 16)` times an exponent.
    - RAM: the exponent grows from 0 at 500 MB to 0.5 at 4000 MB (`CORE_EFFECT_RAM_RANGE_MB`).
    - Build time: the exponent falls from 0 at 5 seconds to -0.35 at 120 seconds (`CORE_EFFECT_GROWTH_BUILD_TIME_RANGE_MS`).
- **Own builds:** the last 20 rows of the pname and architecture with at least 30 % input overlap, weighted by that overlap. torch and torch-bin share no inputs and stay apart. Only rows with a worker credential trusted by the project count. The trust lookup reads only the credentials of the loaded samples. Rows written before credentials were recorded take the project of the last job dispatched for their build to their worker and the active credential that new rows of that job would record, filled once by a migration.
- **Own build time:** Amdahl's law can replace the exponent for packages with own builds. The build time is proportional to `1 - p + p / cores`.
    - The parallel share `p` of an own build is `(1 - 1 / used) / (1 - 1 / given)`, limited to 0 to 1. Used cores are the CPU time divided by the build time.
    - The estimate is the mean of the own builds, weighted by input overlap and age.
    - Only workers with [`build.metrics`](../../reference/configuration.md#workerbuild) can measure the CPU time. Packages can keep the exponent if no own build on two or more cores has a CPU time. Own builds without a CPU time can use the share of the others.
    - Low CPU use can come from other builds on the same worker. The parallel share then has a range from all given cores to an even share per build. The estimate is the value of the general exponent within that range.
- **Own RAM:** The measured values count at the core counts of the own builds. RAM can grow at least with the general exponent above the largest measured core count. RAM can stay the same below the smallest measured core count. Predicted RAM can stay equal or grow with more cores, but never fall. Predicted RAM can fall with fewer cores, at most in proportion to the cores.
- **Usage phases:** CPU and RAM use of the newest own build over time. The check for overlapping peaks can scale these phases to the predicted build time on the chosen cores and to the reserved RAM.
- **Age and outliers:** for build time and output size, the weight of an own sample also falls with `exp(-age / 14 days)`, with age counted from the newest own sample. The weights are then scaled back to the summed overlap. Age can shift weight only among own samples. From 3 own samples on, each value is clipped to 0.7 around their median in log space.
- **Targets:** peak RAM, build time at `REFERENCE_CORE_SCORE` without concurrent builds, output NAR size and average CPU cores, all in log space. The output size comes from the row alone, as written at the completion of its job.
- **Refresh:** `BuildHistoryRefit` can fit the regression again every 300 s on each instance.
- **Blend:** the estimate is `(W * own + 0.1 * predicted) / (W + 0.1)`. `own` is the mean of the own samples at 16 cores after age weights and clipping. `W` is their summed overlap. `predicted` is the value of the regression. Never-measured derivations get the predicted value alone.
- **RAM reserve:** `BuildEstimate::ram_mb(cores)` can give the 90th percentile at that core count. The margin can follow the measured spread up to the largest core count with three own builds on that many cores or more. Three means a summed input overlap of 3. The spread is at least 0.3 on more cores. Core counts at or above an own out-of-memory kill keep at least 1.1 times its killed peak.
- **Before the first fit:** Packages with own builds use the mean of these builds alone. Builds of all other packages count as `RamNeed::Unmeasured`.
- **Tiny builds:** Workers round the peak RAM of a build up to whole MB. A value of 0 means no measurement. Builds with a peak of at most 1 MB (`MAX_EXCLUDED_PEAK_RAM_MB`) only count toward the estimate for their own package. The RAM regression and the instance average peak RAM leave them out. This rule can keep many tiny builds from lowering the predicted RAM for packages that were never built.
- **No samples:** instances without rows give no estimate. Their builds count as `RamNeed::Unmeasured`.

### Core Choice

`choose_cores` can pick the core count per candidate worker. `score_detailed` computes it once per job and worker; `EstimatedTimeRule`, `ResourceSaturationRule` and the assignment reuse that choice. The steps start at the worker's `build_cores`, else its CPU count, and each step is `min(c - 1, ceil(2c / 3))` down to 1.

Target step: largest where predicted RAM can fit the larger of worker's `ram_total_mb` and `largest_usable_worker_ram_mb`. Build can keep it and wait, not use fewer cores.

| Target step | Result |
|---|---|
| Fits `ram_available_mb` now | The target step |
| Fits once RAM is released | The target step and the build waits for the worker |
| Above the worker's `ram_total_mb` | The build waits for a larger worker. Packages that succeeded in earlier builds can use the largest step that can fit now. The core count of that step is at least the smallest core count among those builds. |
| Short on a worker without reservations | The largest smaller step that fits now, else 1 core |
| No target step | RAM proportional to cores picks the step. Kills take the steps down from there |
| Not even 1 proportional core fits | Largest usable worker takes the build with a RAM cap at total RAM. Smaller workers cannot fit the build |

- `EstimatedTimeRule` can score the build time at the chosen cores.
- Assign the build to the worker with RAM for all cores if scores tie.
- The assignment can carry the chosen cores in `BuildSpec.build_cores`. The worker can build with the smaller of that value and its own `max_cores`.
- `largest_usable_worker_ram_mb` is the total RAM of the largest connected worker that the project can use. Only workers that still accept new jobs and report RAM above 0 count. Only build jobs fetch that value.
- Builds that ran out of memory before wait for a worker that can give at least 10 percent more memory than the workers of all kills. They can use all cores there. Busy workers, VMs that the proxy can start and workers that disconnected in the last 10 minutes are also available. Workers that an admin drains are not available.
- The memory that a worker can offer is `ram_free_mb` plus the measured memory of the worker's own jobs. Workers that report no free memory count as 80 percent of `ram_total_mb`.
- A VM size of a proxy counts with the memory that its VMs reported last while they ran no evaluation and no exec job. Sizes without such a report count as 80 percent of the size.
- The memory of a kill is the higher of the measured peak and the memory that was available at build start. The size of the worker is its memory without other builds, or `ram_total_mb` for workers that reported no free memory yet.
- Workers that rejected the build do not count for 30 minutes.
- Larger workers connected to another server instance also count. The scheduler can't see rejections from those workers and the build can keep waiting for such a worker.
- Every kill can take away one core step if no such worker is available. The next attempt needs 10 percent more memory than the largest kill, or almost all memory of the worker with the most memory.
- The first retry can reserve twice the measured peak plus 10 percent. Later retries and retries without a measured peak can reserve twice the memory of the largest kill. Both stop at almost all memory of the worker.
- Attempts with 1 core always need almost all memory of the worker with the most memory (`memory / 1.1`). The build can fail for good only after such an attempt. One worker size allows at most 6 kills from 8 cores, 8 kills from 16 cores and 12 kills from 64 cores.

## Instance Windows

Every `metrics.instanceIntervalSecs` (30 s), `instance_metrics_pass` can run and publish a snapshot through an `ArcSwap` value. It publishes the instance context first and refreshes the evaluation history afterwards, so a slow evaluation history query can't delay the live counts.

| Source table | Windows |
|---|---|
| `derivation_metric` | `peak_ram_mb`, `cpu_time_ms`, `avg_cpu_pct`, `disk_bytes`, `build_time_ms`, `build_time_median_ms`, `closure_size`, `oom_rate`, `completed` |
| `dispatched_job` (builds with `ready_at`) | `wait_secs`, `nar_size_mb`, `missing_paths`, `dependency_cnt` |

- `LATEST_WEEKLY_TRANSFERS_PER_WORKER_KIND`: read the newest 200 small and 200 large transfers of the last 7 days, per worker and span type. Small means less than 1 MB.

    | Span | Instance context | Transfer |
    |---|---|---|
    | `Prefetch` | `input_download_costs_by_bytes` | Download of missing build inputs |
    | `Compress` | `output_upload_costs` | Compression and upload of outputs |
    | `SubstituteFetch` | `substitute_transfer_costs_by_bytes` | Download from an upstream cache |

- `measure_worker_transfer_costs` can turn these spans into three values per worker (`TransferTimings`): `secs_per_transfer`, `secs_per_path` and `secs_per_mb`.
    - `best_matching_timings` can find the three values with the smallest relative error over all spans of the worker.
    - Unusually slow or fast spans have a limited effect on the result.
    - Workers with few transfers stay close to `combined_timings`, the result over the spans of all workers. That result has the weight of 5 transfers (`PRIOR_SAMPLE_COUNT`).
    - `combined_timings` starts from `INITIAL_DOWNLOAD_TIMINGS` or `INITIAL_UPLOAD_TIMINGS` in the same way. At most 50 transfers per worker have full weight in it.
- `EstimatedTimeRule` estimates every transfer as `secs_per_transfer + paths * secs_per_path + MB * secs_per_mb`.
    - Downloads of inputs count compressed bytes (`missing_download_size`). Uploads and substitutions count NAR bytes. Each unit matches the bytes in the measured span.
    - Uploads count as one path.
    - Workers without own transfers take `combined_timings`. The estimate then records `download_cost`, `upload_cost` or `substitute_cost` as fallback.
    - Builds without missing inputs get no download time.
    - The measured times already contain the usual load of storage, network and CPU. No part of the estimate depends on the transfers active at that moment.
- `LARGE_TRANSFER_COUNT_BYTES_ACTIVE_SECONDS`: the stored bytes of all spans over 1 MiB, divided by the seconds with at least one such span active.
    - `NarFetch` spans give `storage_download_rate_mbps` and `NarPush` spans give `storage_upload_rate_mbps`. Only the [storage backlog](#build-stages) can use both rates.
    - Each rate needs 5 transfers in the last 24 hours, else in the last 7 days.
- `EVAL_HISTORY_DURATION`: take the median of the top-level `Fetch` span and of the remaining time of completed eval jobs per task over 7 days. Only jobs with an evaluation span contribute the remaining time. Tasks without runs of a part use the mean over all tasks, weighted by runs.
- `LATEST_WEEKLY_TRANSFERS_PER_WORKER_KIND`, `LARGE_TRANSFER_COUNT_BYTES_ACTIVE_SECONDS`, `STORED_TO_NAR_RATIO`, `EVAL_HISTORY_DURATION` and the 24 h p95 RAM query `EVAL_HISTORY_P95_RAM` read long windows. The pass runs each at most every 5 minutes and reuses the last result in between.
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
- The scheduler can score each eligible candidate build for the requesting worker, from best to worst, against every other worker with an active idle build slot and free build capacity (`HigherScoringWorker`, `SchedulerCore::other_idle_build_worker_ids`). Idle workers (`ScoringPolicy::vetoes_all_builds`) that reach capacity leave this list. Other workers at capacity count only as busy workers. A higher score from a different worker can let the requesting worker skip that candidate. Each other worker can take at most one skipped build per free build slot. The first candidate with no better worker is the winner. The requesting worker can keep that candidate on a tie. Builds reserved for the requesting worker during a wait for free RAM never receive a skip.
- Busy workers can count as better workers (`HigherScoringWorker.time_until_free`). Other workers with a build that can finish within 30 seconds (`MAX_BUSY_WORKER_WAIT_SECONDS`) also count. This includes idle workers with free build slots but no free cores. Each busy worker can have at most one skipped build for one freed slot. The score of a busy worker must exceed the score of the requesting worker by more than `ESTIMATED_TIME_POINTS_PER_SEC` points per second of waiting. Waiting time can't exceed the download seconds and path seconds that a busy worker can save. Builds with 600 seconds or more of build time on the longest chain (`NO_WAIT_DOWNSTREAM_BUILD_SECONDS`) never wait. Chain steps never wait for a busy worker. Builds that are ready for 30 seconds or more also don't wait for a busy worker. The scheduler can compute the score from the load after the end of the next build for each busy worker. The scheduler can subtract that build from the builds already assigned and remove the CPU millicores and reserved RAM of that build. The veto on that load can still apply. Builds with a predicted end time in the past don't count as the next build to finish. Workers without a build with a future predicted end time don't become busy candidates.
- **Late Starts:** Some machines sleep while idle and start the first job late. `JOB_START_AFTER_IDLE_QUERY` can read the first job after each worker's idle period from the past 7 days. `InstanceContext::seconds_until_job_start` can compare the current idle period with those past idle periods. The start delay is the median delay of the 3 jobs (`MEDIAN_DELAY_START_COUNT`) with the most similar idle periods, minus the elapsed time since the first dispatch. A single slow start doesn't change the median. Median delays under 5 seconds (`MIN_COUNTED_START_DELAY_SECS`) count as zero, because awake workers also need up to 1 second for a first start. Active jobs on the worker get zero delay. `TimeEstimate::start_delay_secs` can keep the result outside the total score. Comparisons between workers subtract 1 point per second of delay. Builds of packages without own builds have no delay in these comparisons, because their predicted build time is only a guess. Jobs that only copy outputs always count the delay.
- **Sleeping Workers:** A sleeping worker can hand the build to another worker only, when that worker can start it sooner. An idle worker can only get a build if the score after the start delay is at least the sleeping worker's score. Both workers use the same comparison, so two idle workers never leave the same build to each other. Slots become free at the predicted end time of the running job (`AssignedJob.expected_end`). Jobs that only copy finished outputs use transfer time as the predicted end time. Jobs past their predicted end time need as much additional time as they're already late. Each slot can hold one waiting build at a time. The next build can only count on that slot, after the estimated duration of the previous build is over. A build with unknown duration can occupy the slot for the whole round. The scheduler can choose only workers that can run the build. Those workers have enough RAM at build start. A slot that is free now can only count with enough free RAM at that moment. A later slot can also count the RAM of jobs that end before it. Builds that the scheduler already left to that worker reduce the free slots and free RAM on that worker. Sleeping workers take on the build at the latest after a wait equal to the start delay. Builds with a build time of 600 seconds or more on the longest chain (`NO_WAIT_DOWNSTREAM_BUILD_SECONDS`) don't wait for a full worker. Builds that no other worker can execute can wait for a start delay at most once per idle period.
- **Refusals:** Entries in `JobRefusals` record in memory which workers refused a waiting job. Entries record one reason each, the first and last time, the count of distinct workers and the last worker. The reason is a rule with a veto, or else the lowest rule, or a better worker that the scheduler saved the job for (`kept_for_worker_id`). Repeated refusals for the same reason change the last time, the last worker and the number of workers. The number of workers stops at 64 (`MAX_COUNTED_WORKERS_PER_REASON`). Assignments store the entries in `dispatched_job.candidates`. Waits under 1 second leave no entries and neither do waits on free slots only. Refusals of a full CPU only cover jobs inside the limit of 2,048 visited jobs per worker (`MAX_PENDING_JOBS_VISITED_PER_WORKER_JOB_REQUEST`).
- Every decision, rejected candidates included, will go into a 200-entry ring for the [Job Board](../../ui/job-board.md#job-inspection).

## Worker Speed Signals

| Signal | Measured in | Formula |
|---|---|---|
| `upload_speed_mbps` | Every NAR upload batch, for passthrough, presigned PUT and multipart uploads | Compressed bits of all transfers / seconds with at least one active upload / 10^6 |
| `download_speed_mbps` | Every NAR fetch round (`fetch_round`) and every substitution from an upstream cache | Compressed bits of all transfers / seconds with at least one active download / 10^6 |
| `disk_speed_mbps` | `/proc/diskstats` on every heartbeat, physical disks only | MiB read and written on all disks / busy seconds of the busiest disk |
| `cpu_core_score` | Startup micro-benchmark, or `GRADIENT_WORKER_SYSTEM_CPU_CORE_SCORE` | Static, sent with `WorkerCapabilities` |

- `HostSpeed` in `gradient-worker-client/src/throughput.rs` can measure one network direction of the whole host. Parallel transfers add up and time without a transfer stays out.
- Every value is an average over the last 60 busy seconds (`SPEED_WINDOW_SECONDS`) and `None` until the first sample.
- Transfers under 1 MiB stay out. Connection setup dominates their measured time.
- Both upload and download speeds ignore eval cache segments.
- `cpu_core_score_mean` can average over connected workers with a measured value.
- The wait for the server's upload grant has its own `UploadWait` span. The `NarPush` span can only begin at the first grant.
- The three speeds appear on the [Job Board](../../ui/job-board.md) only. `EstimatedTimeRule` learns from the recorded transfers of a worker instead, see [Instance Windows](#instance-windows).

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
