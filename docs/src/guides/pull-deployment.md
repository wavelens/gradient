<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Pull Deployment

NixOS machines that fetch and switch to their newest configuration built by Gradient on their own. Machines need only outbound access to the server. No deploy host has to push.

**Requirements:**

- A task building the machine's `nixosConfigurations`, see [First Project](../get-started/first-project.md)
- The task's cache as a substituter on the machine, see [Share a Cache](share-a-cache.md#1-use-the-cache-on-a-machine)

## 1. Choose the Deployment Output

### Host System

Set the task's wildcard to the system attribute path so every machine builds its own NixOS closure:

```text
nixosConfigurations.*.config.system.build.toplevel
```

Each machine resolves to an output named `nixos-system-<hostname>-...`. Keep the host name in the configuration identical to that machine's `deployFor` value.

### MicroVM

For an imperative [`microvm.nix`](https://github.com/microvm-nix/microvm.nix) guest, set the task wildcard to:

```text
nixosConfigurations.*.config.microvm.declaredRunner
```

Configure deployment on the MicroVM host. Each hostname must match the NixOS configuration name
and the MicroVM's host-side name:

```nix
system.gradient-deploy = {
  enable = true;
  type = [ "microvm" ];
  microvm.hostnames = [ "guest" "second-guest" ];
  server = "https://gradient.example.com";
  task = "acme/machines";
  apiKeyFile = "/run/secrets/gradient-deploy-key";
};
```

For each hostname, the build result of `nixosConfigurations.<hostname>.config.microvm.declaredRunner` is being fetched into the host's Nix store,
updates the matching MicroVM's `current` runner link and restarts `microvm@<hostname>.service`.
With `type = [ "system" "microvm" ]`, the same evaluation also deploys the host system.
Each MicroVM must already exist under `microvm.stateDir` (default `/var/lib/microvms`) and must not be declarative.

## 2. Create an API Key

Generate a key under **Settings -> API Keys -> New API Key**. Set **Scope** Project to the project that owns the task, so a leaked key grants no access beyond it. Save the key on the machine as a secret, for example at `/run/secrets/gradient-deploy-key`.

## 3. Enable the Deploy Module

Add the client module to the machine in `flake.nix`:

```nix
# flake.nix
nixosConfigurations.office-pc = nixpkgs.lib.nixosSystem {
  modules = [
    ./configuration.nix
    gradient.nixosModules.client
  ];
};
```

Then turn on deployment in `configuration.nix`:

```nix
# configuration.nix
system.gradient-deploy = {
  enable = true;
  server = "https://gradient.example.com";
  task = "acme/machines"; # (1)!
  apiKeyFile = "/run/secrets/gradient-deploy-key";
  dates = "04:00"; # (2)!
};
```

1.  `<project>/<task>`.
2.  Timer schedule in `systemd.time(7)` format.

## Verify Deployment

```sh
sudo gradient-update
journalctl -u gradient-deploy
```

To run a deployment right away instead of waiting for the timer, use `gradient-update`. The journal shows which system or MicroVM runner was activated or why no deployment ran.

The message `... without a deployment for <name>` means no system matched: the `networking.hostName` of the built configuration did not match `deployFor`.

An `Error:` line in the journal means a failed fetch or activation.

A failed MicroVM restart leaves the new runner symlink installed and, like normally, preserves the previous runner under `old`.

To allow users other than root to run `gradient-update`, list them in `trustedUsers`. Those users can start the deploy service, but they can't stop or change it.

```nix
system.gradient-deploy.trustedUsers = [ "alice" ];
```

## Run Behavior

Each round evaluates the task's latest evaluation and reacts to the result.

| Latest deployment target | Action |
|---|---|
| Already active at the evaluated output | Immediate stop |
| Built | Fetch from cache and activate |
| Still building | Wait for the build, then activate |
| Failed, or evaluation failed | Stop, report in the journal |
| Host system not fetchable, or activation failed | `Error:` in the journal. Retry after 10 seconds |
| MicroVM deployment failed | `Error:` in the journal. Retry `microvm.deployRetries` times with a pause of `microvm.retryDelaySec` between retries |
| MicroVM missing, declarative, not a runner, or still failing after the last retry | Skip the MicroVM. Deploy the host system and the remaining MicroVMs, then fail the unit without a restart |

The waiting outcomes keep the unit in a successful state. The waiting service can track the task's live WebSocket. A finished build can turn into an immediate switch.

| Option | Default | Effect |
|---|---|---|
| `type` | `[ "system" ]` | Deploy the host system, imperative MicroVMs, or both |
| `deployFor` | host name | System output name when `type` contains `"system"` |
| `microvm.hostnames` | `[]` | NixOS configuration and host-side MicroVM names to deploy |
| `microvm.stateDir` | `"/var/lib/microvms"` | Host-side MicroVM state directory |
| `microvm.deployRetries` | `3` | Retries of a failed MicroVM deployment |
| `microvm.retryDelaySec` | `120` | Pause before each retry, for a MicroVM that was just restarted to recover |
| `waitForBuild` | `true` | `false` stops at once if a selected output has not been built yet |
| `websockets` | `true` | `false` checks every `pollIntervalSec` instead, for networks that block WebSocket upgrades |
| `pollIntervalSec` | `60` | Check interval without WebSockets |
| `randomizedDelaySec` | `"0"` | Spread out deployments across many machines |
| `trustedUsers` | `[]` | Users who can run `gradient-update` without root |

### Pause

Timer runs start MicroVMs that an admin stopped. These runs also replace a system that an admin enabled by hand with the built system. Stop the timer before a manual repair, then start the timer again after the repair.

```sh
sudo systemctl stop gradient-deploy.timer
sudo systemctl start gradient-deploy.timer
```

A reboot starts the timer again. The `gradient-update` command can deploy even while the timer is off.

## Next Steps

- [Share a Cache](share-a-cache.md): set up the substituter and netrc on the machine
- [Evaluations and Builds](../concepts/evaluations-and-builds.md): learn which build states a machine can wait for
