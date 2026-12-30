<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Architecture

Four parts make up Gradient. These parts are a Rust server, a Rust worker, an Angular frontend and a Rust CLI. The database and the NAR store belong to the server. The server can talk to the Nix daemon only through the `nix-store` storage backend. All other store operations run on the worker.

```mermaid
flowchart LR
    ui[Frontend] -->|/api/v1| web
    cli[gradient CLI] -->|/api/v1| web
    nix[nix clients] -->|/cache| web
    subgraph server[gradient-server]
        web[web] --> actors[graph, scheduler, effects]
        proto[proto sessions] --> actors
    end
    worker[gradient-worker] <-->|/proto| proto
    actors --> pg[(PostgreSQL)]
    actors --> store[("NAR store, file, S3 or nix-store")]
    worker --> daemon[nix-daemon]
    store -.->|"nix-store only"| hostdaemon[host nix-daemon]
```

## Binaries

| Binary | Crate | Role |
|---|---|---|
| `gradient-server` | `backend/` (root) | HTTP API, binary cache, worker sessions and the scheduler |
| `gradient-worker` | `gradient-worker` | Fetch, evaluate and build through a local `nix-daemon` |
| `gradient` | `cli/` | Command-line client for the REST API |
| `gradient-sql-gate` | `backend/` (feature `sql-gate`) | Explain every registered statement, see [Tests](tests.md#sql-plan-check) |
| `gradient-daemon` | `gradient-daemon` (feature `mock`) | Nix daemon protocol server with a mock store, built for VM tests |
| `gradient-proxy` | Separate, closed-source repository | Gateway for [Federation](proto/federation.md) |

## Server

One process makes up the server. All long-lived tasks live under a supervision tree (`gradient_util::supervision`, built on ractor), rooted at the shared `Shutdown` coordinator. Subsystems can register children through `Shutdown::supervise` or `supervise_now`.

```text
root
├── graph                                actor: sole writer of the graph and the cache index; stopped last
├── scheduler                            supervisor
│   ├── scheduler-core                   actor: WorkerPool and JobTracker behind messages
│   ├── trigger-dispatch                 every 5 s
│   ├── eval-dispatch                    5 s tick, woken by every created evaluation
│   ├── sbom-eval-dispatch               5 s tick: at most 2 waiting jobs of SBOM evaluations per project
│   ├── sbom-outputs-queue               every 5 s: jobs that compute the SBOM data of build outputs
│   ├── build-dispatch                   actor: kicks admit builds, 5 s tick for estimates and waiting reasons, resync every 60 s
│   ├── transient-retry-requeue          every 5 s: transient failures past their backoff back to the queue
│   ├── needed-output-requeue            every 5 s: passthroughs missing an output a wanted build reads back to real builds
│   ├── cluster-dispatch                 5 s tick, woken by queued member jobs of a split evaluation
│   └── upstream-probe                   1 s tick, woken by each probe request: upstream cache lookups for newly wanted shared builds and their dependencies
├── sessions                             supervisor: one actor per worker connection
├── worker-sample, instance-metrics      metrics collection passes
├── unreclaimed-job-sweep                every 10 s: requeue jobs of disconnected workers that outlive the grace period before reclaim and discard aborts that no worker acknowledged within 300 seconds
├── closed-worker-job-requeuer           every 10 s: requeue jobs whose worker connection closed and stayed closed past its hold
├── worker-liveness, graph-consistency   absent when disabled
├── graph-stuck-reheal                   at the consistency check interval, or every 300 s without the check
├── eval-completion-watchdog,
│   orphaned-dispatch-requeue            every 60 s
├── cache-maintenance, sign-sweep,
│   signature-backfill, debug-index,
│   eval-cache-sweep,
│   pushed-store-path-unsigned-signature-placeholder-insert
│                                        cache sweeps
├── effects                              actor: internal pending deliveries; effects-workers factory beneath
├── external-delivery                    actor: calls to other servers; external-delivery-workers factory beneath
├── retention (hourly), rollup,
│   cache_metric_flush, otlp-snapshot    metrics pipeline; otlp-snapshot only with an OTLP endpoint
├── cache_usage_recount                  every 15 min or more: recount stored bytes per cache
└── outbound-connect                     every 15 s: dials workers with a registered URL
```

| Actor | Owned State | Details |
|---|---|---|
| `graph` | Every request-path write to `derivation*`, `build_job`, `build_attempt`, `cached_path`, and the retires of maintenance | [Shared Builds](scheduler/shared-builds.md) |
| `scheduler-core` | `WorkerPool` and the candidate cache (`JobTracker`). `Scheduler` is a facade, one message per method | [Capabilities and Assignment](proto/capabilities-and-dispatch.md) |
| `SessionActor` | One worker connection. Frames come from the reader in order, up to 32 MiB unanswered. TCP backpressure can hold any frame past that limit. `CacheQuery` and `QueryKnownDerivations` get their answer from the reader directly. | [Connection](proto/connection.md) |
| `effects` and `external-delivery` | Pending deliveries (`pending_delivery`) in two pools: 8 workers for internal work, 16 workers for calls to other servers. Each project, cache or team can have at most 4 such calls at the same time. The pause after a failed attempt can double from 30 seconds up to a cap of 15 minutes. Retries last 24 hours, then dead letter. Receivers with 5 consecutive failures get one attempt every 5 minutes. Server processes keep a count of these failures in memory. 3xx responses and 4xx responses other than 408, 425, 429 or an exhausted rate limit, go to dead letter immediately. `Retry-After` and the rate limit reset time extend the wait to at most 1 hour. | [Events and Webhooks](../reference/events.md) |

- **Pull-based assignment:** A claim means a `dispatched_job` insert in Postgres (`gradient_db::scheduling::assignment_record::claim_assignment`). The scheduler actor can only cache candidates.
- **Session signals:** The scheduler can reach a session only through `SessionPort` signals. Examples are `JobsAvailableForRequestedKinds`, `Draining`, `Reauth`, `Abort`, `Close` and `StartCluster`. Signals for new work go only to a worker with a valid idle slot and free capacity.
- **Off-session RPCs:** The reader will run `CacheQuery` and `QueryKnownDerivations` as tracked tasks the moment they arrive. `WorkerMetrics` will run the same way inside the session. A slow frame can never hold back a lookup the worker needs. Log chunks go through a per-session queue. Jobs only wait for their own logs. The server can [pause a log](proto/transfer.md#logs) until storage can catch up. A respawned core actor will get every live session and its jobs back from the sessions supervisor.
- **State:** `AppState` (alias `ServerState`) contains three pools (`worker_db`, `web_db`, `cache_db`), `RuntimeConfig` and the NAR store. Also part of the state: `UploadAdmission`, the graph handle, the event bus, and the `startable_set` and `probe_requests` channels for build-dispatch and the probe.
- **Events:** Each event is a typed value (`gradient_types::events::Event`) and can travel two ways. The in-process `EventBus` will feed live sockets and `/api/v1/metrics/events`, with a slow subscriber skipping. `gradient_db::deliveries::events::record` will store durable pending deliveries (`pending_delivery` rows) inside the caller's transaction. The `effects` actor will spread those rows out into action and webhook deliveries.
- **Uploads:** Admission happens before any byte can move. All uploads share one server-wide count and byte budget, round-robin across sessions, FIFO within one, small uploads first. See [Transfer](proto/transfer.md#upload) and [NAR Storage](internals/nar-storage.md).

### Supervision Rules

- A panicking or exiting child will come back after a backoff of 1 s doubling to 60 s. Five healthy minutes reset the backoff.
- A pass over its budget will be cancelled in place and will tick again afterwards.
- Restarts, errors, timeouts and the last good pass per child appear on the `/api/v1/board/health` endpoint.
- Run work outliving a request as a tracked task. Shutdown will drain these tasks. Bare `tokio::spawn` is a clippy error in the backend workspace.

## Worker

- Connecting to the server at `/proto`, or accepting connections with the `discoverable` option.
- Running flake jobs (fetch, evaluate) and build jobs ([Jobs](proto/jobs.md)).
- Evaluating in a subprocess pool ([Eval Worker Setup](eval-worker.md)).
- Talking to the local `nix-daemon` through harmonia and holding GC roots for the worker's builds.
- Never signing. Signatures for every cached path come from the server ([Cache Serving](internals/cache-serving.md)).

## Crates

The workspace root is `gradient-server`. All backend crates live under `backend/gradient-<name>`.

| Group | Crate | Role |
|---|---|---|
| Server state | `core` | `AppState`, upstream narinfo lookup, sources |
| | `db` | All queries plus a graph repair pass over the pools, and `DbContext` |
| | `entity` | SeaORM entities, one module per table |
| | `migration` | SeaORM migrator |
| | `graph` | Graph writer |
| | `effects` | Effects actor |
| Scheduling | `scheduler` | Scheduler actor, assignment passes, upstream probe |
| | `pool` | Worker registry, capability aggregate, scoring rules |
| Protocol | `wire` | Protocol types, framing, handshake, dial and accept |
| | `proto` | Server side: sessions, NAR transfer, signing, assignment handlers |
| | `worker-client` | Peer side: connection, reconnect, reply correlation. Shared by worker and proxy |
| HTTP | `web` | Axum API and binary cache endpoints |
| | `git-host` | Reporters per Git host, webhook parsing, signature checks |
| Background | `cache` | Cache sweeps: maintenance, signing backfill, debug index, eval cache, deep GC |
| | `ci` | Triggers, `apply_trigger`, evaluation creation, Git host checks |
| | `state` | Declarative state DTOs and apply |
| | `notify` | Email through `EmailSender` |
| | `report` | Diagnostic report extractor |
| Storage and Nix | `storage` | NAR and log storage (files, S3, or Nix store on the host), client of the Nix daemon and GC roots, intake of uploads, partial transfers, passthrough, hot cache |
| | `sources` | Store paths, the daemon pool, git and SSH sources, cache keys, the `flake.lock` updater |
| | `derivation` | `.drv` parsing |
| | `eval` | Flake evaluator, used by the worker and `gradient eval` |
| Binaries | `worker` | `gradient-worker` |
| | `daemon` | Mock Nix daemon for VM tests |
| Shared | `types` | IDs, runtime config, events, entity aliases |
| | `api-types` | Request and response types of the REST API that the CLI shares |
| | `util` | Shutdown, supervision, HTTP clients, logging, metrics setup |
| | `test-support` | Shared test fixtures, see [Tests](tests.md#test-support) |

**Entity aliases** (`gradient-types/src/entity_aliases.rs`): `MFoo` model, `AFoo` active model, `EFoo` entity, `CFoo` column.

## Database

- PostgreSQL 19 or newer serves as the sole database. Migrations live in `backend/gradient-migration/src/` and the server applies them at startup ([Migrations](migrations.md)).
- A graph transaction can make up to 5 attempts after a deadlock, a serialization failure, or a lock wait timeout. The `Gc`, `Demote`, and `Requeue` transactions each get two attempts within 30 seconds. The steps of the consistency check each get exactly one attempt. Background loops outside the graph writer get no retry. Each loop can repeat the work on the next tick.
- Counter seeds and state changes stay consistent through advisory locks in namespace `643` (`gradient_db::graph::shared_build_guard`) plus hash-ordered row locks ([Shared Builds](scheduler/shared-builds.md)).
- A `max_locks_per_transaction` value of at least 512 is required. The server logs an error below that threshold.
- Timestamps use `NaiveDateTime` in UTC. The `NULL_TIME` value (`1970-01-01 00:00:00`) can stand for "never".
- `backend/clippy.toml` forbids `reqwest::Client::new` and raw `Statement` construction. All statements go through `gradient_db::sql!` for the plan check.

## Frontend

- `frontend/` holds a standalone Angular 22 app. It communicates only with the REST API. The build output is static files, served by nginx or Caddy.
- Components are standalone and use signals. Styling relies on SCSS variables from `_variables.scss`. Charts come from Apache ECharts, and the in-repo `gr-ui` layer builds on `@angular/cdk`. Details in the [Frontend Style Guide](frontend-style-guide.md).

## CLI

- The `cli/` workspace contains two crates: `gradient-cli`, the binary named `gradient`, and `connector`, a typed client for the REST API.
- The `connector` crate can use `backend/gradient-api-types` as a path dependency for the types of the REST API. The server can build the OpenAPI spec from the same types.
- The optional `eval` feature points at `backend/gradient-eval` as a path dependency, so local evaluation work against that crate.
- Settings live in `$XDG_CONFIG_HOME/gradient/accounts.toml`, which resolves to `~/.config/gradient/accounts.toml`. A `config.toml` in the same directory is the single-login file of older CLI versions: the CLI reads it only while `accounts.toml` is missing and never writes it. On macOS, an existing legacy native path takes precedence and stays in use.

## Related

- [Internals](internals/index.md): webhook handling, NAR storage, cache serving, graph queries, and authentication for the Git host
- [Scheduler](scheduler/index.md) and [Proto](proto/index.md)
