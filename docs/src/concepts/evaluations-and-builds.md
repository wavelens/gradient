<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Evaluations and Builds

**Evaluations** read a flake at one commit and find every derivation matching the task's wildcard. The derivations found this way turn into **builds**. Builds can start before the evaluation is done. The whole instance will build each derivation only once.

```mermaid
flowchart LR
    a[Evaluation, project A] --> build[Build]
    b[Evaluation, project B] --> build
    build --> worker[Worker]
    worker --> cache[(Cache)]
```

## Evaluation

| Status | Meaning |
|---|---|
| Queued | The evaluation awaits an evaluating worker |
| Fetching | A worker clones the repository and gathers its flake inputs from the store, the cache or a download by a worker with `network` |
| Evaluating | A worker walks the flake and reports derivations in batches |
| Building | All derivations are known. Builds are running |
| Waiting | No connected worker can make progress, e.g. no worker with the needed system or features. The evaluation resumes on its own. Builds needing a system or features absent from every connected worker abort the evaluation after 5 minutes with a warning. A task can opt into waiting for workers instead |
| Completed | Every build succeeded |
| Failed | The evaluation or at least one build failed |
| Aborted | Stopped by hand, replaced by a newer evaluation, or stopped because no connected worker can build a required system. The card names the reason: who aborted it, or a link to the evaluation that replaced it |

Repositories without a `flake.nix` in projects that use Nix channels receive a generated `flake.nix` during Fetching. Pinned channel versions appear on the evaluation page. Retries reuse those pinned versions. Refer to [Build a Repository Without flake.nix](../guides/nix-channels.md).

Evaluations skip every dependency subtree that an earlier evaluation recorded. Click **Run** on the task page and check **Walk all inputs** to walk the full closure again. The result is a new evaluation.

Task option **Only Evaluate** (`only_evaluate`, off by default) can end each evaluation right after Evaluating. Such evaluations build nothing and start no exec jobs.

The evaluation page groups builds by status, with each entry point above its dependencies. The merged live log and **Abort** appear on the same page. Right-click a build to reach **Graph**, **Show Job** (the [Job Board](../ui/job-board.md) assignment), **Artefacts** and **Download Log**.

## Summary

The evaluation menu has a **Summary** entry. Click it to reach a report page for package maintainers. Share the link freely. Public projects need no login to view it.

The page lists build outcomes in a table.

| Part | Content |
|---|---|
| Headline | Number of packages that did not build |
| **Newly failing** | Failed builds that break a package which built in the previous evaluation |
| **Still failing** | Failed builds where every affected package was already broken in the previous evaluation |
| **Failed to evaluate** | Attributes without a derivation, with the first line of the error |
| **Fixed** | Packages broken in the previous evaluation that built now |

Rows list only builds that failed themselves. Packages blocked by a failed dependency appear under that dependency's build. Click a row to open the build on the evaluation page. **Timed out** and **Worker fault** mark failures not caused by the package.

## Build

Builds belong to a derivation, not to an evaluation. Every evaluation that needs the same derivation shares one build and one log, across all projects.

| Status | Meaning |
|---|---|
| Queued | Wait for dependencies or for a free worker |
| Building | Run on a worker |
| Completed | The build succeeded |
| Substituted | No build ran. The outputs already exist in a cache or an upstream cache |
| Failed | The builder failed or timed out. Infrastructure errors such as out of memory, a full disk or a network problem get retried first |
| Dependency Failed | Dependency failures stop the build before it can start. This can also happen to a completed build. Its outputs reference store paths that exist in no cache, and the builds producing those paths fail. The Web UI can display "Skipped: Dependency failure" |
| Aborted | Cancelled by hand or together with the evaluation |
| Skipped | An unneeded build-time dependency whose outputs already sit in a cache |

The server can only mark a build as Completed, when stored copies of every needed output are on the server. Builds without stored copies go back to the queue and fail after the last try.

### Out of Memory

The kernel can kill builds on workers with no free memory. Gradient can then retry those builds.

- Builds that run out of memory wait for a larger worker. That worker can give at least 10 percent more memory than the worker of the kill. Each such build can use all cores on that worker.
- This wait also includes busy workers, virtual machines that the proxy can start and workers connected to other server instances. Workers that disconnected in the last 10 minutes are included too.
- Builds run again with a third fewer cores and up to twice the memory if no larger worker is available.
- The last attempt has 1 core and almost all memory of the largest worker. The build can fail after that attempt ran out of memory.
- The evaluation page can show "Waiting for more memory" during the wait. The log of a build can show the memory, the cores and the next step of each attempt.

## Abort and Retry

- **Abort** on a running build can stop that build in the current evaluation. Dependent builds then fail. The evaluation can finish with status Aborted. A later evaluation can run that build again.
- **Retry** on a failed or aborted build can put that build back in the queue, along with the dependent builds that failed through it. Build retry can only work while an evaluation is in progress.
- Finished evaluations never change. Their status, duration and logs stay as they are. **Retry failed builds** on a finished evaluation, or **Failed builds only** in the **Run** dialog, can start a new evaluation of the same commit with kind Retry. That new evaluation can reuse completed builds and put failed builds back in the queue. Retries of an evaluation with error messages evaluate the flake again. The words "Retry of" on its card refer to the previous evaluation.
- **Run again** in the evaluation menu can start a new evaluation of the same commit as a manual run by the user who clicked.
- Retries of an evaluation with a generated `flake.nix` use the channel pins that evaluation recorded.
- The task list, the Task API (`last_evaluation`, `last_evaluation_status`), the dashboard, status badges and download links show the current evaluation for a task. That evaluation is the newest run of the newest commit on the branch. Retries of that commit replace this evaluation.
- Pull requests, merge queue commits, chosen commits, chosen attributes, input updates and **Run again** of older commits do not replace the current evaluation.
- Each try to build a derivation is an attempt with its own log. Log pages have an attempt selector. Links to log lines point to that attempt. `GET /builds/{build}/attempts` can list attempts and `?attempt=N` on the log endpoint can read one of them. The CLI can receive `gradient builds log --attempt N`.
- Both kinds of retry query [upstream caches](caches.md#upstream-types) again. The worker can then substitute the builds from that query.
- A new evaluation can query the upstream caches again about a failed build, one hour after the last query.
- New evaluations can requeue all the failed builds that they need. The task option **Rebuild failed builds in each new evaluation** (`retry_failed_builds`, on by default) can instead leave builds with a build error in the failed state until a retry. Timeouts and transient failures still run again in each new evaluation.
- Within one evaluation, transient failures such as worker loss get up to `build.maxAttempts` attempts in total (admin setting, default 3). A timeout can end the build in that evaluation without more attempts.

## Skipped Attributes

Evaluations of pull requests can skip expensive attributes such as tests for NixOS VMs when changed files are unlikely to break them. The **Skip Rules** page of a task has two ways to select these attributes. Both are empty by default, and all evaluations build all attributes.

- **Auto-Learn Wildcards** (`auto_learn_wildcards`): Gradient can learn from past builds which files matter to the matching attributes. The page can list each learned attribute with the result for each folder and file.
- **New Wildcard** (`skip_path_rules`): Fixed rules for the paths under one wildcard, valid for all matching attributes. **Ignore** rules let pull requests skip these attributes without learned results.

Skips follow these rules. The counts of successful builds only matter for learned attributes.

- **Target Branch**: Evaluations on the target branch always build all attributes. Gradient can compare that result with the files that changed since the last counted build of the attribute.
- **Start**: Gradient can learn only for the target branch of a pull request. The first build on the target branch after the first pull request is the start of learning. At first all files count as important. A folder or file can lose this status after 30 successful builds that modified files beneath it.
- **Failures**: Failures double the required number of successful builds for a changed file, up to a maximum of 240.
- **Pull Requests**: A pull request can skip an attribute only when all changed files have enough successful builds or an **Ignore** rule. The changed files are the diff between the pull request and a commit where that attribute succeeded. This commit is the last successful build on the target branch or the last successful build of the pull request itself. Either comparison can allow a skip. This can preserve results from before a rebase. Commits on the target branch with incomplete builds also count as changes. A pull request with an identical source tree can also skip attributes. The pull request must rebuild the attributes that failed in its latest build. Only successful builds from the past 14 days count. Results of deleted evaluations no longer count for the pull request. Changed files with no past result force a build. A missing list of changed files can force a build too. A failure in the last build on the target branch can force a build too.
- **Push Triggers**: Push triggers for all branches fully build every feature branch as well and the savings cancel out. Limit push triggers to the target branch.
- **Flake Files**: Changes to `flake.nix` and `flake.lock` always trigger a build unless a rule can ignore that file.
- **Replaced Flake Inputs**: Tasks that replace a flake input with another URL always build all attributes. Results of these tasks don't count for other tasks.
- **Nix Channels**: Tasks for repositories without a `flake.nix` always build all attributes. The list of changed files does not contain new versions of their Nix channels.
- **Missing Lock Entries**: Gradient cannot detect new versions of flake inputs without an entry in `flake.lock`. Commit a complete `flake.lock` before pull requests skip attributes.
- **Flaky Tests**: Failed tests get a second attempt before the failures count. Successes on the second attempt count as successes. Failed dependencies of the attribute count at once.

Members with permission to edit the task can replace a learned result with a fixed rule for one attribute.

| Rule | Effect |
|---|---|
| **Learned** | Gradient decides from past builds |
| **Always Build** | A change below the path always builds the attribute |
| **Ignore** | A change below the path never causes a build of the attribute |

Rules of a wildcard replace the rules of learned attributes for the same path. The rules of a wildcard are read-only on the page while the state or `gradient.toml` defines the task.

Commit statuses for skipped attributes report success and the description states the skip. Builds in another evaluation of the same commit take precedence over that status. Manual evaluation and `/gradient run` build all attributes.

## Releases

Tasks can have products with releases. Each release uses the completed builds of one evaluation.

- **Creation**: Builds of a matching Git tag can create a release. Users and CI jobs can also create releases from other evaluations.
- **SBOM**: Workers read the stored files of the release again to list the packages inside them.
- **Retention**: Evaluations of releases survive garbage collection. They don't count toward `keep_evaluations`.

See [Publish SBOMs for the Cyber Resilience Act](../guides/cyber-resilience-act.md).

## Flake Inputs

Workers fetch the inputs of a flake without any login of their own host. Only the SSH key and the HTTPS credentials of the [project](projects-and-tasks.md) give access to a private input. A worker needs the `secrets` [capability](workers.md) to receive them.

- Private inputs need the type `git+https://` or `git+ssh://`. Types such as `github:` and `gitlab:` only reach public repositories.
- Workers ignore `access-tokens`, netrc files, SSH keys, SSH agents, `ssh_config` and Git config of the host for these fetches.
- `path:` type inputs can only point to paths in the Nix store. Files and folders on a worker cause evaluation to fail. Relative paths in the repository still work.
- Submodules of a remote repository can't point to a local repository of the worker.

## Imported Derivations

Import from derivation (IFD) allow a flake to read a derivation's output during evaluation.

- A worker with a matching system can build the imported derivation like any other build.
- The evaluating worker can wait for that build and then fetch the outputs from the cache.
- On the task page, the build can be listed under the entry point `other.<system>.<name>` with an **IFD** tag.
- An imported build and all its unfinished dependencies below it receive a priority lift, see [Scheduler Policies](../reference/scheduler-policies.md).
- When an import fail, every attribute that depend on it fail too, with the error `import from derivation '<name>' failed: build <build id> <status>`.
- If no connected worker has the target system, the import fail after 5 minutes. A task can opt into waiting for workers instead.
- Later evaluations of an unchanged flake list the same imported builds, even when those results come from the evaluation cache. Gradient doesn't run these imports again.
- Imported builds without a saved output don't appear in that list. Gradient doesn't rebuild imports solely to populate the list.

## Restricted Evaluation

A task can enable Nix setting `restrict-eval` for its evaluation. Fetches during evaluation (`builtins.fetchTree`, `fetchurl`, `fetchTarball`, `fetchGit`) reach only the URLs below while that setting is on.

- The exact URLs of inputs locked in `flake.lock`. Nix can build those URLs the same way Nix can fetch those inputs during flake load.
- Prefixes from the server option `GRADIENT_EVAL_ALLOWED_URI_PREFIXES` (comma-separated). See [Configuration](../reference/configuration.md).
- URL prefixes that a task can allow in addition (`extra_allowed_uri_prefixes`).

All other fetches fail with `forbidden in restricted mode`.

Build requests (`gradient build` and SSH submissions) always evaluate without restriction. Task options don't affect them.

- Prefixes match the same URL, or a longer URL with `/` right after the prefix.
- Prefixes that end in `:` (for example, `github:`) match an entire URL scheme.
- Prefixes can't be empty and can't contain whitespace.

The task option `restrict_evaluation_fetches` can turn on this restriction for one task. This option is off by default. Use the task settings page, the `patchTask` API, or [declarative state](../reference/state.md) to change both task options.

Builds of [imported derivations](#imported-derivations) run inside the same restricted evaluator.

Limitations:

- Earlier unrestricted evaluations of the same locked flake fill the eval cache. Restricted evaluations still read from that cache.
- Nix does not check URLs for top-level fetches of `builtins.getFlake`.
- The restriction does not apply to flake inputs. A repository can fetch any URL for inputs that `flake.nix` or `flake.lock` specify. Nix can fetch locked inputs before any allowlist exists.

## Related

- [Projects and Tasks](projects-and-tasks.md): where evaluations come from
- [Overview](overview.md): how workers and caches work
- [First Project](../get-started/first-project.md): run an evaluation for the first time
