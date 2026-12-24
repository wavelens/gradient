<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Store NARs in the Nix Store

Cached store paths exist in the host's `/nix/store`. The server can delete the uploaded compressed copy after import. Only store paths remain on disk. Roots for the garbage collector from Gradient keep each path until the cache can discard that path.

**Requirements:**

- Gradient server from [Installation](../get-started/installation.md)
- `nix-daemon` on the server host. NixOS installations include `nix-daemon` by default.
- One server host. Multiple server instances on different hosts can't share the Nix store of one host.

## Fit

- Small setups with one server host, ideally a host only for Gradient.
- Hosts outside a VM, where the host Nix store is fast local disk.
- Medium setups and setups with more than one server instance fit the `file` or `s3` backend better. See [Deciding the Storage Method](../get-started/installation.md#4-deciding-the-storage-method).

## 1. Enable the Backend

```nix
services.gradient.storage.backend = "nix-store"; # (1)!
services.gradient.nixStore = {
  narZstdLevel = 1; # (2)!
  gcrootsDir = "/nix/var/nix/gcroots/gradient-server"; # (3)!
};
```

1.  Set the backend to nix-store. The defaults of the other options fit a standard NixOS host.
2.  zstd level for NARs to clients (-7 to 9). The server can compress each NAR on the fly. Lower levels save CPU on the server.
3.  Location of the symlinks that keep cached paths in the host Nix store. Each root is at `<gcrootsDir>/<first 2 chars of hash>/<hash>-<name>`.

The module can set up the host for this backend.

- The trusted users of Nix include `gradient`.
- Server startup after `nix-daemon.socket` and connection to the daemon through `nixStore.daemonSocket`.
- The module can create `gcrootsDir` to store the roots of the garbage collector.
- Assertions require `gcrootsDir` in `/nix/var/nix/gcroots/`. The server doesn't start otherwise.

The fields in [nixStore reference](../reference/configuration.md#nixstore) describe the daemon socket and the maximum number of daemon connections.

## 2. Switch from the File Backend

A server with cached paths in the `file` backend can switch to `nix-store` on the same host and the same `baseDir`.

- The first import pass can put every existing NAR file into the import queue.
- Each path can stay available from its NAR file until the import finishes.
- Both copies take disk space until deep GC can delete old files after `gc.narUploadGraceHours`.

All other switches and the switch from `nix-store` to `file` fail at the server while paths stay in the cache. Log messages show this error.

```text
NAR storage changed from `nix-store` to `file`. Cached paths in `nix-store` remain in the database. Set `storage.backend` back to `nix-store`. Only a switch from `file` to `nix-store` on the same host and base directory can keep those paths.
```

## Host Exposure

!!! warning
    The `gradient` user is a Nix trusted user on this host. A trusted user can add any path to the store and that is close to root access. Every local user of the host can read every cached path in `/nix/store`, also paths of private caches. Run this backend on a host only for Gradient, with no other user accounts.

The server cannot start with this storage and `services.gradient.trust.isolateProjects` on. Use local files or S3 for isolated projects.

## Disk Usage and Cache Limits

- Cached paths take up space on the `/nix/store` filesystem. Uploads wait for import as staged zstd files under `baseDir`. Import commits trigger the server to remove each staged file.
- Paths that already exist in the host store with the same NAR hash consume no extra space. Imports only add a root.
- Imported paths contribute their NAR size to the cache's **Max Storage (GB)**.
- Missing references come from the cache's upstream caches. Those paths enter the store without their own roots and remain as references of rooted paths. Cache limits don't count them.
- Staged uploads before import, build logs and SSH keys for hosts live in `baseDir`.

## Host Garbage Collection

The roots in `gcrootsDir` protect every kept path and its references from `nix-collect-garbage` and `nix.gc.automatic`.

- Eviction or GC can remove the cache entry and the root of that entry. Host garbage collections free the path on the next run.
- Passes of the deep GC recreate the missing roots for paths that stay in the cache.
- Passes of the deep GC delete cache entries for paths that are absent from the host store. Workers build those paths again when evaluations need them.

## Import Status

Worker uploads can arrive in any order. The server can stage each NAR as a file and import paths in reference order. A new import pass can start every 5 seconds. The queue is visible in the **Storage** tab on the [Administration](../ui/administration.md) page.

| Tile | Meaning |
|---|---|
| **Storage Backend** | Backend of this server, here `nix-store`. |
| **NARs Waiting For Import** | Staged NARs that wait for a reference or a retry, with the time of the oldest one. A short wait after uploads is normal. Retries back off up to 60 minutes. |
| **NARs Blocked** | Imports that stop until an administrator can act. Includes the latest error. |

Blocked imports have one of these errors.

| Error | Fix |
|---|---|
| "Another variant of this store path already exists in the Nix store." | A non-reproducible build produced different bytes for a path already in the host store. Use `nix-store --delete` to delete that other variant after all references go away. The next deep GC puts the import back in the queue. |
| "Storage has no staged NAR file ..." | The staged file is gone. The cache entry and its queue row disappear in the next Deep GC round. Use **Run Deep GC** to start a round immediately. A worker can rebuild the path for the next evaluation. |

## Backup

A full backup of this backend has three parts.

- The database, see [Back Up and Restore](back-up-and-restore.md).
- `baseDir` with staged uploads, build logs and the SSH host key.
- The rooted paths in `/nix/store`. A filesystem snapshot of `/nix` covers them. Without a snapshot, `nix copy` can copy them into a file binary cache.

```sh
# backup
printf '%s\n' /nix/var/nix/gcroots/gradient-server/*/* \
  | xargs -r readlink -f > /var/backup/gradient-store-paths # (1)!
xargs -a /var/backup/gradient-store-paths \
  nix copy --to file:///var/backup/gradient-store
```

1.  Store paths behind all roots, one per line. The restore command can read this list again.

A restore copies paths back before server startup. The next Deep GC can recreate those roots. Deep GC can remove cache entries for paths that don't exist. Worker processes build those paths again.

```sh
# restore
xargs -a /var/backup/gradient-store-paths \
  nix copy --no-check-sigs --from file:///var/backup/gradient-store # (1)!
```

1.  The file binary cache has no signatures. Run the restore as root.

## Verify Deployment

- `journalctl -u gradient-server` can display `NAR storage: nix-store` at startup.
- The **Storage** tab can show `nix-store` under **Storage Backend**.
- **NARs Waiting For Import** can drop to 0 within seconds after the build.
- `ls /nix/var/nix/gcroots/gradient-server` can list the shard directories at the root.

## Next Steps

- [Deciding the Storage Method](../get-started/installation.md#4-deciding-the-storage-method): the three backends compared
- [Back Up and Restore](back-up-and-restore.md): database, secrets and `baseDir`
- [Administration](../ui/administration.md#storage-and-gc): deep GC and the storage tab
- [nixStore options](../reference/configuration.md#nixstore): every setting of this backend
