<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Tests

Test structure and the patterns new tests follow. The source tree is the catalogue of individual tests, and per-test lists fall behind the code.

## Layers

| Layer | Location | Coverage |
|---|---|---|
| Backend unit | `#[cfg(test)] mod tests` next to the code | Pure logic with no I/O |
| Backend integration | `backend/gradient-*/tests/*.rs` | Real router and handlers on top of a mocked database |
| Shape tests | `backend/gradient-graph/src/cases/`, `backend/gradient-scheduler/src/cases/` | Graph writer and scheduler on a real Postgres 19 database ([Shape Tests](#shape-tests)) |
| Property tests | `proptest` next to the code it covers, `backend/gradient-scheduler/src/cases/scheduler_action_sequence_property_tests.rs` | Codec, attribute patterns, permission masks, polling jitter and random action sequences on the scheduler with its invariant checks |
| Test support | `backend/gradient-fixtures/`, `backend/gradient-test-support/` | Test database, shape builder, fakes and fixtures for all suites ([Test Support](#test-support)) |
| CLI | `cli/tests/*.rs` | The `gradient` binary against a stubbed HTTP server |
| Frontend | `frontend/src/**/*.spec.ts` | Components and services under vitest |
| Frontend browser | `frontend/playwright-tests/*.spec.ts`, `nix/tests/gradient/web_ui_browser/` | User flows in Chromium against the packaged frontend and a real server |
| Report inspector | `nix/tools/report-inspector/tests/` | Inspector commands on a report fixture built during the test |
| NixOS VM | `nix/tests/gradient/<name>/`, `nix/tests/harness/` | A booted machine with the packaged server, or a module against a scripted API |
| API conformance | `nix/tests/gradient/openapi-response-check/` | Schemathesis requests generated from `docs/gradient-api.yaml` against a booted server, checked against the documented status codes, content types and response schemas |
| SQL plan check | `backend/src/sql_gate/`, started by the e2e VM test | The plan of every registered statement at production scale |
| Mock daemon | `backend/gradient-daemon/`, `nix/tests/store-spec/`, `nix/tests/gradient/scheduler/`, `nix/tests/gradient/cluster/` | Scheduler and workers against a scripted Nix store |
| Eval benchmark | `nix/tests/bench/evalbench/`, on request | Evaluation speed per stage, with a capture bundle per round ([Eval Benchmark](eval-benchmark.md)) |
| Scheduler speed check | `backend/src/scheduler_speed_test/`, `nix/tests/bench/scheduler_speed_check/` | Database transactions, SQL statements, graph writer messages and worker protocol frames per build for 20,000 simulated builds, checked against limits ([Scheduler Speed Check](#scheduler-speed-check)) |

- Put tests for public entry points (an HTTP route, a CLI call) in a crate's `tests/` directory. Keep all other tests in a `#[cfg(test)]` module next to the code.
- Build the inspector fixture at test time. Committed `.db` binaries drift from the schema.

## Running

| Command | Checks |
|---|---|
| `nix flake check` | All checks listed below |
| `nix build .#checks.x86_64-linux.unittest` | Backend tests (nextest, followed by doc tests and the [scheduler speed check](#scheduler-speed-check)) against a disposable Postgres 19 |
| `nix build .#checks.x86_64-linux.cli-unittest` | Tests of the CLI and the connector |
| `nix build .#checks.x86_64-linux.frontend-unittest` | Frontend tests |
| `nix build .#checks.x86_64-linux.gradient-<name>` | A single VM test |
| `nix build .#checks.x86_64-linux.gradient-openapi-response-check` | Schemathesis run against the API, about 13 minutes at the server rate limit of 5 requests per second |
| `nix build .#gradient-evalbench` | The eval benchmark, kept outside `nix flake check` |
| `pnpm -C frontend exec ng test --watch=false` | Frontend tests |
| `pnpm -C frontend run test:browser` | Run browser tests for the frontend against `GRADIENT_WEB_UI_BASE_URL` from the dev shell (default `http://localhost:4200`). Sign in as `stateadmin` and `statemember`. Both accounts come from the state of the `api` VM test |

!!! warning
    A full `cargo test` or `cargo nextest` run over the backend workspace can exhaust the memory of a typical workstation. The Nix checks are the supported path.

- The cargo suites exist as checks and not as the packages' check phase. `nix build .#gradient` can only build the binary.
- Backend tests fail without `nix`, a writable Nix store, `virtiofsd` or `mkfs.ext4`. The dev shell and the `unittest` check provide the tools.
- The `[profile.test]` profile compiles tests unoptimised and without the full DWARF of a released binary. Dependencies remain optimised through `[profile.dev.package."*"]`.
- Each folder under `nix/tests/gradient/` becomes a check named `gradient-<folder>`, with no extra wiring required.
- VM tests write NARs to local disk. S3 storage has no VM test.

## Scheduler Speed Check

The ignored tests in `scheduler_speed_test` follow the documentation tests under the `unittest` check.

- Main test: synthetic evaluation of 20,000 derivations and a report to a live server. 16 simulated workers with 128 slots each do the builds.
- Graph: strict chain of 200 derivations like the nixpkgs bootstrap, then 19,800 derivations across 20 wide levels of equal width. Each wide derivation can depend on the last chain derivation and up to 5 derivations at lower levels. Input closures range from hundreds to thousands of derivations.
- **Size and Deadline:** Use `SPEED_TEST_DERIVATIONS` to set the derivation count (default 20,000). Use `SPEED_TEST_DEADLINE_SECS` to set the deadline in seconds (default 900). Other sizes keep the chain of 200 derivations and the 20 wide levels.
- Build time: 100 ms for each simulated build, from input arrival to completion report.
- Statistics: The server can ANALYZE hot tables on its own and check every 5 seconds. ANALYZE can run only if rows (inserted, updated, deleted) that changed since the last ANALYZE exceed the larger of 1,000 and the analyzed row count. The harness can subtract these statements, their transactions and the run time from the count and treat them the same as its own status polling. `analyze_count` in `measurements.json` can store the number of ANALYZE executions.
- Distance from optimal: wall time of each phase against wall time of a server with no delay. Optimal time can add one build time for each graph level. A level above 2,048 slots can need more rounds.
- Phase boundary: chain phase from first build assignment to first assignment of a wide-level build. Startup: time from evaluation claim to first build assignment. Report lines show startup as a separate line outside the chain phase.
- Report values: efficiency (optimal divided by measured), server overhead for each chain step, and builds per second in the wide phase.
- `write_report.py`: each count divided by the number of builds and compared to the limits in `baseline.json`.
- `spread_per_build` in `baseline.json`: smallest and largest count of earlier runs. A limit can be at most 1.5 times the largest count. Update both values together after an intended change.
- Failure: a count above its limit, or a wall time above 3x `reference_wall_ms`.
- No wall-time check while `reference_wall_ms` is `null`.
- Dispatch to busy workers: second ignored test `measure_dispatch_to_busy_workers`. 32 simulated workers with 4 slots each form the test setup. Active jobs each add 50% to the CPU usage that workers report. Two jobs saturate a worker. The simulated workers report CPU every 10 seconds. That interval is the heartbeat interval of a real worker. Old CPU reports come back in this test. Those reports block a freed slot until the next report. Start with a single chain build. All wide builds then become ready at once.
- Busy worker size: `SPEED_TEST_WORKERS` and `SPEED_TEST_SLOTS_PER_WORKER` set workers and slots in both tests (default: 16 x 128 in the main test, 32 x 4 here). Use `SPEED_TEST_BUSY_DERIVATIONS` to set the number of derivations. The default can keep the wide phase busy at half the optimal rate. The wide phase can stay busy for at least 3 CPU report intervals. At least 1,000 builds wait in the queue. Use `SPEED_TEST_CPU_PERCENT_PER_BUILD` to set CPU usage that each running job can add to the simulated worker report (default: 0 in the main test, 50 here). Simulated builds wait for the server to check all builds against the upstream cache. The test can then measure dispatch only.
- Busy worker output: `busy_workers_dispatch.json` in `SPEED_TEST_JSON_DIR`. The fields give the time from a freed slot on the same worker to the next assignment (median, 95th percentile, max, count). They give ready to dispatched time, steady build per second and wall time of the wide phase against the optimum. They also give time of a dispatch step and busy time of the scheduler. `write_report.py` can add the section Dispatch to Busy Workers to `index.html` and one line to `summary.txt`. Limits don't apply yet.
- The ignored tests share Postgres statistics and CPU. Nextest can run them one after the other with `--test-threads 1`.

| Output file | Content |
|---|---|
| `summary.txt` | One line per count with its limit, the distance from optimal per phase, a table of milliseconds per build for each phase and the verdict |
| `summary.json` | Counts per build, wall time, distance from optimal and failures |
| `report/index.html` | Graph statistics, distance from optimal, count table, phase timeline and the slowest statements |
| `scheduler-speed.tar.gz` | All files above in one bundle |

CI build pages use `nix-support/hydra-build-products` to show these files.

Start a Postgres server with `shared_preload_libraries = 'pg_stat_statements'` and `autovacuum = off` for local runs. Autovacuum workers commit transactions in the test databases and distort the transaction count. Run these commands from `backend/`.

```sh
psql -c 'CREATE EXTENSION IF NOT EXISTS pg_stat_statements'   # once, as a superuser
psql -c 'SELECT pg_stat_statements_reset()'                   # before each run, as a superuser
SPEED_TEST_JSON_DIR=$PWD/target/scheduler-speed cargo nextest run -p gradient-server --run-ignored only \
  --test-threads 1 -E 'package(gradient-server) & test(/^scheduler_speed_test::/)'
python3 ../nix/tests/bench/scheduler_speed_check/write_report.py target/scheduler-speed/measurements.json \
  ../nix/tests/bench/scheduler_speed_check/baseline.json target/scheduler-speed/out
```

### Measurement Fields

Test runs write `measurements.json` to `SPEED_TEST_JSON_DIR`. These groups also go into the file, beyond totals such as `wall_ms` and `analyze_count`.

| Field | Content |
|---|---|
| `counts` | Transactions, statements, graph writer messages and transactions, retried writer transactions (`retried_writer_transactions`), writer savepoints (`writer_savepoint_count`) and WebSocket frames in both directions |
| `phase_measurements` | Per phase (`startup`, `chain`, `wide`): wall time, builds per second, graph writer and scheduler timings, SQL time and statement count |
| `latency_percentiles` | Median, 95th percentile and maximum for the time between chain builds, for chain builds before the last record transaction, for dependency finish until the build can start and for start until dispatch |
| `transaction_measurements` | Graph writer time, count and longest duration of record transactions and the end of the last record transaction |
| `unblock_measurements` | Parent count of the derivation with the most parents, the unblock transactions and the time until its last parent could start and rows with `last_unblocked_parent_id` still set at the end |
| `top_statements`, `all_statements` | Calls, time, rows and buffer hits per statement from `pg_stat_statements` |
| `max_builds_in_progress` | Peak count of builds in progress at the same time |
| `cache_queries` | The fields for each query type (`direct_inputs`, `input_closure`) are query count, path count, paths in answered queries, detected paths, failed queries and latency percentiles. Simulated builds send these cache queries during a scheduler run. A build can request outputs of direct inputs. One build in 16 can also request outputs for the whole input closure, up to 1,000 paths. Failed queries appear in the report, but they don't fail the check. Missed paths in answered queries cause the check to fail. |
| `max_cache_queries_in_flight` | Peak count of cache queries that waited for an answer at the same time |
| `heap_memory` | Heap bytes of the server before the run, sampled peak during the run and the increase per derivation. The count allocator can count allocations on server threads only, so simulated workers and the test harness fall outside that number |
| `upstream_cache` | Number of requests to the fake upstream cache, and the number that waited 2 seconds. The fake cache and cache.nixos.org both advertise `WantMassQuery: 1`. All paths receive a 404 after 100-200 ms. About 1 in 100 requests receive a response after 2 seconds |

### Size Comparison

Run `compare_speed_runs.py` to compare a 2,000-derivation run against a 20,000-derivation run with the scaling limits in `scheduler_scaling_limits.json`.

- **Output:** one line per limit, in the format `<target> <PASS|FAIL> <value> <limit> <label>`. FAILs set exit code 1. A run outside the test profile can print line `a SKIP (profile <name>)`, because target `a` can apply only to the CI run.
- **Targets:**
  - `a`: total elapsed time of the CI run
  - `b1`, `b2`: build count per second in the wide phase and milliseconds per build for the graph writer, admission pass and scheduler actor
  - `c1` to `c3`: increase in these values from 2,000 to 20,000 derivations and time for a dispatch session per build
  - `c4`: increase in buffer hits in Postgres per call for a statement at 1% or more of statement time. Statements that exist only in the 20,000 run fail above 1,000 hits per call.
  - `d1`: duration of the timer pass. Use `pass_ms_by_part` with the `timer.<step>` label to time each step in the pass. The report page can list them from slowest to fastest.
  - `e1`, `e2`: recording of evaluation results
  - `f`: chain efficiency
  - `g`: Increase in server heap per derivation in the larger run, up to 3 KB
- **Ratio Limit:** the value for the 20,000 run divided by the value for the 2,000 run. Ratios closer to 1 point to a flat cost per build across evaluation sizes.
- **Run Noise:** wide builds per second can differ by 6% between runs of one size. The longest record transaction can differ by 50%. Compare the median of three runs per size for a value close to its limit.
- **Cargo Profile `speed-run-test`:** a test profile with `opt-level = 2`. Local size comparison: an extra `--cargo-profile speed-run-test`. CI check with the test profile. SQL time: the same in both profiles. CPU time in Rust: different.

```sh
for n in 2000 20000; do
  psql -c 'SELECT pg_stat_statements_reset()'
  SPEED_TEST_DERIVATIONS=$n SPEED_TEST_JSON_DIR=$PWD/target/scheduler-speed/n$n cargo nextest run -p gradient-server \
    --cargo-profile speed-run-test --run-ignored only -E 'package(gradient-server) & test(/measure_full_scheduler_speed/)'
done
python3 ../nix/tests/bench/scheduler_speed_check/compare_speed_runs.py target/scheduler-speed/n2000/measurements.json \
  target/scheduler-speed/n20000/measurements.json ../nix/tests/bench/scheduler_speed_check/scheduler_scaling_limits.json
```

## Shape Tests

Tests cover the graph writer and the scheduler against a real Postgres 19 database. Each test declares its rows as a shape. The real graph writer and scheduler then work on those rows, and assertions on every table follow each step.

```mermaid
flowchart LR
    shape["Shape builder"] --> db["Test database"]
    db --> graphcase["Graph Case"]
    db --> schedcase["SchedulerCase"]
```

### Test Database

`TestDatabase` (`backend/gradient-fixtures/src/database.rs`) can create a fresh database per test.

| Aspect | Behavior |
|---|---|
| Server | `PGHOST`, `PGUSER` and `PGDATABASE`. The role must hold the `CREATEDB` attribute |
| Template | Every migration applied to `gradient_template` by the first test on a server, under an advisory lock |
| Clone | A `test_<uuid>` database per test, created with `CREATE DATABASE ... TEMPLATE gradient_template` |
| Cleanup | `finish()` with `DROP DATABASE ... WITH (FORCE)`. Tests without `finish()` panic on drop |
| Failure | Failing tests leave the database behind for inspection and print the name |
| Readers | `rows::<E>()`, `find::<E>(id)`, `shared_build(path)`, `attempts(path)`, `output_of(path, name)` and more |

The `unittest` check can bring up Postgres 19 through `postgresqlTestHook`, with `fsync = off`, autovacuum off, 500 connections and the `pg_stat_statements` extension.

### Shape Builder

Shapes (`backend/gradient-fixtures/src/shape/`) declare the rows of a test as a chain of setters.

```rust
let seed = shape()
    .evaluation(e1)
    .evaluation_status(EvaluationStatus::Building)
    .derivation(A)
    .inputs_recorded()
    .entry_point("pkg.a")
    .job()
    .output(A_OUT)
    .build_status(BuildStatus::Queued);
```

- Each setter acts on the evaluation, derivation, cache or assignment named last.
- Every new evaluation receives a fresh project, task and commit. All projects share a single owner.
- `into_database()` can create the test database and insert the rows. `insert_into(connection)` can add a second shape to a running test.
- `declared_statuses()` can list the declared build statuses. Once the seed has settled, the case layers assert those statuses.
- Scheduler setters (`shape/scheduling.rs`) add triggers, clusters, eval assignments, metrics, upstream caches and worker registrations.

### Case Layers

Case layers start the real component on a shape. Tests read like the case steps, with assertions after each step.

| Layer | Location | Start | Per step | End |
|---|---|---|---|---|
| Graph `Case` | `gradient-graph/src/cases/mod.rs` | Seed settled, graph writer spawned, zero drift | Graph operations, `zero_drift(after)` | `finish()`: writer stopped, zero drift, database dropped |
| `SchedulerCase` | `gradient-scheduler/src/cases/mod.rs` | Seed settled, graph writer and scheduler core spawned, zero drift | Worker sessions, passes, admin calls, `check(after)` | `finish()`: core and writer stopped, invariants checked, database dropped |

- Zero drift means an empty report from the [consistency check](scheduler/repair-pass.md#consistency-check).
- Files of `SchedulerCase`: `session.rs` for worker sessions, `control.rs` for passes and admin calls, `readers.rs` for rows and core state.
- `second_instance()` can start a second scheduler with its own memory, core and graph writer on the same database.
- `start_with(shape, config)` can change the runtime config before the start.
- `signals(worker)` can drain the signals of a worker since the last call.
- `aliases.rs` can wrap production names with banned words.
- External services are local doubles in `outside.rs`: a temporary Git repository and an upstream cache over HTTP.

`check(after)` can wait for detached tasks, expect zero drift and assert the invariants below. Failure messages name the invariant and the step.

| Id | Invariant |
|---|---|
| S1 | A single open row per job |
| S2 | Open rows without an outcome. Closed rows stay closed |
| S6 | No open row of a disconnected worker |
| S7 | No open row of a connected worker dispatched before the start |
| S8 | Open build rows within the build slots of a worker |
| S11 | A single core list per job key (pending, active, cluster book) |
| S12 | No pending job with an open row. Rows of workers on another instance stay out |
| S14 | A single running attempt per shared build |
| S18 | Evaluation statuses along allowed transitions, also with more than a single move per step |
| S19 | A waiting reason only on `Waiting` evaluations |
| S20 | A single active evaluation per task, concurrent evaluations aside |
| S21 | A single open attempt per cluster |
| S22 | No open row of a closed cluster attempt |
| S23 | A started attempt per running cluster, with a row per member |
| S24 | A single open row per attempt and worker. Pinned members stay on the pinned worker |
| S27 | A single undelivered firing per trigger key |
| S28 | `last_fired_at` moving forward only, after a delivered firing |

**Conventions**

- Test names start with the case id: `c01_a_won_claim_opens_the_row_and_leaves_the_build_queued_until_the_start`.
- Assertion messages name the step: `"after 2: sb(A).status"`.
- Row assertions go first, then signals, then `case.check("step 2")`.
- Second instances finish first: `second.finish()`, then `case.finish()`.

## Test Support

Shared test code lives in two crates. Place new helpers there instead of inside individual test files.

| Crate | Module | Contents |
|---|---|---|
| `gradient-fixtures` | `database.rs`, `shape/` | Test database plus a shape builder |
| | `rows/`, `ids.rs` | Entity models with stable IDs (`project()`, `user()`, `task()`, ...) |
| | `mock.rs` | `MockDatabase` helpers for suites that still use a mocked database |
| `gradient-test-support` | `fakes/` | In-memory doubles such as `FakeDrvReader`, `FakeWorkerStore`, `RecordingJobReporter` |
| | `fakes/store_fixture.rs` | `StoreFixture`: a real 951-derivation `hello` closure from `backend/test-store/` |
| | `state.rs` | `TestState` and `test_state()`: a wired `ServerState` |
| | `web.rs` | `make_test_server()`, `make_token()`, `signed_in()` for authenticated requests |
| | `cli.rs`, `log_storage.rs`, `cache_fixture.rs` | `test_cli()`, log storage doubles, populated cache states |

The common items and the scripted protocol peers (`MockProtoServer`, `ProtoPeer`) come in through `use gradient_test_support::prelude::*`.

## Patterns

### Scope

- **Test what we wrote.** Tests asserting that serde serialised a field, or that SeaORM returned the handed row, only check a dependency. Tests without effect on our confidence stay out.
- **Fakes, not a mock framework.** Calls into nix, git, the filesystem or the network go through a trait. Fakes implement the trait and log each call. Tests can then assert the sequence of effects.
- **Fakes for a single algorithm stay local.** Some traits only lift a single algorithm out of its I/O (`UpstreamIo` in the substitute executor of the worker). The fakes of such traits stay in the tests of that module.
- **Actors with side effects sit behind small traits.** The `gradient-effects` actor can take `PendingDeliveryStore` and `Handoff` as inputs. The actor's one promise is at most the worker count in flight, with one pass per burst of wakes. In-memory fakes are asserting this promise with no database and no clock.
- **Closure logic outside the shape tests must use `StoreFixture`**, a genuine derivation graph instead of a hand-built three-node tree.

### VM Tests

- **Modules under test get a scripted API.** Some modules only consume the HTTP API (`gradient-client/deploy.nix`). Tests of such modules talk to a stdlib-only stub, steered through the `/control` endpoint.
- The stub's `/control` endpoint can swap the scripted state. The VM needs no Postgres and no builder.
- **Assert on the database's own accounting.** The e2e test can check plan shapes (`EXPLAIN`: nested loop, no merge join). The test can also bill the round through `pg_stat_statements`. Thresholds stay loose (pathology detectors on a slow VM). The top statements appear in the output.
- **Two database sessions prove a lock.** The setup can use two FIFO-fed `psql` sessions from a single script. A third connection can poll `pg_stat_activity` for `wait_event_type = 'Lock'` rows. The test can play the same interleaving twice, with and without the lock, and assert the contrast.
    - Waits have a bound. Failures print a `pg_stat_activity` dump.
    - Every exit path can tear down both backends. Locks apply to synthetic rows only.
    - Rows offered by no fixture go into a phase-owned schema: `CREATE TABLE <schema>.<t> (LIKE public.<t> INCLUDING DEFAULTS INCLUDING INDEXES)` plus `SET search_path = <schema>, public`.
    - Statements stem from `gradient-sql-gate --print <NAME>`, not from a pasted copy. Pasted copies still pass after a code change.

### SQL Plan Check

Hand-written statements go through `gradient_db::sql!` with parameter kinds and tier. `backend/clippy.toml` can forbid every other way of building a `Statement` value. The last phase of the e2e test can amplify the database to production scale and then start `gradient-sql-gate`. The check can pick real parameters and explain each statement in a rolled-back transaction.

| Tier | Scope | Extra |
|---|---|---|
| `Hot` | Default | |
| `Bulk` | Cost following a working set: dashboards, metric scrapes, batches over id arrays, the build assigner's ranking | |
| `Walk` | Recursive closure walks | Asserting the `OFFSET 0` fence in the recursive term |
| `Sweep` | Timer-driven work allowed to scan | |

- **Failures:** A sequential scan of a large relation throwing most of its read away. A buffer or amplification budget overrun. A per-row rescan. A disk spill. A statement cancelled after the statement timeout of 30 seconds.
- **Exceptions:** Aggregates, statements returning nothing and batches each have their own rule.
- **No wall-clock budgets:** CI runners are slow and busy with other jobs.
- **Unmeasured statements** land in the report instead of the pass list. Two or more make the phase fail. One of them is `ANALYZE_TABLES`, a `DO` block that PostgreSQL can't EXPLAIN. New tables need rows in the test before the check.
- **Tables filled only by users** (stars) get rows through the real API before the check. Values differing per round (commit hash prefixes) are parameter kinds with random draws.
- **Draws are ordered**, not in heap order. Kinds other than the evaluation take the oldest rows by id.
- **The evaluation is a copy** of the evaluation naming the most shared builds. That copy is the worst case for evaluation statements.
- **The copy is newer than the statistics.** The check can write the copy after the last ANALYZE, like a new evaluation in production. The planner can then estimate the copy from the evaluations outside the most common values. A plain VACUUM after the copy can mark its pages all-visible and leave the statistics as they were.

### CLI and Lints

- **CLI tests drive the real binary.** The `assert_cmd` crate can run `gradient` with `HOME` and `XDG_CONFIG_HOME` in a `TempDir` with a seeded `config.toml` file. The `wiremock` crate can stand in for the server.
- **`unwrap` only with a reason.** Both workspaces deny `clippy::unwrap_used` calls. Test scaffolding can opt out per file with the attribute below.

```rust
#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]
```

- Bare `#[allow(unused)]`, `#[allow(dead_code)]` and `#[allow(unused_imports)]` fail CI everywhere, tests included.

## Mock Daemon

The `gradient-scheduler` and `gradient-cluster` suites drive the real server and workers. To test without that, `gradient-daemon serve --backend mock` can replace the `nix-daemon` of each worker on the stock socket. Both suites share the server node (`scheduler/server.nix`) and the script helpers (`scheduler/helpers.py`). Enable the `mock` feature of `backend/gradient-daemon` to add the binary to the `daemon` output of the `gradient` package.

| Aspect | Behavior |
|---|---|
| Store spec | A plain attrset: `derivations.<id>` with `deps`, `outputs.<o>.references` (`"<node>.<output>"`), `build.outcome` (`success`, `fail`, `hang`), `present.workers`, `present.cache`, `sameAs` (a twin: another `.drv` with the same name, output paths and FOD content). Defaults and invariants in `nix/tests/store-spec/default.nix`. Presets `chain n`, `diamond`, `fanOut n`, `wide depth width` |
| Paths | `derivations.nix` will feed both the published flake and the daemon config. The `store-spec` check can assert that drv and output paths agree |
| Downloads | `download = true` will turn a node into a real `<nix/fetchurl.nix>` call with an SRI hash. The server node will host its content under `/downloads/` and a worker can fetch it without the mock daemon |
| Presence | `present.workers` is seeded at boot. `present.cache` will become a signed file cache used as upstream cache |
| Timing | Seeded lognormal delays (median 40 ms). `GRADIENT_DAEMON_SEED` can replay a round |
| Violations | A build with a missing input, a rebuild of a valid output, an unknown derivation, an unmodelled op. Every phase must end with `violations == []` |
| Control | `gradient-daemon ctl` with the query commands `journal`, `builds`, `latency`, `violations` and `running` and the steering commands `seed`, `forget`, `outcome` and `release` |
| Latency | Each phase will append to `latency.jsonl` the spreads from can-start to assignment and of builds, the critical path and the overhead factor |

As in Nix, every reference points inside the runtime closure of the requested inputs.

**Production replay:** `gradient-report <report.db> store-spec -o spec.nix` can turn a report into a store spec with edges, references, sizes and scaled durations. Pass `--allow-failed` to replay failures. Pass `--anonymize` to rename packages to `n0`, `n1`, ...

## Topologies

The scheduler and e2e suites are `mk.nix { self, pkgs, topology }`. Both suites take `nix/tests/harness/topologies/direct.nix` as the topology in `default.nix`. The flake can export both as `lib.tests.{scheduler,e2e} { system, topology }` for other repositories.

- A topology is `{ pkgs, lib, workers, token, ... }: { nodes, upstreamPeers, upstreamUrls?, workerNodes, provides, pythonPrelude }`.
- The optional `upstreamUrls` attribute can map each upstream peer dialed from the server to its URL.
- The `server` node (e2e also `client`) and each worker's role belong to the suite.
- The way workers reach the server and the IDs registered by the server belong to the topology.
- Assertions on the contract in `nix/tests/harness/contract.nix` (`lib.tests.contract`) take place at evaluation. The `test-topologies` check in `check.nix` can pin the direct topology.
- Scripts use the prelude, never a hardcoded unit or ID: `WORKER_NODES`, `wait_workers_ready()`, `fleet_units()`, `requires(what, *tags)`.
- Some assertions need the server to see each worker directly. These go under `requires(..., "distinct-upstream-workers")`.
- `requires` conditions belong on the assertion, not the phase, when later phases need the state.
- Both suites run in the proxy repository over its `proxied` and `server-dials` topologies as `scheduler-proxied`, `e2e-proxied`, `scheduler-server-dials` and `e2e-server-dials`.

## Conventions

- Each contract lives in its own file, named after the contract: `cache_roles.rs`, `auth_middleware.rs` or `body_size_limit.rs`.
- Module doc comments describe the scope and the setup of the file. A suite built on a mocked database records the replayed query script there.
- Test names state the asserted behaviour, as in `a_refused_session_backs_off`.
- Regression tests start with a one-line comment: the defect plus the issue number.
