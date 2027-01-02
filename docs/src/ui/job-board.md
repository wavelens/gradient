<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Job Board

The **Job Board** in the header shows scheduler and worker activity, both live and historical. It covers running jobs, the reasoning behind each worker decision, fleet load and the most expensive builds.

![Job Board overview](../assets/screenshots/job_board_overview.png)

| Tab | Content | Actions |
|---|---|---|
| Overview | Connected workers, pending and active jobs, builds per hour | |
| Live Jobs | Currently running jobs with live updates | Open a job's inspection page |
| Scheduler | Queue wait and dependency wait, score distribution, average contribution for each scoring rule. Superusers only | **?** next to a rule explains that rule |
| Throughput | Builds created, completed and failed, evaluations per hour, active jobs per worker | |
| Durations | Distribution of build duration by duration band and hour, plus the average and max of build duration. | |
| Workers | A worker table for slots, CPU load, and free RAM, then fleet size and load by capability, system, and feature. | Reveal a missing worker kind. Capability and system load: **Now** or the average over **24h**, **7d**, **30d** |
| Cache | Stored size, traffic, growth, latency per upstream cache. The 10 busiest caches by bytes sent in the last 24 h, limited to public caches and caches visible to the viewer | Switch traffic between **Total** and **External**. **External**: only NARs sent over the HTTP binary cache and the `/proto` cache session |
| Storage | NAR storage latency and errors per operation (file or S3), writer lane fill and send stalls, NAR delivery queue and failures. All charts share one time axis across the whole window, minute resolution up to 6 h. Superusers only | Choose the time window |
| Network | NAR egress, worker upload, download and disk speed, HTTP latency per route (top 10 busiest routes first, **Load more** for the rest) | |
| High Cost | The builds with the highest cost in real time, peak RAM, CPU time, disk I/O, or the evaluations with the highest cost in time, peak memory, thunks, function calls, allocations | Switch between **Builds** and **Evaluations**. Select a time frame |
| System Health | Server runtime, metric pipeline lag, route stats, and supervised background loops that restarted or failed. Superusers only | |

The chosen sub-tab, time window and traffic view stay in the URL. A copied link opens the same view.

=== "Live Jobs"

    ![Live Jobs tab](../assets/screenshots/job_board_live.png)

=== "Scheduler"

    ![Scheduler tab](../assets/screenshots/job_board_scheduler.png)

=== "High Cost"

    ![High Cost tab](../assets/screenshots/job_board_expensive_jobs.png)

Superusers find **Run Deep GC** and **Enable Draining** under [Administration](administration.md).

## Storage Metrics

The **Storage** tab pulls its data from the metric keys below. Each bucket keeps its own counts. A bucket with no events reports zero.

| Key | Labels | Unit | Chart |
|---|---|---|---|
| `storage.op_ms` | Operation: `get`, `head`, `put`, `put_part`, `multipart_create`, `multipart_complete`, `delete` | ms per call | Storage latency |
| `storage.op_errors` | `<op>/error`, `<op>/cancelled`, `read/error` | count | Storage errors |
| `proto.bulk_lane_fill` | `bulk` | peak fill 0-1, shown as % | Writer lanes |
| `proto.control_lane_fill` | `control` | peak fill 0-1, shown as % | Writer lanes |
| `proto.send_stalls` | `bulk`, `control` | count | Writer lanes (bars) |
| `nar.serves_waiting` | `waiting` | peak serves | NAR serves |
| `nar.serves_active` | `active` | peak serves | NAR serves |
| `nar.serve_failures` | `not_found`, `storage_timeout`, `storage_error`, `send_stalled` | count | NAR serves (bars) |

- A `cancelled` call is a dropped request. A timeout on a hung backend usually cut it off.
- Lane fill and send stalls cover every protocol session, worker and cache alike. A stall is a failed send after a wait without any queued message leaving the connection. The limit is `nar.sendChunkTimeoutSecs` (30 s) for each started 512 KiB of the last message. A NAR chunk has a limit of 60 s and a full group of small NARs up to 270 s.
- Build log objects on S3 go through the same store and share the storage operation labels.

## Job Inspection

![Job score breakdown](../assets/screenshots/job_board_job_score.png)

Open a job from **Live Jobs** to see five sections.

- Values **Queued**, **Wait**, **Worker time** show the queue entry time, the wait before server assignment, and the worker-reported job runtime.
- Worker timeline with nested phases (fetch, evaluate, build, compress, upload wait, NAR push), duration, percentage, and bytes moved. Exec jobs add [reported phases](../exec/phases-and-outputs.md) and **Program run** to the period from program start to the end of the attempt.
- Superusers see the score breakdown under **Scheduler details** and the context for the worker, job, and instance (closed by default). Scoring rules show their contribution to the winning worker in the breakdown, with the total at the end.

A slow job's timeline shows where the time went. The score explains why the server picked that worker.

**Abort** can halt a running job in any project for a superuser.

### Resource Usage

CPU cores and RAM across the job build appear in the **Resource usage** section. A toggle can switch between the two views.

- **Measured:** CPU cores and RAM GB per phase, as the worker recorded them during the build. Visible to everyone who can see the job.
- **At dispatch:** The scheduler made this prediction when it assigned the job. The chart can display this job in accent colour above builds already running on the same worker. Builds already running on the same worker use muted colour. Dashed lines mark the worker's core count and RAM. Peak cores, peak RAM and parallel build count appear on the summary line. Hover can reveal the name of the other build. Click can open that job's page. Superuser only.

Jobs without recorded phases got a flat reservation for the whole build, labelled "no recorded phases, flat reservation" in the chart. The **At dispatch** view doesn't appear if schedulers skip the overlap check. A note with the reason goes in too. See [Scoring](../contributors/scheduler/scoring.md#contexts) for the overlap check.

### Cluster Jobs

[Multi-node exec jobs](../exec/multi-node.md) and [split evaluations](../guides/multi-node-evaluations.md) form cluster jobs. Cluster jobs hold one sub job per node or part.

- **Live Jobs** and every **Show job** button open the cluster job, never a single sub job.
- Cluster job pages list every member with its sub jobs, newest attempt first.
- Members without a worker show **Waiting for a worker**.
- Sub jobs open the inspection page above, with a link back to the cluster job.

??? note "Timeline Phases"
    | Phase | Meaning |
    |---|---|
    | `fetch` | Cloning the flake source and fetching its missing flake inputs |
    | `commit_download` | Downloading the commit and its submodules from the Git server, nested under `fetch` |
    | `write_source_path` | Writing the source of the commit into the local Nix store of the worker, nested under `fetch` |
    | `load_flake_inputs` | Loading the locked flake inputs missing in the local Nix store, nested under `fetch` |
    | `push_inputs` | Uploading the flake source and its inputs to the cache |
    | `eval_flake` | Evaluating the flake outputs |
    | `eval_derivations` | Resolving the outputs to derivations |
    | `eval_cache_pull`, `eval_cache_push` | Waiting for and returning the shared evaluation cache |
    | `known_derivations_wait` | Waiting for the server to name the `.drv` files already known to the server |
    | `drv_closure_push` | Pushing a batch of `.drv` closures |
    | `prefetch` | Bringing a build's inputs from the cache into the local store |
    | `nar_fetch` | Time with at least one input download active, nested under `prefetch` |
    | `nar_import` | Importing downloaded inputs into the local store, nested under `prefetch`. Can overlap with `nar_fetch` |
    | `substitute_fetch` | Fetching one output from an upstream cache |
    | `download` | One `builtin:fetchurl`, fetched by the worker without Nix |
    | `build` | One derivation build |
    | `compress` | Packing the job's outputs for upload |
    | `nar_push` | Uploading a batch of NARs, nested under `compress` for outputs |
    | `nar_compress` | Time spent compressing at least one NAR for upload. Nested under `nar_push`. For small outputs sent together in one message, nested under `compress`. |
    | `sending_nar_bytes` | The time for at least one NAR to travel to the server or S3 storage. Nested under `nar_push`. Can overlap with `nar_compress`. |
    | `nar_store_wait` | Waiting until the server has checked and stored at least one sent NAR, nested under `nar_push`. Can overlap with `sending_nar_bytes` |
    | `cache_query_wait` | Waiting for a cache status reply |
    | `last_input_commit_wait` | Waiting for the last input of a dependent build to be committed on the server |

    Jobs record at most 2000 phases. Further phases still run without individual timing.

## Workers

![Worker load](../assets/screenshots/job_board_workers.png)

Each load chart shows running jobs of one kind next to the worker slots reserved for that kind. A chart close to 100% names the worker type to add: evaluation, build, a system such as `aarch64-linux`, or a feature such as `kvm`.

Per-worker CPU, memory, disk, upload and download history appear under **Project -> Workers -> Metrics**. Connection and disconnect events stay there for [`retentionDays`](../reference/configuration.md#general) (90 days by default).

## Visibility

| Viewer | Visible Scope |
|---|---|
| Superuser | Everything on the board, with links to every project page |
| Signed in | Jobs, workers and statistics of own projects. Jobs of public projects without worker names. Other projects show as counts only |
| Signed out | Jobs and statistics of public projects without worker names. No counts of other projects |

Public projects appear on the board only with the server option [`publicListing`](../reference/configuration.md) turned on. Members always see their projects.

The resource tabs require build metrics from the workers. Enable them with [`services.gradient.worker.build.metrics`](../reference/configuration.md#workerbuild). Retention of these metrics is configured under [metrics pipeline and retention](../reference/configuration.md#metrics).

## Related

- [Workers](../concepts/workers.md): capabilities and build matching
- [Scheduler Policies](../reference/scheduler-policies.md): the scoring rules
