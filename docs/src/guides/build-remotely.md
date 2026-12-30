<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Build Remotely

Gradient can act as a remote Nix store over two transports, `ssh-ng://` and `grpc://`. Both transports build on the same workers.

**Requirements:**

- A project with a cache subscription and a worker, see [First Project](../get-started/first-project.md)
- The `TriggerEvaluation` permission on the project, needed for copying paths in and building, see [Members and Roles](../ui/members-and-roles.md)

## 1. Enable the SSH and gRPC Stores

```nix
# configuration.nix
services.gradient.ssh = {
  enable = true;
  openFirewall = true; # (1)!
};
```

1.  Opens port `2222`, the SSH port. The gRPC store uses the web port, so this option doesn't touch that port. See [`ssh`](../reference/configuration.md#ssh) for the host key and listen address.

## 2. Add a Key

Paste an OpenSSH public key line into **Settings** -> **SSH Keys** -> **Add SSH Key**.

Generate a key and print the public part:

```sh
ssh-keygen -t ed25519 -f ~/.ssh/gradient -C laptop
cat ~/.ssh/gradient.pub
```

- A key has one owner.
- The SSH user name is the project name. A user key can open all projects of that user.

### Project SSH Keys

Deploy hosts and other machines without user accounts use SSH keys for a project. Keys belong to one project and can log in only to that project. Members with the `manageProjectApiAndLoginKeys` permission can list, add and delete keys for the project. Adding and deleting keys require browser sign-in.

- Manage project keys in **Settings** -> **API Keys and SSH Keys** of the project, or with the [REST API](../reference/api.md) under `/projects/{project}/ssh-keys`.
- New keys get the `viewProject`, `triggerEvaluation`, `openJobTerminal` and `useSecrets` permissions of the member who added them. SSH sessions check only these 4 permissions.
- A fingerprint identifies one key. Two registrations of the same fingerprint produce `409`.
- Build requests from a project key record the key, not a user.
- SSH sessions open for a key end after deletion of the key or the project.

## 3. Add the Client Module

The `client` module registers Gradient as a Nix remote builder over SSH. Builds for every system in the list move to the CI workers.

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

1.  The SSH user name is the project name. Store URLs work without the `myproject@` prefix.
2.  The Nix daemon reads the key as `root`. Plain `nix copy` and `nixos-rebuild` use the calling user's access to the key instead.

## 4. Use the SSH Store

| Use | Command |
|---|---|
| Substituter | `substituters = ssh-ng://myproject@ci.example.com` plus the cache's [public key](share-a-cache.md) |
| Copy out | `nix copy --from ssh-ng://myproject@ci.example.com /nix/store/...-hello` |
| Copy in | `nix copy --to ssh-ng://myproject@ci.example.com ./result` |
| Build host | `nixos-rebuild switch --build-host ssh-ng://myproject@ci.example.com` |
| Remote store | `nix build --eval-store auto --store ssh-ng://myproject@ci.example.com .#hello` |
| Build log | `ssh -p 2222 myproject@ci.example.com nix log /nix/store/...-hello.drv` |

- Read requests can get answers from the project's subscribed caches.
- Copied paths enter the project cache like build outputs. Only caches with signing enabled in the subscription add signatures to those paths.
- All build requests from a user or project key share one evaluation in the project's **Build Requests** task. Multiple SSH connections use the same evaluation.
- New requests add their entry points to the evaluation already running for that user or key.
- Once the evaluation has finished, further requests start a new one.
- New requests restart only the failed builds they need. Failed builds from earlier requests in the same evaluation stay failed.
- The server can reject a build request if project storage is full or the user or key already has 256 unfinished requests.
- Builds continue after a disconnect. Evaluations finish together with their last build.
- The Nix output lists missing systems as long as no connected worker can build them.
- Aborting an evaluation fails every unfinished build with an error, for example after [5 minutes without a matching worker](../concepts/evaluations-and-builds.md).
- Build logs flow back the same way local logs do. Package names lead every log line from `nix build -L`.
- Stored logs for a derivation or a derivation output come from `nix log`, `nix-store --read-log` and `nix-store -l`. Upstream caches provide a fallback.

## 5. Use the gRPC Store

The gRPC store uploads the whole derivation graph from the client. Gradient schedules each derivation on a worker. The client needs Nix with the nix-grpc-store plugin loaded. Standard Nix can't use the gRPC store.

**Requirements:**

- Nix with the [nix-grpc-store](https://github.com/Mic92/nix-grpc-store) plugin loaded, through `plugin-files` in `nix.conf` or the NixOS client module of that project
- A project API key with the `viewProject` and `triggerEvaluation` permissions. Create it in **Settings** -> **API Keys and SSH Keys** of the project.

### Save the Key

Create a file that only your user can read, then paste the key into it with an editor:

```sh
install -m 600 /dev/null "$HOME/gradient-token"
```

### Build Over gRPC

```sh
nix build --eval-store auto --no-link --print-out-paths \
  --store "grpc://ci.example.com:443?token-file=$HOME/gradient-token" \
  -f ./graph.nix
```

- `--eval-store auto` evaluates on the local machine.
- `--store` sends the built derivation graph to Gradient.
- Add `&ca-cert=<path>` to the URL for a certificate the system does not trust, such as one from a private CA.

## Verify Deployment

For the SSH store:

```sh
nix store ping --store ssh-ng://myproject@ci.example.com
```

Expected output: the store URL and `Trusted: 0`.

For the gRPC store, check that an uploaded path is available:

```sh
nix path-info --store "grpc://ci.example.com:443?token-file=$HOME/gradient-token" /nix/store/...-hello
```

Build requests from both stores appear in the UI under **Build Requests**.

## Limits

Both stores:

- Gradient refuses `--check`, `--rebuild` and `--repair`.
- [Dynamic derivations](dynamic-derivations.md) and floating content-addressed derivations don't work.
- An upload ends after 60 seconds without data. It also ends when its average speed stays below 16 KiB/s after the first minute.

SSH:

- `ssh://` has no support in Gradient. Use `--build-host` with the `ssh-ng://` prefix instead.
- The Nix client can't run `nix log --store ssh-ng://`. Use an SSH command to run `nix log` instead.
- Pass `--eval-store auto` to `nix build --store`. Gradient rejects evaluation writes.

gRPC:

- Cache keys can't use the gRPC store. Job tokens can't upload or build over it.
- One API key can run 24 builds over gRPC at a time. Further builds wait for a free slot.
- One request can name up to 50000 store paths.
- One API key can hold 32 gRPC calls open at a time. Calls beyond that fail with `RESOURCE_EXHAUSTED`.
- Calls count toward the rate limit of the caller's network address. Calls beyond the limit fail with `RESOURCE_EXHAUSTED`.

## Next Steps

- [Share a Cache](share-a-cache.md): substituter URL and public key
- [Build Before Pushing](build-before-push.md): building uncommitted changes with `gradient build`
- Every `ssh` option: [Configuration](../reference/configuration.md#ssh)
- Terminal sessions inside exec jobs: [Open a Terminal](../exec/terminals.md)
