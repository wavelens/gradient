<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Eval Benchmark

`gradient-evalbench` can measure how much eval time the server and the eval worker each take. The benchmark uses a NixOS VM test on the e2e hello flake with four passes. Every pass leaves one capture bundle in the output directory. Open a bundle in a viewer to drill into the details.

```mermaid
flowchart LR
  server["server VM: server, Postgres"] <-- "/proto" --> worker["worker VM: worker, eval subprocess"]
  server --> bundle["$out/&lt;run&gt;/"]
  worker --> bundle
```

## Running

```sh
nix build .#gradient-evalbench -L
cat result/summary.txt
```

- `nix flake check` skips the benchmark. Perf and strace slow it down and produce noisy output.
- A Gradient-built benchmark exposes four downloads on the evaluation page through its `nix-support/hydra-build-products` file.
- The downloads: `evalbench.tar.gz` (the full bundle), `summary.txt`, `summary.json` and `index.html` (the [report](#report)).
- The builder needs the `kvm` and `nixos-test` system features.
- The summarizer ships with its own cheap check: `nix build .#checks.x86_64-linux.evalbench-summarize`.

## Benchmark Passes

| Pass | State before | Captured data |
|---|---|---|
| `cold-clean` | Fresh `gradient` database, worker eval cache empty | Spans, pcaps, Postgres statistics, wait samples |
| `warm-clean` | The same commit, evaluated a second time | Spans, pcaps, Postgres statistics, wait samples |
| `cold-instrumented` | Database reset in the same way as `cold-clean` | Spans, perf, strace, `auto_explain` |
| `warm-instrumented` | The same commit, evaluated a second time | Spans, perf, strace, `auto_explain` |

- A cold reset drops the database and recreates it. The server re-provisions the database from `services.gradient.state`.
- Fetched sources stay in the worker's Nix store.
- Capture runs from the start of the manual evaluation until the evaluation leaves the `EvaluatingDerivation` status.
- The pass waits for `Completed` before the next pass can start.
- `summary.txt` covers only the `cold-clean` and `warm-clean` passes. Perf, strace and `auto_explain` distort timings.
- The test can fail only on a failed evaluation or a missing capture file. No timing thresholds apply.

## Multinode Benchmark

Use `gradient-evalbench-multinode` to measure the speedup of [split evaluations](scheduler/clusters.md#split-evaluations) on 1 to 4 eval workers.

```sh
nix build .#gradient-evalbench-multinode -L
cat result/summary.txt
```

| Part | Setup |
|---|---|
| Server | One VM with 4 cores and 8 GiB |
| Workers | Four eval-only VMs with 4 cores and 6 GiB each, `eval.maxConcurrent = 1` |
| Links | `netem` on every worker: 40 ms delay and 100 Mbit in each direction, 80 ms round trip |
| Large flake | 192 small NixOS machines in `hydraJobs.machines` with the task wildcard `hydraJobs.**`. The machines each need their own module evaluation. Only a small part of the work is common to all of them. |
| Nixpkgs flake | `hydraJobs.perl` and `hydraJobs.python` come from nixpkgs. One worker can evaluate them once, with no split check. The evaluations in this flake have more than 10,000 entry points. |
| Small flake | The e2e hello flake |

- Package sets like `hydraJobs.python` don't run faster. Those packages mostly use the same Nix values. Every worker has to re-evaluate those values. The server can also write the results of one evaluation to the database, one transaction at a time. More workers don't make these writes any shorter. The planner keeps such flakes on one worker.
- A warm-up evaluation of a large flake on a single worker records a cost estimate. The warm-up doesn't run if the database already has a cost estimate for that flake.
- Server spans for each measured evaluation go into `spans-<task>-<N>.jsonl`. Worker spans go into `spans-<task>-<N>-<worker>.jsonl` for each active worker, including the eval subprocess. The log can print a table of span totals per process, ordered by total time.
- Names for all job phases appear in the log, for example `eval_flake` and `nar_push`.
- Measured rounds commit a changed comment, wipe the worker eval caches, collect garbage, then stop the surplus workers.
- End-to-end spans go from evaluation creation to the first status after evaluation (`Completed` or `Failed`). Benchmark tasks set `only_evaluate` and schedule no builds. Both timestamps come from the server database, from `evaluation.created_at` and the corresponding `phase_event` rows. Both have microsecond precision.
- The worker phase is the span from the first start to the last end of the `eval_flake` and `eval_derivations` phases across all jobs. `summary.txt`, `summary.json` and the HTML page show this second number next to end-to-end time, but the verdict does not use it.
- Statements come from `pg_stat_statements` calls of the `gradient` role, reset before each evaluation.

| Target | Check |
|---|---|
| Speedup rate (report only) | End-to-end time with 1 worker divided by end-to-end time with N workers. The target is at least 1 + 0.15 × (N - 1). |
| Split | Multiple jobs on multiple workers |
| Entry points | There are exactly 192 entry points in the large flake and 1 in the small flake. Both finish at `Completed`. There are more than 10,000 entry points in the nixpkgs flake. The final state of the nixpkgs flake is `Failed`. About 1200 broken or removed packages in nixpkgs throw errors. Package errors are the only allowed errors. |
| Small flake | One job with 4 workers up, end-to-end time at most 10% slower than standalone |

- ``summary.txt`` and the HTML page show a speedup below target. The test doesn't fail. A missing split or small flake check can make the test fail. That failure can only happen after ``summary.txt`` and ``evalbench-multinode.tar.gz`` exist.
- Set at least 20 CPUs on the builder. QEMU threads of each VM pin to separate cores. Fewer CPUs trigger an immediate test failure.
- The report check can run with `nix build .#checks.x86_64-linux.evalbench-multinode-report`.

### Local Runs

The app `evalbench-multinode-local` can start the same VMs outside the Nix sandbox and keep their disks between runs.

```sh
MULTINODE_EVAL_WORKER_COUNTS=1,4 MEASURE_SMALL_FLAKE_BENCHMARK=0 nix run .#evalbench-multinode-local
```

| Variable | Default | Effect |
|---|---|---|
| `MULTINODE_EVAL_WORKER_COUNTS` | `1,2,3,4` | Worker counts measured on the large flake |
| `MEASURE_SMALL_FLAKE_BENCHMARK` | `1` | `0` skips the small flake |
| `LOCAL_BENCHMARK_VM_STATE_DIR` | `/tmp/evalbench-multinode` | VM disks and driver sockets, kept between runs. Keep the path short, unix socket paths allow at most 108 bytes |
| `BENCHMARK_RESULT_DIRECTORY` | `<state>/results-<time>` | `summary.txt`, span files and the report |

- The second run reused the disk. It skipped the repository seed, the nixpkgs unpack on the workers and the warm-up.
- Local VMs keep a writable Nix store on the VM disk, not in RAM. The VMs also read their own store image with only their closure, not the whole host store, as in the sandbox. These form the only differences from sandboxed builds.
- Remove the state directory to get a fresh setup.
- Summary lines list only elapsed time when `1` is absent from `MULTINODE_EVAL_WORKER_COUNTS`. They don't check the speedup target.
- Arguments after `--` go to `nixos-test-driver` (for example: `--interactive`).

## Report

The `gradient-evalbench-inspector` tool turn a bundle into a single self-contained HTML page. Each chart can also appear as a standalone SVG next to that page. The benchmark itself place its bundle in the `result/report/` directory. A downloaded bundle work with the same tool.

```sh
nix run .#gradient-evalbench-inspector -- evalbench.tar.gz -o report
xdg-open report/index.html
```

- **All passes:** Mode, evaluated seconds, traced wall time, `evaluation_metric`, and span totals, shown side by side.
- **Assignment per pass:** The assignment path. Each step from the evaluate request down to the worker's `job` span, plus the wait before each step.
- **Jobs per pass:** Job phase totals, plus a phase Gantt chart for each assigned job.
- **Spans per pass:** A span timeline with one lane per process, a span flame graph folded by nesting, and span totals.
- **Database per pass:** The `pg_stat_statements` view, `auto_explain` statements ranked by total plan time, and the slowest plans.
- **CPU per pass:** The perf flame graphs.
- Hover over any bar to see its details in a title tooltip.
- The page directory also hold a copy of `<run>/trace.json` for Perfetto.

## Bundle

| Path | Open with | Contents |
|---|---|---|
| `summary.txt`, `summary.json` | Any editor | Per pass: wall time, worker clock offset, `evaluation_metric`, spans ranked by total time |
| `<run>/trace.json` | [ui.perfetto.dev](https://ui.perfetto.dev) | Server, worker and eval subprocess on a single timeline |
| `<run>/trace/*.jsonl` | `jq` | Raw spans, one file per process |
| `<run>/proto.pcap` | Wireshark | Worker to server `/proto` traffic: round trips and frame sizes |
| `<run>/pg.pcap` | Wireshark (`pgsql` dissector) | Every statement the server sent, with latency |
| `<run>/pg/pg_stat_statements.json` | `jq` | Top 100 statements of the `gradient` role by total time, including planning time |
| `<run>/pg/wait_samples.json` | `jq` | State and wait event of busy `gradient` backends, sampled every 100 ms (clean passes) |
| `<run>/pg/job_phases.json` | `jq` | Job phases as reported by the worker (`dispatched_job_phase`) |
| `<run>/pg/auto_explain.log` | Any editor | `ANALYZE` plans for every statement, without per-node timing (instrumented passes) |
| `<run>/perf.data`, `<run>/flame.svg` | `perf report`, a browser | CPU profile of the server VM (instrumented passes) |
| `<run>/worker/perf.data`, `<run>/worker/flame.svg` | `perf report`, a browser | CPU profile of the worker VM, eval subprocess included |
| `<run>/worker/strace/worker.<pid>` | Any editor | Syscalls with timestamps and durations, one file per thread and child |
| `<run>/run.json` | `jq` | Evaluation id and the number of seconds until the evaluation left `EvaluatingDerivation` |

## Spans

Set `services.gradient.log.traceDir` and `services.gradient.worker.log.traceDir` in the [Configuration](../reference/configuration.md). With a trace directory in place, each process writes every closed `gradient*` span at level `debug` or higher as a single JSON line. The console log level does not change this output.

```json
{"name":"flush","target":"gradient_graph::writer","ts_us":1759140000123456,"dur_us":8123,"pid":812,"process":"server","fields":{"batches":2,"rows":100}}
```

| Process | Spans |
|---|---|
| `server` | `assign_queued_evals`, `send_assign_job_for_available_requested_job_kind`, `on_request_job`, `request_and_claim_assignment`, `claim_dispatch`, `send_credentials`, `assign_job`, `job_event` (`kind`, `combined_report_count`, `queue_wait_us`), `shard_queue_poll`, `handle_eval_result`, `record`, `flush`, `commit_one`, `transact_once`, `apply_batch` plus one span per batch step, the `advance_can_start` steps (`lock_seed_shared_builds`, `became_fetchable`, `seed_blocking_deps`, `promote`, `unpromote_ungated`, `emit_transition_effects`, `move_batch_need`), `after_commit`, `known_derivations`, `eval_stream_completed`, `on_upload_request`, `on_upload_admitted` (`already_stored`, `open_transfer`), `on_upload_chunk`, `on_upload_finished`, `upload_commit` (`place_upload`, `upload_graph_commit`) |
| `worker` | `job`, `fetch_repository` (`clone_and_checkout`, `run_input_update`, `fetch_inputs`, `missing_paths`), `evaluate_flake`, `evaluate_derivations`, `wave`, `parse_drv_wave`, `query_known_derivations`, `report_eval_result` |
| `eval` | `open`, `lock_flake`, `discover`, `plan_shards`, `resolve` (`attr`) |

- Subtract `flush` from `record` to get the time a batch spent waiting in the graph writer's mailbox.
- Values in `job_event.queue_wait_us` measure how long an accepted report waited in the queue of its job behind earlier reports from that job.
- A `job_event` span with `kind = eval_result` can apply the evaluation results of one job as a single batch of up to 5000 derivations. The evaluations for that job waited back-to-back. Use `combined_report_count` for the number of those reports and `queue_wait_us` for the wait time of the oldest report.
- All looks at the shard queue use `shard_queue_poll` outside the lane for job events. A request that waits for work has one span per look. A `job_event` span with `kind = finished_shard_report` can apply to the `Done` mark of shards that the worker reported.

## Clock Alignment

Server and worker run on separate VMs, so their clocks differ. `summarize.py` shifts the worker and eval subprocess spans onto the server clock.

- Upstream pairs: assign `combined_report_count` slots to each `job_event` of a job that has `kind = eval_result`. Pair the n-th `report_eval_result` of that job with the n-th slot. Store the receive time (start minus `queue_wait_us`) on the first slot of the span only. Other slots remain unpaired.
- Downstream pairs: the end of `assign_job` matched with the start of the worker's `job`.
- Offset: (minimum upstream delay - minimum downstream delay) / 2. The fastest message in each direction then carries the same delay.
- A pass without pairs in both directions will remain unaligned (`offset 0`, marked `unaligned`).
