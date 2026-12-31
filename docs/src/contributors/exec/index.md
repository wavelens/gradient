<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Exec Jobs

Exec jobs start a flake app on a worker once the program is in the cache. Apps turn into entry points during evaluation. Jobs wait for the program build and then go to a matching worker. The user side is in [Gradient Exec](../../exec/index.md).

```mermaid
flowchart LR
    app["App with meta.gradient"] --> ep["Entry point"]
    ep --> created["Created"]
    created --> queued["Queued"]
    queued --> starting["Starting"]
    starting --> running["Running"]
    running --> done["Completed, Failed or Aborted"]
```

## Crate Map

| Crate | Part |
|---|---|
| `gradient-wire` | `ExecSpec`, `ExecRequirement`, `ExecInventory`, device strings, defaults and caps |
| `gradient-types` | `gradient_types::exec`, wait reasons, `exec_job.*` events, the `exec.enable` option |
| `gradient-eval` | The app leaf in the flake walk and `EXEC_APP_EXPR` |
| `gradient-worker` | Conversion of the eval result into an `ExecSpec` (`worker_pool::exec_app`), the job side in `exec/` |
| `gradient-vm` | Guest units, warm pool, devices, reattach and the guest supervisor |
| `gradient-guest-agent` | The agent inside the guest |
| `gradient-db` | Every exec statement under `gradient_db::exec_jobs` |
| `gradient-graph` | Every exec job transition and event |
| `gradient-pool` | Matching (`WorkerCaps::fits_exec`) and device holds |
| `gradient-scheduler` | Loading, placement, dispatch, wait reasons and pre-warm counts |
| `gradient-proto` | Phases, program start, logs and the inventory on the session |
| `gradient-web` | `/exec` endpoints, browser terminals and the project and task switches |
| `gradient-ssh` | SSH logins into exec jobs |

## Entry Points

- Attribute sets with `type = "app"` are leaves of the traversal. Apps without `meta.gradient` build the `program` derivation and don't get exec jobs.
- `EXEC_APP_EXPR` can read the block. Apps without exactly one derivation output in the string context of `program` fail with a message.
- The eval cache can resolve `image` to `config.system.build.gradientGuest`. Images get a second entry point, `<attr>.passthru.gradient.image`.
- Specs live as JSON in `entry_point.exec`. Exec entry points reference the program derivation in `entry_point.derivation`.
- The graph writer can refuse an entry point before insertion, with a message.

| Message | Check |
|---|---|
| `exec jobs are disabled on this instance` | `exec.enable` off, checked first |
| `exec jobs are disabled for this task` | `task.exec_enabled` off |

- Refused programs also lose the image entry point, even in a later batch.
- Restarts copy `entry_point.exec` along with the entry point.

## Placement

- `ExecSpec::requirement_on` can build the `ExecRequirement` from the spec and the worker `defaults`. Defaults only fill fields the app left out.
- `ExecInventory.allow` can restrict every field. Requirements outside `allow` make the worker unfit, without a downgrade.
- `ExecSpec::limits_on` can clamp `timeout`, `maxSilent` and `retries` to the caps of `allow` at dispatch.
- Placed jobs hold their devices and guest size until the end of the attempt, see [Guest Sizes](#guest-sizes). Held parts are never free, even before the next `WorkerMetrics`.
- Exec jobs skip the build scoring rules, see [Scoring](#scoring).
- Exec jobs count as `RamNeed::Predicted(memory_mb)` for builds placed on the same worker.
- Only workers without draining and with access to the job's project count, for placement and for wait reasons.
- `WaitingReason::ExecWorkers` can specify unmet labels, devices, mounts, guest size, node count, custom image, network, SSH, or ports.
- `fits_exec` and `exec_unmet` share the field checks of `ExecFit` in `gradient-pool/src/exec_fit.rs`.
- Jobs under `UnplaceableExecJobs` fail after 300 seconds when unmet requirements stay the same or no matching worker can take the job. Set task option `wait_for_workers` to disable this. The timer does not write state to disk. Server restarts start the count again.
- `ExecUnmet` can hold only the architecture when zero exec workers of the job's architecture connect.

### Scoring

`gradient_pool::score::exec` can rank the exec jobs for a worker asking for one. The terms add up, and the highest total wins.

| Term | Points |
|---|---|
| `ExecWarmGuest` | `30` for a worker with a usable warm guest |
| `ExecProgramCached` | `300` minus the download seconds of the missing program closure at 100 MB/s, `0` without a measurement |
| `ExecDeviceFit` | `600` times the share of the idle worker devices in the request, `600` on a worker without idle devices |
| `ExecWaitTime` | One point per second in the queue, at most `3600` |

- Usable warm guests need a job without a custom image and the same `cpus` and `memory_mb` as an entry of `ExecInventory.warm_guest_sizes`.
- `ExecWarmGuestElsewhere` can veto a worker without a usable warm guest. The veto needs another worker with free capacity and a usable warm guest for the job.
- Vetoes end after 2 dispatch rounds, and the cold worker can start the job then.

### Multi-Node Jobs

Apps with `nodes > 1` turn into one `exec_job` row per node and a single [cluster job](../scheduler/clusters.md#exec-jobs). The cluster planner can place, prepare and start those nodes.

| Part | Value |
|---|---|
| Rows | `exec_job.node_index` from 0 to `nodes - 1`, unique per entry point (`idx-exec_job-entry_point-node`) |
| Cluster | `cluster_job` with `same_zone = true`, `retry_budget = 3` |
| Members | One `cluster_member` per row, `role = "node"`, `primary = false`, no `pin`, member index = node index |
| Requirement | `ExecRequirement.nodes` against `allow.nodes`. `nodes > 1` sets `network` |
| Master | Node 0 |
| Master port | `master_port` in `take_placement`, from `allow.ports` of the node 0 seat |
| Devices | Held per seat until the end of each node attempt |
| Wait reason | `unmet.nodes = N` while no zone holds `N` workers with a fit against device totals |

- Master port: 29500 when the range boundaries cover it and the job's `ports` exclude it. Other setups take the lowest port of the range outside `ports`.
- Warnings go out for fully forwarded ranges. Such ranges leave the cluster unplaced.
- Node attempts keep the port in `exec_job_attempt.master_port`. Nodes get the port from `JobContext.master_port`.
- Each node has its own job key `exec:<id>`, attempts, phases, logs, outputs and job token.
- List views and job pages treat node 0 as the job. Endpoints accept any node row ID and resolve the siblings with `nodes::nodes_of`.
- List views and events pull the combined node status from `nodes::aggregate_status`. Any open node: `Running` if one node runs, else the lowest open status. All final: `Aborted`, then `Failed`, then `Completed`.
- Status events go out under node 0 only. `exec_job.phase` events go out for every node with the field `node`.

## Pre-Warm Counts

Workers get `ServerMessage::PreWarmVms { count, sizes }` as an absolute target of guests to boot ahead. `sizes` can list a `WarmGuests` entry per `cpus` and `memory_mb` of the upcoming jobs. `count` is the sum, the only part for workers below protocol 54.

- Exec entry points from a running evaluation without a job join the upcoming set. Jobs in `Created` or `Queued` belong to the same set.
- Custom images keep their jobs out of the count. Jobs waiting for a manual start stay out of the count too.
- The scheduler can refresh the counts after new capabilities, an exec pass, a recorded eval result and an abort.
- Counts go out only on change. New connections start at 0.

Future jobs add one guest per node. Nodes each get a separate worker in one zone. All worker counts sum to the required guest count.

Four conditions define a qualifying worker. The worker is not in drain mode. The job can fit within the device total. The worker can access the job's project. The worker can report a nonzero `max_server_requested_warm_guests`. Workers report that value as `maxPreWarm` minus `preWarm`.

Jobs with the fewest qualifying workers go first. Assign each node to a qualifying worker with free capacity and the fewest assigned guests. Break ties with the lowest worker ID. Jobs with no zone that can hold qualifying workers for each node skip that count. Workers below protocol 64 count as unlimited.

## Lifecycle

| Status | Meaning |
|---|---|
| `Created` | Waiting for the program (and image) build, the `dependsOn` attributes or a manual start |
| `Queued` | Builds cached, waiting for a worker |
| `Starting` | Attempt open, program not started yet |
| `Running` | The worker reported `ProgramStarted` |
| `Completed`, `Failed`, `Aborted` | Final |

- Dispatches open an attempt in `exec_job_attempt`. Attempt end reasons are `Completed`, `Failed`, `Timeout`, `Lost` and `Aborted`.
- `Failed` and `Timeout` lead to a restart while `retries_left > 0`, one retry per restart.
- `Lost` attempts never use a retry. Ten losses in a row fail the job.
- Final reasons for these jobs append the failure text the worker reported when every loss in that row reported the same text. Otherwise, those reasons keep the generic text.
- Late reports for a closed attempt change nothing. Aborted jobs don't restart.
- Specs with `manual_start` (Nix `dependsOn = null`) create rows with `waits_for_manual_start`. Those rows stay `Created` and don't queue.
- `exec_jobs::create` can match `ExecSpec.depends_on` against `entry_point.eval` of the evaluation. `exec_job.waits_for_entry_points` can hold the matched entry points and everything those entry points wait for, the own entry point excluded.
- Rows in a wait cycle or with a positive pattern without a match start as `Failed`. Interactive evaluations from `gradient run` skip `depends_on`.
- Rows behind a row with `waits_for_manual_start` in `Created` count as waiting rows too, through `exec_jobs::waits_for_manual_start_sql`.
- Settle passes queue a row once the builds of every entry point in `waits_for_entry_points` succeeded and their exec jobs are `Completed`.
- A failed build or a `Failed` or `Aborted` exec job of such an entry point can fail the row.
- Waiting rows stay out of `has_open_exec_jobs` and the consistency check. Evaluation can finish without them.
- `run_again::requeue` can clear the flag on every node. The next settle pass can queue those nodes once builds finish.
- Waiting rows carry the wait reason `manual_start` in the job JSON.
- Status changes emit `exec_job.queued`, `started`, `phase`, `completed`, `failed` or `aborted`, see [Events and Webhooks](../../reference/events.md).
- Logs share storage for build logs and a `build_log_chunk` table per attempt ID. All server instances can read the logs from there. Logs can lag up to 30 seconds behind while exec jobs run. Deep GC can retain logs for all exec attempts.

The single-job rules above don't apply to multi-node jobs. `exec_verdict` can decide one fate for all nodes. A single `ExecClusterSettled` graph transition can assign that fate.

| Fate | When | Nodes | Retries |
|---|---|---|---|
| `Complete` | Every node completed | `Completed` | - |
| `Abort` | A node aborted | Every node `Aborted`, no restart | - |
| `Retry` | A node lost (`Lost` end reason) | Every node `Queued` from its last phase | None used, counts against `retry_budget` |
| `Restart` | A node failed or timed out, without `keepRunning`, `retries_left > 0` | Every node `Queued` from its last phase | One per restart on every row |
| `Fail` | Same without retries, or a failure with `keepRunning` after the last node ended | Each node with its own end, survivors `Aborted` | - |

- `ExecCluster.retries_left` is the lowest `min(retries_left, retries_cap)` over the seats.
- `Restart` counts in `cluster_job.attempts_outside_budget` and never against `retry_budget`.
- A requeue after a server stop doesn't count against the budget.
- Nodes of a started job wait for a worker after a lost connection. A node back on the same server instance within the grace period can continue. The fate of a node lost after the grace period is `Retry`.
- Nodes of a stopped server instance wait for the grace period. Every node worker back on one server instance can continue the attempt there.
- Nodes back on different server instances return all nodes to `Queued` from the last phase. A grace period without every node back has the same effect.
- Late reports from survivors after a server stop change nothing.
- Only node 0 can activate `gradient/continue.json`, once every node completed.

### Held Guests

`exec_job.keep_vm_running` can hold the guest after the program exit. `ExecJob.keep_vm_running` carries the switch at dispatch, `ServerMessage::ExecKeepVmRunning` later.

| Step | Effect |
|---|---|
| `Exited` while held | The worker sent `JobUpdateKind::ProgramExited`. `exec_job.program_exit_code` keeps the code, the job stays `Running` |
| Release | The worker reported the result of the recorded code |
| `GuestShutdown` while held | Same as a release |
| `GuestShutdown` during the program | The worker sent `JobUpdateKind::AbortRequested`. `abort_exec_job` ended the job `Aborted` |

- A switch set after dispatch makes the server send it again through `ProgramStarted`.
- Workers on another server instance get the switch through `dispatched_job.keep_vm_running_send_requested_at`.
- The worker stores the switch in `guests/<id>/keep-vm-running`. A reattach after a restart reads it from there.
- A new attempt clears `program_exit_code`. A finished job clears `keep_vm_running`.
- The worker waits up to 30 s for the abort after `AbortRequested`. A guest lost during that wait never ends the attempt as `Lost`.

### Job Tokens

| Step | Effect |
|---|---|
| Dispatch | `mint_job_token` can mint `GRJ_` plus 64 alphanumeric characters into `JobContext.token` |
| Attempt insert | The graph writer can store the lowercase hex SHA-256 in `exec_job_token`, in the attempt transaction |
| Attempt close | `attempts::close` can revoke the tokens of the attempt in the same statement batch |

- Tokens expire `timeout + 3600 s` after dispatch. 30 days cover the case with no timeout.
- New attempts get a fresh token. Route scope and the rights of a token live in [Exec Actions](actions.md#job-principal).

### Phases

- Programs post phases to the agent with `gradient-phase`. Agents append `::gradient-phase:: <name>` to the output log. They send `Phase` afterwards.
- Names hold 1 to 128 printable characters. Payloads cap at 65536 bytes. A call to `SecretRedactor::redact` can process each payload.
- Workers accept 10000 phases and 64 MiB of phase data per attempt. The job log gets one line about dropped phases.
- The scheduler can put the last phase into `JobContext.last_phase` of the next attempt.

### Abort at the End of a Phase

- `gradient-phase --abort finish` posts `/phases?name=<name>&finish_on_abort=true`. The flag lands in `exec_job_phase.finish_on_abort`.
- Aborts without `force` on running single-node programs leave the attempt open. These aborts make the server set `exec_job.abort_requested_at`. The server doesn't read the phase flag. The guest agent can kill the program immediately unless the current phase started with `--abort finish`. Jobs with a program that never started, or already finished, abort right away.
- Schedulers send `ServerMessage::StopJobAtPhaseEnd` and repeat it after `ProgramStarted`. Workers on a protocol older than 76 get `AbortJob` instead. Workers forward `StopAfterPhase` to the agent. Agents on a guest protocol older than 13 receive `Kill`.
- Workers on another server instance get the stop through `dispatched_job.stop_after_phase_requested_at`.
- Waiting aborts turn off `keep_vm_running`. Exited programs never leave the VM running. Workers that reattach jobs after a reconnect receive the stop again.
- The agent can kill the program on the next phase call and return 409. Attempts that end with `abort_requested_at` still set put the job in `Aborted` with no retry.
- Three cases skip the wait and abort at once: a request with `force: true`, any multi-node job and a guest shutdown.
- The same rules cover cancellation of an evaluation. The evaluation action `force_abort` can stop jobs that wait for the phase to end.

### Outputs

```mermaid
flowchart LR
    agent["Agent POST /outputs"] -- "UploadStart, UploadChunk, UploadEnd" --> worker["GuestUploads"]
    worker -- "UploadRequest ExecOutput" --> server["Session"]
    server --> store["exec-outputs/job/path"]
```

| Part | Step |
|---|---|
| Agent | Streams the request body over vsock, refuses `gradient/tree.patch` from the program |
| Worker | Stages each upload in `guests/<id>/outputs/<upload_id>`, then `push_exec_output` with a passthrough grant |
| Server | `place_exec_output` adopts the file into `exec-outputs/<job>/<path>`, `record_exec_output` upserts `exec_job_output` |

- `follow` can wait for open uploads before mapping `Exited`. All outputs reach the store before the attempt is over.
- The agent can upload `gradient/tree.patch` after the post-script. The upload can happen before `Exited`.
- Paths pass `check_output_path` when relative and `/`-separated. Paths don't allow empty, `.` or `..` segments. The limit is 1024 bytes.
- The evaluation GC can delete the output files of `GcReport.deleted_exec_jobs` right after the commit of each GC part. Task and project deletions leave objects in place. The deep GC pass `exec-outputs` can delete those objects.

### Continuations

`exec_job_continuation` can hold one row per job with a `gradient/continue.json` output. Rows move from `Recorded` to `Queued`, then `Done` or `Failed`.

- New attempts drop a `Recorded` row.
- Queued rows keep evaluation `Building`. Find the full sequence in [Exec Actions](actions.md#continue-evaluation).

## Guests

Exec jobs start in their own cloud-hypervisor guests. Guest units, pools and devices belong to `gradient-vm`. Jobs don't appear in `gradient-vm`. Code in `gradient-worker/src/exec/` can convert an `ExecJob` to `gradient-vm` calls.

```mermaid
flowchart LR
    worker["gradient-worker"] -- "systemd D-Bus" --> unit["gradient-guest@ID.service"]
unit <--> vm["gradient-guest-vm@ID.service"]
    vm --> ch["cloud-hypervisor"]
    unit --> fs["virtiofsd"]
    worker -- "api.sock" --> ch
    worker -- "vsock.sock" --> agent["Guest agent"]
```

| Part | Location |
|---|---|
| Guest unit | Instance `gradient-guest@<id>.service` of the template in the NixOS module at `gradient-guests.slice` (start through D-Bus) |
| Supervisor | Main process of the unit, `gradient-worker --guest-supervisor <dir>` as root with the worker's group |
| Guest directory | `/var/lib/gradient-worker/guests/<id>/`, mode `0710`, group `gradient-guests` |
| Files | `state.json`, `console.log`, `serial.sock`, `console.sock`, `sockets/api.sock`, `sockets/vsock.sock`, `control.sock`, `guest-store.sock`, `writable-store.img`, `work.img`, `mounts/<name>.sock` |

- All virtiofsd, tap and USB/IP bindings belong to the supervisor. cloud-hypervisor can run as the dynamic user `gradient-guest-<id>` inside `gradient-guest-vm@<id>.service`. The two units bind to each other in both directions. The worker process does not include a guest.
- NixOS switches leave both units of a running guest alone. The next guest can use the new unit files.
- Workers drive the cloud-hypervisor API, the supervisor control socket and the agent over hybrid vsock.
- The supervisor can check every request against the devices, mounts and bridges in the unit environment. These values come from the NixOS module, not from the worker.
- State files hold the unit, the vsock CID, held devices, mounts and a job record without the token.

### Guest Store

Guests never see the host store. Images bring the closure of their own system as a read-only disk.

| Layer | Guest path | Source |
|---|---|---|
| Lower | `/nix/.ro-store` | `store.img` of the image, an erofs disk with serial `nix-store` |
| Upper | `/nix/.rw-store/upper` | `writable-store.img` of the guest, an ext4 disk with label `writable-store` |
| Store | `/nix/store` | overlayfs of both layers |

- `nixosModules.guest` can build `store.img` from `closureInfo` of the toplevel. Disks also hold a Nix database for exactly that closure.
- Workers create `writable-store.img` with `mkfs.ext4` before `vm.create`. Images are sparse and `exec.guestStoreMb` in size.
- Writable store disks belong to the guest directory and go away with the guest.
- The guest `nix-daemon` can open a `local-overlay://` store over a `read-only` local lower store.
- `gradient-guest-store.socket` can start `nix-daemon --stdio` per vsock connection on port `GUEST_STORE_VSOCK_PORT` (7001).
- `GuestStorePassthrough` can pass `guest-store.sock` through to that port. Workers open a `LocalNixStore` on the socket.
- `ensure_path` can fetch the program closure from the Gradient cache into the guest store. Paths of the image stay untouched.
- Fetches start after the first agent answer of the job. Warm guests need no job data before then.
- `vsock_loopback` stays unloaded in the guest. Job processes can't reach port 7001 from inside.

### Pre-Warm

- Workers pause a guest after the first agent answer.
- Warm guests belong to a size, by `cpus` and `memory_mb`. `warm_targets` in `gradient-vm/src/pool.rs` can turn the last `PreWarmVms` into a target per size.
- `preWarm` guests of the image size come first. Upcoming jobs of the image size count against them.
- The other asked guests share `maxPreWarm` minus `preWarm`. Asked sizes receive one guest each before a second round starts.
- Sizes with more upcoming jobs come first, then the image size, then the smaller size.
- Jobs of the image size alone lead to the target `max(preWarm, min(count, maxPreWarm))`.
- Warm guests of a size above its target stop. Jobs short of budget can stop warm guests of any size.
- `ExecInventory.warm_guest_sizes` can report the warm guests per size. Workers below protocol 54 report the most common size in `warm_guest_size`.
- New connections start at count 0. Warm guests above the target stop.
- Jobs take a warm guest, or boot a new one when none is warm. Replacement boots launch right after.
- Server `Draining` can end new boots. Warm guests stop once no exec job is active.

### Cloud-Hypervisor Calls

| Call | Use |
|---|---|
| `vm.create`, `vm.boot` | Boot from `kernel`, `initrd` and `guest.json` of the image, `store.img` as a read-only disk, `writable-store.img` as a writable disk |
| `vm.pause`, `vm.resume` | Warm guests |
| `vm.add-device` | VFIO devices |
| `vm.add-disk` | `work.img` as `/work`, serial `work` |
| `vm.add-fs` | Mounts, one virtiofsd each. `/work` for agents below guest protocol 5 |
| `vm.add-net` | Tap on `exec.bridge` for networked jobs |
| `vm.remove-device`, `vm.shutdown`, `vmm.shutdown` | Teardown |
| `vm.info` | Paused check of a warm guest after a restart |

### Devices, Mounts and Network

| Kind | Path into the guest |
|---|---|
| VFIO | PCI hot-plug, device bound to `vfio-pci` on the host |
| `/dev` file | Byte copy over vsock, a pty at `/dev/gradient/<name>` in the guest |
| USB | `usbip bind` on the host, attached in the guest over vsock |
| Mount | virtiofs at `/mnt/<name>`, `perJob` mounts get `<path>/<guest id>` |
| Network | Tap `gr-tap-<cid>`, a leased guest address, bridge address as gateway |

- USB devices attach through one vsock connection per device. The supervisor can check that the guest imports only the device of the job.
- Devices keep their hold until teardown. Held devices don't appear in the advertised inventory.
- `GuestAddresses` lease the lowest free host above the bridge address of `exec.subnet.v4`. Leases end at guest teardown or at a released cluster hold.
- A call to `AddressLease::network` adds `GuestNetworkIpv6` together with `exec.subnet.v6`. Guest IPv6 addresses use the IPv6 subnet plus the host offset of the IPv4 lease. The first host in the IPv6 subnet is the gateway.
- The supervisor derives an IPv6 address from the checked IPv4 address in `PrepareTap`. A single `nft` call adds the IPv4 and IPv6 set entries. The supervisor also writes a permanent neighbour entry (`nud permanent`) for the guest on the bridge.
- Agents for guest protocol 11 turn off router advertisements, duplicate address detection, and link-local addresses before link-up. These agents then configure a static IPv6 address and the IPv6 default route.
- Full subnets end the job with ``No free guest addresses in `exec.subnet.v4` ``.
- Guests resolve names through the forwarder on the bridge, or through `exec.nameservers`.
- Teardown is always an explicit step. Dropped tasks leave the guest running.

### Guest Sizes

Guest sizes follow the device path. `GuestSize { cpus, memory_mb, disk_mb }` travels in `ExecSpec.guest` and `ExecRequirement.guest`.

| Step | Part |
|---|---|
| Worker | `GuestBudget` in `gradient-vm/src/budget.rs` with the total from `ExecArgs::guest_budget`. `hold` returns a `BudgetHold` or `None` |
| Report | `ExecInventory.guest_capacity` with `{ total, free }` per resource |
| Server hold | `AssignedJob.guest` through `WorkerPool::hold_exec`, subtracted by `effective_free_amount` |
| Fit | `ExecFit::guest` in `fits_exec`, free for placement, total for wait reasons and pre-warm counts |

- Old workers report all-zero capacity. Such workers fit every size.
- Warm guests hold a `BudgetHold` of the image size. Refills start only when the budget can hold a boot.
- `GuestPool::take` can hand out a warm guest only when `cpus` and `memory_mb` match. Other sizes boot cold from `GuestImage::sized`.
- Missing budgets at boot end the attempt with `the worker has no guest budget left for this job`, a transient error.
- Job holds drop in `retire` with the devices and the guest address.
- Reattach operations adopt `GuestState.size` with `GuestBudget::adopt`, even above the total.

`build_work_disk` in `gradient-worker/src/exec/work_disk.rs` can turn the checkout in `work-staging/` into `work.img`.

1. A sparse image results from `mkfs.ext4 -q -F -L work -d <staging> work.img <diskMb>M`. Budget totals cover the full size, not the sparse one.
2. A full image can fail the job with `the checkout does not fit in diskMb = <n>`. That error is permanent.
3. Cleanup steps remove the staging directory. `vm.add-disk` can attach the image.
4. The agent can find the disk with serial `work` in `/sys/block` and mount it as ext4 on `/work`. The guest setup needs `work_disk` for this. The agent needs no udev link.

### Worker Restart

| `stopGuestsWithWorker` | Stop | Next start |
|---|---|---|
| `true` | Abort of every exec job, reported `Canceled`, then all guest units stop | Leftover guest units stop |
| `false` | Exec jobs stay active, builds and evaluations abort | Reattach |

Reattach can sort guest units and state files into four groups.

| Unit | State file | Result |
|---|---|---|
| Active | With job | Busy, the job resumes |
| Active | Without job | Warm, adopted when `vm.info` reports `Paused` |
| Inactive | Present | Lost, directory removed |
| Any | Unreadable | Unit stopped, directory removed |

- Resumed jobs show up in `RunningJobs` of the first connection. The server can keep their assignments for the reclaim grace.
- Agents replay output from the byte count in `job-logs/<key>.accepted`.
- Busy guests without a sent job never resume. The server can count a lost attempt.

### Custom Images

Jobs with `meta.gradient.image` boot a guest image of their own. The image is the `gradientGuest` output of a NixOS system with `nixosModules.guest`. Placement can pick only workers with `ExecAllow.custom_images` (`exec.allow.customImages`).

1. `guest_source` in `gradient-worker/src/exec/job.rs` can return `Warm` or `Custom(<image>)`. Workers without custom images fail the job with `custom images are not allowed on this worker`.
2. `ensure_path` can realise the image on the host. A GC root can keep the image alive until teardown.
3. `GuestImage::load` can read `kernel`, `initrd`, `store.img` and `guest.json` like the worker image. Images without `store.img` fail with `guest image <path> has no store.img`.
4. `GuestPool::boot_custom` can take a CID from `next_cid` for `Guest::boot`. Warm guests, the warm target and `PreWarmVms` stay untouched.
5. Checkout, plug, `RunJob`, follow and teardown match a warm guest job. Custom guests never go back to the pool.

- `cpus` and `memory.size` follow the job size, through `GuestImage::sized` of the worker image.
- A boot wait can take up to `GUEST_BOOT_TIMEOUT` (120 s). Images with no `toplevel/etc/systemd/system/gradient-guest-agent.service` then fail with `guest image has no gradient agent, import the gradient.guest module`.
- `attempt_end_reason` can move `GuestBoot` to `Failed` when a job has an image.
- These attempts consume one retry. Warm guest boot failures stay `Lost`.

## Guest Agent

The agent `gradient-guest-agent` can accept the worker on vsock port 7000. Frames use the codec of `gradient-wire`, versions agree on `GUEST_PROTO_VERSIONS`. The agent can accept connections from the host only. Connections without a handshake end after 30 seconds.

| Worker to agent | Effect |
|---|---|
| `Attach { output_offset }` | Output replay from the offset, then `ProgramStarted` and `Exited` once known |
| `RunJob` | The job, accepted once per agent life |
| `Kill` | SIGTERM to the program group, SIGKILL after 10 s |
| `StopAfterPhase` | `Kill` at the next phase call, at once outside a phase with `--abort finish` |
| `UploadSettled { upload_id, error }` | Answer of the server to one output upload |

| Agent to worker | Worker result |
|---|---|
| `ProgramStarted` | `JobUpdateKind::ProgramStarted`, the job moves to `Running` |
| `Output`, `OutputDropped` | Log chunks, a note on dropped bytes |
| `Phase` | `JobPhase`, dropped above 64 KiB |
| `UploadStart`, `UploadChunk`, `UploadEnd` | One output upload, guest protocol version 3 |
| `SetupFailed` | `GuestBoot` if the guest caused the failure (such as a missing disk), else `Permanent`. Guest protocol version 15 tells the cause |
| `Exited` | `Permanent` for a non-zero code, or a [held guest](#held-guests) |
| `JobLost` | `Transient`, sent by a restarted agent |
| `GuestShutdown` | Guest protocol version 6, see [Held Guests](#held-guests) |

- Stops of `gradient-guest-shutdown` trigger `gradient-guest-agent shutdown`. Calls to `POST /shutdown` on the local API of the agent yield `GuestShutdown`.
- Polkit rules in `nixosModules.guest` allow `poweroff`, `reboot` and `halt` for `gradient`.

### Job Steps

1. Resolve placeholders in `args` and `env`. Unknown placeholders fail the setup.
2. Write `/run/gradient/context.json` and `/run/gradient/secrets/<name>` with mode `0400`. Write the CLI config `/home/gradient/.config/gradient/config.toml` with mode `0600`.
3. Write `/run/gradient/phase-payload` for a job with an earlier phase.
4. Mount the `/work` disk and the virtiofs shares.
5. Configure the network and `/etc/resolv.conf`.
6. Start the device bridges over vsock and attach USB devices.
7. Execute `/etc/gradient/pre-script` as root. Start the program as `gradient` in `/work/<RunJob.flake_dir>`. Then run `/etc/gradient/post-script` as root.
8. Upload the diff of `/work` against the start commit as `gradient/tree.patch`. Untracked files count too. An empty diff triggers no upload. The diff can take up to 5 minutes and 64 MiB. A child process of the agent with the user `gradient` can create the diff. Files above the limit stay out of the patch and the job log can list up to 20 of them.

- `GRADIENT_*` variables win over app `env` of the same name.
- Output from programs can land in `/run/gradient/output.log`. Only the last 64 MiB stay.
- `127.0.0.1:7777` handles `POST /phases?name=<name>&finish_on_abort=<bool>`, `POST /outputs/{*path}` and `POST /redact`. `gradient-phase`, `gradient-upload`, `gradient pr open` and `gradient pr set-comment` hit those routes.
- Timeouts belong to the worker watchdog. Workers log the timeout line, send `Kill` and wait up to 10 minutes for open uploads, the post-script and `Exited`.
- Workers queue up to 64 messages for the guest agent. They treat the agent as gone if it reads no message for 10 seconds.

### Guest Channels

Numbered guest channels connect browser terminals and SSH sessions to a running job. The server can issue a new `channel_id` for every channel.

```mermaid
flowchart LR
    client["Browser or ssh"] --> server["Server"]
    server -- "OpenGuestChannel" --> worker["Worker"]
    worker -- "OpenChannel" --> agent["Guest agent"]
    worker -- "console.sock" --> supervisor["Guest supervisor"]
    supervisor -- "serial.sock" --> ch["cloud-hypervisor"]
```

| Kind | Worker side | Guest side |
|---|---|---|
| `Shell { pty, attach: false }` | Agent | A new `bash` next to the program |
| `Shell { pty, attach: true }` | Agent | The terminal of the program |
| `Forward { port }` | Agent | A TCP connection to `127.0.0.1:<port>` |
| `Console` | Supervisor, over `console.sock` | The serial console |

- The agent frames `OpenChannel`, `ChannelData`, `Resize` and `CloseChannel` require guest protocol version 2. Server messages live in [Messages](../proto/messages.md).
- Data frames top out at 32 KiB. Agents queue 256 input chunks per channel. Agents close a full channel with `the guest stopped reading the channel input`.
- Output follows a window like SSH. The server opens each channel with `max_unread_output_bytes` (1 MiB) and reports the bytes the client has read with `GuestChannelTotalOutputBytesRead`. The worker passes both to the agent as `OpenChannel.max_unread_output_bytes` and `ChannelTotalOutputBytesRead`, guest protocol version 9. The agent stops reading the PTY, the TCP connection or the output log while it is a full window ahead of the client.
- Shells and forwards of a job without `ssh` fail the worker checks. Ports outside `ports` and agents below version 2 fail too.
- Channel traffic can never move the `maxSilent` deadline.

| Program terminal | Behaviour |
|---|---|
| Start | `ssh = true` sets `RunJob.program_pty`. The program starts on a PTY with `TERM=xterm-256color` at 80x24 |
| Output | PTY output goes into the output log like piped output. Typed input echoed by the PTY counts as output |
| Attach | Attached channels follow the output log from the attach point. Input and resizes go to the program PTY |
| Close | Closing an attached channel leaves the program active. The program exit closes every attached channel with its exit code |

| New shell | Behaviour |
|---|---|
| User | `gradient` with the job groups, in its own session on a PTY |
| Environment | `/work`, the environment of the program, `TERM=xterm-256color` only on a PTY |
| Without PTY | Pipes, stderr merged into stdout |
| Close | SIGHUP to the process group, SIGKILL after 2 s |

| Console | Behaviour |
|---|---|
| Supervisor | Holds `serial.sock`, appends every byte to `console.log`, accepts one client on `console.sock` (mode `0660`) |
| Replay | New clients get the last 64 KiB of `console.log` first. Clients lose the connection after 5 s of no reads |
| Viewers | The worker keeps its own 64 KiB scrollback for each new viewer. The oldest viewer holds the input |
| Read-only | Later viewers get a read-only notice once. The next viewer takes the input when the holder leaves |
| Worker restart | The console waits for `JobSecrets` from the agent. Agents older than guest protocol 2 get no console |
| Old guests | Guests without `console.sock` close the console channel with `this guest has no console socket` |

| Close | Effect |
|---|---|
| Either side | `CloseGuestChannel` ends the route on both sides. Later frames for the id go nowhere |
| Session end | The worker closes every channel of its exec jobs. The server closes them with `the worker disconnected` |
| Slow client | Agent channels pause output when a client is 1 MiB behind. The console, old workers and old agents close the channel with `the terminal could not keep up` at a server buffer of 8 MiB. |
| Forward refused | `nothing listens on port <port> in the guest` |
