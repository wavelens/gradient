<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Federation

A proxy can add workers to a Gradient server, for example one worker per VM. The proxy can hold one session on `/proto` and send the list of its workers there. All listed workers open their own sessions and take jobs like other [workers](../../concepts/workers.md). Jobs, NARs and logs never go through the session of the proxy.

```mermaid
sequenceDiagram
    participant P as Proxy
    participant S as Server
    participant W as Added Worker
    P->>S: InitConnection { federate, id }
    S->>P: InitAck { federate }
    P->>S: SupportedVmKinds
    S->>P: QueuedAndRunningWork
    P->>S: AddedWorkers { worker ID, wants_signin }
    S->>P: WorkerDecision { sign-in token }
    P-->>W: worker ID and token
    W->>S: own session with the token
    S->>W: AssignJob
```

## Permission

- Proxy registrations need `can_manage_workers`. The details appear in [Workers of a Proxy](../../concepts/workers.md#workers-of-a-proxy).
- The proxy provides the `federate` capability and needs protocol version 80 or later. The granted capabilities are in `InitAck`.
- Proxies with registrations in multiple projects need `can_manage_workers` on all registrations that proved the token.
- Sessions with `federate` receive no jobs and have no job slots. All other capabilities are off in those sessions.
- `AddedWorkers` messages in sessions without `federate` lead to error `400` and session termination.
- Added workers never get `federate`. Only the proxy can add workers.
- Proxy sessions end after `proto.workerHeartbeatTimeoutSecs` (120 seconds) without messages. The proxy can repeat an unchanged `SupportedVmKinds` every 30 seconds to keep the session open, and the server does no other work for the repeat.

## Worker List

- `AddedWorkers` is always the complete list. The server can remove every worker absent from the new list.
- Resend the list after each `InitAck`.
- `WorkerDecision` can hold one response per entry. Rejected entries do not affect other entries. Rejecting an entry can also remove that worker if the server added that worker earlier and accepted no other entry with that ID.
- `WorkerDecision` can arrive without a new list after an admin changes `max_added_workers`.
- One message can contain up to 1000 entries. Longer lists lead to error `400`. The server can ignore that list and keep the session open.
- Failed list saves produce error `503` and end the session. The proxy can reconnect and resend the list.

| Field | Refused For |
|---|---|
| `worker_id` | A value that is not a UUID, a second entry with the same ID, or the ID of a registered worker, a team worker or a worker of another proxy |
| `display_name` | An empty name or one of only spaces, more than 100 characters, or control characters |
| All entries | More accepted workers than `max_added_workers` (default 50, range 0 to 1000) |

## Sign-In of an Added Worker

- **Token:** Entries containing `wants_signin` obtain a new sign-in token at `Accepted`. The database can store only the hash of that token.
- **Handshake:** Workers connect with their own worker ID and need to send the token for peer `*`, as described in [Handshake](connection.md#handshake).
- **Single Use:** Tokens are valid for one sign-in only. All later sign-ins need a new list with `wants_signin`, including after a lost connection.
- **Server-Dialed Proxy:** `Accepted` can never carry a token in proxy sessions that the server opened. The **Token** and **Single Use** rules above don't apply to that case. The server can open such sessions for a registration with `url`. The server can then use the worker ID and registration token to open a separate connection to that URL for each listed worker. Failed connections resume after 15 seconds.

## Access of an Added Worker

- Added workers have the projects and the allowed capabilities of the proxy. Changes to the registration of the proxy apply to all of them.
- A proxy and all its workers operate for one project under `trust.isolateProjects = true`. The server stored that project for the worker ID of the proxy.
- The answer to a `ReauthRequest` of an added worker is one `AuthUpdate`, without an `AuthChallenge`. An `AuthResponse` in that session has no effect.
- Added workers don't count toward the per-address connection limit after sign-in. Connections that the server opened count toward `proto.maxConnections`.

## Lost Connections and Removal

| Event | Effect |
|---|---|
| Lost connection of an added worker | The server can hold its jobs for `proto.assignmentReclaimGraceSecs`, at most 2 minutes. The worker can [reclaim](jobs.md#abort-and-lost-workers) them after the reconnect |
| Lost connection of the proxy | The added workers keep their sessions and jobs for 2 minutes after the proxy disconnected |
| No connection of the proxy for 2 minutes | Removal of all its added workers, connected and building ones included |
| Removal of a worker from the list | End of its session with the reason `ProxyRemovedWorker`. Its jobs return to the queue at once and do not count as lost |
| Drain of the proxy | No new jobs for all its workers |
| Draining of the whole server | No queued work in `WorkTotals`. The totals of running work stay complete |
| `can_manage_workers` turned off, or the registration deactivated | End of the sessions of the proxy and of all its workers |

## VM Kinds

- `SupportedVmKinds` is the list of VM kinds that the proxy can start. A VM kind has architectures, system features, capabilities, cores, RAM, job slots and exec settings.
- VM kinds count as connected workers in the [missing workers](../scheduler/waiting-and-recovery.md#waiting-reasons) check. Jobs for a VM kind stay in the queue until the VM is connected.
- Only connected workers receive jobs. VM kinds don't.
- Capabilities that the registration of the proxy forbids are off for all its VM kinds.
- An empty list and a drained proxy don't add VM kinds to this check.

## Work Totals

- `QueuedAndRunningWork` tells the proxy the amount of work for its VMs. `queued` has one total per architecture, `builtin` included. `running` has one total per added worker.
- Each total has the number of jobs, the number of exec jobs, core seconds, millicores and RAM.
- `queued_by_job_size` can split `queued` by job size (protocol 81 and later). Each entry can store totals for all jobs of one architecture, with an expected average CPU use of up to `max_job_cores` cores and an expected RAM peak of up to `job_ram_mb`.
- Use `max_job_cores` values that start at 1 and double each step and `job_ram_mb` values that start at 2048 and double each step. Count each job once, in the entry with the smallest limits that fit it. Omit entries with no jobs.
- The limits for a job shared by several proxies come from the whole job, not from the share of one proxy.
- Separate rounding of each entry can make the sum of the entries exceed `queued` when proxies share a job. Use `queued` for the total.
- Exec jobs use the configured cores and RAM of their guest instead of expected values.
- `job_ram_mb` is the memory that the job itself must have. Compare it with the free memory available to the build, not with the total RAM of the VM. After an out-of-memory kill of a build, `job_ram_mb` is at least the memory that the next attempt must have, even when the predicted RAM peak is lower.
- `queued` counts only jobs that can start on one of the VM kinds of the proxy.
- Input fetches that no connected worker can accept belong to `builtin`. A fetch that failed on an added worker can no longer count at that worker's proxy.
- Proxies that can take the same job get equal shares of its amounts.
- The server can send the message once per second at most and only after an amount changed by at least a quarter, or from or to zero.
