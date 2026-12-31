<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# NAR Storage

NAR objects live in dedicated storage. This page describes where they reside, how writes reach that storage, and how the storage and database stay in sync. [Cache Serving](cache-serving.md) handles delivery of NARs to clients.

```mermaid
flowchart LR
    w[Worker] -->|presigned PUT| s3[(S3)]
    w -->|passthrough /proto| srv[Server]
    cli[nix copy] -->|REST upload| srv
    srv -->|adopt / put| store[(NAR store)]
    store -.->|"nix-store: import"| hoststore[("host /nix/store")]
    store --- db[(cached_path)]
    gc[Deep GC] -.->|check| store
    gc -.-> db
```

## Layout

```text
${baseDir}/nars/<2 chars>/<rest>.nar.zst
```

- The storage key `<store-path hash>-<SHA-256 of the compressed file>` is the name of each stored NAR object. The keys live in column `cached_path.nar_object_storage_key`. Store path hashes map to one row per stored content.
- Presigned upload URLs point to `nar-uploads/<store-path hash>-<UUID>.nar.zst`, a temporary object. Hash and size checks run on the server before the move of that object to the storage key.
- The narinfo will advertise `nar/<store hash>.nar.zst` as the URL, with the hash as the client sees it.
- NAR requests keyed by file hash end with `404`. All copies of the same NAR share one file hash. Only the store hash can name a single path.
- `last_fetched_at` and `fetch_count` on `cached_path_signature` contribute to eviction for each cache.

## Writes

| Path | Write |
|---|---|
| Presigned upload (S3) | The worker writes directly to S3. On `UploadFinished`, the server completes the multipart upload. |
| Passthrough (local storage) | Every upload streams through the server. At commit time, the server checks length and SHA-256, then moves the file in with `adopt_file`. |
| Passthrough (S3, NAR up to 8 MiB) | Uploads stream through the server. The server can inspect the bytes in memory, then write to the final S3 key in one PUT. |
| REST upload (`nix copy`) | Uploads go through server staging into a temporary object. Hash and size checks follow. Next is the move to the storage key through `move_verified_upload_to_final_storage_key`. |

- **Chunks:** Chunked REST uploads (`gradient cache upload`) send 8 MiB chunks in parallel and in any order. Each chunk is a temporary object in S3. The server can read all chunks in order, verify the NAR, and write the storage key in one multipart upload in the same pass. The upload can only complete once all checks pass. The `chunked_uploads` table can store one offset per chunk.
- **Verify:** A client can send a verify request before the finalize request. The server can then read the NAR once, check both hashes and scan for references. The finalize request can use the saved results while the narinfo and chunks stay the same.
- **Order:** A client can upload all referenced paths, then send the finalize request. The verify request doesn't wait. Closure NARs can upload in parallel.
- **Waiting:** The server can read up to 64 upload bodies at once across HTTP and SSH combined. The limit is 32 for each user, each API key or SSH key of a project or cache and each job. Other requests wait in a queue. A request can set the maximum wait time in the `Prefer: wait=600` header. The default is 20 seconds, with a maximum of 10 minutes. The server response after that, or on shutdown, is `503` with `Retry-After`.
- **Slow Uploads:** The server can end an upload after 60 seconds without data. A slow upload has an average speed below 16 KiB/s after the first minute. The server can end such an upload only while an upload from another user, key or job waits in the queue.
- **Resending:** The client can send a chunk or verify request again after a lost connection, for example during a server restart. The client can make up to 20 attempts, about 4 minutes in total for a server that is away. Incomplete chunks store nothing. Only the first complete chunk at an offset can stay. The client can send a finalize request again after a lost response. The server can then repeat an earlier refusal. A `400` can mean that the server already deleted the chunks. The client can then compare the NAR hash in the cache with the hash of the upload. Only equal hashes count as success. The client can try again after a missing path or another hash. No chunks remain on the server after success.

### Derivation Files

- Evaluations save `.drv` files without a NAR object. The table `derivation_text` has the texts.
- Workers can request a `.drv` file as a store path. `write_drv_on_request` can then write the NAR object from the verified text once.
- Such requests are rare. Build jobs already contain the `.drv` text.

### Stored Contents per Path

Stored paths keep one `cached_path` row per stored content. Storage keys are unique per row. Non-reproducible builds sometimes generate different bytes for one input-addressed path.

- **Stored:** A `cached_path` row. Such rows contain the file hash, NAR hash and NAR size.
- **Grant:** A worker can upload the NAR of a stored path like any other NAR, without a skip grant.
- **Writes:** Uploads that carry the NAR hash of a stored row reuse that row. Server-side deletes drop uploaded objects with no referencing row.
- **Commit:** Commits with different NAR hashes add a new `cached_path` row with their own storage key. Existing row fields, including deriver, do not change.
- **Narinfo:** Narinfo requests get exactly one signed row in that cache. Rows that were uploaded to that cache come first. Rows that jobs built on Gradient workers come next. Rows with the oldest age come last.
- **Concurrent Uploads:** Uploads of a path take turns on a server, and each upload rechecks the row on its turn, see [Transfer](../proto/transfer.md#upload).
- **Self-Heal:** Missing objects retire only the `cached_path` row for that content.
- **Damaged Objects:** Workers can report an input with a wrong hash. The server can then read the stored object once and compare the SHA-256 of the file with the recorded `file_hash`. The server can delete a damaged object and repair the path the same way as for a missing object. Checks of the same object take place at most once every 10 minutes per server.

!!! warning "Bucket Requirements"
    - No object versioning, object lock or replication. Object lock and replication force versioning.
    - Versioned buckets retain a copy of every deleted NAR. No S3 GC can reclaim those copies.
    - Set an `AbortIncompleteMultipartUpload` lifecycle rule as a fallback (for example, 7 days). NARs larger than 16 MiB use multipart upload. Allowed multipart uploads each get a `multipart_upload` row until commit or abort. Deep GC can abort uploads in the `partials` pass once worker connections close and job holds end.

## Nix Store Backend

`nix-store` backend can hold imported paths in the host `/nix/store` (`gradient-storage/src/nix_store/`). Staged NARs, build logs and BLOBs remain in a file backend under `baseDir`. `NarObjectLocation::parse` can distinguish two key forms.

| Key | Location |
|---|---|
| `<store-path hash>-<SHA-256 of the compressed file>` | Staged zstd file under `${baseDir}/nars/`, before the import |
| `/nix/store/<hash>-<name>` | Imported path in the host store. `file_hash` and `file_size` are NULL |

- **Queue:** The graph writer is responsible for one `nar_awaiting_store_path` row for each new `cached_path` row with a staged key (`gradient-graph/src/nar.rs`).
- **Import Loop:** `StagedNarImportLoop` (`gradient-cache/src/nar/staged_import.rs`). The `nar-import` pass can run every 5 seconds, only for this backend. This pass can order due rows by reference order, add each NAR through the daemon, then add the root. `CachedNarAddedToStore` can set the key to the store path and delete the queue row.
- **Waiting:** Rows with missing references in the host store. `fetch_and_import_missing_references` can fetch them from the upstream cache of that cache with only a temporary root. Failed imports trigger a retry with exponential backoff up to 60 minutes. Newly imported references make all rows that wait on them due again.
- **Blocked:** `next_attempt_at IS NULL` with `last_error`. The causes are invalid metadata, a missing staged file and another variant of the path in the host store.
- **Variants:** A host store can hold only one content per store path. The same NAR hash can make an existing path a root with no transfer. A different NAR hash can block that row.
- **Backfill:** The first pass after startup can call `backfill_nar_awaiting_store_path` and queue all rows with a staged key. This step is for the switch from `file` to `nix-store`.
- **Delivery:** Function `store_path_to_zstd_nar` can stream an imported path as a NAR and compress it with zstd at `nixStore.narZstdLevel` on the fly. Responses for imported paths have no `Content-Length`. Their narinfo has `Compression: zstd` and no `FileHash` or `FileSize`. Staged rows keep both fields until their import.
- **Sizes:** The cache size is `coalesce(file_size, nar_size)`. The input to upload admission on this backend is the NAR size (`gradient-db/src/caches/capacity.rs`).
- **Roots:** The `GcRootSymlinkDirectory` type can store one symlink per path in `{gcrootsDir}/{hash[..2]}/{hash}-{name}`. Path roots disappear with the last `cached_path` row for that path.
- **Deep GC:** One `nars/<xx>` unit can recreate missing roots for valid paths and retire rows whose paths left the host store. Blocked rows in that shard go back to the queue after their paths disappear from the host store.
- **Startup Checks:** The server does startup checks for daemon reachability, `gcrootsDir` in `/nix/var/nix/gcroots/`, store path mapping without hash rewriting and the backend switch rule in `server_instance.storage_identity` (`gradient-core/src/lib.rs`).

## Build Logs

Build logs share the NAR backend with other artifacts (`gradient-storage/src/log.rs`). To pick a shard, take the last byte of the `BuildAttemptId` value. That byte form the random tail of a UUIDv7.

```text
logs/<last 2 chars>/<attempt>.log                  # live log
logs/<last 2 chars>/<attempt>/chunk_<n>.zst        # sealed
```

- **Live:** appended to `${baseDir}/logs/...` while the attempt is active, also with S3 (S3 has no append).
- **Sealed:** Server instances write full lines as zstd chunks once `log.chunkBytes` collect, after 10 seconds, and at each job completion during a build. Each sealed chunk can get `build_log_chunk` rows before the object write. A reader on any instance can read sealed chunks and the local unsealed tail. A second instance can write the same chunk index and fail on the unique index. That instance doesn't overwrite the object.
- **Finalized:** the `finalize_build_log` function can seal the rest of the live file and delete the file. Finalization on an instance with no live file: no action. The flush at job completion can seal the rest for an instance with a session.
- **Finalize Triggers:** The shared build turning terminal. A new attempt replacing the latest one (abort, lost worker, retry). An upstream log arriving after the build (log substitution). Every trigger will queue a `LogFinalize` pending delivery (`pending_delivery` row) for the attempt.
- **Missing Chunks:** A `[log chunk unavailable]` line per indexed line for a chunk with a missing object. A single such line in its place after a re-finalize.
- **Reclaimed:** Logs together with the derivation for the orphan-derivation GC. Logs without a `build_attempt` row for the [deep GC](#deep-gc) log pass.

## Storage Migrations

Layout changes of NAR, log and blob storage are storage migrations, the storage counterpart of the database migrations (`gradient-cache/src/storage_migrations/`).

- **Units:** An ascending unit list per migration. Every unit is idempotent. Apply a cut unit again in full after a restart.
- **Ledger:** A row per migration in the `storage_migration` table, the last finished unit in `checkpoint`, the done mark in `applied_at`.
- **Order:** Registry order for pending migrations, a unit per `gc.deepPaceMs`, ahead of any [deep GC](#deep-gc) unit. The deep GC: the current layout only.
- **Readers:** For a migration moving live objects, the old location readable until completion.

## Deep GC

Every storage backend checked against the database, a unit at a time (`gradient-cache/src/deep_gc/`). A round: every unit once, in ascending key order.

| Unit | Removed |
|---|---|
| `blobs` | `build-request-blobs/...` objects and `build_request_blob` rows without a partner |
| `logs/<xx>` | Logs of a shard, named by `BuildAttemptId`, without a `build_attempt` row. An attempt without a log is legitimate |
| `nars/<xx>` | Two-character NAR shards out of 1024. Objects older than `gc.narUploadGraceHours` with no row to keep them. All `cached_path` rows of a shard with a missing object (index range on `hash`). Maintenance: eviction of outdated live paths. |
| `partials` | Expired temporary NAR uploads. Multipart uploads with `multipart_upload` rows whose worker connection closed and job hold ended. Abort them in S3, then delete the rows. Chunked HTTP uploads with no writes during `nar.partialTtlSecs` (`chunked_uploads` rows and their `upload-chunks/...` objects). `upload-chunks/...` objects older than `nar.partialTtlSecs` with no rows. |

- **Rounds:** an `admin_task` row, `kind = deep_gc`, `pending` -> `running` -> `completed`. A single active round per the partial unique index `admin_task_one_active_per_kind`.
- **Background:** A round `gc.deepIntervalSecs` after the last round, a value of `0` to disable background rounds, a unit per `gc.deepPaceMs` in a background round. The `storage-maintenance` pass can check for due work every `gc.intervalSecs`, or every `gc.deepIntervalSecs` when that is shorter. A background round can start up to one check interval after it is due. A pass can stop after 10 minutes and wake itself to continue. Pending storage migrations start at server start.
- **Local files:** Each instance can sweep its `nar-partial` and `nar-upload-partial` directories in the `staging-file-sweep` pass every `gc.intervalSecs`. Each instance can remove files older than `nar.partialTtlSecs`. Running SSH uploads hold a lock on their file, and locked files of any age stay. A deep GC round can run on a single instance and cannot reach the disks of other instances.
- **Requested:** A `POST /api/v1/admin/maintenance/deep-gc` call (superuser, `202`) for a round. The call can wake the `storage-maintenance` pass of the receiving instance. A `POST` during an active round: back to the first unit. A requested round: units back to back.
- **Checkpoint:** The `admin_task.checkpoint` column for the last finished unit, the running report in `progress`.
    - Both for the `GET /api/v1/admin/tasks[/{task_id}]` endpoint.
    - A server restart: continuation after the checkpoint.
- **Restart Race:** A checkpoint saved only for the round that took the unit, with `started_at` unchanged since that round started. A `POST` in between: a reset of `started_at` and a win.
- **Failure:** The checkpoint in place after a failed unit. The same unit again on the next tick.
