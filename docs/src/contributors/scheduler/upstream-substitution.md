<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Upstream Substitution

A build with outputs already available in an upstream cache is fetched, not built. The `upstream-probe` loop will ask upstream caches only about [shared builds](shared-builds.md) wanted by another build or an evaluation. The answer must decide between a passthrough (fetched from upstream, `cache_available`) and a real build.

```mermaid
flowchart LR
    D[Shared build is needed] --> P[upstream-probe]
    P -->|every output available| R[Passthrough: Substitute job]
    P -->|miss| B[Build: Build job]
    P -->|no answer| P
    R -->|narinfo References| D
    B -->|build inputs| D
```

## Probe Loop

Probe work happens over HTTP, in `gradient-scheduler/src/probe.rs`. The loop is a supervised periodic child, kept outside the [graph writer](shared-builds.md#graph-writer). A round trip inside a graph transaction can block the single graph writer, so the two stay apart.

| Constant | Value | Role |
|---|---|---|
| `PROBE_TICK` | 1 s | Pass interval while no request arrived |
| `PROBE_BUDGET` | 120 s | Supervision budget of one pass |
| `PROBE_DESCENT` | 60 s | A pass will stop descending after this. The rest must wait for the next tick |
| `PROBE_BATCH` | 256 | Shared builds per chunk and lines per recovery check |
| `PROBE_IN_FLIGHT` | 4 | Chunks waiting for upstream answers at once |
| `PROBE_SWEEP` | 60 s | Recovery check interval on an idle tick |
| `PROBE_SWEEP_BUSY_MAX` | 600 s | Recovery check interval while requests keep arriving |

- **Requests:** probe work enters through an in-memory channel (`ProbeRequests`). Batch recording must enqueue every shared build the batch walked, plus the needs-build marks the batch moved. The transition emitter (`gradient-db/src/status/effects.rs`) and the graph writer after `UpstreamHits` / `UpstreamProbed` enqueue as well.
- **Wake-Up:** requests inside a graph transaction stay staged until the commit. The commit can then wake the loop without waiting for the tick.
- **Descent:** a pass can walk the closure top-down. The loop can read the unanswered dependencies of each chunk before an answer can arrive. Those dependencies join the queue as later chunks. Up to `PROBE_IN_FLIGHT` chunks can wait for an answer at the same time.
- **Hits:** a shared build with every output in an upstream cache can stop the descent below it. The queue can drop a dependency once every parent above it hit. Parents that missed while the hit was still in flight count as covered by that hit. Requested shared builds always stay in the queue.
- **Carry-Over:** the next pass can start with the shared builds still queued when `PROBE_DESCENT` ended and with the shared builds of a failed chunk. Passes keep the ids of shared builds not reached within `PROBE_BUDGET`. The next pass can look up those ids first.
- **Recovery check:** every shared build with recorded inputs left to build, with `probed = false` set. The check must cover a process stopped between a commit and the channel send.
- **Retry:** `probed` and `probed_at` hold the answer. A user retry of a build and evaluation retries that keep the entry points clear the flag on every requeued shared build with no output in any cache. The probe can then ask again. Evaluation retries that did not finish listing entry points evaluate again from the start. All other evaluation retries inherit the entry points. Evaluation retries that evaluate from the start clear only an upstream miss older than one hour.
- **Stale Miss:** an upstream cache can gain a missed path later. Every other requeue can clear the flag on a miss older than one hour.

## One Chunk

Two functions handle one chunk. `plan_probes` can build the plan, and `probe_chunk` can apply it.

1. All requested shared builds that are wanted and not in any cache form the start of the pass. Dependencies join later chunks through the queue.
2. Drop each shared build without `derivation_output` rows. These unwalked stubs remain unanswered until a later batch walk the stub and send it again.
3. Skip outputs already stored in our cache (a `cached_path` row of the hash with a `file_hash`) or with an `external_url`.
4. Group the remaining outputs by the evaluation that name the shared build (`build_job`). The project of that evaluation pick the upstream caches.
5. `EvaluationUpstreams` (`gradient-scheduler/src/eval.rs`) can load the project and the store path mapping once per evaluation. Evaluations are asked newest first.
6. Request the `<hash>.narinfo` for every output of the chunk, once per evaluation. Each request can read the upstream caches again and write `upstream_metric`.
7. Send all hits of the chunk in one `GraphMsg::UpstreamHits` message. Then send one `GraphMsg::UpstreamProbed` message for every shared build with all outputs answered by all its evaluations, hit or miss.
8. Shared builds with output that got [no answer](#no-answer) do not appear in that message. The build for the first chunk can start before the last chunk can get an answer.

A shared build with `probed = false` do not count as a real build yet. Nothing below such a shared build can get built or handed out before the answer arrive. A build queued with "no answer yet" cannot be recalled after a worker take the job.

### No Answer

A miss count as final only after every upstream cache answered with `403`, `404`, `410` or with an unsigned narinfo. A timeout, an error status, a tripped breaker or an unreadable upstream list do not count as an answer.

- The shared build keep `probed = false` and stay unbuildable.
- The probe can query that shared build again after 5 seconds. Further errors double the delay, up to 60 seconds. Shared builds that wait only for a tripped upstream cache get a new query at the end of the earliest breaker cooldown.
- The recovery check ask again within one `PROBE_SWEEP` interval.
- The server can log one warning with the reason at the first trip of a breaker. The next warning needs an answer of the upstream cache in between.
- The evaluation can show one warning per silent upstream cache, with `upstream-probe` as the source.
- An admin can deactivate a silent upstream cache. The next pass then ask only the remaining upstream caches.

## Applying a Hit

`apply_upstream_hits` in `gradient-graph/src/record.rs` does the following.

- **Persist:** write `external_url`, `nar_hash`, `file_hash`, `file_size`, `references_list` and `deriver` to every `derivation_output` row with the same hash and no cache entry. Also write `nar_size` and `ca` where unset. All hits of a chunk share one statement.
- **Runtime dependencies:** record the narinfo `References:` line as `store_path_reference` rows of the hit path.
- **Passthrough:** set `cache_available = true` only if every output of the shared build is available upstream. A terminal-success shared build with this flag can skip its build. A failed one can become a passthrough.
- **Needs build:** update the mark for touched shared builds and for builds newly available in a cache. Send the newly needed set back to the probe.

`mark_probed` must set `probed = true` (`MARK_PROBED`) and update the needs-build marks. On a miss, the shared build remains a real build and from then on needs its build inputs.
Misses follow the gain walk (`gain_need`). Builds that are newly available in the cache follow the full walk (`update_need`). Requested builds that already missed in an earlier probe still go through the substitution check. Our cache can now hold the needed outputs.

## Upstream Selection

`gradient-core/src/upstream.rs` holds this logic. The probe and the worker cache query both use it.

| Rule | Detail |
|---|---|
| Candidates | Rows in `cache_upstream` with `kind = Http` and a URL. Rows with `WriteOnly` on the upstream or project subscription get excluded (`upstream_endpoints_for_project`) |
| Trust | A hit needs a `Sig` that verifies against the upstream `public_key` and a `StorePath` that matches the asked hash (`verified_narinfo`). An upstream without a key can never produce a hit |
| Order | Hit rate first, then average latency over the last 60 min of `upstream_metric`. Upstream caches without measurements rank last |
| At most 4 upstream caches | Queried in parallel. The fastest hit wins |
| More than 4 | Query the highest-rated cache first. A miss or error can trigger parallel queries to the next caches, up to the number of free lookup slots. Query them one at a time while no slot is free. A path that no cache can supply can require two round trips instead of one per cache |
| Timeout | 2 s per narinfo request. 30 s to wait for a free lookup slot |
| Concurrency | Upstream caches with `WantMassQuery: 1` in `nix-cache-info` and no `http1_only` each get a separate pool of `cache.upstreamHttp2QueryConcurrency` lookup slots (default 128). All other upstream caches share one pool of `cache.upstreamQueryConcurrency` slots (default 32). The probe can reread `nix-cache-info` once per hour (`refresh_stale_upstream_cache_info`). |

**Breaker:** 8 consecutive errors trip an upstream for 60 s. Transport failures count, as do any status codes outside 2xx except 403, 404 and 410. The path of a download comes from the client. Among the other 4xx codes, only 401, 408 and 429 count for downloads. After the cooldown, requests pass again and a single further error trips the breaker again. These three codes count as a miss and reset the error count. Breakers live process-wide and the cache narinfo endpoint shares them.

**HTTP/1.1 only:** requests offer HTTP/2 by default. Some upstream caches negotiate HTTP/2 and then reset streams mid-body. A NAR passed through then breaks after the `200`. Nix clients then see `HTTP error 200 (curl error: Stream error in the HTTP/2 framing layer)`.

- The add and edit forms of an HTTP upstream cache write the `cache_upstream.http1_only` column.
- Declared caches take the value from `http1_only` in `services.gradient.state`.
- Requests to such an upstream cache use a client limited to the HTTP/1.1 ALPN (`upstream_download_client` in `gradient-util/src/http.rs`).
- These upstream caches get an `HTTP/1.1` badge in the upstream list.
- `POST /caches/{cache}/upstream-caches/{id}/test` (`probe_protocol` in `gradient-core/src/upstream_source.rs`) can fetch `nix-cache-info` twice. Both requests use a single-protocol ALPN, HTTP/1.1 only or HTTP/2 only. The test leaves `http1_only` untouched. A small `nix-cache-info` over HTTP/2 can prove nothing about resets inside large NAR bodies.
- `POST /caches/{cache}/upstream-caches/{id}/test` can complete a WebSocket handshake against the upstream cache of Gradient Proto (`check_upstream_cache_reachable` in `gradient-proto/src/handler/cache_consumer.rs`). The connection then closed. The response included `kind: gradient_proto` and `websocket_handshake` probes.

## Never Copy to Cache

HTTP upstream caches with `cache_upstream.never_copy_to_cache` keep their paths outside the Gradient cache. Database checks allow the flag only when `kind = Http` is present and `encrypted_credential` is absent. Workers never receive upstream cache credentials.

- **Hold:** Treat an output with `external_url` and an active never-copy upstream cache in `verified_by_upstream` as held. A probe hit in `apply_upstream_hits` and `write_never_copy_outputs` are the two writers that create that record. `invalidate_upstream_narinfo` can delete old records for an upstream cache after admins turn on its flag. Never respond with `cached = true` for such a path before that write.
- **Lock Conflicts:** The hold write can make up to 3 attempts after a lock conflict. The push `CacheQuery` can answer with an error if the write does not go through. Workers upload nothing for that query.
- **Presence:** Held outputs act as `cached_path` rows (`sql_condition_for_output_without_cache_or_upstream_hold`) in the graph. `recompute_missing_runtime_deps` can treat held outputs as stored paths too.
- **No Job:** Passthroughs that have all required outputs go from `Created` or `Skipped` to `Substituted` without a job (`substitute_cache_available_shared_builds`). Queued and running builds keep the job. Workers on those jobs receive the answer `cached = true` and upload nothing.
- **Pull:** Pull `CacheQuery` can provide NAR URLs of upstream caches in `verified_by_upstream` for held inputs. Every project can use holds. A pull of a project without that upstream cache can end the hold in `trust.isolateProjects = true`. The output is buildable again. The job policy for workers (`AllowedUpstreams`) can still filter. Rejected workers receive `MissingInputs`. Workers drop every `CacheQuery` answer for a path outside the request.
- **Push:** Push `CacheQuery` requests query the never-copy upstream cache of the producer project. Hits first take the hold. Those hits then get the answer `cached = true`. Workers then upload none of those paths and follow none of their references. Push can record a hold in `trust.isolateProjects = true` only if every project with build jobs for the derivation can also read the upstream cache.
- **SBOM Jobs:** Jobs that read the outputs of a product release set `upload_never_copy_paths` (`gradient-proto/src/handler/inbound.rs`). Push `CacheQuery` requests of these jobs skip the never-copy upstream caches. The paths then get no `cached = true` and workers upload them to the Gradient cache.
- **Ranking:** Never-copy cache hits take priority over normal cache hits for the same output. `select_best_hit` can rank never-copy upstream caches ahead of latency. `write_never_copy_outputs` can replace normal records but not never-copy records.
- **Derivation Files:** Upstream caches never answer for a `.drv` path.
- **End of a Hold:** A hold can end on turning off the flag, deactivation, deletion, changes to the URL, key, or credentials, a miss on Pull, or demotion. `invalidate_upstream_narinfo` and `end_cache_hold` clear `external_url` and `verified_by_upstream` in one transaction. They also remove stored answers and update the needs-build marks in that transaction. A consistency check can then demote a `Substituted` build without its outputs.
- **Silent Upstream Caches:** Timeouts, error statuses, or tripped breakers never end a hold.

## Stored Narinfo Answers

- The table `upstream_narinfo` can store one answer for each upstream cache and store hash. That answer is narinfo text on a hit, `NULL` on a miss and `checked_at`.
- `probe_batch_cached` (`gradient-core/src/upstream.rs`) can read answers newer than `NARINFO_CACHE_LIFETIME` (1 hour) and query the upstream cache only for the rest. The probe loop, the query for the worker cache and the narinfo endpoint of the cache use stored answers.
- Stored hits pass a signature check against the current `public_key` on every read.
- Silent upstream caches leave no stored answers.
- `store_hash` is the hash that upstream caches receive after the mapping of the store path. Different mappings never share a row.
- Changes to the URL, key or credentials invalidate all answers for that upstream cache. Deletion can remove answers through a foreign key.
- The retention pass can delete answers older than 1 hour (`PRUNE_STALE_UPSTREAM_NARINFO_ANSWERS_SQL`).

## Substitute Jobs

`decide_build_spec_kind` in `gradient-scheduler/src/assign_mode.rs` reads the flag alone. No other input enters that decision.

| Shared build | Kind | Worker |
|---|---|---|
| `cache_available` | `Substitute` | Any |
| `builtin` system, fixed-output | `Download` | Any, no Nix store |
| Everything else, `builtin:buildenv` included | `Build` | Matching system |

The `(name, store_path)` pairs have to travel inside the `BuildSpec`. The worker never opens the `.drv` file (`gradient-worker/src/executor/substitute.rs`).

1. Skip outputs the Gradient cache already stored.
2. Identify each remaining output by `CacheQuery { external: true }`. One path per query. The server can respond from a [stored narinfo answer](#stored-narinfo-answers) that is less than one hour old. The server can query the `Http` upstream cache first, then all `GradientProto` upstream caches in parallel, for every other output. Answers of both kinds need a valid signature from the configured public key.
3. Download through a client with redirect support. A body length other than the declared `file_size` can only pass when the decompressed bytes match `nar_size` and `nar_hash`. Any other body counts as a missing output.
4. Detect compression from the magic bytes, with the URL extension as fallback.
5. Compress and upload the NAR during the download. NARs under 8 MiB wait for the download to finish. Larger NARs wait until at most 60 seconds of download time remain.
6. Compare the entire NAR with `nar_size` and `nar_hash` at the end of the download. Only a matching NAR can complete its upload. Mismatches cancel the unfinished upload.

- **Order:** Outputs of a single job download one after another. Uploads take no upload slot before they start.
- **Slow download:** An active upload can wait up to 120 seconds for new download bytes. After that, workers cancel the upload. They start a new upload once the download is complete.
- **Repeated download:** A download can start again from the first byte after a lost connection. Workers then cancel the active upload. They start a new upload once the download is complete.
- **Upload time:** Recorded upload times leave out the time in which all uploads of a job wait for a download.
- **Failed download:** Failed downloads end the job and cancel all open uploads for that job.

The job fetches nothing below the outputs. The referenced paths are shared builds in their own right, and the server marked them as needed. Build jobs keep `use_substitutes = false` in the daemon.

## Failures and the Miss Budget

| Worker error | Kind | Server |
|---|---|---|
| No upstream cache held the output, or the narinfo has no `nar_hash` or `nar_size` | `SubstituteUnavailable` | Requeue to `Queued` with no penalty |
| Upstream NAR missing, or not matching `nar_size` or `nar_hash` (`NarSizeOrHashMismatch`) | `InputsUnavailable` | Run a self-heal repair pass, then retry |
| Everything else | `Transient` | Retry |

### Escalation to a Build

- A passthrough that used up its `InputsUnavailable` / `Transient` retries enter the same budget instead of moving to `FailedPermanent` status.
- After `build.substituteMissEscalationThreshold` (default 2) missed substitutions within one evaluation, `exhaust_substitution` take action. The function clear `cache_available`, the upstream columns of the outputs, and `attempt`. The function also set the shared build to `Created` status.
- The shared build then build through the ordinary queue conditions.

## Cache Endpoints

The code is in the `gradient-web/src/endpoints/caches/` directory. All endpoints ask only the upstream caches of their cache that workers would substitute from (`kind = Http`, a URL, not `WriteOnly`, per `substitution_sources` in `gradient-core/src/upstream_source.rs`). All endpoints also skip tripped upstream caches and feed the shared breakers. Redirects are followed for NAR and log downloads.

| Endpoint | Upstream behaviour |
|---|---|
| `narinfo.rs` | The endpoint will ask every such upstream with a `public_key` in parallel for a narinfo missing from the cache. The `Sig` must verify against `public_key`, and the `StorePath` must match the asked hash. The endpoint will rewrite `URL:` to `nar/upstream/<id>/...` and append the cache's own `Sig` next to the upstream's |
| `nar.rs` (`upstream_nar`) | Trying the named upstream first, then every other one. The NAR path is content-addressed, and an upstream row may have been deleted |
| `debuginfo.rs` | Asking the upstream caches one after another, 5 s per request and 10 s in total. Every failure ends in a `404` |
| `build_log.rs` | `/log/<drv>` will answer with the local log (`X-Cache: HIT`), else the first non-empty upstream log (`X-Cache: MISS`) |

## Build Log Substitution

The code is in the `gradient-scheduler/src/log_substitution.rs` file. The scheduler will fetch the build log of the upstream after `BuildCompleted` on a `cache_available` shared build.

- **Source:** `<upstream>/log/<drv basename>` from the project's candidates (`upstream_endpoints_for_project`, best first), through `fetch_upstream_log`, the same fetch as in the cache log endpoint.
- **Limits:** the first non-empty body will win. 10 s timeout, capped at 16 MiB with a `[truncated]` marker.
- **Target:** appended to the latest `build_attempt` log, only while that log is still empty.
- **Errors:** logged and ignored.

## Related

- [Shared Builds](shared-builds.md)
- [Jobs](../proto/jobs.md)
