<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Evaluation Metrics

Evaluations produce metrics, collected the same way build jobs collect resource metrics. The Job Board's **Evals** tab shows these numbers. They also drive routing: evaluations that need a lot of RAM go to large machines.

```mermaid
flowchart LR
    sub[eval subprocess] -->|stats delta per request| worker[Worker]
    worker -->|EvalStats| server[Server]
    server --> tables[(evaluation_metric,<br/>evaluation_attr_cost,<br/>flake_output_node,<br/>eval_set_cost, eval_subtree_cost,<br/>eval_task_cost)]
    tables --> board[Job Board: Evals]
    tables --> rule[EstimatedTimeRule: p95 RAM per task]
```

## Tables

| Table | Contents |
|---|---|
| `evaluation_metric` | Per evaluation: thunks, function calls, primop calls, lookups, allocated bytes, peak GC heap and RSS (MB), `total_eval_ms`, `worker_id`, plus the phase columns `fetch_ms`, `eval_flake_ms`, `eval_drv_ms` |
| `evaluation_attr_cost` | Per attribute: thunks, function calls, wall clock and allocated bytes of resolving its derivation. The discovery walk of a request stays with its wildcard target |
| `flake_output_node` | The walked flake-output tree: `path`, `parent`, `name`, `kind`, `is_derivation`, `drv_path` |
| `eval_set_cost` | Per task and split attribute set: estimated startup cost (`startup_ms`), averaged peak RSS (`peak_rss_mb`), largest peak RSS (`max_peak_rss_mb`), sample count |
| `eval_subtree_cost` | Per task and subtree (one child of a split set): estimated attribute count, wall clock per attribute, sample count |
| `eval_task_cost` | Per task and worker count: latest 5 evaluation times (newest first, `recent_eval_ms`) plus split decision count since the last choice of this worker count (`evaluations_since_chosen`) |
| `eval_cost_report` | Per evaluation and job: the staged `EvalStats` totals, sets and subtrees, deleted after the merge |

- The Nix stats do not contain the phase columns.
- The phase columns hold the sum of the job timeline's `fetch`, `eval_flake` and `eval_derivations` spans. The server can compute them on the job's terminal message.
- The phase columns stay 0 when the worker vanished before reporting. Phase names appear on the [Job Board](../ui/job-board.md#job-inspection).
- Eval subprocesses measure every attribute they resolve. The resolver can add up these costs over all requests of an evaluation.
- `worker_id` is the session id of the first reporting worker, never a value from the report.
- Members of a [split evaluation](scheduler/clusters.md#split-evaluations) each send their own `EvalStats`. The server stages every report in `eval_cost_report`.
- The server can merge the staged reports once, at completion or failure of the evaluation. Counters add up, and peaks take the maximum.
- `evaluation_metric` has no row of the evaluation before that merge.
- `flake_output_node` records only the nodes visited by the discovery walk. Walks add no extra evaluation.
- The frontend can render the rows as a `nix flake show`-like tree.

## Cost Estimates

Three estimate tables predict the cost for each flake part and task. Paths persist across commits. Segment lists (`text[]`) hold those paths.

- Split sets hold the attribute path before the first wildcard of a listing call (`packages.*.*` -> `[packages]`).
- The merged report of an evaluation updates the rows of the task once, with a moving average. The new sample and the stored value each weigh half.
- Workers take startup samples from fresh eval subprocesses only. The attributes of a call add nothing to its walk time.
- Startup samples are the first walk time of a subprocess minus the median walk time of later calls of that set.
- Sets listed only by reused subprocesses keep their stored startup cost.
- Members of a split evaluation can report the same set. Merged sets keep the median startup sample and the largest peak RSS. Subtrees with one path add up.
- `max_peak_rss_mb`: the largest sample, not an average. Members of a split evaluation need this much free RAM on each worker.
- Rows of `eval_set_cost` and `eval_subtree_cost` without an update for 30 days disappear on the next report of the task.
- A split evaluation never changes the averages of known subtrees. New subtrees enter with their time divided by the growth of the total work. The largest peak RSS can still rise.
- `eval_task_cost` can keep the last five evaluation times per worker count for successful evaluations. Timings on the server span from dispatch or split creation to report merge. See [Split Forecast](scheduler/clusters.md#split-forecast).
- Failed evaluations on one worker update the set and subtree costs but store no time in `eval_task_cost`. Failed splits store the time until failure plus the time on one worker as slow time there.
- Evaluations with less than half the thunks of a recent evaluation with the same worker count store no time. Most of their results came from the cache.
- Tables take one statement per 1000 rows, never one per attribute.

## Repeated Results

- An evaluation can write one log line on success. That line can compare entry points with the previous evaluation of the same task.
- Entry points and the same wildcard in the previous evaluation are necessary for that line.
- The comparison timeout is 2 seconds. Comparisons that exceed 2 seconds write no log line.
- `same_as_previous` is the number of attributes with the same derivation in both evaluations.
- `same_result=true` means that every attribute had the same derivation as before. That evaluation computed nothing new.

## RAM Routing

`EstimatedTimeRule` (see [Scoring](scheduler/scoring.md)) can use a rolling per-task p95 of `peak_rss_mb` from the last 24 h. Predicted RAM above a worker's free memory can add the expected time of a repeated evaluation to the score. Tasks with heavy memory needs then go to workers with large free memory. The prediction can improve on its own with every finished evaluation, with no manual thresholds.

## Endpoints

| Endpoint | Response |
|---|---|
| `GET /api/v1/board/evals/expensive-by-resource?metric=...&window_days=N` | Project-scoped rankings of evaluations by `time`, `rss`, `heap`, `thunks`, `fncalls` or `alloc`. The `metric` parameter must match a closed list of values |
| `GET /api/v1/evals/{evaluation}/flake-graph` | The full flake-output tree for a single evaluation, produced by walking it |

## Overhead

- `GRADIENT_WORKER_EVAL_METRICS` controls capture. The default is `true`. Set it to `false` to skip the stats read entirely.
- Resolver requests with capture on cost one cumulative-counter read per worker. The metrics come from diffing those counters. No `--count-calls`-style instrumentation involved.
