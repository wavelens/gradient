<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Messages

The message definitions live in `backend/gradient-wire/src/messages` and cover everything sent over `/proto`. All identifiers such as `job_id`, `assignment_id` and peer IDs travel as strings. **Bulk** messages carry payload chunks or job results and use the bulk lane. Every other message uses the control lane.

## Server -> Worker

| Message | Purpose | Key fields |
|---|---|---|
| `Authenticate` | Open a server-dialed session with this first message | `worker_id`, `tokens` |
| `AuthChallenge` | Request for tokens: `*` for all tokens during the handshake, the registered peers in a later reauth | `peers` |
| `InitAck` | Handshake accepted. The entries in `user_url_destination_allowlist` are the private networks and host names that Git connections of jobs can reach. | `capabilities`, `authorized_peers`, `failed_peers`, `user_url_destination_allowlist` |
| `AuthUpdate` | Outcome of a reauth | `authorized_peers`, `failed_peers` |
| `Reject` | Decline the session and close it | `code`, `reason` |
| `Error` | Protocol error | `code`, `message` |
| `Draining` | Session will end soon. Send no more job requests | - |
| `JobDemand` | Number of jobs of this kind that wait for a free worker slot (since 75) | `kind`, `ready` |
| `AssignJob` | Give the job to the worker. Use `cluster` to mark the job as part of the cluster attempt. Workers hold the job until `StartCluster`. `ssh_key`, `ssh_host_keys` and `https_git_credentials` carry the project's Git credentials for this job only. | `job_id`, `assignment_id`, `job`, `cluster`, `ssh_key`, `ssh_host_keys`, `https_git_credentials` |
| `AbortJob` | Cancel a job | `job_id`, `reason` |
| `StartCluster` | All members accepted. Run the held jobs | `attempt`, `roster` |
| `ClusterSignal` | Control message sent by another member of the attempt | `attempt`, `from`, `payload` |
| `AbortCluster` | Drop or abort all jobs of the attempt | `attempt`, `reason` |
| `Credential` | Project secrets for one job. One message per secret name. Only workers with `secrets` receive these messages. | `kind`, `data` |
| `NarStreamHeader` | Open a NAR pull stream | `job_id`, `store_path`, `total_bytes`, `stream_token` |
| `NarPush` (bulk) | One NAR pull chunk of `nar.chunkBytes` zstd | `job_id`, `store_path`, `data`, `offset`, `is_final` |
| `NarUnavailable` | Storage holds no object for the path. No chunks will follow | `job_id`, `store_path`, `reason` |
| `NarAbort` | Pull failed before or during the stream on a storage error or timeout. Retryable | `job_id`, `store_path`, `reason` |
| `NarBatch` (bulk) | Reply to `NarBatchRequest`: compressed NARs that the job can read, up to 4 MiB total (since 75). Replies repeat the request number, so the worker can match each reply to the corresponding request. | `job_id`, `nars`, `request_id` (since 80) |
| `EvalCachePullResult` | Reply to `EvalCachePull`: `Miss` or `Segments`, see [Evaluation Cache Messages](#evaluation-cache-messages) | `job_id`, `outcome` |
| `EvalCacheChunk` (bulk) | One chunk of an inline evaluation cache segment | `job_id`, `data`, `offset`, `is_final` |
| `CacheStatus` | Reply to `CacheQuery` | `query_id`, `cached` |
| `KnownDerivations` | Reply to `QueryKnownDerivations` | `query_id`, `known` |
| `CacheError` | Cache state unknown. The worker can retry. After `answer_too_large`, the worker can query again with half of the paths | `query_id`, `message`, `answer_too_large` |
| `UploadGrant` | Upload admission: skip, passthrough (with resume offset), presigned PUT or multipart | `request_id`, `target` |
| `UploadCommitted` | Upload outcome: ok, retry, rejected, cache full, or over the limit for early uploads | `request_id`, `outcome` |
| `UploadPathResults` | Reply to `UploadOutputs`: the paths that the server did not store, with the reason for each. Server versions since 75 store all other paths. | `request_id`, `rejected` |
| `InputsCommitted` | Workers get a notification that the server stored these input paths for the assigned job (since 75). NAR hashes of the stored content appear in each entry. Workers compare this hash with the local copy that the build already used (since 80). | `job_id`, `paths` |
| `DownloadPendingInputs` | Requests that the worker download the stored inputs of a build that waits for a build on this worker. This isn't an assignment (since 80). See [Early Download of Inputs](jobs.md#early-download-of-inputs). | `download_id`, `build`, `pending_input_paths` |
| `ImportResult` | Reply to `ImportRequest`, sent after the imported derivations finished: completed, failed with the build, or unknown | `job_id`, `request_id`, `outcome` |
| `InputResult` | Reply to `InputRequest`: the fetch answer with the store path, or the download error | `job_id`, `request_id`, `outcome` |
| `InputProgress` | Download bytes of the input fetch an `InputRequest` waits for | `job_id`, `request_id`, `bytes_done`, `bytes_total` |
| `FetchInput` | Download one project input and push the result to the cache. A worker with `secrets` can obtain the project SSH key for SSH inputs. A worker with `secrets` can also obtain the login for Git over HTTPS for the host in the input URL. Only login credentials stored in the project for that host allow that access. A fetch of a fork pull request without maintainer approval cannot bring any of these credentials. `ssh_key_scope` is a list of hosts and repositories where SSH can use the key. Workers that lack this field in the message allow only the repository of the input. | `fetch_id`, `project`, `request`, `ssh_key`, `ssh_host_keys`, `https_git_credentials`, `ssh_key_scope` (since 80) |
| `EvalShardReply` | Reply to `EvalShardRequest`, see [Split Evaluation Messages](#split-evaluation-messages) (since 40) | `job_id`, `outcome` |
| `OpenGuestChannel` | Open a terminal or a port forward into the guest of a running exec job, see [Guest Channels](../exec/index.md#guest-channels) (since 44) | `job_id`, `channel_id`, `kind` (`Shell { pty, attach }`, `Forward { port }`, `Console`), `max_unread_output_bytes` (since 60) |
| `GuestChannelData` | Input bytes for a guest channel, at most 32 KiB (since 44) | `channel_id`, `data` |
| `GuestChannelResize` | New terminal size of a guest channel (since 44) | `channel_id`, `cols`, `rows` |
| `CloseGuestChannel` | Close a guest channel (since 44) | `channel_id` |
| `GuestChannelTotalOutputBytesRead` | Total output bytes a client has read from a guest channel. The guest can send up to `max_unread_output_bytes` beyond that (since 60). | `channel_id`, `total` |
| `WorkerDecision` | Server response for each worker the proxy listed, either accepted or refused with a reason (since 79). Accepted workers can obtain a requested single-use sign-in token, except in sessions that the server opened to the proxy. | `answers` |
| `QueuedAndRunningWork` | Total queued work per architecture and total running work per worker ID. The proxy is the recipient (since 79). Field `queued_by_job_size` can split queued work by per-job CPU cores and RAM (since 81). See [Work Totals](federation.md#work-totals). | `queued`, `running`, `queued_by_job_size` (since 81) |
| `SetJobLogPaused` | Pause or resume the log of one job (since 80). The worker can store paused log lines on disk and send them in order after the end of the pause. | `job_id`, `hold_logs_back` |
| `JobUpdateAcknowledged` | The server processed exactly one numbered job update for good, or marked its evaluation as failed (since 80). Workers keep an update until this message and send it again after a reconnect. A worker can have at most 128 `EvalResult` updates per job without this acknowledgement. | `job_id`, `update_number` (the number from the `JobUpdate`) |

## Worker -> Server

| Message | Purpose | Key fields |
|---|---|---|
| `InitConnection` | Sent first to open the connection | `capabilities`, `id` |
| `AuthResponse` | Carries one token for each challenged peer | `tokens` |
| `ReauthRequest` | Requests a fresh `AuthChallenge` | - |
| `Reject` | Declines a session dialed by the server before `InitConnection` (`400`, `401`) | `code`, `reason` |
| `WorkerCapabilities` | Describes the worker: systems, features, slots, CPU, RAM, core score, zone, endpoint | `architectures`, `system_features`, `max_concurrent_builds`, `zone`, `endpoint`, ... |
| `RunningJobs` | Lists the jobs still running from an earlier session, right after the handshake. An empty list is valid | `assignments` (`assignment_id`, `kind`) (since 42) |
| `WorkerMetrics` | Heartbeat with current load. `lifetime_left_secs` caps the [reclaim grace](jobs.md#abort-and-lost-workers). `disk_space` holds the free disk space of the Nix store and of the base directory and whether the worker is almost full | `cpu_usage_pct`, `ram_free_mb`, `disk_speed_mbps`, `upload_speed_mbps`, `download_speed_mbps`, `build_peak_ram_mb` (since 33), `lifetime_left_secs` (since 42), `disk_space` (since 78) |
| `WorkerLocalStoreBloomFilterChunk` | One chunk of the store summary: a Bloom filter for store paths in a worker's local Nix store, max 1 MiB per chunk. Workers send the chunk after handshake, then resend hourly. | `bit_count`, `probe_count`, `offset`, `bits`, `is_final` |
| `RequestJob` | Reserve one free slot of the specified kind. Workers send this only to servers on protocol 74 or lower. | `kind` (`Flake`, `Build` or `Exec`) |
| `JobLimit` | Set how many jobs of this kind the worker can receive concurrently (since 75). | `kind`, `limit` |
| `AssignJobResponse` | Accepts or declines an `AssignJob` | `job_id`, `accepted`, `reason`, `job_limit_exceeded` (since 75) |
| `ClusterSignal` | Sends a control message to a single member (`to` set) or to all other members (`to` unset) of a started attempt | `attempt`, `to`, `payload` |
| `JobUpdate` | Report job progress. `EvalResult`, `SbomEvalReport`, `StepResult::OutputFiles` and all updates with a nonzero `update_number` can use the bulk lane in job order, at the same point as `JobCompleted`. `EvalResult` batches can have up to `worker.eval.chunkBytes` (default 512 KiB). `StepResult::OutputFiles` can hold up to 4 MiB per message, or one file of up to 7 MiB. All other updates use the control lane. A nonzero `update_number` can request a `JobUpdateAcknowledged`. | `job_id`, `assignment_id`, `update`, `update_number` (since 80) |
| `JobCompleted` (bulk) | Mark the job complete. Carry the phase timeline. Use the bulk lane after logs and uploads of this job and before logs and uploads of all other jobs. | `job_id`, `assignment_id`, `spans` |
| `JobFailed` (bulk) | Mark a job failed and carry the metrics of the failed build. Same place in the bulk lane as `JobCompleted` | `job_id`, `assignment_id`, `error`, `kind`, `missing_paths`, `spans`, `metrics` |
| `BuildProgress` | Reports bytes and paths for a build's prefetch, download or upload | `job_id`, `assignment_id`, `build_id`, `phase`, `bytes_done`, `bytes_total`, `paths_done`, `paths_total` |
| `EvalProgress` | Reports flake input downloads or live thunks of an eval job, at most once per second | `job_id`, `assignment_id`, `progress` |
| `Draining` | Tells the server the worker will stop. No further job assignments | - |
| `LogChunk` (bulk) | Streams the build log | `job_id`, `data` |
| `EvalMessage` | Carries a warning or error from the evaluation | `job_id`, `level`, `source`, `message` |
| `NarRequest` | Pulls the given paths | `job_id`, `paths` |
| `NarRequestResume` | Resumes a pull from a byte offset | `job_id`, `store_path`, `received_bytes`, `stream_token` |
| `NarBatchRequest` | Fetch the NAR for the given paths in a single reply (each at most 1 MiB, version 75 and later) | `job_id`, `paths`, `request_id` (since 80) |
| `EarlyInputsDownloaded` | Notice that an early input download finished. The server can count these inputs as present on the worker (since 80). | `download_id` |
| `CancelNarTransfer` | End the transfer of one store path for an early input download while a job downloads its own inputs. The worker can continue later with `NarRequestResume` (since 80) | `job_id`, `store_path` |
| `EarlyInputsDropped` | Notice that the worker dropped an early input download because of a nearly full disk or its own shutdown. The server can request the download again later (since 80) | `download_id` |
| `EvalCachePull` | Requests the evaluation cache segments not applied yet | `job_id`, `fingerprint`, `applied` (since 38) |
| `CacheQuery` | Performs a bulk cache lookup | `job_id`, `query_id`, `paths`, `mode`, `nar_sizes`, `external` |
| `QueryKnownDerivations` | Queries the `.drv` files the server knows to shorten the search. A query with `entry_point_attributes` (version 80 and later) queries the entry points of the evaluation the server saved | `job_id`, `query_id`, `drv_paths`, `entry_point_attributes` (since 80) |
| `UploadRequest` | Requests an upload slot for a NAR (`UploadObject::Nar`) or an evaluation cache segment (`UploadObject::EvalCacheSegment`, since 38) | `job_id`, `assignment_id`, `built_before_input_confirmation` (since 80), `request_id`, `object`, `size` |
| `UploadChunk` (bulk) | Streams upload bytes through the server | `request_id`, `data`, `offset`, `is_final` |
| `UploadFinished` | Marks an upload done and carries NAR metadata | `request_id`, `metadata` |
| `UploadCancel` | Cancels an upload in progress | `request_id` |
| `UploadOutputs` (bulk) | Upload compressed output NARs in one message. Each NAR: 1 MiB limit. Whole message: 4 MiB limit (since 75). | `job_id`, `assignment_id`, `built_before_input_confirmation` (since 80), `request_id`, `nars` |
| `ImportRequest` (bulk) | Tell the server to build the listed derivations now for the evaluation. Uses the bulk lane. Reaches the server only after the earlier `EvalResult` batch that reported the same derivations. Sent again with the same `request_id` after 5 minutes without a reply | `job_id`, `request_id`, `drv_paths` |
| `InputRequest` | Asks for an input missing from the store and the cache, because the evaluation needs the input | `job_id`, `request_id`, `request` |
| `InputFetchProgress` | Reports download bytes of a `FetchInput` | `fetch_id`, `bytes_done`, `bytes_total` |
| `InputFetched` | Reply to `FetchInput` after the push: the fetch answer or the download error. `Unplaced` answers return the fetch to the server for another worker | `fetch_id`, `outcome` |
| `EvalSourceReady` | Names the fetched source of a split evaluation, sent by the primary member (since 40) | `job_id`, `store_path`, `fingerprint` |
| `EvalShardsPlanned` | Carries the shard plan of a split evaluation, sent by the primary member (since 40) | `job_id`, `shards` |
| `EvalShardRequest` | Request for the next shard of a split evaluation. `finished`: the last completed shard. `held`: the shard still in progress (40 onward, `held` is 55 onward). Requests with `finished` set travel on the bulk lane behind the shard's `EvalResult` batches. | `job_id`, `have_source`, `finished`, `held` |
| `GuestChannelData` | Output bytes of a guest channel, at most 32 KiB (since 44) | `channel_id`, `data` |
| `CloseGuestChannel` | Close of a guest channel by the worker, with the shell exit code or a refusal text (since 44) | `channel_id`, `exit_code`, `message` |
| `SupportedVmKinds` | Kinds of VM that a proxy can start (since 79) | `kinds` |
| `AddedWorkers` | Complete list of the workers of a proxy, one per VM (since 79) | `workers` (`worker_id`, `display_name`, `wants_signin`) |

## Cache Query Modes

| `mode` | Request |
|---|---|
| `Normal` | The paths that live in the caches. The response contains no URLs |
| `Pull` | The held paths, each with a transfer URL. The worker streams a path without a URL via `NarRequest`. One named path can originate from an upstream cache marked `external` |
| `Push` | The paths that still require an upload |

## Evaluation Cache Messages

| Field | Content |
|---|---|
| `EvalCachePull.applied` | Keys of the segments the worker already applied to its local file |
| `Segments.keys` | Every segment key of the fingerprint across the readable caches of the project |
| `Segments.fetch` | One `SegmentFetch` per key outside `applied`: a presigned URL or an inline size |
| `Segments.stream_token` | Set only with at least one inline source |

- Inline segments arrive as `EvalCacheChunk` streams after the result. They follow `fetch` order.
- Inline segments start at offset 0 and end with exactly one `is_final` chunk each.
- Workers can forget any applied key outside `Segments.keys`. A `Miss` can clear every applied key.

## Split Evaluation Messages

| `outcome` | Worker action |
|---|---|
| `Wait { retry_after_ms }` | Ask again after the delay |
| `Source { store_path, fingerprint }` | Fetch the source from the cache, then ask with `have_source = true` |
| `Plan` | Plan the shards, then send `EvalShardsPlanned` |
| `Shard(EvalShard)` | List the shard. Pull the derivations in `drv_paths` first, a list filled only for a shard taken over from a lost member |
| `Finished` | End the job with success |

- `EvalShardSpec` fields: a `pattern`, the attribute path `set` before the first wildcard, and the `children` batch.
- `finished` fields: the shard id and the deferred sets found while listing the shard.
- A worker without work can wait up to 20 s for the answer to `EvalShardRequest`. The answer arrives as soon as there is work.
- See [Split Evaluations](../scheduler/clusters.md#split-evaluations) for the server side.

## SBOM Steps

These job steps supply the SBOM data. All of them need protocol version 80. The server can only hand out jobs that contain any of these steps to workers at version 80 or later.

| Step | Job | Result | Content |
|---|---|---|---|
| `HashNarOutputs` | `Compute` | `StepResult::OutputHashes` | Hash of each output NAR with the given algorithms |
| `HashOutputFiles` | `Compute` | `StepResult::OutputHashes` | Hash of each regular file of the outputs with the given algorithms |
| `ReadOutputFiles` | `Compute` | `StepResult::OutputFiles` | Executable files, archives, linked store paths, short file hashes for each output and text of all files matching specified filename patterns. Workers read these files inside tar, zip and `ar` archives up to one level. |
| `EvaluateDependencyDescriptions` | `Flake` | `SbomEvalReport` | License, homepage, source addresses, CPE, purl, name and store path of the source of the packages behind the given attribute paths and names |

`HashNarOutputs`, `HashOutputFiles` and `ReadOutputFiles` read outputs from the worker's local store. A worker without the output can download only this output's NAR from the Gradient cache. Workers always check the NAR hash first. The worker can then unpack the NAR into a temporary folder under `<baseDir>/unpacked-build-outputs` and skip the import into the local store. Worker processes each use their own subfolder there and hold a lock on that subfolder. Workers delete only the subfolders without a lock at startup. The cache can lack some store paths in the output's set of dependencies.

Read limits are 256 MiB of text per output, 4 GiB of expanded archive bytes, and 1,000,000 archive entries. `skipped` lists each matching file, archive and program that was not fully read. Every WebAssembly program and every Windows program with Go build info is in that list. Archive formats the worker can't open also belong in that list, such as 7z, rar, rpm, cpio, and disk images. `skipped` can hold at most 10,000 paths and 4 MiB. A limit hit and a lack of room in `skipped` both set `read_stopped_at_size_limit` to `true`.

Invalid paths in `linked_store_paths`, `interpreter` or `src_path` stay out of the report. All other report fields remain. Messages with invalid `store_path` or `drv_path` fail as a whole.

## Evaluation Messages

An `EvalMessage` can attach a message to the evaluation of the job, shown on the evaluation page.

- The server will store the message only while the job is active.
- The server will drop later messages.
- An `Error` message will fail the evaluation once the evaluation is finished.
- Sources in the reference worker: `fetch` (warnings while fetching inputs) and `build-prefetch`.
