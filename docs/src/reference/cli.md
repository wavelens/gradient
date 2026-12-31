<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# CLI

Every command in `gradient`, taken from the CLI's `--help` output.

Commands target the selected project and task. To act on a different one for a single command, pass the global `--project <NAME>` or `--task <NAME|PROJECT/NAME>` flag. The selection stays unchanged.

## Install

=== "Linux binary"

    ```sh
    curl -fLo gradient "https://public.gradient.ci/api/v1/tasks/gradient/main/entry-point-downloads?eval=packages.x86_64-linux.gradient-cli-static&filename=gradient"
    chmod +x gradient && sudo mv gradient /usr/local/bin/
    ```

    [Download Gradient CLI](https://public.gradient.ci/api/v1/tasks/gradient/main/entry-point-downloads?eval=packages.x86_64-linux.gradient-cli-static&filename=gradient){ .md-button }

    A static x86_64 binary from the latest `main`, built by the public instance. Nix support is absent, so Nix is not required.

=== "NixOS"

    ```nix
    environment.systemPackages = [ inputs.gradient.packages.${pkgs.system}.gradient-cli ];
    ```

=== "Without installing"

    ```sh
    nix run github:wavelens/gradient/latest#gradient-cli -- --help
    ```

| Package | Contains |
|---|---|
| `gradient-cli` | Every command below except `eval` |
| `gradient-cli-full` | Also `gradient eval`, linked against libnix |
| `gradient-cli-static` | One static musl binary without Nix support. `gradient build` downloads products into `result/`, and `cache upload` accepts only `--nar-file` |

## Configuration

```sh
gradient login https://gradient.example.com
```

- `gradient login` opens a browser window for login confirmation.
- Superusers can select **Allow superuser actions** on the approval page in the browser. Sessions without this option have the rights of a normal account.
- Pass `--no-browser` to get the login URL printed in the terminal instead.
- For scripts, use `--username` and pipe the password into `gradient login`. Other users on the machine can see the value of `--password` in the process list.
- With multiple projects available, the CLI asks which one to select.
- Settings live in `~/.config/gradient/accounts.toml` (or `$XDG_CONFIG_HOME/gradient`). Only the owner can read the file, since it holds the login tokens.
- `gradient config <key> [value]` reads or writes one of `server`, `authtoken`, `selectedproject`, `selectedtask` for the current account.
- `GRADIENT_SERVER` and `GRADIENT_TOKEN` replace the saved server and token. Use them in a CI job with no config file, for example. A saved token can go only to the server that stored it. Pass `GRADIENT_TOKEN` too with another `GRADIENT_SERVER`. `gradient config server <url>` with another server can also clear the saved token.
- `gradient config authtoken <token>` needs a saved server address. Run `gradient config server <url>` first.
- Tokens in the output of `gradient config authtoken` show only the first and last characters (example: `GRAD…1234`).
- Add `--json` to any command for machine-readable output with all prompts disabled.
- Without a terminal on stdin, or with `--json`, commands never open `$EDITOR`: pass every required field as a flag, otherwise the command fails and names the missing flag.
- Commands with `--yes` in their table row show a confirmation prompt in the terminal. Pass `--yes` (`-y`) to skip the prompt. These commands fail without `--yes` when no terminal is available or `--json` is present.
- The `edit` commands open the current values in `$EDITOR` without a field flag. Use any flag to change only those fields and keep the rest untouched. The description can stay empty.
- A server behind a private CA works once the CA certificate is in the system trust store, e.g. `security.pki.certificateFiles` on NixOS.

## Multiple Accounts

Each account is a server with its own login, selected project and selected task. `gradient login` saves to the current account and makes that account the default.

```sh
gradient login https://gradient.example.com
gradient --account work login https://ci.work.example
gradient account list
gradient account switch work
```

- Pass `--account <NAME>` or set `GRADIENT_ACCOUNT` to run one command with another account.
- Current CLI versions read the old CLI version's `config.toml` as account `default`. The only change to that file is file mode `0600`.
- If saved accounts exist but none is the default, for example after `gradient account remove` deleted the default one, commands fail until you run `gradient account switch <NAME>` or pass `--account <NAME>`.

| Command | Options | Description |
|---|---|---|
| `gradient account list` | - | List saved accounts, the default one marked with `*` |
| `gradient account switch [NAME]` | - | Switch the account used by later commands. Without a name, pick one from the list |
| `gradient account remove <NAME>` | - | Remove the saved account and its login token from this machine. Login tokens remain valid on the server. Run `gradient logout` first to invalidate the token. |

## Account

| Command | Options | Description |
|---|---|---|
| `gradient config <KEY> [VALUE]` | - | Read or update a configuration value |
| `gradient status` | - | Show whether the server connection works |
| `gradient register` | `--username <USERNAME>`, `--name <NAME>`, `--email <EMAIL>`, `--password <PASSWORD>` | Create a new user account |
| `gradient login [SERVER]` | `--username <USERNAME>`, `--password <PASSWORD>`, `--no-browser` | Authenticate against a server |
| `gradient logout` | - | Revoke the login token on the server, then delete the token from this machine. Revocation failures still delete the token locally. |
| `gradient info` | - | Print details of the logged-in user |
| `gradient hash` | - | Produce an argon2id PHC string from a password, for `services.gradient.state.users.<name>.password_file` |

## Logged-In User

| Command | Options | Description |
|---|---|---|
| `gradient logged-in-user ssh-public-keys list` | - | List SSH keys for the Nix daemon |
| `gradient logged-in-user ssh-public-keys add <NAME> [PUBLIC_KEY]` | `--file <FILE>` | Add an SSH public key. Provide the key inline or use `--file`. |
| `gradient logged-in-user ssh-public-keys delete <ID>` | `--yes` | Delete SSH key |
| `gradient logged-in-user api-keys list` | - | Show a list of API keys. |
| `gradient logged-in-user api-keys create <NAME>` | `--permission <PERMISSION>`, `--cache-permission <PERMISSION>`, `--expires-in-days <DAYS>`, `--project-permission <NAME:PERMISSIONS>`, `--named-cache-permission <NAME:PERMISSIONS>`, `--allowed-ip <IP>` | Create an API key and output it once. |
| `gradient logged-in-user api-keys edit <KEY>` | `--name <NAME>`, `--permission <PERMISSION>`, `--cache-permission <PERMISSION>`, `--project-permission <NAME:PERMISSIONS>`, `--named-cache-permission <NAME:PERMISSIONS>`, `--allowed-ip <IP>` | Change an API key. The given permissions, cache permissions, project or cache entries, or IP addresses replace the current ones. |
| `gradient logged-in-user api-keys revoke <KEY>` | `--yes` | Revoke an API key. The API key can remain in the list for the audit trail. |
| `gradient logged-in-user api-keys delete <KEY>` | `--yes` | Delete API Key |
| `gradient logged-in-user api-keys permissions` | - | List the permissions that an API key can grant. |
| `gradient logged-in-user active-login-sessions list` | `--page <PAGE>`, `--per-page <PER_PAGE>` | List active login sessions |
| `gradient logged-in-user active-login-sessions revoke <ID>` | - | Revoke the session and sign out of that device. |
| `gradient logged-in-user invitations list` | - | List pending invitations to projects, caches and teams. Subscription requests and team grant requests appear in the `GET /user/requests` JSON output and on the **Requests** page. |
| `gradient logged-in-user invitations accept <TOKEN>` | - | Accept the invitation |
| `gradient logged-in-user invitations decline <TOKEN>` | - | Decline Invitation |
| `gradient logged-in-user linked-external-login-accounts list` | - | List login providers and show whether an account links to them. |
| `gradient logged-in-user linked-external-login-accounts disconnect <PROVIDER>` | - | Unlink an Account from a Login Provider |
| `gradient logged-in-user print-account-settings` | - | Print Settings for an Account |
| `gradient logged-in-user delete-account` | `--password <PASSWORD>`, `--confirm-username <USERNAME>` | Delete the account completely, then log out. Pass either `--password` or `--confirm-username` with `--json`. Prompts never appear in that mode. |

## Projects and Tasks

| Command | Options | Description |
|---|---|---|
| `gradient project select <PROJECT>` | - | Choose the project that later commands target |
| `gradient project create` | `--name <NAME>`, `--display-name <DISPLAY_NAME>`, `--description <DESCRIPTION>` | Create a project. Fields left empty open in `$EDITOR` |
| `gradient project show` | - | Display the currently selected project |
| `gradient project list` | - | List all projects owned by the current user |
| `gradient project edit` | `--new-name <NEW_NAME>`, `--display-name <DISPLAY_NAME>`, `--description <DESCRIPTION>`, `--enable-nix-channels <BOOL>` | Edit details of the selected project. Use `--enable-nix-channels true` to turn on Nix channels for the project. |
| `gradient project delete` | `--yes`, `--delete-published-sboms` | Delete the selected project. Without `--delete-published-sboms`, projects that have published SBOMs remain. |
| `gradient project user list` | - | Show all project members |
| `gradient project user add <USER> [ROLE]` | - | Grant a user access to the project |
| `gradient project user remove <USER>` | `--yes` | Revoke a user's access to the project |
| `gradient project ssh show` | - | Print the public SSH key used for repository access |
| `gradient project ssh recreate` | - | Generate a new SSH key pair and print the new public key |
| `gradient project cache list` | - | Show all caches the project subscribes to |
| `gradient project cache add <CACHE>` | `--mode <MODE>` | Subscribe the project to a cache. Use `--mode` to choose ReadWrite, ReadOnly or WriteOnly. |
| `gradient project cache remove <CACHE>` | - | End the project's subscription to a cache |
| `gradient project api-keys list` | - | List the API keys |
| `gradient project api-keys create <NAME>` | `--permission <PERMISSION>`, `--named-cache-permission <NAME:PERMISSIONS>`, `--expires-in-days <DAYS>`, `--allowed-ip <IP>` | Create an API key and print it once. The API can't show the key again. |
| `gradient project api-keys edit <KEY>` | `--name <NAME>`, `--permission <PERMISSION>`, `--named-cache-permission <NAME:PERMISSIONS>`, `--allowed-ip <IP>` | Edit the API key. The given permissions, cache entries or IP addresses replace the current ones. |
| `gradient project api-keys revoke <KEY>` | `--yes` | Revoke the API key. Revoked keys remain in the list for the audit trail. |
| `gradient project api-keys regenerate <KEY>` | - | Replace the API key with a new one and print it once. The old key stops working. |
| `gradient project api-keys delete <KEY>` | `--yes` | Delete the API key |
| `gradient project login-ssh-keys list` | - | List the SSH keys |
| `gradient project login-ssh-keys add <NAME> <PUBLIC_KEY>` | - | Add an SSH public key |
| `gradient project login-ssh-keys delete <ID>` | `--yes` | Delete an SSH key |
| `gradient project secret list` | - | List secret names for the selected project. No values appear. |
| `gradient project secret show <NAME>` | - | Show who last set a secret and when. |
| `gradient project secret set <NAME>` | `--value <VALUE>` | Create or replace a secret. The command can read from piped stdin or a hidden prompt when `--value` is absent. |
| `gradient project secret delete <NAME>` | `--yes` | Delete secret |
| `gradient project channel list` | - | List the Nix channels of the selected project with their URLs. |
| `gradient project channel add <NAME> <URL>` | - | Add a Nix channel. The name works in lookup paths like `<nixpkgs>`. The project needs Nix channels turned on. |
| `gradient project channel update <NAME> <URL>` | - | Change the URL of a Nix channel. |
| `gradient project channel remove <NAME>` | - | Remove a Nix channel. Channels from the declarative state stay. |
| `gradient project task-repository list` | - | List the repositories, their tasks and the result of the last sync. |
| `gradient project task-repository add <REPOSITORY>` | `--git-host-connection <GIT_HOST_CONNECTION>` | Add a repository and create tasks from its `gradient.toml`. Without a flag, the server can select the only matching connection to the Git host. |
| `gradient project task-repository update <REPOSITORY>` | `--git-host-connection <GIT_HOST_CONNECTION>`, `--no-git-host-connection` | Change the connection to the Git host for a repository and its tasks. |
| `gradient project task-repository sync <REPOSITORY>` | - | Read `gradient.toml` from the default branch and update the tasks. |
| `gradient project task-repository remove <REPOSITORY>` | - | Remove a repository from the project. Its tasks stay and become editable. |
| `gradient project show-sops-recipient` | - | Print the SOPS recipient to encrypt the repository's sops files for |
| `gradient project make-public` | `--yes` | Allow users to view selected projects without login. |
| `gradient project make-project-private` | - | Restrict selected projects to their members |
| `gradient project team-grant list` | - | List the teams that have access to a project, including pending requests. |
| `gradient project team-grant add <TEAM>` | `--role <ROLE>`, `--users`, `--workers` | Grant access to the team. A user without admin permissions for the team can send a request to a team admin. |
| `gradient project team-grant edit <TEAM>` | `--role <ROLE>`, `--users <BOOL>`, `--workers <BOOL>` | Change roles or access for team grants |
| `gradient project team-grant remove <TEAM>` | `--yes` | Delete the team grant or withdraw the pending request. |
| `gradient project pending-membership-invitation list` | - | List pending membership invitations for a project. |
| `gradient project pending-membership-invitation revoke <USER>` | - | Cancel Pending Invitations for a User |
| `gradient project webhook <VERB>` | see [Webhooks](#webhooks) | Manage webhooks for the selected project. See [Webhooks](#webhooks). |
| `gradient project git-host-connection list` | `--owner <OWNER>` | List the owner's connections to Git hosts and the connections that the owner can use. |
| `gradient project git-host-connection create` | `-n, --name <NAME>`, `--host-type <gitea\|forgejo\|gitlab\|github>`, `--installation-id <ID>`, `-d, --display-name <DISPLAY_NAME>`, `--base-url <URL>`, `--allowed-repository-hosts <HOSTS>`, `--access-token <TOKEN>`, `--secret <SECRET>`, `--allowed-ips <IPS>`, `--receives-events <BOOL>`, `--reports-status <BOOL>`, `--auto-add-project <PROJECT>`, `--wildcard <PATTERN>`, `--post-commit-status <BOOL>`, `--trigger <TRIGGER>` | Create a Git host connection. The Webhook URL and generated secret appear a single time. `--host-type github` needs `--installation-id` and `--owner instance`. The ID is the number at the end of the installation settings URL on GitHub. `--auto-add-project`, `--wildcard`, `--post-commit-status` and `--trigger` set the project and task settings for tasks that Gradient can add to new repositories in a GitHub App installation. See [Add New Repositories Automatically](../guides/github.md#add-new-repositories-automatically). `--wildcard` and `--trigger` accept multiple values and replace the whole list. Valid values for `--trigger` are `polling`, `cron=<EXPRESSION>`, `push`, `pr`, `pr-comment=<WORD>` and `nix-channel[=<SECONDS>]`. |
| `gradient project git-host-connection show <CONNECTION>` | - | Show one connection to a Git host with its account, token expiry, last event, refused signatures, last commit status post and task count. |
| `gradient project git-host-connection test <CONNECTION>` | - | Sign in to the Git host with the stored access token. Print the account or the error from the host. |
| `gradient project git-host-connection tasks <CONNECTION>` | - | List the tasks that use the connection, with their repository and commit status setting. |
| `gradient project git-host-connection edit <CONNECTION>` | Flags of `create`, all optional | Edit the connection. Omitted flags keep their current values. Leave `--access-token`, `--base-url`, `--allowed-repository-hosts` or `--allowed-ips` empty to clear the value. Changes to `--host-type` or to the scheme, host or port of `--base-url` delete the stored access token, OAuth refresh token and webhook secret. A new `--access-token` and a new `--secret` in the same edit remain stored. A new access token does not keep the old webhook secret. Runs of the edit command only print a new webhook secret one time, if the server generated one during that edit. |
| `gradient project git-host-connection delete <CONNECTION>` | `--yes` | Delete a connection. Tasks that use the connection stop reporting commit status. |
| `gradient project git-host-connection deliveries <CONNECTION>` | - | List the latest 50 webhook deliveries for the connection, newest first. |
| `gradient project git-host-connection repository-grants <CONNECTION> list\|create\|delete` | `--repository-owner <OWNER>`, `--repository-name <NAME>` or `--all-repositories` (`create`), `<REPOSITORY_GRANT_UUID>` and `--yes` (`delete`) | List, create and delete repository grants for instance connections or team connections. Tasks in the selected project can use that connection through the grant. A newly created grant can link the matching tasks in the project. These tasks are unmanaged, have no connection and have the repositories for the grant. Create requests that take over a grant from the state file or an upgrade don't link tasks. Specify `--repository-owner` and exactly one of `--repository-name` (a single repository) or `--all-repositories` (all repositories of an owner) for `create`. A request with no option or with both options is invalid. |
| `gradient task select <TASK>` | - | Choose the task that later commands target, within the selected project |
| `gradient task show` | - | Display the selected task, its last evaluation and its builds |
| `gradient task log` | - | Stream logs from the last evaluation of the selected task |
| `gradient task create` | `--name <NAME>`, `--display-name <DISPLAY_NAME>`, `--description <DESCRIPTION>`, `--repository <REPOSITORY>`, `--wildcard <WILDCARD>`, `--branch <BRANCH>`, `--trigger <TRIGGER>`, `--no-default-trigger`, `--include-path <PATTERN>`, `--exclude-path <PATTERN>`, `--git-host-connection <NAME_OR_ID>`, `--report-status <BOOL>`, `--sign-outputs <BOOL>`, `--kind <KIND>`, `--channel-branch <BRANCH>`, `--auto-learn-wildcards <PATTERNS>`, `--enable-compile-cache <BOOL>` | Create a task in the selected project. Fields left empty open in `$EDITOR`. `--git-host-connection` can specify a connection for the project, its team, or the instance. The server can select the single connection with the same Git host as the repository URL if no flag is present. Team connections and instance connections need a repository grant for the project and that repository. A connection without a repository grant is outside automatic selection. `--report-status` is on by default when the connection can report status. Valid values for `--trigger` are `polling`, `cron=<EXPRESSION>`, `push`, `pr`, `pr-comment=<WORD>`, `post-request`, or `nix-channel[=<SECONDS>]`. A `/gradient trigger <WORD>` comment on a pull request fires the `pr-comment` trigger. The default for `nix-channel` is a check of the project's Nix channels every hour. Enable Nix channels for the project. See `gradient project edit --enable-nix-channels true`. The flag can appear multiple times. Omit `--trigger` to add one polling trigger for `--branch` to the task. Add `--no-default-trigger` to create the task without a trigger. `--include-path` and `--exclude-path` set the path filters for polling, POST request, push and pull request triggers. See [Path Filters](../concepts/triggers.md#path-filters) for details. Both flags can appear multiple times. Valid values for `--kind` are `build` (default) and `channel`. A task of kind `channel` can publish commits on `--channel-branch` as a Nix channel. Always set that flag for a task of kind `channel`. Use `--sign-outputs false` to disable signing of the build outputs of a task with the cache key. Apply this option to tasks that build untrusted code, such as pull requests from forks. Set comma-separated wildcard patterns at `--auto-learn-wildcards` for attributes that a pull request can skip after Gradient has learned from past builds. The list is empty by default. See [Skipped Attributes](../concepts/evaluations-and-builds.md#skipped-attributes). Use `--enable-compile-cache true` to start a Rust build from the compiler files of a previous build. |
| `gradient task duplicate` | `--name <NAME>`, `--display-name <DISPLAY_NAME>`, `--branch <BRANCH>` | Copy the selected task to a new task with its settings, triggers and actions. All triggers of the copy use `--branch`. |
| `gradient task list` | - | List all tasks in the selected project |
| `gradient task edit` | `--new-name <NEW_NAME>`, `--display-name <DISPLAY_NAME>`, `--description <DESCRIPTION>`, `--repository <REPOSITORY>`, `--wildcard <WILDCARD>`, `--kind <KIND>`, `--channel-branch <BRANCH>`, `--sign-outputs <BOOL>`, `--auto-learn-wildcards <PATTERNS>`, `--enable-compile-cache <BOOL>` | Change details of the selected task. Pass `--kind build` to delete the channel branch. Pass `--kind channel` with `--channel-branch` when the task has no channel branch yet. `--auto-learn-wildcards` patterns replace the current list. An empty value can clear the list. Use `--enable-compile-cache true` to start a Rust build from the compiler files of a previous build. |
| `gradient task delete` | `--yes`, `--delete-published-sboms` | Delete the selected task. Without `--delete-published-sboms`, tasks that have published SBOMs remain. |
| `gradient task evaluate` | - | Trigger a new evaluation of the selected task |
| `gradient task transfer <PROJECT>` | - | Move the selected task to another project. |
| `gradient task repository show` | - | Show four steps from the task to the Git host. The four steps are Repository, Connection, Incoming Events, and Commit Status. Each step can show status, details, and the next command to fix that step. |
| `gradient task repository set-connection` | `--connection <NAME_OR_ID>`, `--no-connection`, `--report-status <BOOL>` | Select the connection to the Git host for a task and turn commit status reports on or off. The command needs at least one flag. `--no-connection` removes the connection from the task. Omitted flags keep the current values. The server can decide the commit status setting when only `--connection` is given. |
| `gradient task repository check-commit-status` | - | Post a successful test commit status on the last evaluated commit through the task connection. |
| `gradient task repository install-deploy-key` | - | Add the project's SSH key as a read-only deploy key on the Git host through the task connection. |
| `gradient task repository install-webhook` | - | Create a webhook on the Git host. The webhook can send repository events to the task's connection. |
| `gradient task action list` | - | List actions of the selected task. |
| `gradient task action show <ACTION>` | - | Print one action by name or UUID |
| `gradient task action create --name <NAME> --config <JSON>` | `--events <EVENTS>`, `--inactive` | Create an action from JSON settings. Command output: the token for the new send_web_request action, one time only. |
| `gradient task action edit <ACTION>` | `--name <NAME>`, `--config <JSON>`, `--events <EVENTS>`, `--active <BOOL>` | Change the action. Omitted flags keep their current values. |
| `gradient task action delete <ACTION>` | `--yes` | Delete action |
| `gradient task action deliveries <ACTION>` | `--limit <LIMIT>`, `--offset <OFFSET>` | List past deliveries of an action |
| `gradient task action delivery <ACTION> <DELIVERY>` | - | Print one delivery, with request body and response body |
| `gradient task action test <ACTION>` | - | Run an action right away with a test event. Actions for the Git host only check the connection. |
| `gradient task flake-input list` | - | List the flake input overrides of the selected task |
| `gradient task flake-input show <INPUT>` | - | Print one override by input name or UUID. |
| `gradient task flake-input create <INPUT_NAME>` | `--url <URL>` | Override the flake input. Omit `--url` to update the input and keep the original URL. |
| `gradient task flake-input edit <INPUT>` | `--new-name <NEW_NAME>`, `--url <URL>`, `--clear-url` | Rename the override or change its URL. |
| `gradient task flake-input delete <INPUT>` | `--yes` | Delete override |
| `gradient task trigger list` | - | List the triggers of the selected task. |
| `gradient task trigger show <TRIGGER>` | - | Print one trigger |
| `gradient task trigger create --config <JSON>` | `--inactive` | Create Trigger from JSON Configuration |
| `gradient task trigger edit <TRIGGER>` | `--config <JSON>`, `--active <BOOL>` | Change the trigger. Omitted flags keep their current values. |
| `gradient task trigger delete <TRIGGER>` | `--yes` | Delete a trigger |
| `gradient task trigger test <TRIGGER>` | - | Fire the trigger now against the current head commit of the task. |
| `gradient task trigger default <TRIGGER>` | - | Set the trigger to default. Manual evaluations use that branch. |
| `gradient task trigger rotate-trigger-secret <TRIGGER>` | - | Replace the secret of a `post_request` trigger and print the new secret once. |
| `gradient task channel show` | - | Show the channel URL, the current update, the newest evaluation of the channel branch and the last failure to publish an update. |
| `gradient task channel history` | - | List the updates of the channel, newest first. |

- `project create`, `task create`, `task duplicate`, `cache create`, `team create`, and `task evaluate` print the UUID of the new item. Pass `--json` to print `{"id", "name", "url"}` instead. Find the web page of the new item at `url`.
- `project show`, `project create`, and `task create` also list missing prerequisites in text mode. See `Wait for a cache subscription before evaluation: gradient project cache add <cache>` for an example.
- Choose `instance`, `team/<name>`, or `project/<name>` for `--owner`. The default is the selected project. Use a connection name or UUID within that owner for `<CONNECTION>`. See [Git Host Connections](../guides/gitea.md#git-host-connections).

## Builds and Evaluations

| Command | Options | Description |
|---|---|---|
| `gradient build [TARGET]` | `--system <SYSTEM>`, `--background`, `--quiet`, `--no-link`, `--override-input <INPUT> <FLAKE>` | Submit a build request from the current git repository |
| `gradient run [TARGET]` | `--no-shell`, `--cpus <CPUS>`, `--memory <MB>`, `--network`, `--labels <LABELS>`, `--timeout <TIMEOUT>`, `--system <SYSTEM>`, `--attach <JOB_ID>`, `-L, --forward <[LOCAL:]PORT>` | Run the flake program on an exec worker and stream the program output to this terminal, see [Run a Program from the CLI](../exec/run.md) |
| `gradient watch <EVALUATION>` | - | Show live build logs and status of an evaluation in a full-screen view. Print a status line like `gradient evaluation wait` and exit if there's no terminal or `--json`. |
| `gradient logs <EVALUATION>` | `--exit-code` | Print complete logs for every build in an evaluation. `--exit-code` can exit with the evaluation result, like `gradient evaluation wait`. |
| `gradient download [FLAKE_REF]` | `--evaluation <EVALUATION>`, `--products <PRODUCTS>`, `--out <OUT>`, `--yes` | Download evaluation artefacts |
| `gradient builds graph <ID>` | `--interactive` | Show a build's dependency graph |
| `gradient builds log <ID>` | `--interactive`, `--lines <LINES>`, `--search <SEARCH>`, `--case` | View a build's log |
| `gradient builds retry <ID>` | - | Queue a failed, timed-out, aborted or dependency-failed build again, with the builds that failed only because of it |
| `gradient builds abort <ID>` | - | Abort the builds in created, queued, or running state for the evaluation in progress |
| `gradient builds prioritize <ID>` | - | Assign builds and their unresolved dependencies before other work. Superuser only. |
| `gradient builds closure <ID>` | `--runtime-closure` | Show the dependency closure of a build and the size of each store path. `--runtime-closure` shows the paths that the output references at runtime instead. |
| `gradient builds sbom <ID>` | `--output-file <PATH>`, `--build-dependencies` | Save the CycloneDX SBOM of the build, with the packages that its outputs need at runtime. `--build-dependencies` adds the build tools with the scope `excluded`. Default file: the name from the server in the current directory. |
| `gradient builds follow <ID>` | - | Print live status and progress events for a build. With `--json`, each event is one line of JSON. |
| `gradient evaluation retry <EVALUATION>` | - | Start a new evaluation of the same commit. If the previous evaluation has error messages or did not finish listing its entry points, evaluate from the start. Otherwise keep the entry points and rebuild only the failed builds. Print the UUID of the new evaluation. |
| `gradient evaluation abort <EVALUATION>` | `--force` | Abort a running evaluation. `--force`: Stop at once, also a job in a phase started with `gradient-phase --abort finish` |
| `gradient evaluation prioritize <EVALUATION>` | - | Distribute all builds of the running evaluation ahead of other jobs. Superuser only. |
| `gradient evaluation summary <EVALUATION>` | - | Show failed builds with the packages that they block, the attributes that failed evaluation and the packages that were fixed since the last evaluation. |
| `gradient evaluation report <EVALUATION>` | `--output-file <PATH>`, `--keep-real-identities`, `--anonymize-package-names`, `--exclude-failed-build-logs`, `--include-worker-fleet`, `--include-exec-jobs` | Save an SQLite diagnostic report for a bug report. Default settings anonymize identifying information and include failed build logs. Only a user with permission to manage workers can use the `--include-worker-fleet` flag. |
| `gradient evaluation closure <EVALUATION>` | `--runtime-closure` | Display the dependency closure for all entry points, with the size of each store path. `--runtime-closure` can show the runtime closure instead. |
| `gradient evaluation show-flake-graph <EVALUATION>` | - | List the flake outputs that the evaluation reached, with their type and derivation path. |
| `gradient evaluation follow <EVALUATION>` | `--exit-code` | Emit live events from an evaluation until completion. Pass `--json` to get one line of JSON per event. Pass `--exit-code` to exit with the evaluation result, as in `gradient evaluation wait`. Use `gradient watch` for full-screen display. |
| `gradient evaluation wait <EVALUATION>` | `--timeout <SECONDS>` | Wait for evaluation completion. Print one line on each status change. Exit with 0 on completion, 1 on failure, 4 on cancellation, or 5 for a timeout from `--timeout` before evaluation completion. |
| `gradient eval <PATTERN>...` | `--workers <N>`, `--max-rss <MiB>`, `--max-memory <MiB>` | Evaluate a flake to derivations locally, a JSON line per attribute. Only in `gradient-cli-full`, see [below](#local-evaluation) |

- `build` and `run` no longer accept the `-p` short flag. Use the global `--project <NAME>` instead.
- `<EVALUATION>` can receive an evaluation UUID, `project/task` (the latest evaluation of the task), `project/task@<commit>` (a full or short commit hash), or a link from the Web UI. Build `<ID>` can receive a build UUID, or a link to a log page with `?build=<id>` appended. `--task` can also receive a link to a task page.
- Exit codes 0, 1, 2, 3, 4 and 5 map to success, server error or evaluation failure, incorrect usage, not logged in, evaluation abort and timeout. A script designed to accept an aborted evaluation can check for 4, for example ``gradient evaluation wait acme/web || [ $? -eq 4 ]``.

## Release SBOMs

| Command | Options | Description |
|---|---|---|
| `gradient sbom list` | - | List the products of the selected task with their releases and the state of each SBOM |
| `gradient sbom create <PRODUCT> <VERSION>` | `--commit <SHA>`, `--evaluation <EVALUATION>`, `--wait`, `--timeout <SECONDS>` | Create a release from the build of one commit. Exit with code 0 on release creation or on an existing release for this commit. The server may still be reading the packages then. Exit with code 1 on failure, for an unknown product, or for a release built from another commit. Exit with code 7 without a completed evaluation for the commit. |
| `gradient sbom status <PRODUCT> <VERSION\|next>` | `--wait`, `--timeout <SECONDS>` | Show whether a release SBOM is complete and list unresolved questions. Exit 0 for a complete SBOM, a published SBOM with no later changes and a published SBOM whose build was deleted. Exit 1 on failure. Exit 6 for unresolved questions or unknown packages. Exit 7 when the release doesn't exist yet or the server hasn't finished reading packages or lock files. Exit codes 1 and 7 also apply to a published SBOM when the server must read packages again. |
| `gradient sbom publish <PRODUCT> <VERSION>` | `--commit <SHA>`, `--wait`, `--timeout <SECONDS>`, `--allow-missing <REASON>` | Publish the SBOM for a release. Exit with 0 for a successful publish or no changes from the last publish. Exit with 1 on failure. Exit with 6 for unresolved questions or a release where the server can't identify every package. Exit with 7 for a missing release or an incomplete server read of the packages or lock files. |
| `gradient sbom download <PRODUCT> <VERSION\|next>` | `--format <cyclonedx\|spdx>`, `--draft`, `--replace-existing` | Save the published SBOM of a release and its signature in the current directory. `--draft` can save the current SBOM without a signature instead. Existing files stay unless `--replace-existing` is present. |
| `gradient sbom verify <FILE> <SIGNATURE_FILE>` | `--key <NAME:BASE64>` | Check the signature of an SBOM file without a connection to the server |

- `create` and `publish` need the commit of the release. The default is `HEAD` of the Git checkout in the current directory. Pass `--commit <SHA>` outside a checkout. Both commands fail for a release built from another commit. The API key needs the `editProducts` permission.
- Commands without `--wait` exit immediately. Commands with `--wait` can wait for evaluation, tag builds and release packages. The default `--timeout` is 3600 seconds. Short server outages don't end the wait. The wait can stop early with exit code 1 if success is impossible. Examples include an unknown hostname, a rejected certificate, `next` for a product without a branch and a commit that a new tag build replaced.
- Through the MCP tool `run_gradient_command`, `--wait` has a limit of 480 seconds. Rerun the same command to continue.
- Connection interruptions make `publish` read the release again. The result is exit code 0 if the server has published the SBOM. Running `publish` again is safe.
- Exit codes 6 and 7 belong to `gradient sbom`. Unresolved questions or unknown packages in the SBOM give exit code 6. Exit code 7 is for commits without a completed evaluation in `create`, releases that don't exist yet and packages or lock files the server hasn't read yet. CI jobs can check for 6, for example in `gradient sbom status gateway v2.5.0 --wait || [ $? -eq 6 ]`. Releases with a published SBOM and deleted builds can return exit code 0, because the count of unknown packages is no longer available.

## Pull Requests

| Command | Options | Description |
|---|---|---|
| `gradient pr open [PATH]...` | `--title <TITLE>`, `--body <FILE>`, `--branch <NAME>`, `--base <REF>`, `--yes` | Open or update a pull request from the working tree changes of the listed paths, all paths by default |
| `gradient pr set-comment [TEXT]` | | Set the pull request comment for the current exec job. A new text can replace the previous one. Read standard input when `TEXT` is absent. |

- Before upload, the command can print every file in the patch and ask for confirmation. Pass `--yes` in scripts. Exec jobs upload without a prompt.
- Start commit: `GRADIENT_COMMIT` inside an exec job, else the merge base of `HEAD` and `origin/<base>`.
- Pull requests use the connection to the Git host of the selected task. See [Open Pull Requests](../exec/pull-requests.md).

## Caches

| Command | Options | Description |
|---|---|---|
| `gradient cache create` | `--name <NAME>`, `--display-name <DISPLAY_NAME>`, `--description <DESCRIPTION>`, `--priority <PRIORITY>`, `--max-storage-gb <MAX_STORAGE_GB>` | Create a cache. Fields left empty open in `$EDITOR` for completion |
| `gradient cache list` | - | List all caches owned by the current user |
| `gradient cache edit <NAME>` | `--display-name <DISPLAY_NAME>`, `--description <DESCRIPTION>`, `--priority <PRIORITY>`, `--max-storage-gb <MAX_STORAGE_GB>` | Change settings of an existing cache |
| `gradient cache delete <NAME>` | `--yes` | Remove a cache |
| `gradient cache show <NAME>` | - | Print the public key of a cache |
| `gradient cache rotate-key <NAME>` | `--yes` | Replace the cache signing key and print the new public key. Store paths keep the old signature until the next rotation. |
| `gradient cache api-keys list <CACHE>` | - | List the API keys |
| `gradient cache api-keys create <CACHE> <NAME>` | `--permission <PERMISSION>`, `--named-cache-permission <NAME:PERMISSIONS>`, `--expires-in-days <DAYS>`, `--allowed-ip <IP>` | Create an API key and print it once. The API can't show the key again. |
| `gradient cache api-keys edit <CACHE> <KEY>` | `--name <NAME>`, `--permission <PERMISSION>`, `--named-cache-permission <NAME:PERMISSIONS>`, `--allowed-ip <IP>` | Edit the API key. The given permissions, cache entries or IP addresses replace the current ones. |
| `gradient cache api-keys revoke <CACHE> <KEY>` | `--yes` | Revoke the API key. Revoked keys remain in the list for the audit trail. |
| `gradient cache api-keys regenerate <CACHE> <KEY>` | - | Replace the API key with a new one and print it once. The old key stops working. |
| `gradient cache api-keys delete <CACHE> <KEY>` | `--yes` | Delete the API key |
| `gradient cache install-netrc --server <SERVER> --cache <CACHE>` | `--server <SERVER>`, `--token <TOKEN>`, `--cache <CACHE>`, `--netrc-file <NETRC_FILE>` | Write a netrc entry for a cache from an existing API key. The server is not contacted. Run as root to write `/etc/nix/netrc` |
| `gradient cache nar list <CACHE>` | `--hash <HASH>`, `--package <PACKAGE>`, `--sort <SORT>`, `--order <ORDER>`, `--pinned <PINNED>`, `--page <PAGE>`, `--per-page <PER_PAGE>`, `--interactive` | List the NARs stored in a cache |
| `gradient cache nar show <CACHE> <HASH>` | - | Print the full metadata of one NAR |
| `gradient cache nar delete <CACHE> <HASH>` | `--yes` | Remove a NAR from a cache |
| `gradient cache nar pin <CACHE> <HASH>` | `--include-referenced-paths` | Pin that NAR. Garbage collection for the cache can then keep that NAR regardless of `gc.narTtlHours` or retained evaluations. Specify `--include-referenced-paths` to also pin every path in this cache that the NAR transitively references |
| `gradient cache nar unpin <CACHE> <HASH>` | `--include-referenced-paths` | Remove a pin from a NAR. Use `--include-referenced-paths` to unpin all paths in its closure too |
| `gradient cache nar stats <CACHE>` | - | Print aggregate statistics over all NARs in a cache |
| `gradient cache upload <CACHE> [PATHS]...` | `--nar-file <NAR_FILE>`, `--narinfo <NARINFO>`, `--no-closure` | Upload one or more NARs to a cache. Uploads exclude NARs that are already in the cache. |
| `gradient cache enable <NAME>` | - | Enable a cache that was disabled. |
| `gradient cache disable <NAME>` | - | Turn off the cache. The Nix client and builds no longer use the cache. |
| `gradient cache publish <NAME>`, `gradient cache unpublish <NAME>` | `--yes` (`publish`) | Allow cache access without login, or make the cache private again. |
| `gradient cache subscribers <NAME>` | - | List projects that subscribe to the cache. |
| `gradient cache user list\|add\|edit\|remove <CACHE> [USER] [ROLE]` | `--yes` (`remove`) | List, invite, change roles for, or remove cache users. |
| `gradient cache invitation list\|revoke <CACHE> [USER]` | - | List or revoke pending invitations in the cache. |
| `gradient cache role list\|show\|create\|edit\|delete <CACHE>` | `--name <NAME>`, `--role-permission-names <PERMISSIONS>`, `--yes` (`delete`) | Manage custom roles. The `list` outputs also include the permissions that a role can use. |
| `gradient cache team list\|add\|edit\|remove <CACHE> [TEAM] [ROLE]` | `--yes` (`remove`) | Manage the teams that can access the cache and their roles. |
| `gradient cache request list\|approve\|deny <CACHE> [PROJECT]` | - | List, approve, or deny requests from projects to subscribe to the cache. |
| `gradient cache upstream list\|add\|edit\|delete\|test <CACHE> [ID]` | `--display-name <NAME>`, `--internal-cache-name <CACHE>`, `--url <URL>`, `--public-key <KEY>`, `--http1-only`, `--never-copy-to-cache`, `--remote-cache-name <CACHE>`, `--api-key <KEY>`, `--cache-access-mode <MODE>`, `--active <BOOL>`, `--basic-auth-user <USER>`, `--basic-auth-password-file <PATH>`, `--bearer-token-file <PATH>`, `--remove-credential`, `--yes` (`delete`) | Manage upstream caches. `add` can take `--internal-cache-name` for a cache on this server. The same command can take `--url` with `--public-key` for a Nix binary cache and `--url` with `--remote-cache-name` for another Gradient server. `add` and `edit` can set the credential for a Nix binary cache with `--basic-auth-user` and `--basic-auth-password-file`, or with `--bearer-token-file`. Read the secret from a file. Use `edit --remove-credential` to delete the stored upstream credential. Use `list` to show the credential type. Use `add --never-copy-to-cache` or `edit --never-copy-to-cache <BOOL>` to keep the paths of a Nix binary cache out of the Gradient cache. Use `edit --remote-cache-name` to point a Gradient Proto upstream cache at another cache on the same server. `test` can probe HTTP/1.1 and HTTP/2 of a Nix binary cache and the handshake of another Gradient server. |
| `gradient cache webhook <VERB> <CACHE>` | see [Webhooks](#webhooks) | Manage webhooks for the cache. See [Webhooks](#webhooks) |

## Workers

| Command | Options | Description |
|---|---|---|
| `gradient worker register --display-name <DISPLAY_NAME>` | `--url <URL>`, `--enable-network <BOOL>`, `--enable-secrets <BOOL>`, `--enable-exec <BOOL>`, `--enable-eval <BOOL>`, `--enable-build <BOOL>`, `--can-manage-workers [<BOOL>]`, `--max-added-workers <N>` | Register a worker in the chosen project. Generate a worker ID and a token on the server, then print a NixOS configuration and a peers line. |
| `gradient worker list` | - | Show every worker in the selected project |
| `gradient worker delete <WORKER_ID>` | `--yes` | Remove a worker from the selected project |
| `gradient worker metrics <WORKER_ID>` | - | Print worker load samples, connections and dispatched jobs |
| `gradient worker check <WORKER_ID>` | - | Check the connection of the worker and the permission to work on the selected project. |

## Exec Jobs

Exec jobs are programs that `gradient run` can launch on exec workers. These commands inspect and control a job by its ID.

| Command | Options | Description |
|---|---|---|
| `gradient exec-job list <EVALUATION>` | - | List the exec jobs for an evaluation |
| `gradient exec-job show\|logs\|cancel <JOB>` | `--force` (cancel) | Show details of an exec job, output logs, or cancel the job. |
| `gradient exec-job artifact list <JOB>`, `gradient exec-job artifact download <JOB> <PATH>` | `--node-index <N>`, `--output-file-path <FILE>` | List the output files of a job, or download one of them. Keep a path with `/` as one argument. |
| `gradient exec-job keep-vm-running <JOB> on\|off` | - | Specify whether to leave the VM running after program exit, or to stop it. |
| `gradient exec-job console <JOB>` | `--node-index <N>` | Connect the terminal to the VM serial console. Use `~.` at the start of a line to detach without stopping the job. The console can reject `--json`. |
| `gradient exec-job pull-requests <JOB>` | - | List the pull requests that the job opened. |

## Administration

These commands act on the whole instance. They need a superuser account. The session also needs **Allow superuser actions**. A superuser can select that option in the browser during `gradient login`. AI agents can't use them through `gradient mcp`.

| Command | Options | Description |
|---|---|---|
| `gradient administration state` | `--export-format <nix\|json>` | Output the live configuration as `services.gradient.state`. The fields in the credentials file stay empty. |
| `gradient administration drain on\|off` | - | Turn drain on or off. Workers receive no new jobs while drain is active. |
| `gradient administration deep-gc` | - | Start deep garbage collection for the database and storage. Print the task ID. |
| `gradient administration task list\|show [TASK_ID]` | - | List the administration tasks, or show one task (for example, to track deep garbage collection). |
| `gradient administration webhook <VERB>` | see [Webhooks](#webhooks) | Manage webhooks across the entire instance. See [Webhooks](#webhooks) for details. |
| `gradient administration worker list\|show\|drain\|undrain [WORKER_ID]` | - | List registered workers with team, project and connection status, or show a single worker. Drain a worker to finish running jobs and block new jobs, or end the drain. |
| `gradient administration config` | - | Show all server options with their values and sources. Secret values stay hidden. |
| `gradient administration storage` | - | Display free disk space and the stored size of each cache, project, and task. |
| `gradient administration gc` | - | Start a GC round immediately, without waiting for the next interval. |

## Webhooks

`gradient project webhook`, `gradient team webhook`, `gradient cache webhook`, and `gradient administration webhook` share these verbs. Team and cache webhooks take a team name or a cache name before other arguments.

| Command | Options | Description |
|---|---|---|
| `list`, `show <ID>` | - | List webhooks with the result of the last delivery, or print a single webhook. |
| `create` | `--name <NAME>`, `--url <URL>`, `--event <PATTERN>`, `--active <BOOL>` | Create a webhook and output its signing secret once. Repeat `--event` for multiple patterns. Omit `--event` to send all events. |
| `edit <ID>` | `--name <NAME>`, `--url <URL>`, `--event <PATTERN>`, `--all-events`, `--active <BOOL>` | Change a webhook. `--event` replaces all event patterns |
| `delete <ID>` | `--yes` | Remove a webhook |
| `deliveries <ID>`, `delivery <ID> <DELIVERY_ID>` | `--limit <N>`, `--offset <N>` | List past deliveries, or print one delivery with its request body and response body. |
| `rotate-secret <ID>`, `ping <ID>` | - | Replace the signing secret, or send a ``webhook.ping`` event. |

- AI agents can run webhook commands for projects, teams and caches through `gradient mcp --control`. The MCP server rejects `create` and `rotate-secret`, since both commands print the signature secret.

## Teams

| Command | Options | Description |
|---|---|---|
| `gradient team list` | - | List your teams with your role in each |
| `gradient team show <TEAM>` | - | Display the settings of a team |
| `gradient team create` | `--name <NAME>`, `--display-name <DISPLAY_NAME>` | Create a team and become its admin. Fields left empty open in `$EDITOR` |
| `gradient team edit <TEAM>` | `--display-name <DISPLAY_NAME>`, `--new-project-users <BOOL>`, `--new-project-workers <BOOL>`, `--new-project-role <ROLE>`, `--oidc-group <GROUP>`, `--scim-group <GROUP>` | Change the settings of a team. Only superusers change the groups and the new project settings |
| `gradient team delete <TEAM>` | `--yes` | Remove a team with its grants, grant requests, invitations and workers |
| `gradient team members list <TEAM>` | - | Show the members of a team |
| `gradient team members add <TEAM> <USER>` | `--role <ROLE>` | Invite a user, `member` by default. A superuser adds the user right away |
| `gradient team members edit <TEAM> <USER>` | `--role <ROLE>` | Change the role of a member |
| `gradient team members remove <TEAM> <USER>` | `--yes` | Remove a member |
| `gradient team pending-invitations list <TEAM>` | - | Show the invitations not accepted yet |
| `gradient team pending-invitations withdraw <TEAM> <USER>` | - | Withdraw the invitation of a user |
| `gradient team grant-requests list <TEAM>` | - | Show the projects and caches asking to grant the team access |
| `gradient team grant-requests approve <TEAM> <REQUEST_ID>` | - | Approve a grant request |
| `gradient team grant-requests reject <TEAM> <REQUEST_ID>` | - | Reject a grant request |
| `gradient team projects-and-caches <TEAM>` | - | Show the projects and caches that grant the team access |
| `gradient team worker list <TEAM>` | - | Show the workers of a team |
| `gradient team worker register <TEAM>` | `--display-name <DISPLAY_NAME>`, `--url <URL>`, `--enable-network <BOOL>`, `--enable-secrets <BOOL>`, `--enable-exec <BOOL>`, `--enable-eval <BOOL>`, `--enable-build <BOOL>`, `--can-manage-workers [<BOOL>]`, `--max-added-workers <N>` | Add a worker that builds for every project granting the team its workers |
| `gradient team worker edit <TEAM> <WORKER_ID>` | `--display-name <DISPLAY_NAME>`, `--active <BOOL>`, `--draining <BOOL>`, `--enable-network <BOOL>`, `--enable-secrets <BOOL>`, `--enable-exec <BOOL>`, `--enable-eval <BOOL>`, `--enable-build <BOOL>`, `--can-manage-workers [<BOOL>]`, `--max-added-workers <N>` | Edit a team worker. Disabling it can abort running jobs. Use `--draining true` to let running jobs complete and to stop new job submission. |
| `gradient team worker delete <TEAM> <WORKER_ID>` | `--yes` | Remove a team worker |
| `gradient team worker missing-worker-capabilities <TEAM>` | `--projects <PROJECTS>` | Show what waiting evaluations need that no connected worker offers |
| `gradient team webhook <VERB> <TEAM>` | see [Webhooks](#webhooks) | Manage team webhooks. See [Webhooks](#webhooks). |

## Tools

| Command | Options | Description |
|---|---|---|
| `gradient generate apikey` | - | Create an API token plus the digest needed for a declarative `api_keys.<name>.key_file`, see [API Key Files](../concepts/declarative-state.md#api-key-files) |
| `gradient search [QUERY]` | `--limit <LIMIT>` | Search readable projects, tasks, caches, commit records and store paths. List starred items if the query is empty. |
| `gradient mcp` | `--control` | Expose this Gradient instance to MCP clients over stdio |

## Interactive Mode

Add `-i` to switch a command from plain output to a full-screen view. This flag conflicts with `--json`.

| Command | View | Keys |
|---|---|---|
| `gradient cache nar list -i` | NAR browser with filter | Type to filter, arrows to move, `Esc` to quit |
| `gradient builds graph <id> -i` | Dependency tree, like `nix-tree` | Arrows to move, `Enter` to expand, `Esc` to quit |
| `gradient builds log <id> -i` | Log pager | Arrows to scroll, `f` to follow, `/` to search, `Esc` to quit |

## Download Filters

An interactive choice of evaluation and build products in `gradient download`. `--evaluation` and `--products all` (or `1,3-5`) are skipping the pickers. A positional `'#packages.x86_64-linux.app'` (comma-separated for more) can select by attribute instead of `--products`.

The files go to the current directory if `--out` is absent. The command can then display the file names and prompt for confirmation, unless the files come from the interactive picker. Pass `--yes` in scripts.

Artifacts from different entry points that share a file name go into separate folders. Folder names derive from the attribute of each entry point (for example `packages.x86_64-linux.app/`).

## Local Evaluation

Run the worker's evaluator on the local machine with `gradient eval`, in the same way as `nix-eval-jobs`. Output is one JSON line per attribute with `attr`, `attrPath` and `drvPath`. A failed attribute produces a line with `error`.

```sh
gradient eval 'packages.x86_64-linux.*'             # the flake in the current directory
gradient eval .#hello                              # a concrete attribute, as fast as nix eval
gradient eval 'github:NixOS/patchelf#hydraJobs.*'  # any flake ref before the #
```

Local flakes in a Git checkout behave like `nix eval .`. Only tracked files reach the store. This command doesn't write `flake.lock`. New inputs with no pinned revision need `nix flake lock` first.

The Nix settings of the current user apply. Gradient does not add restrictions on URLs, unlike evaluations on a worker.

| Flag | Default | Behavior |
|---|---|---|
| `--workers <N>` | core count, capped at 16 | Maximum number of evaluation subprocesses in the pool |
| `--max-rss <MiB>` | `2048` | Ceiling on the resident memory of an idle subprocess between calls |
| `--max-memory <MiB>` | unset | Ceiling on the resident memory of the whole pool |

The initial pool size is 4 subprocesses. More subprocesses join up to `--workers` while enough tasks wait in the queue. Its eval cache lives in the user's cache directory, kept separate from `nix eval`.
