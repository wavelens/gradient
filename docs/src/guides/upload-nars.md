<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Upload NARs

Build store paths outside of Gradient and push them into a cache with the `gradient` CLI.

**Requirements:**

- A cache with the Write role, see [Share a Cache](share-a-cache.md)
- The CLI: `nix shell github:wavelens/gradient/latest#gradient-cli`

## 1. Log In

```sh
gradient login https://gradient.example.com
```

The command opens a browser window for confirmation. After approval, the CLI stores the server address and the token for later use.

## 2. Upload

```sh
gradient cache upload main $(readlink -f result)
```

- The CLI can upload that path together with its full runtime closure. Run the upload again after an interruption to complete the closure.
- Uploads exclude NARs that are already in the cache.
- `--no-closure` will upload only the named paths.
- Paths are full store paths.
- `readlink -f` can resolve a `result` link.

NARs over 8 MiB upload in parallel chunks of 8 MiB, below the body limit of the reverse proxy. The server will cap a single NAR at [`services.gradient.nar.maxUploadSize`](../reference/configuration.md#nar), 512 MiB by default.

The CLI can adjust the parallel chunk count to match the connection speed. Any number of upload commands can run at the same time. Uploads wait during periods of high server load.

??? note "Machines Without Nix"
    Upload a NAR dumped elsewhere together with the matching narinfo. Compress the NAR file with zstd. The `FileHash` and `FileSize` fields in the narinfo describe the compressed file. The `NarHash` and `NarSize` fields describe the NAR. This mode is also the only upload mode of the [static binary](../reference/cli.md#install).

    ```sh
    gradient cache upload main --nar-file hello.nar.zst --narinfo hello.narinfo
    ```

## Verify Deployment

Check the upload with the CLI:

```sh
gradient cache nar list main --package hello
```

The cache page shows the same entries under **NARs**, filterable by hash and package.

## Manage NARs

| Command | Effect |
|---|---|
| `gradient cache nar list <cache>` | List NARs. Filter with `--hash` and `--package`, sort with `--sort`. |
| `gradient cache nar show <cache> <hash>` | Show one NAR: store path, sizes, signature and fetch count. |
| `gradient cache nar stats <cache>` | Show the NAR count and total size. |
| `gradient cache nar delete <cache> <hash>` | Delete the NAR from the cache. |
| `gradient cache nar pin <cache> <hash>` | Pin the NAR so garbage collection doesn't delete it. Add `--include-referenced-paths` to pin its closure too. |
| `gradient cache nar unpin <cache> <hash>` | Unpin the NAR. Add `--include-referenced-paths` to unpin that closure too. |

Pinned NARs survive garbage collection and stay in the cache, no matter `gc.narTtlHours` or the evaluations that remain. Use `gradient cache nar list --pinned true` to list pinned NARs. NARs that leave the cache lose their pin. Pinned NARs also protect all NARs that they reference in the same cache.

A NAR can live in several caches at once. Storage of a NAR continue until the last cache delete it. A delete in one cache leave all other caches intact.

## Next Steps

- [Share a Cache](share-a-cache.md): reuse the uploaded paths on other machines
- [Caches](../concepts/caches.md): upstream caches, pull-through and substitution order
