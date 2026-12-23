<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Run Exec Jobs Without a VM

The worker can start each exec job as a systemd service on the worker host. No cloud-hypervisor guest is part of this mode.

**Requirements:**

- A NixOS host with `gradient-worker`, see [Add a Remote Worker](../guides/remote-worker.md)
- Exec jobs turned on for the instance, see [Turn On Exec Jobs](enable.md)

A small machine without `/dev/kvm` is ideal for this mode. A Raspberry Pi next to a 3D printer is one example. Jobs need a printer connected over USB. Memory use in a VM is too high.

!!! warning
    Jobs share the network, devices and files of the host. No VM stands between the project code and the host. Register such a worker only for trusted projects.

## 1. Configure the Worker

```nix
# configuration.nix
services.gradient.worker = {
  capabilities.exec = true;
  exec = {
    runWithoutVm = true;
    labels = [ "printer" ]; # (1)!
  };
};

users.users.gradient-exec.extraGroups = [ "dialout" ]; # (2)!
```

1. The app can request labels for this worker. See [Declare an Exec App](apps.md).
2. Jobs start as user `gradient-exec`. Extra groups open devices such as `/dev/ttyUSB0` to the job.

- ``exec.image``, ``exec.subnet.v4``, devices, mounts and warm guests have no effect in this mode.
- The worker can handle one exec job at a time.
- Jobs that specify ``ssh`` or ``ports`` never go to this worker.
- Jobs of a pull request from a fork go to this worker only after approval of the pull request. Before approval they wait for a worker with VMs.

## 2. Limit the Jobs

Jobs each get their own unit `gradient-host-agent@<id>.service`. A drop-in on the template unit can limit all jobs.

```nix
# configuration.nix
systemd.services."gradient-host-agent@".serviceConfig = {
  MemoryMax = "1G";
  CPUQuota = "200%";
};
```

- Jobs above `MemoryMax` fail as out of memory. The default is 80% of the host memory.
- The `cpus` and `memoryMb` requests of an app don't limit the job. Only the drop-in does.

## Job Environment

| Path | Content |
|---|---|
| `/work` | Writable checkout of the repository |
| `/home/gradient` | Home directory of the job |

- Jobs use the host network directly. `exec.allow` Network rules don't apply.
- Jobs can call `nix` through the host Nix daemon.
- Jobs find the system packages of the host, `gradient-upload` and `gradient-phase` on `PATH`.
- systemd units remove `/work` and the home directory after the job.
- Leftover directories of jobs disappear at the next boot of the host.
- Secrets in `args` of the app are visible to all users of the host in the process list. Use `env` or a sops file instead.
- Worker stops end the running job. Jobs go back to the queue for a new attempt without a retry.

## Verify Deployment

- The worker can report the `exec` feature at registration time, see [Workers](../concepts/workers.md).
- `systemctl list-units 'gradient-host-agent@*'` can list one unit while a job is active.

## Next Steps

- [Set Up an Exec Worker](worker.md): jobs in a VM for untrusted projects
- [Declare an Exec App](apps.md): requests matched against the worker
- [Workers](../concepts/workers.md): registrations, capabilities and worker sops files
- [Configuration](../reference/configuration.md): every `worker.exec` option
