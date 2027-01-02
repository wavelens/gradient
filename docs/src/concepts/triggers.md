<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Triggers

Triggers determine when to evaluate a task and which commit to use for that evaluation. Git host triggers react to webhooks in seconds. Polling triggers and cron triggers need no webhook. They work with any Git remote.

```mermaid
flowchart LR
    hook["Git host webhook"] --> push[Push] & pr[Pull Request] & comment["Pull Request Comment"]
    clock["Server clock"] --> polling[Polling] & time["Time (cron)"] & channel["Nix channel"]
    push & pr & comment & polling & time & channel --> eval[Evaluation]
```

| `type` | UI label | Fires on | Commit already evaluated |
|---|---|---|---|
| `polling` | New commits | A new head commit on the polled branch | Skipped |
| `time` | Time (cron) | Each time of the cron schedule | Evaluated again |
| `reporter_push` | Push (reporter) | A push, a release or a merge queue entry | Skipped |
| `reporter_pull_request` | Pull Request (reporter) | A pull request event or a `/gradient run` comment | Skipped, except for `/gradient run` |
| `reporter_pull_request_comment` | Pull request comment | A `/gradient trigger <word>` comment with the word of the trigger | Evaluated again |
| `post_request` | POST request | A POST request to the trigger URL with the trigger secret | Skipped |
| `nix_channel_polling` | [Nix channel](#nix-channel) | A newer tarball in a Nix channel of the project | Evaluated again |

A task can have triggers in any combination. Use [declarative state reference](../reference/state.md#trigger-types) to list the options for each type. Use [concurrency table](projects-and-tasks.md#concurrency) to get the branch name of each evaluation.

Select a connection on the **Repository** page to replace a task's unmodified default triggers. A connection with **Receives events** enabled can replace the default **New commits** trigger with a push trigger and a pull request trigger. Remove that connection to restore the default **New commits** trigger. Edited triggers stay as they are.

The **Triggers** page of a task and the last step of **Connect repository** also suggest push and pull request triggers. These suggestions appear when the project can use a Git host connection that can receive events and match the repository host. Suggested triggers start unchecked. The same suggestions come from `GET /projects/{project}/trigger-suggestions?repository=<URL>`.

## Polling

- **Interval**: `interval_secs`, at least 1, default 300. Each round can include a random delay of up to 10% of the interval to spread load across many tasks.
- **First Round**: Immediately after creation or enabling.
- **Server Minimum**: Server option `scheduler.minPollIntervalSecs` (default 60, minimum 1) is the minimum time between two polls for polling triggers and for triggers on Nix channels. The server stores shorter intervals, but polling uses this value. The server checks due triggers every 5 seconds.
- **Branch**: `branch`, or the remote default branch if that branch is absent.
- **Requested Branches**: Gradient can ask the Git server for only the polled branch, through version 2 of the Git protocol over HTTPS or SSH. Lookups of the default branch request `HEAD` and all branches, without tags and pull requests.
- **Older Git Servers**: Servers without version 2 of the Git protocol send the full list of branches, tags and pull requests. The found commit is the same. OpenSSH servers need `AcceptEnv GIT_PROTOCOL` in `sshd_config` for the short list.
- **New Commit**: An evaluation can start only for a remote head that is different from the branch's latest evaluation.
- **Skip Markers**: A head commit with a [skip marker](projects-and-tasks.md#skip-a-commit) starts no evaluation.
- **Fallback**: A polling trigger next to an active push trigger can catch only missed webhooks. The **Pause polling** button on the **Triggers** page can pause a polling trigger.
- **Path Filters**: `include_paths` and `exclude_paths` limit polling to commits that change specific files. See [Path Filters](#path-filters).

## Time (cron)

- **Schedule**: `cron` expression. Always UTC. Schedule checks happen on the server every 5 seconds.
- **First Fire**: The first scheduled time after trigger creation. A new trigger doesn't run right away.
- **Shortest Interval**: Two fires of one trigger are at least 10 seconds apart. Schedules that fire more often fail validation in the API.
- **Commit**: the HEAD of `branch`, or the HEAD of the remote default branch if `branch` is absent. A trigger can evaluate that HEAD even with no new commits.
- **Downtime**: A restart can combine all schedule times missed while the server was down into one evaluation.
- **Fields**: 5 fields as in crontab, or 6 or 7 fields with a seconds field added at the start. Gradient stores a 5-field expression with the seconds field `0`.

| Position | Field | Values |
|---|---|---|
| 1 | Second | `0`-`59` |
| 2 | Minute | `0`-`59` |
| 3 | Hour | `0`-`23` |
| 4 | Day of month | `1`-`31` |
| 5 | Month | `1`-`12` or `Jan`-`Dec` |
| 6 | Day of week | `1`-`7` with `1` = Sunday, or `Sun`-`Sat` |
| 7 | Year, optional | `1970`-`2100` |

- **Operators**: Use `*` for any value, `a-b` for ranges, `a,b` for lists, and `*/n` or `a/n` for steps. The two day fields read `?` as `*`.
- **Names**: Day names and month names are case-insensitive, even in ranges like `Mon-Fri`.
- **Shorthands**: `@hourly`, `@daily`, `@weekly` (Sunday at 00:00), `@monthly`, `@yearly`.
- **Both Day Fields**: Always require both a restricted day of month and a restricted day of week to match. `0 0 0 13 * Fri` can fire only on Friday the 13th.

!!! warning
    Day of week values count ``1`` as Sunday. Classic crontab rules define ``1`` as Monday. The day of week and month fields reject ``0`` in the 5-field format too. Day names avoid the off-by-one trap.

| Expression | Fires |
|---|---|
| `0 2 * * *` | Daily at 02:00 UTC |
| `30 6 * * Mon-Fri` | Monday to Friday at 06:30 UTC |
| `0 0 */6 * * *` | Every 6 hours, at 00:00, 06:00, 12:00 and 18:00 UTC |
| `0 3 1 * *` | On the first day of each month at 03:00 UTC |

## Nix Channel

- **Requirement**: Projects need Nix channels turned on. The API, declarative state and UI reject this type otherwise. Projects with the setting disabled stop the trigger.
- **Interval**: `interval_secs`, minimum 1, default 3600. Each round can include the same random delay as polling.
- **Branch**: `branch`, or the remote default branch if that branch is absent.
- **Check**: Each round can send a `HEAD` request to the tarball URL of every [project channel](../guides/nix-channels.md) and follow redirects. The final URL, `ETag` and `Last-Modified` form the channel version.
- **First Round**: First versions of channels go into storage without evaluation.
- **Newer Tarball**: Changed versions start normal evaluation at the branch head even for an already evaluated commit.
- **Failed Check**: Channels with a failed request drop out of that round. Other channels still count.
- **Concurrency**: Task [concurrency policy](projects-and-tasks.md#concurrency) settings apply. A `skip` policy can leave the new versions unstored for a retry in the next round.
- **Flake Inputs**: No update of flake inputs.
- **Path Filters**: Not available for this type.

## Flake Input Updates

Tasks with an active **PR** action and tracked flake inputs start an input update at each polling or cron fire. Triggers that fire on a commit without a normal evaluation can start both a normal evaluation and an update evaluation. The trigger can start only an update evaluation on an already evaluated commit. See [Update Flake Inputs](../guides/flake-updates.md).

A push trigger with `include_flake_inputs` set can also start an input update on a push to the repository of a tracked input. See [Pushes to Flake Inputs](#pushes-to-flake-inputs).

## Push

Push triggers need a connection to a Git host that can receive events. Select that connection on the **Repository** page of the task. See the [GitHub](../guides/github.md), [Gitea or Forgejo](../guides/gitea.md), or [GitLab](../guides/gitlab.md) guides. Add a push trigger on the **Triggers** page.

| Event | Fires when | Filter |
|---|---|---|
| Branch push | `releases_only` is off | `branches` against the pushed branch |
| Tag push | `releases_only` is off | `tags` against the pushed tag |
| Release | `releases_only` is on | `tags` against the tag of the release |
| GitHub merge queue entry | `releases_only` is off | `branches` against the target branch of the queue |

- **Patterns**: `*` can match any text. `/` can appear in that match. Other characters match only themselves.
- **Exclusions**: Patterns that start with `!` exclude matching names, regardless of list position. A filter with only exclusions can match every other name, so `[ "!main" ]` can fire on pushes to every branch except `main`.
- **Empty Filter**: An empty `branches` or `tags` list can match everything. Triggers with no filter fire on every branch push and every tag push.
- **Releases Only**: Triggers ignore normal pushes and merge queue entries. Nothing can start on a tag push with no release.
- **Skip Markers**: Valid only on pushes to branches and tags.
- **Path Filters**: `include_paths` and `exclude_paths` restrict branch pushes to commits that change specific files. See [Path Filters](#path-filters).

### Pushes to Flake Inputs

`include_flake_inputs` is off by default. When on, a push to the repository of a tracked flake input starts the task's input update. Such a push never starts a normal evaluation.

- **Repositories**: Match only repositories other than the task's own repository. A match needs the same host, owner name and repository name.
- **Input Types**: `github`, `gitlab`, `sourcehut`, and `git`. Tarballs, paths, and indirect inputs never match. An input that follows another input never matches.
- **Branch**: Use the ref or branch of an input in `flake.lock`. Inputs without that ref or branch follow the default branch from the webhook.
- **Ignored Events**: Pushes of tags and releases.
- **Filters**: The `branches`, `tags`, and `releases_only` settings do not apply to these pushes.
- **First Update**: Gradient can discover the input repositories during an update round. A push cannot start anything before the first update round of the task from polling, a cron schedule, or **Poll now**.
- **Webhooks**: Deliver webhooks for input repositories to the task's Git host connection. Use the GitHub App installed on the fork, or webhooks on the fork.
- **Skipped Pushes**: Tasks skip the push with reason `input_update_not_configured` when they have no active **PR** action and no tracked input. Gradient can skip a push during an active update with reason `input_update_running`.

## Pull Request

Pull request events from the Git host activate this trigger. Push events don't activate this trigger. A push to the source branch of a pull request can reach Gradient twice. Push events go to the Push trigger. Pull request events with action `synchronize` go to the Pull Request trigger.

| Option | Matches |
|---|---|
| `actions` | Action names of the event, by default `opened`, `synchronize`, `reopened`. An empty list fires on every action except `closed` and `merged`. |
| `branches` | Target branch of the pull request (e.g. `main`). An empty list can match all target branches. |
| `include_paths`, `exclude_paths` | Files changed between the tip of the target branch and the head of the pull request. See [Path Filters](#path-filters). Empty by default. |
| `require_approval` | Commits in pull requests from forks wait for maintainer approval by default. Evaluations from Gradient start only after approval. Each new commit must get a new approval. Pull requests from the same repository start immediately. Fork pull requests start immediately only when their authors own the fork and can push to the repository. The user who pushed the commit needs push access to the repository too. Fork pull requests on forks that belong to another person or an organization wait. Off: Fork pull requests start immediately, but nothing from the project is available. These evaluations get no project secrets, project SSH keys or project HTTPS Git logins. Their exec jobs can't use mounts, devices or custom images. Task actions don't start for their events. Their results don't go to the evaluation cache. Their evaluations can read only public paths, plus paths of other fork evaluations in the project. Paths in private caches and other paths in the store of a worker stay hidden. Merge requests from forks always wait for approval on GitLab, even with the option off. The webhook from GitLab doesn't include the author of the merge request. |

- **Action Names**: The `actions` list and webhooks share `opened`, `synchronize`, `reopened` and `closed`. The `synchronized` name in Gitea and Forgejo and the `update` name in GitLab mean `synchronize`. The GitLab names `open`, `reopen`, `close` and `merge` mean `opened`, `reopened`, `closed` and `merged`. Other names stay as sent.
- **Missing Event**: Webhooks without a pull request event, or `actions` without `synchronize`, block evaluation for a push to a branch with a pull request.
- **Closed Pull Requests**: Gradient can cancel unfinished evaluations of a closed pull request and delete its approvals. Gradient doesn't run commands on closed pull requests. A reply gives the reason.
- **Approval in the UI**: The task page can list each waiting commit with an **Approve** button. The button needs the `triggerEvaluation` permission and no account on the Git host.
- **Approval Off for the Server**: Server option `pullRequests.skipForkApproval` can disable approval for all tasks on the server regardless of `require_approval`. Commits from forks then start immediately and run without project secrets. `/gradient run <commit>` can run the commit as approved code with secrets. Commits that already wait still need approval or a newer commit. A newer commit removes the old one from the list.
- **Dismissed Reviews**: Gradient can cancel the evaluation of a commit after dismissal of an approving review on GitHub. The commit then waits for approval again. Gitea, Forgejo and GitLab don't send dismissal events.
- **Other Actions**: Events with an action other than `actions` don't start an evaluation. The webhook response can list each skipped event with reason `pull_request_action_not_in_trigger`.

Users with write permission to the repository can steer a pull request with comments. One command per comment. Quoted lines that start with `>` contain no command.

| Comment | Effect |
|---|---|
| `/gradient run` | New evaluation of the current head commit. Fork pull requests get no evaluation while `require_approval` is on, even when their authors can push. Gradient replies contain `/gradient run <commit>` for the head commit. |
| `/gradient run <commit>` | Approve and evaluate that commit when approval for that commit is pending. Otherwise, start a new evaluation of that commit when that commit is the current head commit. A commit with a prior evaluation can still get a new evaluation. |
| `/gradient run [<commit>] <wildcard>` | The same with a different [wildcard](../reference/wildcards.md) |
| `/gradient trigger <word> [<commit>]` | New evaluation of the current head commit by every [pull request comment trigger](#pull-request-comment) with that word. Fork pull requests need the `<commit>`. |
| `/gradient approve <commit>` | Approval and evaluation of that commit if its maintainer approval is pending. |
| `/gradient summary` | One comment with the built, failed and unchanged packages, updated after every push |
| `/gradient abort` | Abort of all running evaluations for the pull request in every task |

A `<commit>` is a full 40-character commit hash. Gradient does not accept short hashes. A brute-force search can identify a short prefix. Commands with a commit target only that commit. A `/gradient approve` comment with no commit approves the head commit only when Gradient recorded that commit at least 60 seconds before the comment. Other `/gradient approve` comments without a commit get no approval. Gradient may have recorded the head commit later, or not at all. Replies from Gradient then contain `/gradient approve <commit>` with the full hash of the head commit. Replies to a rejected command show the command name and the full hash of the current head commit. Approve commands on a pull request with no pending approval get no reply. Approval requests on a commit status show a command with the full hash. Approval reviews on GitHub apply to the commit under review. Approval reviews in Gitea and Forgejo attach to the commit of the reviewer's latest approval review in the review API. See [Gitea and Forgejo](../guides/gitea.md#pull-requests) for details. Later pushes need a new approval. Newer pushes replace pending approval for an older commit. Gradient can't create an evaluation before approval. Approved commits can use project secrets, SSH keys for the project, and all task actions.

`/gradient run` fire pull request triggers with action `synchronize`. Triggers without `synchronize` in `actions`, or with a `branches` filter that does not match, ignore that command.

## Pull Request Comment

The trigger for a pull request comment can start an evaluation only on request. A comment `/gradient trigger <word>` on a pull request can start every active trigger with that word. The typical use is a slow test task that a maintainer can start by hand.

- **Word**: `word` has 1 to 64 letters, digits, `-`, `_` or `.`. Uppercase and lowercase letters are equal. Two triggers can share a word and one comment can then start both.
- **Branches**: `branches` can filter the target branches of pull requests. An empty list can match every target branch. Gradient can reply that the evaluation did not start when no trigger with that word can cover the target branch.
- **Permission**: Only users with write permission to the repository can use the command. Gradient can ignore the comment of any other user.
- **Commit**: The current head commit of the pull request. Commits with an earlier evaluation evaluate again.
- **Fork Pull Requests**: The comment needs the full hash of the head commit, as in `/gradient trigger <word> <commit>`. That hash is the approval of the commit for this one evaluation. Gradient can reply with the full command if the hash is absent. A commit with an earlier approval for the same task needs no hash.
- **Unknown Word**: Gradient can reply with a list of the configured words of the repository.
- **Path Filters**: Not available for this type.

## Path Filters

`include_paths` and `exclude_paths` restrict polling, POST request, push, and pull request triggers to commits that change specific files. Both lists are empty by default. Empty filters match all commits.

| Trigger | Base of the comparison | Head of the comparison |
|---|---|---|
| Polling | Commit of the newest evaluation on the branch | New head of the branch |
| POST Request | Commit of the newest evaluation on the branch | New head of the branch |
| Push | Commit of the newest evaluation on the pushed branch | Pushed commit |
| Pull Request | Tip of the target branch | Head of the pull request |

- **Match**: Triggers fire when the changed files include at least one file with a match for a `include_paths` pattern and no match for a `exclude_paths` pattern. All files match an empty `include_paths` list.
- **Patterns**: Paths are relative to the repository root. Don't add a leading ``/``. ``*`` can match any text. ``/`` can appear inside that match. ``?`` can match exactly one character. Empty patterns are invalid.
- **Limits**: A trigger can include at most 64 patterns. ``include_paths`` and ``exclude_paths`` share that limit. Each pattern can contain at most 512 characters.
- **Renames**: Both the old path and the new path of a renamed file count as modified.
- **Skipped Commits**: Skipped commits do not change the base for comparison. Commits after a skipped commit still compare against the same evaluated commit. Changes from every skipped commit enter that comparison.
- **Pull Requests**: Pull requests compare the file tree at the tip of the target branch with the file tree at the pull request head, not the merge base. A pull request behind the target branch can trigger more often. The stored list can miss paths from a newer tip of the target branch for up to 2 minutes. That pull request can trigger less often than a new comparison.
- **Fork Pull Requests**: Pull requests from forks that need maintainer approval have an approval check even when path filters skip that commit. Path filters apply to the task list after approval. Only matching tasks start. The approval check can show that changed files don't match and no evaluation can start.
- **Fail Open**: Triggers always fire when Gradient cannot list changed files. Reasons include no previous evaluation on the branch, equal base and head, a fetch failure, a Git error, or a timeout. Timeouts are 30 seconds per polling or POST request. All triggers for one webhook share an 8-second limit.
- **Fetch Limits**: Triggers of one project and repository share one Git fetch for the list of changed files. That fetch can stop at 120 seconds or 2 GiB of received data. A trigger whose own time limit ends first can fire without waiting for the fetch.
- **Stored Lists**: Lists of changed files with a commit as base stay for 10 minutes. Lists with a target branch as base stay for 2 minutes. Later triggers with the same base and head reuse that list. They do no Git fetch.
- **Not Filtered**: Time triggers, manual evaluation, `/gradient run` comments, tag pushes, releases, entries in the merge queue, updates to flake inputs and the first poll after a change to a task's evaluation settings ignore path filters.
- **Skipped Webhooks**: The webhook response can list each skipped trigger with a reason `no_changed_file_matches_path_filter`.

Pull request evaluations can also leave out single attributes, see [Skipped Attributes](evaluations-and-builds.md#skipped-attributes).

!!! warning
    Skipped commits get no evaluation and no commit status. Rules that protect a branch and require the Gradient check block merges of pull requests whose head commit was skipped.

## POST Request

Triggers for POST requests start from one HTTP request from an external system. Sources include repository webhooks on GitHub, Gitea, Forgejo and GitLab, CI jobs, cron jobs on another host, and curl. Triggers for POST requests require no connection to the Git host.

- **URL**: `https://<gradient>/api/v1/hooks/trigger/<trigger id>`. View the URL on the trigger page for the task.
- **Secret**: Gradient generates a secret at creation and shows it once.
- **Replace Secret**: Create a new secret with the "Replace secret" button on the trigger page, `gradient task trigger rotate-trigger-secret <trigger id>`, or `POST /api/v1/tasks/<project>/<task>/triggers/<trigger id>/secret`. Triggers without a secret show a "Generate secret" button instead. Old secrets stop working immediately.
- **No Secret**: Triggers on duplicated tasks and triggers that are created with the task start without a secret. Trigger URLs respond with `401` until creation of a new secret.
- **Answer**: `202` with a trigger ID. Evaluation results do not appear in the response.
- **Body**: The request body is ignored by Gradient except for the signature check.
- **After the Request**: The flow is the same as the polling trigger. Checks by Gradient target the HEAD of `branch`, or the HEAD of the remote default branch when `branch` is absent. New HEAD commits start an evaluation.
- **Skip Markers**: Gradient skips the evaluation of a HEAD commit with a skip marker.
- **Path Filters**: `include_paths` and `exclude_paths` limit evaluation to commits that change specific files. See [Path Filters](#path-filters) for details.
- **Refusals**: `404` for an unknown or inactive trigger, a trigger of another type, or an inactive task. `401` for a missing secret or absent or wrong credentials.

Gradient can accept a request when a valid secret is in any of the request headers. Requests with no such header, or with only wrong credentials, get `401`.

| Header | Content |
|---|---|
| `Authorization: Bearer <secret>` | The secret in plain text. |
| `X-Hub-Signature-256` | HMAC-SHA256 of the body, GitHub format `sha256=<hex>` |
| `X-Forgejo-Signature` / `X-Gitea-Signature` | The HMAC-SHA256 of the body in hex. |
| `X-Gitlab-Token` | Plaintext secret in GitLab format |

### Fire a Trigger with curl

```sh
curl -X POST -H "Authorization: Bearer $SECRET" \
  https://gradient.example.com/api/v1/hooks/trigger/<trigger id>
```

### GitHub Repository Webhook

Webhooks for a GitHub repository send a trigger on every push. Use these values to add a webhook in the repository Settings > Webhooks.

| Field | Value |
|---|---|
| Payload URL | `https://gradient.example.com/api/v1/hooks/trigger/<trigger id>` |
| Content type | `application/json` |
| Secret | The trigger secret |

Gitea, Forgejo, and GitLab webhooks work the same way for the trigger URL and trigger secret.

## Related

- [Projects and Tasks](projects-and-tasks.md): Default triggers, skip markers, concurrency
- [Declarative State](../reference/state.md#trigger-types): All trigger options
- [Update Flake Inputs](../guides/flake-updates.md): Polling and cron triggers for pull requests on `flake.lock`
- [Build a Repository Without flake.nix](../guides/nix-channels.md): Nix channels of a project
