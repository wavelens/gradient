<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Configuration

The `services.gradient` NixOS module exposes one option per setting. The definitions come from `nix/modules`. Each option maps to a CLI flag and an environment variable with the same name.

- `upload.bytesBudget` maps to `--upload-bytes-budget` and `GRADIENT_UPLOAD_BYTES_BUDGET`.
- `worker.build.maxConcurrent` maps to `--build-max-concurrent` and `GRADIENT_WORKER_BUILD_MAX_CONCURRENT`.
- Module-only options such as `packages`, `reverseProxy` and `postgres` lack an environment variable.

Declarative entities under `services.gradient.state` appear in the [state reference](state.md).

--8<-- "docs/generated/configuration-options.md"

## Build Failures

A failed build ends in one of three states.

| Status | Retried | Cause |
|---|---|---|
| `FailedPermanent` | No | The builder exited with a non-zero code, or no connected worker had enough free memory |
| `FailedTransient` | Yes, `build.maxAttempts` times with a doubling `build.retryBackoffSecs` | Out of memory, full disk, network or substitution failure, builder crash |
| `FailedTimeout` | No | `build.defaultTimeoutSecs` or `build.defaultMaxSilentSecs` exceeded |

Derivations can override the server defaults through `timeout`, `maxSilent` and `preferLocalBuild`. The options `build.maxTimeoutSecs` and `build.maxSilentSecs` cap both timeouts at 7 days by default. The `meta.*` attributes never reach the `.drv`, so they have no effect here.

## Local Worker

Set `localWorker` and `worker.enable` to register the worker on the same host automatically. Registration has three parts.

- A stable worker ID, derived from the host name.
- A token in `/var/lib/gradient-worker/local-token`, generated at first start. Delete the file and restart both services to rotate the token.
- Membership in team `server`. The server can create this team at startup. Projects only get workers when admins grant the `server` team with workers on that project. All new projects receive a worker with `grantLocalWorkerToNewProjects` set.

Jobs on the local worker run on the server host. They can access its Nix store and network. Only superusers can create projects by default. Set `permissions.createProject = "everyone"` to allow all signed-in users to create projects again.

Worker connection attempts use backoff capped at 60 seconds. They wait for a project with a cache subscription to grant team `server` the workers flag.

## Postgres Sizing

With `postgres.enable`, host-independent defaults come from `mkDefault` entries.

| Setting | Default | Reason |
|---|---|---|
| `random_page_cost` | `1.1` | Matches SSD storage and keeps the planner on index-only scans of the graph tables |
| `max_connections` | `200` | Headroom for three server pools (56 connections by default), a fixed pool of 2 connections for waiting evaluations, a fixed pool of 4 connections for the graph writer, autovacuum and `psql` |
| `max_locks_per_transaction` | `2048` | Graph writes lock every shared build they touch. The server logs warnings below `512` |
| `autovacuum_max_parallel_workers` | `2` | Cleanup of the three indexes of the dependency table by up to two parallel autovacuum workers |
| `wal_compression` | `zstd` | Shrinks the full page images in the write-ahead log |
| `wal_buffers` | `64MB` | Keeps large graph writes from flushing the write-ahead log mid-transaction |
| `checkpoint_timeout` | `15min` | Fewer checkpoints mean fewer full page images after each one |
| `synchronous_commit` | `off` | Commits of the `gradient` role no longer wait for the disk. A database crash can lose at most the last second of commits and cause no corruption. The module sets the value for this role only. Other databases on the same server keep the PostgreSQL default |

RAM-dependent settings live in module options.

| Option | Rule of thumb |
|---|---|
| `postgres.sharedBuffers` | A quarter of the RAM, e.g. `"4GB"` on 16 GB |
| `postgres.effectiveCacheSize` | Three quarters of the RAM, e.g. `"12GB"` on 16 GB |
| `postgres.workMem` | `"32MB"` for the default pool sizes |
| `postgres.maintenanceWorkMem` | Up to `"1GB"` with RAM to spare |

All eleven values are manual for an external database (`database.urlFile`).

## Prometheus and OpenTelemetry

The [Monitor Gradient](../guides/monitoring.md) guide covers setup, metric names and alert examples.

## Hashing

Gradient computes SHA-256 hashes for NARs and cached files. Nix clients work without any experimental feature enabled. Uploads made earlier with `blake3:` hashes remain resolvable.
