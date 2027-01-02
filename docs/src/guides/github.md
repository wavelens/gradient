<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Connect GitHub

A GitHub App can link a Gradient instance to GitHub. With this connection in place, every push and pull request can trigger evaluations. Each commit then shows a status check.

## GitHub App

**Requirements:**

- A Gradient account with the superuser flag.
- Admin rights on the GitHub user or organization that owns the repositories.
- A task with a GitHub repository URL, see [First Project](../get-started/first-project.md).

### 1. Register the GitHub App

Register an App once per instance in the **GitHub App** section of **Administration -> Git host connections**.

1. Enter the GitHub organization in **Organization**. Leave the field empty for a personal account.
2. Click **Create on GitHub** and confirm the registration on GitHub.

Gradient shows **App ID**, **Private key (PEM)**, and **Webhook secret** only once, next to the `services.gradient.githubApp` snippet. Store the key and secret as files on the server.

### 2. Configure the Server

```nix
services.gradient.githubApp = {
  enable = true;
  id = 123456; # (1)!
  privateKeyFile = "/run/secrets/gradient-github-app.pem";
  webhookSecretFile = "/run/secrets/gradient-github-app-webhook";
};
```

1. The App ID obtained in step 1.

### 3. Install the App

Click **Install on GitHub** in the **GitHub App** section. Select the account that has the repository. The GitHub servers then redirect the browser back to **Git host connections**.

| Message | Meaning |
|---|---|
| "Installed on <account>" | Installation is active. The tasks that Gradient linked to the installation open from the link. |
| "Ask the owner of the account to approve the installation on GitHub." | Installations from a non-owner await approval on GitHub. |
| "GitHub doesn't report the installation yet." | Events from GitHub haven't arrived yet. **Open app on GitHub** leads to the App. Failed deliveries show under **Advanced** in the App settings. Reload the list with **Check again**. |
| "The GitHub App is on GitHub, but this server doesn't have it yet." | The server configuration from step 2 isn't active yet. Apply it and restart the server, then open the page again. |

- Each installation is a connection named `github-<account>` with the instance as owner.
- Tasks only use that connection, if they have [repository grant](../concepts/projects-and-tasks.md#repository-grants) for their repository. Superusers create grants. Declared tasks get grants from the state file. Users with a connected GitHub account get a grant at task creation for repositories that their GitHub account can push to. Connections receive events and report status.
- Gradient can link a new installation to all unmanaged tasks without a connection. Gradient can also link the repositories added to that installation to those tasks. The repository for each task is in that installation. Tasks need a repository grant for that repository. Users who install the App on GitHub get that grant for each editable task through a GitHub account that is connected to Gradient. A new repository grant can link the same tasks later.
- Linked tasks that left the default trigger for polling unchanged get push and pull request triggers. These tasks keep the polling trigger as an inactive trigger, and past evaluations keep their trigger. Edited triggers don't change.
- All installations appear under the App with their account, last event and task count.
- Deletions of a GitHub installation remove the connection.

#### Approval of an Installation

New installations wait for approval when GitHub doesn't return the user to Gradient, or when the GitHub account that installed the App doesn't belong to that Gradient user. Pending installations don't start evaluations and don't post statuses.

- Project admins can approve installations in the **GitHub App installations waiting for approval** list under **Project settings -> Git host connections**. Only superusers and the user who installed the App see account names in that list.
- Approval doesn't grant access to a repository. Each project still needs a [repository grant](../concepts/projects-and-tasks.md#repository-grants). Grants from push access end when the users who created them lose push access to that repository.
- Installations declared in `services.gradient.state` need no approval.

The **Connect repository** page, the **Repository** page, and the overview page for a task show **Install on GitHub** when the App installation doesn't match the repository. Any user who can create tasks can use the button on the first two pages. Only a user who can edit the task can see the button on that overview page.

All three pages open GitHub in the same tab. GitHub can then redirect the browser to `/github-app/installed`. That page can return to the page with the button and wait for the new installation. Instance admins who haven't opened **Connect repository** reach **Git host connections**. Instance admins of a server without a GitHub App can get **Set up GitHub App** at **Connect repository**.

### 4. Choose the Connection on the Task

Tasks map to one Git host connection each. Push triggers and pull request triggers fire for tasks on an event from their Git host connection. Commit statuses go through the same connection.

Repository URLs for SSH over port 443, such as `ssh://git@ssh.github.com:443/acme/app.git`, also fit a GitHub installation. No extra host on the connection is necessary for them.

=== "UI"

    Gradient can pick the fitting installation for a new task with a GitHub repository. **Report commit status** is then on.

    Steps from Connection to Commit Status map to one section each on the **Repository** page of a task. A status and one action appear in each section.

    | Section | Actions |
    |---|---|
    | **Connection** | Choose another installation. Use **Install on GitHub** if no installation matches. |
    | **Incoming Events** | **Add trigger** for the push and pull request triggers |
    | **Commit Status** | Turn **Report commit status** on or off. **Test the status report** can post a `success` status to the head commit of the last evaluation. |

    The **Triggers** page and the last step of **Connect repository** also offer the same triggers.

=== "Declarative"

    A declarative task has no connection and no triggers by default. Declare a connection for the app installation with the installation ID, then add both triggers to the task. The installation webhook can reuse the declared connection.

    Declarative state does not select or link a connection on its own. Declared values always take precedence. A declared installation can report status by default. Keep the task repository under `account_login`.

    ```nix
    services.gradient.state.git_host_connections.github-acme = {
      owner = "instance";
      git_host_type = "github";
      installation_id = 12345678; # (1)!
      account_login = "acme";
      reports_status = true;
      created_by = "alice";
    };

    services.gradient.state.tasks.app = {
      project = "acme";
      repository = "https://github.com/acme/app.git";
      created_by = "alice";
      git_host_connection = "github-acme";
      report_status = true;
      triggers = [
        { type = "reporter_push"; }
        { type = "reporter_pull_request"; }
      ];
    };
    ```

    1.  ID of the app installation. Find this number at the end of the URL in the settings for the app installation on GitHub.

### Verify Deployment

- A push to the repository triggers an evaluation within seconds.
- Gradient reports its status on the GitHub commit page.

### Pull Requests

Push events require the **Push (reporter)** trigger from step 4. Pull Requests require the **Pull Request (reporter)** trigger.

| Action on GitHub | Effect |
|---|---|
| Open or update a pull request | Evaluation of the pull request's head commit |
| Comment `/gradient run` | New evaluation of the head commit. Fork pull requests get no evaluation while maintainer approval is on, even when their authors can push. Gradient replies carry `/gradient run <commit>` for the head commit. |
| Comment `/gradient trigger <word>` | New evaluation of the head commit by every [pull request comment trigger](../concepts/triggers.md#pull-request-comment) with that word. Fork pull requests need the full commit hash after the word. |
| Comment `/gradient approve <commit>` | Evaluation of that commit in a fork pull request awaiting maintainer approval. Use the full 40-character hash for the commit. |
| Approve the review | Evaluation of the reviewed commit in a fork pull request awaiting maintainer approval. Reviews approve nothing if checks of write access take longer than 4 seconds. Use a `/gradient approve` comment with the full commit hash instead. |
| Comment `/gradient summary` | One comment with the built, failed and unchanged packages, updated after every push |
| Comment `/gradient abort` | Abort of all evaluations in progress on a pull request |

Commits in pull requests from forks wait for maintainer approval before the start of evaluation. The `gradient/<task>: Approval` check can show the **Approve and run** button. Each new commit must get a new approval. Set **Require maintainer approval for PRs from non-writers** with the **Pull Request (reporter)** trigger to enable this check.

A `/gradient approve` comment can approve only the commit with a full 40-character hash. A comment with an abbreviated commit hash can approve nothing. A comment without a commit approves the head commit only when Gradient recorded that head commit at least 60 seconds before the comment. Other comments with no commit don't get approval. Gradient may have recorded the head commit later, or not at all. Replies from Gradient then contain `/gradient approve <commit>` with the full hash of the head commit. New pushes require new approval. Fork pull requests run without project secrets, project SSH keys, and the `open_pr` and `start_evaluation` actions when the check is off.

### Merge Queue

Merge queue entries count as a push to the target branch of the queue. A **Push (reporter)** trigger with a branch filter on the target branch can start the evaluation.

1. Add the status check `gradient/<task>: Evaluation` to the required checks of the target branch.
2. Enable **Require merge queue** on the same branch ruleset.

GitHub can merge an entry after a passed check, or drop the entry after a failed one. Gradient can cancel the evaluation of a dropped entry.

### Release Files

Products can attach their published SBOM files to the matching release on GitHub. The option **Attach to the release on the Git host** in the product settings can turn the upload on or off.

- **Files**: One CycloneDX file and one SPDX file. Projects with a signing cache also attach `.sig` files with the signature for each file.
- **Conditions**: The build starts from a Git tag. GitHub has a published release for this tag. Drafts get no files.
- **Later Releases**: Releases that GitHub publishes after the SBOM also get files. GitHub needs to send an event to Gradient to make that happen.
- **New Versions**: Files from a newer published SBOM replace files with the same name.
- **Moved Tags**: Published SBOM files remain on the release of the tag used at publication, even when the tag later moves to another commit.
- **Equal File Names**: Two products can upload to the same release, for example from two tasks with the same repository. Give them different names. Products with the same name and version replace each other's files. File names have `-` in place of spaces and other special characters. The products `a b` and `a-b` therefore share one file name.
- **Permission**: GitHub App `contents: write`. Apps created with `contents: read` can't attach files. Change permissions in the App's **Permissions & events**. Each installation then needs to approve the new permissions on GitHub.
- **Immutable Releases**: GitHub doesn't accept new files for them.

### Add New Repositories Automatically

An installation can create a task for each new flake repository. A push to a new repository can start CI without setup.

=== "UI"

    Choose a project in **Add new flake repositories to** on the installation under **Git host connections**. Choose **Off** to stop. Only projects where the current user can create tasks appear in the list.

=== "Declarative"

    ```nix
    services.gradient.state.git_host_connections.github-acme = {
      # ...
      auto_add_project = "acme";
    };
    ```

- **Events**: Gradient can add a task on a push from a repository without tasks. Gradient can also add a task on a pull request from a branch in the same repository. A repository added to the installation can get a task as well. Pull requests from forks create no task. New installations can add repositories only for connections that have existing projects. One example is the connection declared in `services.gradient.state`. A new installation from the UI starts without a project.
- **Existing Repositories**: Gradient can scan all repositories in an installation once a day. It can also scan right after project selection. Gradient can start a scan at server start when the last scan is more than one day old. Gradient can skip archived repositories.
- **Conditions**: `flake.nix` is in the event commit or on the repository default branch. Gradient can check `flake.nix` on push or pull request before the event can reach a new task. Repositories added to the installation get a background check after the webhook response.
- **Tasks**: The task name is the repository name. Wildcards, commit status and triggers come from the task settings of the connection below. The connection creator is the task creator and the creator of the repository grant for that task. The source of the repository grant is `Added for new repository`.
- **First Evaluation**: The push or pull request that created the task. Gradient can evaluate repositories from a scan or repositories newly added to the installation only after the first push or pull request.
- **Opt-out**: **Deactivate** on an added task can exclude the repository from CI. Gradient can add a removed task again on the next push or scan.
- Existing tasks take precedence. Gradient cannot add a task for a repository that already has a task in a project with access to the connection. Tasks in projects without a repository grant do not count.
- **Listed Repositories**: Gradient doesn't add tasks to repositories listed on the **Repositories** page of a project with access to the connection. Tasks for those repositories come from [`gradient.toml`](tasks-in-gradient-toml.md). Gradient does add a default task to a repository that isn't listed, even with `gradient.toml`. Older tasks from Gradient remain active alongside tasks from the file. Members with `editTask` permission can delete older tasks.
- **Private Repositories**: Gradient can read `flake.nix` only on repositories that the installation can access. Repositories outside the installation get no tasks. Added tasks use the project's HTTPS credentials for `github.com` to fetch `https://github.com/<owner>/<repo>`. Gradient can use the read token from the installation for task repositories when no project credentials exist. See [Read Requests to github.com](#read-requests-to-githubcom) for details. SSH keys of a project don't apply to `https` URLs.

#### Task Settings for Added Tasks

A wildcard, commit status settings and triggers for added tasks belong to each connection. Changes affect only future tasks from Gradient. Existing tasks keep their values.

| Setting | Default |
|---|---|
| Wildcard | `packages.*.*`, `checks.*.*`, `devShells.*.*`, `nixosConfigurations.*.config.system.build.toplevel` |
| Commit status | on, when the connection also reports status |
| Triggers | **Push (reporter)** and **Pull Request (reporter)** |

`post_request` triggers need a secret. Added tasks can't use them.

=== "UI"

    The **Task settings** button next to the project selection can open the wildcard, the commit status and the push and pull request triggers of added tasks. Other triggers from the CLI or declarative state don't change.

=== "Declarative"

    ```nix
    services.gradient.state.git_host_connections.github-acme = {
      # ...
      auto_add_project = "acme";
      auto_add_task_defaults = {
        wildcard = [ "packages.*.*" "checks.*.*" ];
        report_status = true;
        triggers = [
          { type = "reporter_push"; config.branches = [ "main" ]; }
          { type = "reporter_pull_request"; }
        ];
      };
    };
    ```

=== "CLI"

    ```sh
    gradient project git-host-connection edit github-acme --owner instance \
      --auto-add-project acme \
      --wildcard 'packages.*.*' --wildcard 'checks.*.*' \
      --trigger push --trigger pr \
      --post-commit-status true
    ```

    Use `--auto-add-project ''` to disable the setting. `--wildcard` and `--trigger` can appear multiple times and they replace the whole list. Omitted flags keep their current value.

??? note "Registering the App by Hand"
    Use [GitHub's documentation](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/registering-a-github-app) to register the App by hand if the manifest flow does not fit. Enter these values during registration.

    | Setting | Value |
    |---|---|
    | Webhook URL | `https://gradient.example.com/api/v1/hooks/github` |
    | Setup URL | `https://gradient.example.com/github-app/installed` |
    | Permissions | `metadata: read`, `contents: write`, `pull_requests: write`, `issues: write`, `statuses: write`, `checks: write`, `merge_queues: read` |
    | Events | `push`, `pull_request`, `release`, `check_run`, `issue_comment`, `pull_request_review`, `merge_group` |

### Read Requests to github.com

Anonymous read requests to GitHub have a limit of 60 per hour per IP address. Tokens let Gradient authenticate repository polling, commit checks, and flake.lock input updates. Gradient can pick the first available source.

1. HTTPS credentials for `github.com` in the project. Gradient can send the credentials for the repositories of tasks. Gradient can send them to all other repositories too when **Hosts for Git Credentials** is empty or contains `github.com`.
2. A read token from the installation of the GitHub App for the task. This token can read only the contents of the task repository. The token is valid for 1 hour. Set up a connection and a repository grant on the task.
3. Server-wide GitHub token from `services.gradient.github.accessTokenFile`. Only the server can use this token for its own requests. Workers don't receive it.
4. No token.

Create a fine-grained token on GitHub under Settings -> Developer settings -> Personal access tokens. Select read-only access to public repositories. Store only the token in the file.

```sh
install -d -m 700 /var/lib/gradient-secrets
install -m 600 /dev/null /var/lib/gradient-secrets/github-token
printf '%s' 'github_pat_...' > /var/lib/gradient-secrets/github-token
```

```nix
services.gradient.github.accessTokenFile = "/var/lib/gradient-secrets/github-token";
```

!!! note
    Updates to flake.lock on workers use only the HTTPS credentials of the project for github.com or a read token from the installation of a GitHub App. Fork pull requests without approval receive no token.

Rate-limited responses from Git hosts follow the handling steps below.

- **flake.lock Updates**: Gradient can wait up to 5 minutes for the limit reset, then retry once. Longer waits can produce an update failure with the host and reset time.
- **Polling Triggers**: The next poll can start after the limit reset, not before. Errors from a task fetch show the host and reset time.
- **Git Fetches**: Errors show the host and reset time instead of a bare code for the HTTP status.

### Troubleshooting

| Symptom | Fix |
|---|---|
| `400 manifest state invalid or expired` | Over 10 minutes elapsed. Repeat step 1 |
| `404 Pending credentials` after App creation | The credentials got shown once already, or the server restarted. Repeat step 1 |
| `403 superuser required` | The account has no superuser flag, or the CLI session has no **Allow superuser actions** |
| Approved reviews don't start evaluation of pull requests from forks | The App predates the `pull_request_review` event. Enable **Pull request review** under the App's **Permissions & events** |
| Merge queue entries wait for the Gradient check without end | The App predates the `merge_group` event. Grant **Merge queues** read access and enable **Merge group** under the App's **Permissions & events** |
| "GitHub doesn't report the installation yet." stays after **Check again** | App webhook doesn't arrive at `https://gradient.example.com/api/v1/hooks/github`. Check the App's **Advanced -> Recent Deliveries** on GitHub |
| "An instance admin can install the GitHub App on <account>" | The server doesn't recognize the GitHub page of the App yet. Click **Install on GitHub** on **Git host connections** as an instance admin. |
| Pushes arrive but no evaluation starts | The task's **Repository** page shows the failing step (no connection, no push trigger, no [grant](../concepts/projects-and-tasks.md#repository-grants) for the repository, or a repository outside the installation account) |
| `github-<account>` missing from the task's connection list, or `403 This task can't use Git host connection` | No grant for the task repository on the connection. Connect a GitHub account in **Settings > Profile > Connected Accounts** with push access to the repository. Or ask a superuser. |
| "GitHub App installed on <account>, but the project has no repository grant for it" | Missing grant of the project for the installation. Connect a GitHub account with push access to the repository under **Settings > Profile > Connected Accounts**, then select `github-<account>` on the task's **Repository** page. Otherwise ask an instance admin for a grant. |
| `422 Repository <repository> is not part of the GitHub App installation for <account>` | Access of the installation on GitHub is limited to selected repositories. Add the repository under **Repository access** in the installation settings of the account on GitHub. |
| No status on the commit | **Report commit status** is off on the task's **Repository** page |
| `github.com rejected the request due to rate limiting` | Gradient sent anonymous requests or exhausted the token limit. Save HTTPS credentials for `github.com` in the project, connect the task to the GitHub App, or set `services.gradient.github.accessTokenFile` |
| `403 forbidden_source_ip` | The connection's allowed source IPs don't cover the GitHub `hooks` ranges from `https://api.github.com/meta` |

## Next Steps

- [Migrate CI Workflows to Exec](../exec/migrate-ci-workflows.md): existing workflow files as exec jobs
- [Actions](actions.md): mail, web requests and more after an evaluation
- [Projects and Tasks](../concepts/projects-and-tasks.md): triggers, actions and concurrency
