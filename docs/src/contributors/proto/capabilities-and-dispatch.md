<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Capabilities and Assignment

Worker capabilities, the store summary of each worker and job selection for each free slot form the topic of this section. Workers announce job limits per job kind. The server can push jobs to a worker up to that limit.

```mermaid
sequenceDiagram
    participant W as Worker
    participant S as Server
    W->>S: WorkerCapabilities
    W->>S: WorkerLocalStoreBloomFilterChunk ... (is_final)
    W->>S: JobLimit { kind, limit }
    S->>W: JobDemand { kind, ready }
    Note over S: New job entered the queue
    S->>W: AssignJob { job_id, assignment_id, job }
    W->>S: AssignJobResponse { accepted }
```

## Capabilities

After the handshake, workers with the `build` capability send a `WorkerCapabilities` message. Workers without `build` never receive build jobs.

| Field | Meaning | Worker default |
|---|---|---|
| `architectures` | Nix systems the worker can build, as free-form strings | The host system (`macos` show up as `darwin`) |
| `system_features` | Nix system features | System features from the local Nix store plus extras that enabled experimental features add (`recursive-nix`)
| `max_concurrent_builds` | Number of build slots | `GRADIENT_WORKER_BUILD_MAX_CONCURRENT` (1) |
| `cpu_count`, `ram_total_mb` | Hardware details | Detected at startup |
| `cpu_core_score` | Relative single-core speed | A startup micro-benchmark, or `GRADIENT_WORKER_SYSTEM_CPU_CORE_SCORE` |
| `zone` | Locality label used for cluster placement. Workers without a zone share one implicit zone | `GRADIENT_WORKER_ZONE`, unset |
| `endpoint` | Address published for this worker in a cluster roster | `GRADIENT_WORKER_ENDPOINT`, unset |

- `GRADIENT_WORKER_SYSTEM_ARCHITECTURES` and `GRADIENT_WORKER_SYSTEM_FEATURES` replace the detected lists.
- List every system and feature the worker must accept in an override.
- A build can match a worker when the worker's `architectures` contain the build's system and its `system_features` contain every required feature.
- Every `builtin` build will bypass the system check.
- A later `WorkerCapabilities` message can replace the fields. Job assignment can resume. Jobs in progress stay as they are.

## Metrics and Liveness

- The `WorkerMetrics` fields (`cpu_usage_pct`, `ram_free_mb`, `disk_speed_mbps`, `upload_speed_mbps`, `download_speed_mbps`, `build_peak_ram_mb`) travel with the 10 s heartbeat.
- Workers without metrics get unknown values in scoring.
- The server will mark a worker as seen on every message.
- The `worker_liveness_pass` will drop workers silent for `proto.workerHeartbeatTimeoutSecs` (120 s, `0` disabling the check).
- A worker's own `Draining` will stop new assignments.
- Workers send `Draining` with `SIGTERM` and abort all running jobs. See [Worker Stop](jobs.md#worker-stop).
- Drains of one worker by admins make the server send `Draining`. Cancellations of that drain by admins make the server send `DrainCancelled` (protocol 60). Workers then send their job limits again.

## Store Summary

A worker can publish a store summary. This summary is a Bloom filter over store paths in the local Nix store. The server can score the inputs and outputs of each job against this summary. See [Scoring](../scheduler/scoring.md#contexts).

| Property | Value |
|---|---|
| Message | `WorkerLocalStoreBloomFilterChunk`, split into chunks of at most 1 MiB. The last chunk has `is_final` set. |
| Sent | The worker can rebuild the summary every hour and send the summary again. The first rebuild can come right after the handshake. |
| Size | 20 bits per store path, a size for at least 1,024 paths. |
| Probes | The 14 bit positions per path come from enhanced double hashing over the first 16 bytes of the hash of the store path. |
| Server limit | 16 million paths (320 million bits). Workers with a larger store don't send a summary. |

- The latest complete summary is in server memory. Chunks with a wrong offset or a changed size discard only the chunks received so far.
- All inputs count as missing on that worker without a summary.
- Bloom filter false positives can count inputs or outputs as present on a worker without them.
- The summary can lag behind the store by up to one hour. Garbage collection can remove a path. The summary can still list the path as present until the next rebuild. Stale entries make a job look cheaper on that worker. The build can still fetch or build missing paths.
- False positives or stale summaries can mark all outputs of a build as present on a worker. That mark can remove the time and RAM estimates for the build. The scheduler can then ignore the estimates and reserve 0 MB of RAM for that job.

## Assignment

- Workers send ``JobLimit { kind, limit }`` for each job kind. The worker can hold that number of jobs of that kind at once.
- The limit = jobs in progress + free slots. Draining workers send a limit of 0.
- Workers send a limit only on a value change. Workers resend all limits right after ``RunningJobs`` on each reconnect.
- Workers with connections to multiple servers split free slots between those sessions. Session shares follow the pending job count in that server's last ``JobDemand``.
- Workers that evaluate one part of a split evaluation accept no other evaluations from any connected server until completion of that part. Builds can still start.
- New limits lead to a fill for that worker at the end of a message from the scheduler core. Other events also lead to a fill. Jobs enter or return to pending work. Free slots open from completed, rejected or reclaimed jobs and from released input fetches. Capability changes and finished cluster reservations also lead to a fill.
- A 1-second timer (`ASSIGN_PENDING_WORK_INTERVAL`) can fill every worker with free slots. This timer can also pick up jobs whose veto lifted without an event.
- The server can fill workers with builds in order of their id. Pending evaluations go to the workers with the fewest running evaluations first.
- One fill can select at most 8 jobs per worker (`MAX_JOBS_PER_WORKER_PER_FILL`). A worker that hit this cap can get another fill right away.
- Fills also compute the number of pending jobs per kind that the worker can take. The server can send that number as ``JobDemand { kind, ready }`` only at a zero crossing or at a change of at least a quarter.
- Sessions with `federate` never receive jobs. The server can send [work totals](federation.md#work-totals) to a proxy instead.
- Workers on protocol 67 to 74 request work one job at a time with `RequestJob` instead of `JobLimit`. They don't receive `JobDemand`, early assignments, or bundled input closures.
- Workers send one `RequestJob` per kind with free slots to a server at protocol 74 or lower.
- The server can scan pending jobs of that kind in dispatch order on each fill. Priority jobs come first, then the oldest `ready_at`, then the job ID. Jobs that the worker can't run or access never appear in that scan.
- A build job and its `BuildJob` message carry a `requirement` with the Nix system and required system features. Evaluation jobs for flakes leave out this field.
- The server can score up to 2,048 of the remaining jobs. The server can stop after 64 jobs with no rejection for each free worker slot (`SCORED_JOBS_PER_FREE_SLOT`). A fill can score up to 512 jobs (`MAX_SCORED_JOBS_PER_REQUEST`). The rest wait for a later fill.
- The [scheduling policy](../../reference/scheduler-policies.md) provides the score, and the server picks the highest. Ties go to the smaller job ID.
- Jobs below the assignment floor of 0 never leave the queue.
- The server claims the winner by inserting a new `dispatched_job` row.
- A lost race allows the server to move on to the next job, up to 3 attempts.
- Only after the claim does the server send the `AssignJob` message.
- The claim ID appears in `AssignJob.assignment_id`, and every report echoes that ID.
- The worker reports through `JobUpdate`, `JobCompleted`, `JobFailed`, `BuildProgress` and `EvalProgress`.
- The server discards reports with a stale ID.
- The worker answers with an `AssignJobResponse` message.
- The server can requeue a job after a decline (worker draining or full). Declines with `job_limit_exceeded` set put the job back to pending immediately, with no hold.
- Other declines keep the job away from that worker for 30 minutes. The hold can apply only with another capable worker connected.
- An `AssignJob` with `cluster` set is one member of a [cluster job](../scheduler/clusters.md).
- The worker keeps the slot and runs nothing until the `StartCluster` message.
- Without a `StartCluster` message within `cluster.hold_secs`, the worker releases the slot.

## Candidate Sources

| Kind | Pool Entry |
|---|---|
| Evaluation | Every 5 s, each `Queued` evaluation without an open assignment joins the pool. Workers cap this with `GRADIENT_WORKER_EVAL_MAX_CONCURRENT`. Sessions send `JobLimit` 1 without a configuration. A new check can raise that limit while RAM, CPU cores and the size of the subprocess pool allow another evaluation. The limit can return to the number of running evaluations after the start or end of an evaluation |
| Build | Every build ready to start joins the pool. A kick (a build that can now start, a finished job) can add entries at once. Every kick, also after a capability change or a released input fetch, settles input and import waits. The 5 s timer pass can add entries too and refresh estimates and waiting reasons. A full resync can take place every 60 s. The resync reads each build again after it checks which builds the scheduler already tracks, so a build that finished during the scan does not queue again |
