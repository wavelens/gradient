<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Define Tasks in a Repository

The file `gradient.toml` in a repository can define all [tasks](../concepts/projects-and-tasks.md#task) of that repository. Pushes to the default branch update the tasks. The project settings store only the repository URL.

**Requirements:**

- A project role with the permissions `createTask`, `editTask` and `manageTriggers`, such as the role Write.
- A connection to the Git host that can receive events, for a sync on each push. See [Connect GitHub](github.md), [Connect Gitea or Forgejo](gitea.md) or [Connect GitLab](gitlab.md). A manual sync needs no connection.

## 1. Add gradient.toml

Create `gradient.toml` in the top-level directory of the default branch. One task per table under `tasks`.

```toml title="gradient.toml"
[tasks.main]
display_name = "Main"
wildcard = ["packages.x86_64-linux.*", "checks.x86_64-linux.*"]

[[tasks.main.triggers]]
type = "reporter_push"
branches = ["main"]

[tasks.pull-requests]
display_name = "Pull Requests"
wildcard = ["checks.x86_64-linux.*"]

[[tasks.pull-requests.triggers]]
type = "reporter_pull_request"
```

Task names start with the repository name. Tasks `web-main` and `web-pull-requests` in the example belong to the repository `web`.

## 2. Add the Repository

=== "UI"

    Open the project's **Settings -> Repositories**. Click **Add repository** and enter the repository URL.

=== "CLI"

    ```sh
    gradient project task-repository add https://github.com/acme/web
    ```

=== "Declarative"

    ```nix
    services.gradient.state.projects.acme.task_repositories = [
      {
        repository = "https://github.com/acme/web";
        git_host_connection = "github";
      }
    ];
    ```

Repositories added in the UI or CLI sync for the first time right away. Declared repositories wait for the first push or manual sync.

## Sync

- **Push**: A push to the default branch can start a sync through the repository's Git host connection.
- **Definition Changes**: A push that changes the file can start one evaluation with the old task definitions. An evaluation with the new definitions follows.
- **GitHub App**: Repository syncs in Gradient occur after the end of the suspension of the GitHub App. They also occur after the addition of a repository to the App installation.
- **Manual**: Click **Sync** on the page of a repository or use `gradient project task-repository sync web` in the terminal.
- **No Polling**: No scheduled file checks exist in Gradient. The badge **No sync on push** marks repositories without a connection that can receive events.
- **Triggers Without Events**: Tasks with only push and pull request triggers get an extra polling trigger while no events arrive for the repository. Examples are a missing connection or a suspended GitHub App. Later syncs remove this trigger after events arrive.
- **Server Restart**: A server restart during a sync can cancel it. A manual sync or the next push repairs this.
- **Later Connections**: Repositories without a connection don't automatically use a new connection for the project. Click **Select connection** on the page of the repository.

| Change in the File | Result |
|---|---|
| New table | New task |
| Changed table | Updated task. Evaluations and settings outside the file stay |
| Removed table | Inactive task. Evaluations stay and members can delete the task. The task becomes active again with the return of the table |
| Missing or invalid file | No change to any task. The error text is on the page of the repository |

## Fields

All fields are optional. An unknown field is an error.

| Field | Type | Default | Description |
|---|---|---|---|
| `display_name` | string | task name | Name of the task in the UI |
| `description` | string | `""` | Free-text description |
| `wildcard` | list of strings | `["packages.x86_64-linux.**"]` | Flake outputs to build, see [Wildcards](../reference/wildcards.md) |
| `triggers` | list of tables | Same triggers as a new task from the UI | Start conditions of an evaluation, see [Triggers](../concepts/triggers.md) |
| `concurrency` | string | `"auto"` | Handling of a new evaluation while another one is in progress, see [Concurrency](../concepts/projects-and-tasks.md#concurrency) |
| `only_evaluate` | bool | `false` | Evaluation without builds |
| `auto_learn_wildcards` | list of strings | `[]` | Wildcard patterns of attributes with skip rules learned from past builds, see [Skipped Attributes](../concepts/evaluations-and-builds.md#skipped-attributes) |
| `enable_compile_cache` | bool | `false` | Option to start a Rust build from compiler files of a previous build. Failed builds run again without these files. |
| `skip_path_rules` | list of tables | `[]` | Fixed rules for files and folders, see [Skip Rules in the File](#skip-rules-in-the-file) |

Each entry in `triggers` has a `type` and the options from [Trigger Types](../reference/state.md#trigger-types), without a separate `config` table.

- **POST Request**: A `post_request` trigger needs a secret. Add this trigger on the **Triggers** page of the task. The file can't define this type.
- **Pull Requests From Forks**: `require_approval = false` is an error in the file. The default [approval rules](../concepts/triggers.md#pull-request) always apply.

## Skip Rules in the File

Entries in `skip_path_rules` set a fixed rule for a file or folder and for the attributes that match the wildcards. Pull requests can skip these attributes when **Ignore** rules cover every changed file. An entry in `auto_learn_wildcards` is optional. Attributes still need a successful build on the target branch within the past 14 days.

```toml
[tasks.main]
auto_learn_wildcards = ["checks.x86_64-linux.*"]

[[tasks.main.skip_path_rules]]
attributes = ["checks.**"]
path = "docs"
rule = "ignore_path_changes"

[[tasks.main.skip_path_rules]]
attributes = ["checks.x86_64-linux.vm-*"]
path = "nixos/modules"
rule = "always_build_attribute_on_path_change"
```

| Key | Default | Description |
|---|---|---|
| `attributes` | - | Wildcard patterns for the attributes of this rule. Rules require at least one pattern. `checks.**` can match every check. A lone `**` can match only names with one or two parts. |
| `path` | - | File or folder relative to the repository root, without wildcards. Rules for a folder also apply to everything under that folder. |
| `rule` | - | `ignore_path_changes`, `always_build_attribute_on_path_change` or `decide_from_learned_results`. The last value can cancel a rule for a parent folder or an earlier entry for the same path. See [Skipped Attributes](../concepts/evaluations-and-builds.md#skipped-attributes). |

The rule for the deepest path takes effect, with one exception. Always Build rules of the task also override Ignore rules that members set for a deeper path on the **Skip Rules** page. The last matching entry in the file takes effect for the same path.

The **Rules** list on the **Skip Rules** page can show these rules for each wildcard but not change them. Rules stay active after a repository removal or in a copy of the task. Members with permission to edit the task can then change or remove the rules in the list.

## Permissions

- **Push Sync**: Sync operations after a push use the permissions of the person who added the repository. Sync operations stop with an error if that account is disabled or deleted, or if any of the following permissions are absent. A member with all three permissions can then start a manual sync. Later pushes use that member's permissions.
- **State File**: Repositories in the state file sync with permissions of that file, not personal permissions. Only repositories of the state file can update tasks in projects of that file.
- **Manual Sync**: Callers need `createTask`, `editTask` and `manageTriggers`.
- **Default Branch Only**: Other branches and pull requests can't change tasks. Anyone with push access to the default branch can change tasks.
- **Own Tasks Only**: The file can change only tasks of its own repository in its own project. There's an error for the name of another existing task. No changes happen in that case.
- **Settings Outside the File**: Actions, products with their releases, exec jobs, signatures, rules for evaluation fetches and entries that override flake inputs stay in the UI, CLI and API.

The task **General** page and the **Triggers** page show the file settings as read-only.

Tasks of a removed repository stay in the project. The removal dialog in the UI can also delete them. All settings of the remaining tasks become editable. A re-added repository can't define tasks with those names. Rename or delete the old tasks first.

## Limits

- 256 KiB per file
- 100 tasks per file
- 50 triggers per task
- 100 repositories per project
- One repository per repository name in a project

## Verify Deployment

Open the repository in **Settings -> Repositories**. The page has the last sync, the commit and all tasks of the repository. The command `gradient project task-repository list` can print the same information.

## Next Steps

- [Triggers](../concepts/triggers.md)
- [Projects and Tasks](../concepts/projects-and-tasks.md#task)
- [Notify with Actions](actions.md)
- [Manage Gradient with Nix](manage-with-nix.md)
