<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Compile Cache

The compile cache lets a Rust build start from the compiler files of the previous successful build. Small changes then compile only the crates that changed. The cache is a per-task switch and is off by default.

```mermaid
flowchart LR
    saved[(Saved files)] -- private copy --> cached[Build with saved files]
    cached -- pass --> saved
    cached -- failure --> normal[Build without saved files]
```

## Enable Compile Cache

=== "UI"

    Open the task settings and check **Enable Compile Cache**.

=== "Declarative"

    ```nix
    services.gradient.state.tasks.web-app.enable_compile_cache = true;
    ```

=== "gradient.toml"

    ```toml
    [tasks.main]
    enable_compile_cache = true
    ```

=== "CLI"

    ```sh
    gradient task edit --enable-compile-cache true
    ```

## Saved Files

Successful builds with the switch on store the entire Cargo `target` folder on the worker. The next build of the same package gets a private copy of that folder. Gradient adds a setup script to the build. The flake and the output paths stay the same.

- **Build Scripts**: Build scripts of the project's own crates run again in every build. A new version number therefore always reaches the program.
- **Incremental Compilation**: Entry points under `checks` also use Cargo's incremental compilation. Packages keep their own setting, because incremental compilation makes slower programs.
- **Changed Setup**: A changed compiler, dependency, build flag or attribute starts with an empty folder.

## Retry After a Failure

Builds that fail with the cache start again without the cache in the same job. Only the second result counts. Build logs contain one line between the two attempts. Gradient deletes the files that the branch saved for that package after a successful second attempt. The files of the target branch stay.

Real failures take longer because both attempts have to fail. Builds that never use the cache fail after one attempt.

## Branches and Pull Requests

Files from unmerged code never reach another branch, except for files from the merge queue. The merge queue can test approved code right before merge and keep the files of the target branch up to date.

| Build | Start | Saved to |
|---|---|---|
| Branch | Files of the branch | Files of the branch |
| Pull request from the same repository | Files of the pull request, otherwise files of the target branch | Files of the pull request |
| Merge queue branch | Files of the target branch | Files of the target branch |
| Pull request from a fork, also after an [approval](triggers.md#pull-request) | Files of the target branch | Nothing |

## Shared Builds

A [shared build](overview.md#shared-builds) can belong to multiple tasks. One waiting task with the switch off turns the cache off for that build. Tasks that need the result later use the completed result, even with the switch off.

## Label

The build log page shows the label **Built with Compile Cache** for results of a build with saved files. That output can differ from a build without them. The API field is `used_compile_cache`.

## Disk Use

Files stay on the worker that created them. A different worker starts without them. The saved folder of a large project can take 2 to 10 GB. The worker deletes files after 14 days without use.

| [Worker Option](../reference/configuration.md) | Default | Meaning |
|---|---|---|
| `worker.build.compileCacheDir` | `/var/cache/gradient-worker` | Folder for the saved files, `null` for a worker without a compile cache |
| `worker.build.maxCompileCacheMb` | `102400` | Size limit in MiB. Beyond the limit, the least recently used files go first |

## Limits

- Only Rust builds with `cargo` use the cache.
- Only Linux workers with the Nix sandbox use the cache.
- Fixed-output derivations, downloads from a cache and builds with `gradient build` never use the cache.
- A build that already had a failed attempt or lost its worker never uses the cache.
- The dependency builds of crane stay normal builds.

## Related

- [Evaluations and Builds](evaluations-and-builds.md) - build states and skipped attributes
- [Workers](workers.md) - machines with the saved files
- [Tasks in gradient.toml](../guides/tasks-in-gradient-toml.md) - task settings in the repository
