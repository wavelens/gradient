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

## Rules in `simple` and `resource-aware`

| Rule | Kind | Effect |
|---|---|---|
| `EstimatedTimeRule` | Bonus, up to 3600 | Favor jobs that this worker can likely finish soonest, see [Estimated Time](#estimated-time) |
| `WaitTimeRule` | Bonus, up to 4000 | Raise the score of jobs that wait long, to prevent starvation. The wait count start at the moment all dependencies finish |
| `CriticalPathRule` | Bonus, up to 2000 | Add 2000 times chain priority to the build score. Chain priority is the share of the evaluation's longest remaining chain from this build. Multiply this share by the depth weight. Depth weight is 1 once the longest chain seen for the evaluation is 2 minutes or longer. A chain step is a build with a share of at least 90% and a depth weight of 1. The bonus cap is 2000, below the priority boost from `QosRule` |
| `QosRule` | Bonus, 5000, 3000 and 3000 | Put prioritized jobs above all others. Jobs of a build request ([`gradient build`](../guides/build-before-push.md) or [SSH](../guides/build-over-ssh.md)) receive another 3000. Builds of an imported derivation and their unfinished dependencies also receive 3000 while evaluations wait on the import. Both bonuses sit 1000 above the maximum of `CriticalPathRule` and outrank every build chain |
| `RecentRejectionRule` | Veto | The worker that rejected a build or evaluation doesn't receive it again for 30 minutes. The hold applies only when another connected worker that hasn't rejected the job can run that job |
| `ReserveFetchWorkersRule` | Penalty, up to 300 | Keep workers with `network` free for flake fetches while capacity run short |
| `TransferLimitRule` | Penalty, 4000, and veto | Hold large transfers while all transfer slots sit full, veto them while the storage backlog would pass its limit, see [Transfer Limits](#transfer-limits) |

The **Prioritize** entry in the task or evaluation menu set the `QosRule` flag on a build and its dependencies, or on a whole evaluation. A failed or aborted build or evaluation clear the flag. Only superusers can prioritize.

## Rules in `resource-aware` Only

The saturation check can use live worker load and the predicted peak memory. The prediction can learn from earlier builds of the same package and from builds with the same inputs.

| Rule | Kind | Effect |
|---|---|---|
| `ResourceSaturationRule` | Penalty, up to -17200, and veto | Worker above 80% CPU (90% for `builtin` jobs) or below 10% free memory, or a build above the free memory |
| `CoreSaturationRule` | Veto | Derivation builds only. Substitutions, downloads and builds with outputs already on the worker never match. A worker with running builds and no free CPU core relative to reserved cores and expected cores. Also a worker where one more parallel build can add less than 30% of single-build throughput. A chain step on a worker with all inputs can pass the throughput limit if the slowdown can add up to 10 seconds to build time. Each worker can run one such build. The core limit can still block a build. |
| `FairShareRule` | Penalty, disabled | Would slow projects holding a large share of running work |

- To compute the free memory of a worker, take the measured value and subtract the memory reserved by jobs already assigned to that worker.
- Every assigned job can reserve its predicted peak memory for the whole duration of the job.
- Builds keep the maximum number of cores that fit in the total memory of the workers that the project can use. Builds wait for free memory. A build can start with fewer cores only on workers that have no reservations to release. Each step can reduce the core count by one third, down to 1 core.
- After an out-of-memory kill, the next attempt can get a third fewer cores than the attempt killed.
- Workers with `worker.build.cgroup` sample memory for each running build every 2 seconds. They report the maximum every 10 seconds. Page cache that the kernel can free doesn't count. Workers reserve the reported peak instead for builds that go over the estimate.
- On such a worker, reserved memory that no build has touched yet also count against the measured free memory.
- If a build get lost together with its worker, the last reported peak remain in the history as a sample.
- A build on an architecture without any history can reserve the mean peak memory of the instance's builds over the last 24 hours.
- Substitutions, fetches and evaluations make no reservations.
- A build that demand more than the free memory get a veto and wait until the memory reserved by the assigned jobs on that worker become available.
- A build that demand more than the worker's total memory, or that come up short on a worker with no reservations, take the penalty alone.
- A build held for 60 seconds, or a prioritized build, can keep its memory free on a single worker.
- Other builds have to fit beside that memory. As soon as the held build fit, it will start on that worker.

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
| Download | Missing size at the learned storage read cost, shared with the other downloads over 1 MiB in flight. A worker link too slow for that sharing counts with the time at its own speed when that time is longer |
| Paths | Missing paths times the per-path time of recent prefetches |
| Build | Build time estimate for the selected core count, adjusted by the CPU score of the worker, plus the learned slowdown for each build already running on that worker. 4% when measurements are too few. |
| Upload | Output size at the learned storage write cost, shared with the other uploads over 1 MiB in flight. A worker link too slow for that sharing counts with the time at its own speed when that time is longer |

- A worker that already has every output only performs the upload.
- All outputs in an upstream cache remove the build. The download then amounts to a time per output plus a time per megabyte.
- Medians over the substitutions of the last 7 days can yield both of those times. Below 20 small and 20 large substitutions, the worker download speed is the default.
- The job's own outputs can supply the output size once all of them have a size. An upstream narinfo can supply it before any build, and otherwise earlier builds of the package can.
- An evaluation can take the mean fetch time and mean evaluation time of its task over the last 7 days. A job only counts the parts it actually performs, so downloads and paths drop out.
- With no recorded runs of a part for a task, the mean across all tasks fill in.
- The storage share split the best total throughput of the last hour across the transfers in flight plus this one.
- Storage throughput default to 150 MB/s for reads and 140 MB/s for writes until the first measurement.
- A least-squares fit of prefetch time over its megabytes and paths in the last 24 hours can yield the per-path time. With fewer than 100 prefetches, each path cost 0.18 s.
- An architecture without build history can use the instance's median build time. Most builds finish in under a second, and a few long builds pull the mean far above a typical build.
- Clamp the CPU score ratio between 0.5 and 2.
- Workers measure upload, download and disk speed from their own NAR transfers, substitutions and builds. Transfers under 1 MiB drop out of these measurements.

The cap of 3600 lie below the 4000 of `WaitTimeRule`, so a long-waiting job can always overtake a shorter one. A prioritized job, with its 5000, can outrank any estimate gap. The penalty of `ResourceSaturationRule` include the cap and can still keep a build off a saturated worker.

## Transfer Limits

`TransferLimitRule` can hold back a build in two cases. All server slots stay busy, or the storage backlog would grow past [`scheduler.storageBacklogSecs`](configuration.md#scheduler).

| Slots | Full at | Held build |
|---|---|---|
| Downloads | Builds in prefetch reach [`nar.maxConcurrentDownloads`](configuration.md#nar) | Missing NAR size above the mean of the last hour |
| Uploads | Builds in upload reach [`upload.concurrency`](configuration.md#upload) | Expected output above 1 MiB |

- A build with local inputs or a small output can still take a free worker slot.
- Full slots give a penalty of 4000, the cap of `WaitTimeRule`. Once the wait bonus make up for the penalty, the build reach 0.

### Storage Backlog

| Due transfer | Window | Builds |
|---|---|---|
| Download | From now on | Missing NAR bytes over 1 MiB of builds before or in prefetch. Substitutions download from upstream caches and stay out |
| Upload | Within the limit before or after the expected upload of the waiting build | Expected output over 1 MiB of builds in upload and of builds with an expected upload in the window |

- Storage backlog: the seconds the server storage would need for the due transfers of one direction, at the learned rate of all transfers together. Stored bytes are NAR bytes times the learned compression ratio.
- Builds with a transfer over 1 MiB get a veto while the backlog of one direction plus their own transfer would pass the limit. A veto can't be outweighed by the wait bonus.
- The expected upload of a build is the assignment time plus the estimated download and build time. A long build is therefore judged against the uploads due at its own end.
- Prioritized builds, build requests and builds of imported derivations get the same veto.
- A build's own transfer no longer counts after a wait of 10 times the limit, counted from the moment the build could start. The build can then start as soon as the transfers due fit the limit.
- A transfer that never ends can hold builds with large transfers until its job ends.
- An empty backlog can never hold a build. One large build can always start.
- A direction without a learned rate can add no seconds and never hold a build. A fresh instance has no limit.
- `0` switches the backlog hold off. The default is 120 seconds.
- A build leaving prefetch can wake the held builds. Finished builds do the same. The retry every 5 seconds can pick up builds with a cleared window.
- Limit: uploads past their expected time stay due until the expected time plus the limit. Builds in upload stay due until the end.
- Limit: running transfers stay in the backlog with their full size until the end. The scheduler has no progress of a transfer.
- Limit: builds without an output size estimate add nothing to the due uploads.
- Metrics: `gradient_storage_backlog_seconds` per direction, with uploads due within the limit from now and `gradient_builds_held_by_transfer_limit`, see [Monitor Gradient](../guides/monitoring.md#metrics).

## Custom Policies

A policy is a named set of rules. Each rule is a small scoring function with its own tests. Production setups with special placement needs, such as license-bound machines, a fixed build order or cost-based routing, can add a policy without changes to the scheduler.

1. Write one rule as a single function. The input consists of the job, the worker and the instance averages; the output is a score. Add a description so the Job Board can display it.
2. Combine the rule with the existing ones into a new named policy in `backend/gradient-pool/src/score/policy.rs`.
3. Add a variant to `ScoringPolicy` of `backend/gradient-types/src/cli/scheduler.rs`. The `scheduler.scoringPolicy` option in Nix can accept the new name after a regeneration of `backend/gradient-types/options.json`.

The Job Board then shows the new rule's share in every assignment decision, next to the built-in rules.

## Related

- [Workers](../concepts/workers.md#matching-builds): the rules that decide which workers can take a job
- [Scoring internals](../contributors/scheduler/scoring.md): how contexts and windows work, plus how to add a rule
