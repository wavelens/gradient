# Whole-graph worker: building an evaluation as one scheduler job

Status: design v1. Only `backend/gradient-worker` changes; the server, the web UI and
the wire protocol stay as they are.

## What it is

A worker registered as a project's only build worker. The handshake, the flake fetch
and the evaluation are unchanged (the evaluator runs on the worker and reports every
derivation, so the server builds its DAG and the UI shows the evaluation). Only the
build executor changes: instead of asking a local nix-daemon to realise one derivation
per BuildJob, the worker realises the evaluation's whole graph as ONE job of an
external scheduler per (evaluation, system) and maps that job's per-derivation
progress back onto the server's per-derivation BuildJobs.

The scheduler is reached through a Nix store URI (`nsh://` for the nix-scheduler-hook
plugin; `ssh-ng://<host>` for a plain remote nix-daemon, which the e2e test uses).

## Constraints

- Whole-graph only: never the build-hook path that submits one scheduler job per
  derivation.
- Real outputs: every built output is copied into the worker's store and uploaded to
  the project cache through the existing compress/upload path.
- Builds are reported as Building when they actually start on the node, with the
  node's build log forwarded.
- The machinery the worker no longer needs is removed instead of left as dead paths:
  local nix-daemon realise, input prefetch and server-pushed inputs, the locally-built
  self-heal, gc roots, cache gc.
- Verified with Gradient's own e2e NixOS test (nix/tests/gradient/e2e): the code path
  is identical with `store_uri = ssh-ng://<builder VM>` (plain nix-daemon) instead of
  `nsh://`, so the e2e topology needs no scheduler.

## Scheduler facts the design rests on (nix-scheduler-hook, whole-graph mode)

- `nix build --store nsh:// <installables>`: the builder loops over the requested
  derivations; EACH request is one scheduler job that realises that derivation plus
  its still-missing dependencies. So "one job per evaluation" = request ONE derivation
  whose inputs are all the evaluation's roots.
- `remote-building = true`: the job is a bare reservation; the client plans the graph
  (bulk probes per level), copies the input closures once and drives the node's daemon
  over ssh-ng, up to `node-max-jobs` derivations at a time (default: the node's nproc).
- Keep-going: the graph scheduler finishes every buildable node, rethrows the FIRST
  failure at the end and prints the later ones. Derivations whose dependency failed
  are never started.
- Signals on the client's logger (visible with `--log-format internal-json`):
  - graph activity: `building N derivations on '<host>', up to M at a time (...)`
    with progress(done, total, running);
  - per derivation, a child activity (lvlTalkative, actUnknown):
    `building '/nix/store/<hash>-<name>.drv' on '<host>'`; its build-log lines are
    `result` events (resBuildLogLine) on that activity; `stop` = done;
  - failure: `build of '<drv>' on '<host>' failed: <message>` (BuildError).
- Outputs stay in the node's store; a temporary root keeps them alive until the job's
  copy-back, which copies ONLY the requested outputs. Everything else must be pulled
  while the job is still running.

## Design

1. Jobs and grouping. BuildJobs arrive one per derivation (`BuildSpec { build_id,
   drv_path, kind, outputs, drv_bytes, missing_drv_files, ... }`). Kind `Substitute`
   and `Download` keep the existing code (no daemon build involved). Kind `Build` goes
   to the graph manager. The worker accepts every AssignJob at once and advertises
   `max_concurrent_builds` in the hundreds; a BuildJob is "waiting for the graph job"
   until its derivation starts on the node.
2. Graph manager (new module `executor/graph.rs`). Per (evaluation, system) one graph
   job. The worker ran the evaluation itself, so it knows every derivation of it;
   BuildJobs whose drv belongs to a known evaluation attach to that evaluation's graph
   job; unknown derivations (worker restart, server re-dispatch) are collected over a
   short window (`batch_window_secs`, default 5) into an ad-hoc group. A graph job =
   - an aggregate derivation `whole-graph-<group>` (system = the group's system, a
     builder that only creates `$out`, inputs = every Build-kind derivation of the
     group, written with `nix derivation add` into the worker's store), then
   - ONE `nix build --store <store_uri> --eval-store auto --log-format internal-json
     --option remote-building true [--option node-max-jobs N] <agg>.drv^out` driven as
     a child process; its stderr is the event stream.
   Derivations the group needs but the server has not (yet) assigned are built anyway
   (they are in the graph); when their BuildJob arrives later it is answered from the
   manager's state (already building / already realised / failed).
3. Signal mapping (internal-json parser, unit-tested):
   - child activity start `building '<drv>' on '<host>'` -> `report_stage(Build)`,
     `JobPhase::Build` for that BuildJob, remember `<host>`;
   - build-log results on that activity -> `LogChunk` via the existing rate-limited
     log forwarding;
   - activity stop with no failure -> realised -> copy-back (4);
   - `build of '<drv>' on '<host>' failed: <msg>` -> `JobFailed` with the existing
     `classify_build_error(msg)` kind and the message; the last lines of that
     derivation's log stay attached;
   - graph job exit: every group member not started = `JobFailed` (dependency
     failed); a nix/ssh/scheduler error with no derivation = transient failure of
     the whole group (every pending member fails transient; the server retries).
4. Copy-back and upload. On realised: `nix copy --from ssh-ng://<ssh_user>@<host>
   --no-check-sigs <output paths>` into the worker's local store (bounded
   concurrency, `copy_concurrency`), then the existing path: output discovery from
   the .drv, `report_build_output`, `compress::push_outputs` (UploadRequest /
   UploadChunk / UploadOutputs to the project cache), `JobCompleted`. After the
   upload the copied paths are deleted from the worker store (`nix store delete`):
   the worker store is scratch; there are no gc roots and no cache gc.
5. Removed from the worker: `executor/build.rs` daemon realise
   (`build_derivation`/`realize`/`drain_build_logs`), `proto/prefetch.rs` and the
   Prefetch phase, server-pushed inputs (NarPush/NarBatch handling, the local-store
   bloom-filter sender; the capabilities tell the server the worker holds no inputs
   and needs none), `locally_built_unuploaded_derivations` (self-heal),
   `nix/gcroots.rs` + the gcroots config, the `nix_daemon` config group, build
   cgroup/metrics, the `exec` feature (off by default). Evaluation, eval cache,
   substitute and download executors, compress/upload stay.
6. Config, new group `nsh`: `store_uri` (default `nsh://`), `nix_bin`, `ssh_user`,
   `remote_building` (true), `node_max_jobs` (0 = node nproc), `extra_nix_args`,
   `batch_window_secs` (5), `copy_concurrency` (8), `delete_after_upload` (true).
7. Deployment: one worker process with a scratch store, the scheduler-capable nix
   (the plugin loaded through `plugin-files`) as `nsh.nix_bin`, ssh access to the
   build nodes for the copy-back, and the usual worker identity and token.

## Verification

1. Unit: the internal-json parser (start/result/stop/failure, interleaved
   derivations), grouping (known evaluation / ad-hoc window), failure mapping.
2. e2e: `nix/tests/gradient/e2e` with this worker and `store_uri = ssh-ng://builder2`
   (a plain nix-daemon VM): the existing assertions on stages, phases and cache
   contents must pass unchanged.

## Trade-offs

No builds start before the evaluation finishes (the graph job needs the roots).
Every output travels node -> worker -> server once. A node failure fails the whole
group (the server retries each derivation; the next graph job substitutes what the
cache already has).

## Scheduler client packaging

nix-scheduler-hook is a Nix plugin (`nsh.so`, loaded with `plugin-files`) plus a
configuration file for the cluster. `nsh.nix_bin` names a nix with that plugin loaded
for the graph job and the copy-back, while the worker's own store operations keep
using Gradient's nix-daemon client as before.
