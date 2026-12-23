<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Build over SSH

Gradient exposes its cache as an `ssh-ng://` store. `nix copy` moves store paths in and out. CI workers run builds started with `nixos-rebuild --build-host`.

**Requirements:**

- A project with a cache subscription and a worker, see [First Project](../get-started/first-project.md)
- The `TriggerEvaluation` permission on the project, needed for copying paths in and building, see [Members and Roles](../ui/members-and-roles.md)

## 1. Enable the SSH Server

```nix
# configuration.nix
services.gradient.ssh = {
  enable = true;
  openFirewall = true; # (1)!
};
```

1.  Port `2222` by default, see [`ssh`](../reference/configuration.md#ssh) for the host key and listen address.

## 2. Add a Key

Paste an OpenSSH public key line into **Settings** -> **SSH Keys** -> **Add SSH Key**.

Generate a key and print the public part:

```sh
ssh-keygen -t ed25519 -f ~/.ssh/gradient -C laptop
cat ~/.ssh/gradient.pub
```

- A key has one owner.
- The user name for SSH is the same as the project name. A user key can open all projects of that user.

### Project SSH Keys

Machines without a user account, such as a deploy host, use a project SSH key. The key belongs to one project and logs in only to that project.

- Manage project keys in **Settings** -> **API Keys and SSH Keys** of the project, or with the [REST API](../reference/api.md) under `/projects/{project}/ssh-keys`.
- Members with the `manageProjectApiAndLoginKeys` project permission can list, add and delete project keys. Adding and deleting require a sign-in in a browser.
- New keys get the permissions `viewProject`, `triggerEvaluation`, `openJobTerminal` and `useSecrets` that the member who added them has. SSH sessions check only these four permissions.
- Fingerprints belong to one user key or one project key. Two registrations of the same fingerprint produce `409`.
- Build requests from a project key record the key, not a user.
- SSH sessions that are open for a key end after deletion of the key or the project.

## 3. Add the Client Module

The `client` module registers Gradient as a Nix remote builder over SSH. CI workers then take over builds for every system listed in the configuration.

```nix
# flake.nix
nixosConfigurations.laptop = nixpkgs.lib.nixosSystem {
  modules = [
    ./configuration.nix
    gradient.nixosModules.client
  ];
};
```

```nix
# configuration.nix
nix.gradient-ssh = {
  enable = true;
  host = "ci.example.com";
  project = "myproject"; # (1)!
  identityFile = "/root/.ssh/gradient"; # (2)!
  systems = [ "x86_64-linux" "aarch64-linux" ];
  supportedFeatures = [ "big-parallel" "kvm" "nixos-test" ];
};
```

1.  The SSH user name matches the project name. Store URLs work without the `myproject@` prefix.
2.  The Nix daemon must be able to read the key as `root`. Plain `nix copy` and `nixos-rebuild` use the calling user's access to the key instead.

## 4. Use the Store

| Use | Command |
|---|---|
| Substituter | `substituters = ssh-ng://myproject@ci.example.com` plus the cache's [public key](share-a-cache.md) |
| Copy out | `nix copy --from ssh-ng://myproject@ci.example.com /nix/store/...-hello` |
| Copy in | `nix copy --to ssh-ng://myproject@ci.example.com ./result` |
| Build host | `nixos-rebuild switch --build-host ssh-ng://myproject@ci.example.com` |
| Remote store | `nix build --eval-store auto --store ssh-ng://myproject@ci.example.com .#hello` |
| Build log | `ssh -p 2222 myproject@ci.example.com nix log /nix/store/...-hello.drv` |

- Read requests can be answered from the caches the project subscribed to.
- Copied paths enter the project cache in the same way as build outputs. Only caches with signing enabled in the subscription add signatures to those paths.
- All build requests from a user or project key share one evaluation in the project's **Build Requests** task. Multiple SSH connections use the same evaluation.
- New requests add their entry points to the evaluation already running for that user or key.
- Once the evaluation has finished, further requests start a new one.
- New requests restart only the failed builds they need. Failed builds from earlier requests in the same evaluation stay failed.
- The server can refuse a build request if project storage is full or the user or key already reached 256 unfinished requests.
- Builds continue after a disconnect. Evaluations finish together with their last build.
- The Nix output lists missing systems as long as no connected worker can build them.
- Aborting an evaluation fails every unfinished build with an error, e.g. after [5 minutes without a matching worker](../concepts/evaluations-and-builds.md).
- Build logs flow back the same way local logs do. Package names lead every log line from `nix build -L`.
- Stored logs for a derivation or for a derivation output come from `nix log`, `nix-store --read-log` and `nix-store -l`. Upstream caches provide fallback.

## Verify Deployment

```sh
nix store ping --store ssh-ng://myproject@ci.example.com
```

Expected output: the store URL and `Trusted: 0`. Build requests appear in the UI under **Build Requests**.

## Limits

- `ssh://` has no support in Gradient. Use `--build-host` with the `ssh-ng://` prefix instead.
- The Nix client can't run `nix log --store ssh-ng://`. Use an SSH command to run `nix log` instead.
- [Content-addressed derivations](dynamic-derivations.md) and [dynamic derivations](dynamic-derivations.md) don't work over SSH.
- Pass `--eval-store auto` to `nix build --store`. Gradient rejects evaluation writes.

## Next Steps

- [Share a Cache](share-a-cache.md): substituter URL and public key
- [Build Before Pushing](build-before-push.md): building uncommitted changes with `gradient build`
- Every `ssh` option: [Configuration](../reference/configuration.md#ssh)
- Terminal sessions inside exec jobs: [Open a Terminal](../exec/terminals.md)
