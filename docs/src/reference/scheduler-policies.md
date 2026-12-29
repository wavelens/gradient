<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Scheduler Policies

Each time a worker asks for work, the scheduler scores every queued job that worker can run. The job with the highest score wins. A score is the sum of all rules in the active policy. The [Job Board](../ui/job-board.md#job-inspection) breaks down each rule's contribution for every assigned job.

```nix
services.gradient.scheduler.scoringPolicy = "resource-aware"; # (1)!
```

1.  Choose `resource-aware`, `simple` or `round-robin`, see the table below.

| Policy | Rules | Pick when |
|---|---|---|
| `resource-aware` (default) | The first two tables | Workers report metrics and heavy builds need to land on machines that fit them |
| `simple` | The first table only | Workers lack metrics, or placement by estimated time and wait time alone is enough |
| `round-robin` | `ReadySecondsRule` and `RecentRejectionRule` | Every worker slot should stay busy and jobs should start in queue order without resource checks |

Unknown policy names fall back to `resource-aware`.

## Negative Scores

Workers take the job with the highest total score. Only jobs with a total of at least 0 qualify, and no rule can veto them. A vetoed or negative job waits for a better fit. Workers idle for a round when no job qualifies. Penalties and vetoes are the only way to hold a job back.

The scheduler can assign the build to the idle worker with the highest score for that build. The scheduler does not assign the build to the worker that requested it first. A worker can skip that build when another idle worker is available with another free build slot and a higher score for that build.

Sleeping machines can delay the start of their first job, for example by 50 seconds. The scheduler learned this start delay for each worker from the past 7 days. Workers with a start delay leave a build to another connected worker that likely has a free slot and enough free RAM sooner. Sleeping workers keep the build if they likely finish it sooner despite the start delay. The start delay doesn't count for packages without earlier builds. The scheduler can predict when jobs on that worker finish and how much RAM they free. Each free slot counts for one waiting build at a time. Sleeping workers take on that build at the latest after a wait equal to the start delay. Builds that no other worker can run go to a sleeping worker immediately. They wait at most one start delay for the machine to wake up. Builds with 10 minutes or more of work behind them never wait for a full worker. Workers that already run have no start delay. Start delays under 5 seconds count as zero.

## Rules in `simple` and `resource-aware`

| Rule | Kind | Effect |
|---|---|---|
| `EstimatedTimeRule` | Bonus, up to 3600 | Favor jobs that this worker can likely finish soonest, see [Estimated Time](#estimated-time) |
| `WaitTimeRule` | Bonus, up to 4000 | Raise the score of jobs that wait long, to prevent starvation. The wait count start at the moment all dependencies finish |
| `CriticalPathRule` | Bonus, up to 2000 | Add 2000 times chain priority to the build score. Chain priority is the share of the evaluation's longest remaining chain from this build. Multiply this share by the depth weight. Depth weight is 1 once the longest chain seen for the evaluation is 2 minutes or longer. A chain step is a build with a share of at least 90% and a depth weight of 1. The bonus cap is 2000, below the priority boost from `QosRule` |
| `QosRule` | Bonus, 5000, 3000 and 3000 | Put prioritized jobs above all others. Jobs of a build request ([`gradient build`](../guides/build-before-push.md) or [SSH](../guides/build-remotely.md)) receive another 3000. Builds of an imported derivation and their unfinished dependencies also receive 3000 while evaluations wait on the import. Both bonuses sit 1000 above the maximum of `CriticalPathRule` and outrank every build chain |
| `RecentRejectionRule` | Veto | The worker that rejected a build or evaluation doesn't receive it again for 30 minutes. The hold applies only when another connected worker that hasn't rejected the job can run that job |
| `ReserveFetchWorkersRule` | Penalty, up to 300 | Keep workers with `network` free for flake fetches while capacity run short |
| `TransferLimitRule` | Penalty, up to 4000 and veto | Hold a build with a large transfer while too many other large transfers are due, see [Transfer Limits](#transfer-limits). Otherwise subtract 1 point per second that those transfers need |

The **Prioritize** entry in the task or evaluation menu set the `QosRule` flag on a build and its dependencies, or on a whole evaluation. A failed or aborted build or evaluation clear the flag. Only superusers can prioritize.

## Rules in `resource-aware` Only

The saturation check can use live worker load and the predicted peak memory. The prediction can learn from earlier builds of the same package and from builds with the same inputs.

| Rule | Kind | Effect |
|---|---|---|
| `ResourceSaturationRule` | Penalty, up to -17200, and veto | Worker above 80% CPU (90% for `builtin` jobs) or below 10% free memory, or a build above the free memory |
| `CoreSaturationRule` | Veto | Derivation builds only. Substitutions, downloads and builds with outputs already on the worker never match. A worker with running builds and no free CPU core relative to reserved cores and expected cores. |
| `FairShareRule` | Penalty, disabled | Would slow projects holding a large share of running work |

- To compute the free memory of a worker, take the measured value and subtract the memory reserved by jobs already assigned to that worker.
- Every assigned job can reserve its predicted peak memory until the build process ends. Builds that upload their outputs reserve at most 150 MB and no cores.
- Builds keep the maximum number of cores that fit in the total memory of the workers that the project can use. Builds wait for free memory. A build can start with fewer cores only on workers that have no reservations to release. Each step can reduce the core count by one third, down to 1 core.
- A smaller worker can take such builds with fewer cores. The core count must be at least the smallest core count of an earlier successful build of the package. Free memory must exceed measured memory by at least 47 percent.
- Builds that ran out of memory wait for a worker that can give at least 10 percent more memory than the worker of the kill. They use all cores there. The build can run with one-third fewer cores and up to twice the memory if no such worker is available.
- Workers with `worker.build.cgroup` sample memory for each running build every 2 seconds. They report the maximum every 10 seconds. Page cache that the kernel can free doesn't count. Workers reserve the reported peak instead for builds that go over the estimate.
- On such a worker, reserved memory that no build has touched yet also count against the measured free memory.
- If a build get lost together with its worker, the last reported peak remain in the history as a sample.
- A build on an architecture without any history can reserve the mean peak memory of the instance's builds over the last 24 hours.
- Substitutions, fetches and evaluations make no reservations.
- A build that demand more than the free memory get a veto and wait until the memory reserved by the assigned jobs on that worker become available.
- A build that demand more than the worker's total memory, or that come up short on a worker with no reservations, take the penalty alone.
- A build that waited 60 seconds, or a prioritized build, can wait for the memory of a running build on a single worker.
- Other builds start on that worker if their expected finish time is before the start of the waiting build. A job with an unknown finish time can block the waiting build. Builds within 10 minutes still start in that case.
- Other builds can also use memory and CPU cores that the waiting build doesn't need. The waiting build can start once enough memory and CPU cores are available.

## Rules in `round-robin`

| Rule | Kind | Effect |
|---|---|---|
| `ReadySecondsRule` | Bonus, no cap | One point per second since all dependencies of the job finished. The oldest job wins |
| `RecentRejectionRule` | Veto | Same as in the other policies |

- Workers with a free build slot take the oldest runnable job.
- Memory, CPU, transfer and priority rules don't apply. The **Prioritize** flag can't change the ranking.
- Workers take builds up to the number of build slots (`GRADIENT_WORKER_BUILD_MAX_CONCURRENT`). Limits from other policies that use free CPU cores don't apply.

## Estimated Time

`EstimatedTimeRule` can estimate how many seconds a job will take on a worker. Each predicted second cost one point, up to a cap of 3600.

| Part | Estimate |
|---|---|
| Download | Compressed size of all missing inputs times the time per megabyte of recent downloads by that worker |
| Paths | Fixed time per transfer, plus the number of missing inputs times the time per path. Both come from recent downloads by that worker |
| Build | Build time estimate for the selected core count, adjusted by the CPU score of the worker, plus the learned slowdown for each build already running on that worker. Only packages with builds that normally take more than 1 second contribute to the slowdown value. 4% when that worker has too few measurements. |
| Upload | A fixed time plus the output size times the time per megabyte, both from recent uploads by that worker. Compression is part of that time |

- A worker that already has every output only performs the upload.
- All outputs in an upstream cache remove the build. The download then amounts to a time per output plus a time per megabyte.
- Missing inputs include every path that the direct inputs reference and that the worker lacks.
- The transfers of the last 7 days yield all transfer times, separately for each worker. Workers with few transfers take values close to those of all workers together.
- An instance without transfers starts with 0.1 s per transfer, 0.05 s per path, 100 MB/s for downloads and 50 MB/s for uploads.
- The job's own outputs can supply the output size once all of them have a size. An upstream narinfo can supply it before any build, and otherwise earlier builds of the package can.
- An evaluation can take the mean fetch time and mean evaluation time of its task over the last 7 days. A job only counts the parts it actually performs, so downloads and paths drop out.
- With no recorded runs of a part for a task, the mean across all tasks fill in.
- Packages without earlier builds get a prediction from packages with similar names, inputs and system features.
- An instance without build history can use its median build time. Most builds finish in under a second and a few long builds pull the mean far above a typical build.
- Clamp the CPU score ratio between 0.5 and 2.
- The upload, download and disk speeds of the job board don't enter the estimate.

The cap of 3600 lie below the 4000 of `WaitTimeRule`, so a long-waiting job can always overtake a shorter one. A prioritized job, with its 5000, can outrank any estimate gap. The penalty of `ResourceSaturationRule` include the cap and can still keep a build off a saturated worker.

## Transfer Limits

`TransferLimitRule` can hold back a build with an upload or download over 1 MiB. The rule can reject the build while too many large transfers of other builds are due. Otherwise the rule can lower the score of the build.

- Due: a transfer of a build that already started, either in progress or expected.
- The upload limit is half of [`upload.concurrency`](configuration.md#upload), with a minimum of 1. A build with a large upload waits while at least that many other large uploads are due within 20 seconds of the upload time of that build itself. Uploads that started earlier count too while the storage still has to store them at that time. This limit only applies when those uploads need more than 20 seconds of storage time. Waiting builds yield job slots to builds on the critical path and to builds with small uploads.
- Builds with a large download wait while too many large downloads are due. The limit is [`nar.maxConcurrentDownloads`](configuration.md#nar). Downloads made directly from S3 count too.
- Both limits grow by one transfer per 10 minutes that the build has waited. Every held build can start at some point.
- Count one point per second of storage time for these transfers against the build score, up to 4000 points. Builds with a negative score have to wait.
- The cost can decrease by 1 point per second of waiting. With this rule, builds never wait forever.
- Builds on the critical path get an exemption. These are the chain steps of `CriticalPathRule`. The rule doesn't hold them back, lower their score, or count transfers toward the limit.
- A build with reserved RAM on a worker can start on that worker without these limits.
- Only large transfers of other prioritized builds can hold back a prioritized build. The costs stay the same as for other builds. Builds of build requests have the same limits and costs as other builds.
- A build with local inputs and small outputs can keep all its points.

### Storage Backlog

| Due transfer | Window | Builds |
|---|---|---|
| Download | From now on | Missing NAR bytes over 1 MiB of builds before or in prefetch. Substitutions download from upstream caches and stay out |
| Upload | Up to 20 seconds before or after the expected upload of the waiting build, plus earlier uploads that the storage has not finished by then | Expected upload over 1 MiB of builds in upload and of builds with an expected upload in the window |

- Storage backlog: seconds required by server storage for all counted transfers in one direction. Learned rates cover all transfers together.
- Builds with a download over 1 MiB lose points for counted downloads. Builds with an expected upload over 1 MiB lose points for counted uploads.
- No point cost here for the build's own transfer. That time is already in `EstimatedTimeRule`.
- The expected upload of a build starts at the assignment time plus the estimated download and build time. The rule can compare a long build with the uploads of other builds at that later time.
- The scheduler can predict the upload size as the product of the predicted NAR size of the output and the compression ratio.
    - Builds get the ratio of compressed bytes to NAR bytes from previous builds of the same package.
    - Substitutions get the compressed size from the upstream cache. Outputs that already exist in server storage count as 0 bytes.
    - Other builds get the ratio across all uploads in the instance.
- Unknown storage rates incur no points. New instances have no learned rates.
- The scheduler can score queued builds again after each completed build and every 5 seconds.
- Limit: uploads that don't start at their scheduled time count until the end of the window. In-progress uploads count until completion.
- Limit: in-progress transfers count at their full size until completion. The scheduler doesn't track transfer progress.
- Limit: builds without an estimate of output size add nothing to the counted uploads.
- Metrics: `gradient_builds_held_by_transfer_limit`, plus `gradient_storage_backlog_seconds` per direction. See [Monitor Gradient](../guides/monitoring.md#metrics).

## Custom Policies

A policy is a named set of rules. Each rule is a small scoring function with its own tests. Production setups with special placement needs, such as license-bound machines, a fixed build order or cost-based routing, can add a policy without changes to the scheduler.

1. Write one rule as a single function. The input consists of the job, the worker and the instance averages; the output is a score. Add a description so the Job Board can display it.
2. Combine the rule with the existing ones into a new named policy in `backend/gradient-pool/src/score/policy.rs`.
3. Add a variant to `ScoringPolicy` of `backend/gradient-types/src/cli/scheduler.rs`. The `scheduler.scoringPolicy` option in Nix can accept the new name after a regeneration of `backend/gradient-types/options.json`.

The Job Board then shows the new rule's share in every assignment decision, next to the built-in rules.

## Related

- [Workers](../concepts/workers.md#matching-builds): the rules that decide which workers can take a job
- [Scoring internals](../contributors/scheduler/scoring.md): how contexts and windows work, plus how to add a rule
