<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Transfer

Worker and server exchange four kinds of data: NARs, logs, build progress and credentials.

Workers always compress NARs with zstd. The server never re-compresses them.

## Upload

```mermaid
sequenceDiagram
    participant W as Worker
    participant S as Server
    W->>S: CacheQuery { mode: Push }
    S->>W: CacheStatus (cached or not)
    W->>S: UploadRequest { request_id, object, size }
    S->>W: UploadGrant { Skip / Passthrough / Put / Multipart }
    W->>S: UploadChunk ... (Passthrough only)
    W->>S: UploadFinished { metadata }
    S->>W: UploadCommitted { Ok / Retry / Rejected }
```

| Grant | When | Transfer |
|---|---|---|
| `Skip` | The path is already stored, or the project has no writable cache for an evaluation cache segment | Nothing |
| `Passthrough { resume_offset }` | Local NAR storage, or S3 with a NAR of up to 8 MiB | `UploadChunk` frames of `worker.nar.chunkBytes` into `<baseDir>/nar-partial`, resuming after a break |
| `Put { url }` | S3, NAR over 8 MiB up to 16 MiB | A single signed PUT to a temporary object under `nar-uploads/`. The URL and lease duration are 1 hour plus transfer time at 256 KiB/s. |
| `Multipart` | S3, NAR over 16 MiB | Presign parts of at least 8 MiB. A worker can compress and send up to 4 parts at the same time. |

- **Admission** applies server-wide and treats all sessions fairly.
    - The limits are `upload.concurrency` (8) large uploads and `upload.bytesBudget` (8 GiB) at once.
    - Small uploads of at most 1 MiB of NAR (`SMALL_UPLOAD_BYTES`) get a window of their own, `SMALL_UPLOADS_IN_FLIGHT` (128).
    - Each `EvalResult` batch of an evaluation must wait for the push of its own `.drv` files, so a small upload cost two round trips.
    - Small uploads go ahead of larger ones within their session. Sessions with a waiting small upload get served first.
    - Large worker uploads return their slot as soon as all bytes arrive. Their bytes stay counted until full storage of the object or until upload failure. Worker cancellations and disconnects don't give bytes back early. At most `upload.concurrency` received uploads can pass the check at the same time. The server can allow up to 4 times `upload.concurrency` large uploads, including uploads that wait for the check.
    - Requests for a path coalesce across workers, REST and SSH. Followers get `Skip` once the graph recorded the first upload.
    - After a failed first upload, followers take over the path.
- **Worker Side:** `worker.nar.maxConcurrentUploads` (16) slots for large uploads and 128 for small ones.
    - One job can hold at most half of the large slots.
    - A slot is busy from the request until the worker sent `UploadFinished`. The commit does not count.
    - Commits reach the graph writer in bursts. The graph writer can record many commits in one batch.
    - The worker can retry a `Retry` up to 3 times. A `Rejected` answer made the upload fail.
    - Both rules also hold for an answer arriving before the grant.
    - A failed transfer or an abandoned request led to an `UploadCancel` message.
- **Bundled Outputs:** Workers send uncached NAR outputs of up to 1 MiB each in one `UploadOutputs` message of up to 4 MiB (servers that run protocol 75 or later).
    - The server can check the hash and size of each NAR in memory. The server can write the batch with one directory sync and record each path the same way as a completed single upload.
    - `UploadPathResults` messages list each path that the server did not store, with a reason. Workers then upload those paths one at a time through `UploadRequest`.
- **Early Uploads:** See [Builds Before the Commit of Their Inputs](jobs.md#builds-before-the-commit-of-their-inputs) for outputs of builds with inputs that the server has not saved yet.
    - Workers need to specify the job's `assignment_id` with `UploadRequest` and `UploadOutputs` (80 and later). The server can reject uploads for a previous assignment of the job.
    - `built_before_input_confirmation` can indicate uploads for builds that started before the server stored inputs. The server can reject them with `EarlyUploadLimitReached` when it has no record of that early start, for example after a reconnect.
    - At most 256 uploads (`MAX_EARLY_UPLOADS`) and `upload.bytesBudget` bytes can wait for their record at once, for all workers together. One worker session can use at most half of the free capacity.
    - Uploads that exceed the limit receive `EarlyUploadLimitReached` before the worker can send a single byte. The worker can repeat the upload after the `BuildOutput` report. The server cannot make these uploads wait. Waiting uploads occupy the upload slot that earlier builds need.
    - The server can delete objects with no record after the end of a job or session. Objects shared with another build or upload remain, and so do objects of a build that is in the queue again. Deep garbage collection can remove remnants of server crashes.
- **Commit:** The server does the calculation of the NAR hash, NAR size, file hash, and file size for all transfer types. It compares those values with the declared values from the worker. A mismatch makes the server reject the upload. The server inspects passthrough uploads inside the staged file, then moves them to the NAR store.
    - Local storage: the server can check NARs over 1 MiB while their bytes arrive. At most `upload.concurrency` checks run at the same time. That limit cannot exceed the number of CPU cores. Uploads over that limit get a check after the final byte.
    - S3 passthrough: the server can read the staged file into memory, verify the bytes and write them to the final key in one PUT.
    - Presigned PUT requests and multipart uploads store data at a temporary object key. Commits read the object back. They decode it and run the same checks. Reads abort once the number of bytes read is above the declared size. Commits move the object to the NAR store key only when no other content is present at that path. Commits delete the object otherwise. S3 can copy only up to 5 GiB per request, so objects over 5 GiB on S3 stream to the final key. Deep garbage collection can remove remnants older than 14 days. 14 days is twice the longest upload lease.
- **Disk Space on S3 Servers:** NARs of up to 8 MiB go to `<baseDir>/nar-partial` before the PUT.
    - An upload can take the NAR size plus 1/128 of it and 1 MiB.
    - With default settings, 32 large uploads (290 MiB) and 128 small uploads (257 MiB) can take up to 547 MiB at once.
    - Outputs of exec jobs of any size also go to `nar-partial`. All concurrent uploads share `upload.bytesBudget` (8 GiB). A single large upload can reach `exec.maxOutputBytesPerJob` (50 GiB) on its own.
    - SSH uploads (`nix copy`) go to `<baseDir>/nar-upload-partial` regardless of size. Free space must cover the largest of these files as well.
    - The server can delete the bytes of an interrupted worker upload at once. Only a server crash can leave files for `nar.partialTtlSecs` (1 day).
    - Full disks cause `Retry`.
- **Leases:** A passthrough upload expired after `upload.leaseIdleSecs` (300 s) without progress. A failed job or closed session released its uploads.
- **Evaluation cache segments** reuse the same handshake, with `UploadObject::EvalCacheSegment` and `UploadMetadata::EvalCache` as the payload types.
    - A request over 8 MiB (`SEGMENT_MAX_BYTES`) got `Rejected`.
    - Every grant carried a fresh object key `eval-cache-segments/<cache>/<fp>/<uuidv7>`. The commit wrote to that key.
    - A commit can produce an `eval_cache_store` row. A delayed compaction for the cache in the key can follow, see [Shared Eval Cache](../eval-worker.md#shared-eval-cache).

## Download for a Build

Before any build work starts, workers fetch all inputs that the local store does not have yet.

1. Query missing paths with `CacheQuery { mode: Pull }`. A path without a cache entry aborts the build with failure kind `InputsUnavailable`.
2. Use `NarBatchRequest` messages of up to 4 MiB to fetch paths with NARs of up to 1 MiB in one batch (servers that run protocol 75 or later). A job can open 4 such requests at once (servers that run protocol 80 and later). All jobs on a worker connection share 8 open requests. A job with no open request can always open one, even above that limit. Downloads ahead of the job keep one open request. The server can hold 128 such groups in memory (512 MiB). The reply above that limit and after a failed send is an empty `NarBatch`. The worker can then request the paths again immediately. Retry a path once when the path is absent from the `NarBatch` response, or when the NAR hash is incorrect. Paths with `url` use a presigned download. Other paths use a single `NarRequest`.
3. Download paths with a presigned `url` directly: 8 downloads in parallel, 4 attempts each. The timeout applies to the time without a byte (30 s), not to total length.
4. Fetch all other paths through `NarRequest`. The server answers each path with `NarStreamHeader` followed by `NarPush` frames of `nar.chunkBytes`, or with a `NarUnavailable` / `NarAbort` message.
5. Recover a broken stream with `NarRequestResume { received_bytes, stream_token }`, based on the partial data in `<baseDir>/nar-partial`.
6. Import a NAR into the Nix store as soon as its download is complete and all its references are in the store. Other downloads continue in the meantime.

- Lookups, downloads and imports of one job overlap. One job can import up to 8 NARs at the same time.
- The staged NARs for one job can take up 2 GiB on disk in total. NARs with a reference still missing from the store can use half of that. NARs that can be imported on arrival download first. A NAR larger than the free space waits, and smaller NARs can start before it. The next NAR can always start when no other download or import for that job is active, even above the limit.
- Presigned downloads, `NarPush` streams, and NARs in `NarBatch` responses all stage the compressed NAR under `<baseDir>/nar-partial`.
- Jobs on the same worker share transfers for presigned paths and streamed paths. Later jobs read the same staged file. The NARs in a `NarBatch` response stay outside this sharing. Each job can request its own batch.
- The staged file disappears with its last job, including failed or aborted jobs.
- Jobs waiting on a failed transfer fail with it.
- A NAR that does not pass the size and hash check leaves the shared transfers. The next job downloads it again.
- Workers expand each NAR only once and check its size and hash on the way to the Nix daemon. Workers retain the final chunk until both match. The daemon can never register a NAR with wrong content.
- Workers skip the import of a path that another job imported in the meantime.

| Condition | Delivered As |
|---|---|
| S3 store, NAR over `nar.smallBytes` (1 MiB) | Presigned GET URL |
| Anything else | Stream over `/proto`, at most `nar.maxConcurrentServes` (32) paths per connection and `nar.maxConcurrentDownloads` (64) across all connections. One worker can hold a quarter of these (16) for single NARs and a sixteenth (4) for evaluation caches |

- Small NARs come from an in-memory hot cache, `nar.hotCacheBytes` (512 MiB).
- A `NarUnavailable` answer also removes the stale cache row on the server.
- A storage error or timeout answers with `NarAbort` and leaves the row and object in place.
- A substitute build can obtain an upstream URL through a single-path `Pull` query with `external` set.

## Logs

- Workers stream build output over the bulk lane as `LogChunk { job_id, data }` messages with no acknowledgement.
- The server can append every chunk to the open attempt of the job's build.
- Chunks for evaluations or finished attempts get dropped by the server.
- The server can pause one job's log with `SetJobLogPaused` while storage cannot keep up. The worker can write that paused log to disk, up to 1 GiB per job. That log can go out later, in order. The worker can report the end of a job once the full log has left the disk. Failed and cancelled jobs also wait for that. A cancelled job with a paused log of up to 1 GiB can stay open on the server until storage has accepted the log.
- Workers cap each build's log at `worker.log.burstBytesPerMin` (32 MiB) and `worker.log.sustainedBytesPerHour` (512 MiB).
- The worker can pause forwarding and add a pause note past either limit. The worker can resume after both limits have headroom again and add a note with the number of skipped lines.
- A build already in the store can forward its stored Nix log with `worker.log.fetchFromStore` (on by default).
- At build time, the server can seal complete lines as zstd chunks of up to `log.chunkBytes` (256 KiB). Every server instance can read those chunks.

## Build Progress

- One `BuildProgress` message can report the transfers of a single build. It splits them into three phases, and each phase reports bytes and paths done and total.

| Phase | Transfer | Bytes |
|---|---|---|
| `Prefetch` | Missing inputs pulled from the Gradient cache before the build | Compressed NAR files, totals growing with each newly found reference |
| `Download` | A substitute or `builtin:fetchurl` download | Compressed NAR file or the downloaded file |
| `Upload` | Uncached outputs of the build, sent at the end of the job | NAR bytes read from the store |

- Workers report on a change at most once per second, plus one final report at the end of each phase.
- `bytes_total` can be `None` when a size is unknown.
- `paths_total` can be `None` during prefetch, while path discovery is still in progress. The final report of a phase always includes the total.
- A retried or failed transfer count only once.
- The server keeps the latest value per build in memory for 15 s.
- The build response shows the value only while the build has the `Building` status.
- A build stays `Building` until its job has finished the upload.
- The server also sends `BuildProgress` events to the live endpoints.
- Eval workers report fetch rows or live thunks through `EvalProgress`, at most once per second on a change.
- After 30 s without a change, the worker repeats the unchanged value.
- The server keeps `EvalProgress` values the same way for 60 s. They appear only during the fetch and evaluation steps.
- The server sends `EvalProgress` as `evaluation.activity` events to the evaluation and task live endpoints.

## Credentials

- Git credentials for a job consist of the project SSH key, saved SSH host keys, and saved login credentials for HTTPS Git.
- These credentials appear only inside the ``AssignJob`` message, never in a separate message.
- Workers with ``secrets`` get Git credentials only for a flake job with a fetch step or for an exec job.
- Jobs for pull requests from forks without maintainer approval receive none of these.
- Workers hold the key in locked memory and zero it on drop.
- At job completion, workers clear the key.

## Memory

- Uploads of `Put` (NAR up to 16 MiB) or signed downloads load the whole compressed NAR into memory at once.
- Passthrough and multipart uploads from a store path pass data through a packer in chunks, so the whole NAR never has to fit in memory.
- Workers compress NARs in their own threads and start before they get permission. Each NAR can hold up to 32 chunks or 9 MiB of compressed data in memory, whichever is larger. Set the chunk size with `worker.nar.chunkBytes`. NARs below 8 MiB always fit completely and never occupy a compression thread while they wait for permission.
- Half of the CPU cores can compress NARs under 8 MiB. NARs over 1 MiB split into 1 MiB parts and separate zstd threads process them. At most 8 threads per NAR. All NARs share a pool of zstd threads equal to the number of CPU cores. A NAR with no free threads doesn't wait for threads. Such a NAR can use 1 thread under 8 MiB and 2 additional threads from 8 MiB.
