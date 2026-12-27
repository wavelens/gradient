<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Workers

A **worker** is a machine with `gradient-worker` installed. Workers connect to the server, take jobs from the queues of projects with the worker feature enabled, and return the results to the server. The server holds no Nix. A worker handles every clone, evaluation and build.

```mermaid
flowchart LR
    fetch[Fetch] --> eval[Evaluate] --> build[Build]
```

## Capabilities

Workers declare their capabilities at the handshake. Capabilities cover the jobs and the access of a worker.

| Capability | Default | Meaning |
|---|---|---|
| `network` | on | Internet access. Needed to clone the repository, download missing inputs, substitute from upstream caches and run fixed-output builds |
| `secrets` | on | The server can send the project SSH key and exec job secrets. Needed for an SSH repository URL and for exec secrets from the server |
| `exec` | off | Start [exec jobs](../exec/index.md) on the worker |
| `eval` | on | Walk the flake and report derivations |
| `build` | on | Build derivations and upload the outputs |

- A worker with `network` can perform the fetch step for public repositories.
- A worker with `network` and `build` can run fixed-output builds.
- Exec workers start every job in a VM. Trusted hosts without `/dev/kvm` can start jobs on the host, see [Run Exec Jobs Without a VM](../exec/without-vm.md).
- A worker with `network` alone can take substitutes and downloads. No Nix build is involved in either.
- Workers without `secrets` never get an SSH key.
- An evaluating worker never downloads an input itself. The server can hand each missing input to a worker with `network`, plus `secrets` for an SSH URL. The evaluation can then pull the input from the cache.
- A project or team registration can withhold each capability through `enable_network`, `enable_secrets`, `enable_exec`, `enable_eval` and `enable_build`.
- Turning on `enable_secrets` for a worker and allowing team workers in a project need the `useSecrets` permission.

A single machine can hold every capability. A machine with a lot of memory can evaluate while smaller machines build.

## Matching Builds

Builds only go to workers supporting the derivation's system (e.g. `aarch64-linux`) and every required system feature (e.g. `kvm`, `big-parallel`). Systems come from `worker.system.architectures`, with the host platform as default. Workers read features from their local Nix store. Experimental features such as `recursive-nix` add a system feature to that store once enabled. `worker.system.features` can override the detected features.

The scheduler will score each queued job among the matching workers. The scheduler will also keep heavy builds and evaluations away from workers lacking free memory for the predicted peak. Earlier builds are the source of this prediction. `services.gradient.worker.build.metrics` can record the per-build measurements behind this prediction. The same measurements let the scheduler limit parallel builds per worker.

## Build Sandbox

- **NixOS module:** Builds use the Nix build sandbox.
- **macOS:** Nix has no sandbox by default. Turn it on with `sandbox = true` in `nix.conf`.
- **Kubernetes pods:** Builds fail in pods that can't create a sandbox. The pool setting `sandboxFallback` allows builds without a sandbox. Use it only for trusted projects. Such builds share the network and the readable files of the worker.

## Free Disk Space

Workers with less than 2 GiB of free disk space don't accept new jobs. The limit is 5% of the size on smaller disks. Workers inspect the disk for the base directory and the disk for the Nix store. New jobs start again once enough free space is available.

## Zones

Workers in a single datacenter can share a zone label, `services.gradient.worker.zone`. By default, workers carry no label. A [cluster job](../contributors/scheduler/clusters.md) that needs a fast interconnect places all of its members in one zone. Workers without a label together form one unnamed zone.

`services.gradient.worker.endpoint` specifies the address at which cluster peers can reach a worker. At cluster start, the server hands every member the endpoints of all other members.

## Access

| Kind | Registered | Serving |
|---|---|---|
| Project worker | Under one project | That project |
| Team worker | Under one [team](teams.md) | Every project granting the team's workers |
| Local worker | On the server host, automatically | Projects that grant team `server` the workers flag, or all new projects when `grantLocalWorkerToNewProjects` is true |

All jobs on a worker share the Nix store of that worker. Every worker therefore works for only one project under `trust.isolateProjects = true`. The project of the first connection is stored for each worker ID. Workers with access to more than one project at the first connection are rejected. Later registrations for other projects have no effect. A move to another project needs a new worker ID and an empty Nix store.

Workers receive jobs only from projects with a writable cache subscription. The **Readiness** card on the project page can list the workers that serve that project, the cache subscriptions, and the Git access. Each row can show the changes that its role can grant. Viewers see rows without buttons. The Git access row can show tasks that can't clone the repository on the task's **Repository** page. [Git host connection](../guides/gitea.md#git-host-connections) and deploy keys are on this page.

The server can generate a worker ID for each worker registration through the UI or CLI. The NixOS configuration and the peers line appear in the registration result one time only. See [Add a Remote Worker](../guides/remote-worker.md).

## Team Workers

Each [team](teams.md) can have workers. A team worker works with a single token for the entire team. Projects that granted the team get read-only access to these workers.

Manage team workers in the **Workers** section of the team page.

| Setting | Effect |
|---|---|
| Grant with workers | Team worker active in the project |
| `new_projects.workers` | Team workers granted to every new project |
| `enabled` | Global switch for the worker in every granted project |

A worker ID can point to a team worker or to a set of project registrations. Never to both at once.

## Workers of a Proxy

A proxy can start VMs and add one worker per VM to the server. The proxy itself doesn't process jobs. Registration of a proxy must allow the proxy to add workers.

| Setting | Default | Effect |
|---|---|---|
| **Can add workers**, `can_manage_workers`, `--can-manage-workers` | Off. On for connections to Gradient.CI. | Permission of the proxy to add workers |
| **Maximum added workers**, `max_added_workers`, `--max-added-workers` | 50 | Limit for the workers of the proxy, 0 to 1000 |

- Workers that a proxy added have the projects and capabilities of that proxy. The `via` field in the REST API worker list can hold the name of that proxy.
- Only the proxy can rename or delete those workers. Users can drain or undrain a single added worker.
- Proxy drains also cover all workers of that proxy.
- Project admins can drain added workers only for a proxy with no other project and no team.
- Admins can turn `can_manage_workers` off. The sessions of all added workers then end, and their jobs return to the queue.
- Added workers never participate in cluster jobs or split evaluation.

## Exec Secrets

Exec workers decrypt their own sops files. [Exec jobs](../exec/secrets.md) fetch the values by name. The server can't see them.

```nix
# configuration.nix
services.gradient.worker.exec.sops = {
  files = [ { path = "/etc/gradient/worker-secrets.yaml"; projects = "all"; } ];
  keyFile = "/etc/ssh/ssh_host_ed25519_key"; # (1)!
};
```

1.  An SSH private key, Ed25519 or RSA. Ed25519 keys yield an age recipient through `ssh-to-age < /etc/ssh/ssh_host_ed25519_key.pub`.

- Workers publish names and never values. Jobs that list such a name go only to the worker with that name.
- Set `projects` on each sops file entry. Use the string `"all"` or a list of project UUIDs. Jobs from other projects get the same response as for a secret that doesn't exist.
- Run `systemctl reload gradient-worker` to decrypt the files again. Failed reloads keep the previous values.
- The files need group read for `gradient-worker`. They hold ciphertext only.

## Worker Stop

A worker can stop at any time. That includes a worker with disposable VMs. Jobs survive the stop.

- `systemctl stop` and `systemctl restart` take effect immediately. Drain notices leave the worker for the server. The server won't send new jobs.
- Running jobs end at a worker stop. Those jobs go back into the server queue for other workers.
- exec jobs continue inside the guest under `exec.stopGuestsWithWorker = false` and resume after a restart of the worker.
- An administrator can also drain one worker from **Administration > Workers** or `gradient administration worker drain <id>`. The worker can keep the connection and receive jobs again after **Undrain**.
- Use **Drain All** on the same page to drain all workers at once. **Undrain All** on that page can end all drains that an administrator started.
- A team admin can drain a worker from the team workers page or with `gradient team worker edit <TEAM> <WORKER_ID> --draining true`. Use **Deactivate** instead to abort running jobs immediately.

## Related

- [Quick Start](../get-started/quick-start.md): run a worker locally
- [Add a Remote Worker](../guides/remote-worker.md): hook up extra build machines
- [Set Up Clusters](../guides/clusters.md): zones and endpoints for cluster jobs
- [Evaluations and Builds](evaluations-and-builds.md): the work a worker performs
- [Federation](../contributors/proto/federation.md): the protocol for workers of a proxy
