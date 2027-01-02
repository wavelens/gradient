<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Declarative State

The options below `services.gradient.state` come from `nix/modules`. To work through the setup, read [Manage Gradient with Nix](../guides/manage-with-nix.md). For the model behind this approach, see [Declarative State](../concepts/declarative-state.md).

```nix
services.gradient.state = {
  users.alice = { email = "alice@example.com"; password_file = "/run/secrets/alice-password"; };
  projects.acme = { created_by = "alice"; private_key_file = "/run/secrets/acme-ssh-key"; };
  caches.main = { created_by = "alice"; signing_key_file = "/run/secrets/main-cache-key"; projects = [ "acme" ]; };
  tasks.web-app = { project = "acme"; created_by = "alice"; repository = "https://github.com/acme/web-app"; };
};
```

## General

| Option | Type | Default | Description |
|---|---|---|---|
| `api_keys` | attrs of submodule | `{ }` | API keys, one entry per key name. |
| `caches` | attrs of submodule | `{ }` | Caches, one entry per cache name. |
| `delete` | bool | `true` | Delete users, roles, projects, tasks, products, caches, teams, workers and connections to Git hosts that no longer appear in the declaration. Use `false` to keep them in the database. Users and workers become inactive. Both values delete undeclared API keys. Exceptions appear in [Removal](../concepts/declarative-state.md#removal). |
| `git_host_connections` | attrs of submodule | `{ }` | Connections to Git hosts. One entry per connection. |
| `projects` | attrs of submodule | `{ }` | Projects, one entry per project name. |
| `roles` | attrs of submodule | `{ }` | Custom roles, one entry per role name. |
| `tasks` | attrs of submodule | `{ }` | Tasks, one entry per task name. |
| `teams` | attrs of submodule | `{ }` | Teams, one entry per team name. |
| `users` | attrs of submodule | `{ }` | Users, one entry per user name. |
| `validate` | bool | `true` | Validation of the generated state at build time through the server's `--state-validate`. Schema and reference errors then fail the Nix build instead of the first server start. |
| `workers` | attrs of submodule | `{ }` | Worker registrations, one entry per worker ID. |

## `users.<name>`

| Option | Type | Default | Description |
|---|---|---|---|
| `email` | string | - | Email address of the user. |
| `email_verified` | bool | `true` | Whether the user's email address is verified. |
| `existing_account_id` | null or string | `null` | Declared users take over an existing account with this UUID (signup, SCIM, external sign-in). The takeover deletes the account's password, sessions, undeclared API keys, memberships, invitations, external ID links and SCIM external ID. Servers skip this user and log an error on conflict of a username or email with such an account without the option. |
| `name` | string | `username` | Full name of the user. |
| `password_file` | null or string | `null` | File containing the hashed password. |
| `sign_in_identities` | list of submodule | `[ ]` | External sign-in identities of the user, each with the `issuer` and `subject` from the login provider (`iss` and `sub` claims for OIDC). Gradient never links declared users by email address. |
| `superuser` | bool | `false` | Whether the user is a superuser. |
| `username` | string | attribute name | Unique user name. |

## `projects.<name>`

| Option | Type | Default | Description |
|---|---|---|---|
| `created_by` | string | - | Name of the user who created the project. |
| `description` | null or string | `null` | Free-text description of the project. |
| `display_name` | string | `name` | Name shown for the project in the UI. |
| `enable_nix_channels` | bool | `false` | Set to `true` to enable Nix channels for the project. Use `false` to keep current behavior and ignore the channel list. |
| `git_credential_hosts` | null or list of string | `null` | These hosts, e.g. `github.com` and `git.example.com:8443`, can receive the SSH keys and HTTPS credentials of the project. Repositories of the project's tasks always work without an entry. A repository in a task's flake input override is a repository of that task. Gradient can only fetch submodules, flake inputs and build requests from other hosts without credentials. The value `null` is for automatic hosts. Automatic hosts include all hosts in `git_https_credentials` and the SSH hosts of the task repositories of the project. Specified lists replace the automatic hosts. Empty lists allow only the task repositories of the project. |
| `git_https_credentials` | list of submodule | `[ ]` | Credentials for cloning Git repositories over HTTPS. One entry per host. State apply operations delete a credential that is no longer in this list at the next apply. The REST API does not allow creating, changing or deleting credentials for projects managed by declarative state. |
| `git_https_credentials.*.host` | string | - | A bare hostname with an optional port (for example `github.com` or `git.example.com:8443`). URLs, usernames, paths and IPv6 addresses are invalid. |
| `git_https_credentials.*.password_file` | string | - | File with a password or access token. Passwords stay encrypted on the server. |
| `git_https_credentials.*.username` | string | - | The username on the host. Git hosts that authenticate with a token accept any non-empty name in many cases. Examples include `x-access-token` on GitHub and `oauth2` on GitLab. |
| `allow_exec_in_build_requests` | bool | `false` | Build requests from `gradient build` and `gradient run` start exec jobs that match them. Instance and worker switches still apply. These exec jobs get project secrets and project SSH keys. The exception is a build request from an exec job of a pull request from a fork without maintainer approval. |
| `hide_build_requests` | bool | `false` | Set to `true` to keep the project's automatic `build-request` task out of task listings in the web UI. |
| `id` | null or string | `null` | UUID of the project. Declared values allow a rename of the existing project on a name change. Missing values lead to removal of the old project and creation of a new project on the server. Values that conflict with an existing project of the same name meet rejection from the server. |
| `members` | null or list of submodule | `null` | Project users with roles. Existing memberships stay unchanged with `null`. That value can grant the Admin role to `created_by`. An empty list can remove every membership. |
| `members.*.role` | string | - | Role assigned to the user: one of the built-in `Admin`, `Write` or `View`, or a custom role declared for this project in `state.roles`. |
| `members.*.user` | string | - | Name of the user to add as a member, declared in `state.users`. |
| `name` | string | attribute name | Unique name of the project. |
| `nix_channels` | null or attrs of string | `null` | Use one entry per channel name with the channel URL as its value. Channel names start with a letter or underscore and contain only letters, digits, underscores and dashes. Keep `self` reserved. URLs start with http or https, contain no credentials and point to hosts on the server allowlist. `null` doesn't change existing channels. Channels outside the set vanish on the next state apply. Provide an empty set to delete all channels. |
| `owner_team` | null or string | `null` | Team with ownership of the project. Grants for that project come from the team's `new_projects` settings. |
| `private_key_file` | string | - | Path to the SSH private key used for Git access. |
| `public` | bool | `false` | Set to `true` to make the project visible to all users. |
| `sbom` | submodule | `{ }` | SBOM settings for a project. Declared entries stay read-only in the UI and API. Users can add their own licenses, lockfile readers and file patterns. The declarative state won't change or delete those user entries. |
| `sbom.custom_licenses` | list of submodule | `[ ]` | Licenses that aren't on the list of SPDX licenses. The server deletes a license after its removal from this list. Licenses that SBOM answers use remain and users can edit them in the UI. |
| `sbom.custom_licenses.*.license_ref` | string | - | Add the `LicenseRef-` prefix to the license identifier. Letters, digits, dots and dashes can follow the prefix. |
| `sbom.custom_licenses.*.name` | string | - | Name of the license in the UI and in SBOMs. |
| `sbom.custom_licenses.*.text_file` | path | - | A file with UTF-8 license text. Maximum 200,000 characters. The server does one read of this file on each startup. A file in the Nix store is usable, but files in `/home` or `/tmp` are not. |
| `sbom.file_patterns` | list of submodule | `[ ]` | Patterns for file names. Matching files in a package appear in the SBOM as executables or archives. The server deletes a pattern after its removal from this list. |
| `sbom.file_patterns.*.archive` | bool | `false` | Whether matching files are archives. |
| `sbom.file_patterns.*.executable` | bool | `false` | Whether matching files are executable. |
| `sbom.file_patterns.*.file_pattern` | string | - | A file name, or a pattern with `*` (example: `*.rom`). Slashes don't work. |
| `sbom.lock_file_parsers` | list of submodule | `[ ]` | Readers for formats of lock files unknown to Gradient. A reader uses either `settings` or `wasm_path`. A reader with neither of them reads no packages and its files become questions of the release. The server deletes a reader after its removal from this list. |
| `sbom.lock_file_parsers.*.file_pattern` | string | - | A file name such as `custom.lock`, or a pattern with `*` like `*.lock`. Slashes aren't allowed. |
| `sbom.lock_file_parsers.*.name` | string | - | Name of the reader in the UI. |
| `sbom.lock_file_parsers.*.pname` | null or string | `null` | Use this reader only for files of the package with this name. `null` includes files of all packages. |
| `sbom.lock_file_parsers.*.settings` | null or submodule | `null` | Settings for text files with one package per line. |
| `sbom.lock_file_parsers.*.settings.columns` | list of (one of `name` `version` `license` `creator` `source` `checksum` `ignore`, or submodule) | - | Meaning of each column, from left to right. Use `{ name_and_version.separator = "@"; }` for a column with the package name and the version. |
| `sbom.lock_file_parsers.*.settings.comment_prefixes` | list of string | `[ ]` | Lines that start with one of these texts are comments. |
| `sbom.lock_file_parsers.*.settings.dependency_line_prefix` | null or string | `null` | Lines that start with this text name a dependency of the package above them. |
| `sbom.lock_file_parsers.*.settings.ecosystem` | null or string | `null` | Package ecosystem of the entries, such as `npm` or `pypi`. |
| `sbom.lock_file_parsers.*.settings.separator` | `"whitespace"` or submodule | - | Separator between the columns of a line. Use `whitespace` for spaces and tabs, or `{ text = ","; }` for a specific text. |
| `sbom.lock_file_parsers.*.settings.without_versions` | bool | `false` | Whether the file is a list of packages without versions. |
| `sbom.lock_file_parsers.*.wasm_path` | null or path | `null` | A WebAssembly program (max 10 MiB) that reads the lock file. The server reads this file on every startup. Files in the Nix store work. Files in `/home` and `/tmp` don't work. |
| `sbom.manufacturer` | null or submodule | `null` | Manufacturer in the SBOMs of the project. A declaration needs `name` and `contact`. With `null`, users can edit the values in the UI. The values of a removed declaration stay in the database and become editable again. |
| `sbom.manufacturer.contact` | string | - | Email address or URL for questions about the product. The SBOM can't be published without the manufacturer name and contact, so this option is required. |
| `sbom.manufacturer.name` | string | - | The manufacturer name. An SBOM can't go public without a manufacturer name and contact details, so set this option. |
| `sbom.manufacturer.report_encryption_key` | null or string | `null` | PGP public key as armored text, for example from `builtins.readFile ./security.asc`. Customers can download this key from the customer page and encrypt reports about vulnerabilities. Never enter a private key. |
| `sbom.manufacturer.security_contact` | null or string | `null` | Email address or URL for reports about vulnerabilities in the products. |
| `sbom.manufacturer.signing_cache` | null or string | `null` | Name of the cache whose key signs published SBOMs. The project needs a subscription with write access to this cache. The key of a new cache signs only published SBOMs without a signature. Signed SBOMs keep their existing signatures. |
| `secret_files` | attrs of string | `{ }` | Files with the project secrets of exec jobs, one entry per secret name. The stored values stay encrypted. Secrets that leave this list vanish on the next state apply. Secrets set through the API stay untouched. |
| `task_repositories` | list of submodule | `[ ]` | Repositories whose `gradient.toml` can define tasks of the project. Pushes and manual syncs update these tasks. A state apply can remove entries that are missing from this list, but the tasks remain. Entries from the UI, CLI or API stay in the project but can't update tasks. See [Define Tasks in a Repository](../guides/tasks-in-gradient-toml.md). |
| `task_repositories.*.git_host_connection` | null or string | `null` | Git host connection of the repository. Push events on this connection start a sync. `null` means no sync on push. |
| `task_repositories.*.repository` | string | - | URL of the Git repository, without user name or password. |
| `teams` | list of submodule | `[ ]` | Teams with access to the project. Team grants declared here and later removed from the list get cleaned up on the next state apply. Grants created through the API or by new-project settings remain untouched. |
| `teams.*.role` | null or string | `null` | Role given to the team's users: one of the built-in `Admin`, `Write` or `View`, or a custom role of this project. Required when `users` is `true`. |
| `teams.*.team` | string | - | Name of the team to grant on the project. |
| `teams.*.users` | bool | `true` | Set to `true` to give the team's users `role` on the project. |
| `teams.*.workers` | bool | `true` | Set to `true` to let the team's workers pick up jobs from the project. |

## `tasks.<name>`

| Option | Type | Default | Description |
|---|---|---|---|
| `actions` | list of submodule | `[ ]` | Actions for this task are email notifications, web requests, Matrix and Slack messages and pull request automation. |
| `actions.*.active` | bool | `true` | Whether this action is active. |
| `actions.*.config` | attribute set | `{ }` | Configuration specific to the action type. |
| `actions.*.events` | list of string | `[ ]` | Events this action subscribes to. |
| `actions.*.name` | string | - | Action name, unique within the task. |
| `actions.*.type` | one of `send_mail` `send_web_request` `send_matrix_message` `send_slack_message` `open_pr` `start_evaluation` | - | The kind of action, which determines the expected `config`. |
| `active` | bool | `true` | Whether this task is active. |
| `auto_learn_wildcards` | list of string | `[ ]` | Wildcard patterns of the attributes whose skip rules Gradient can learn from past builds. A pull request can skip these attributes after at least 30 successful builds on the target branch with changes to the same files. Failures raise that number up to 240. All attributes always build on the target branch. Learned results can't skip any attribute with an empty list. Only `ignore_path_changes` rules in `skip_path_rules` then allow pull requests to skip attributes. |
| `channel_branch` | null or string | `null` | The branch where tasks of type `build_and_publish_channel` publish evaluated commits as a Nix channel. Required for that type. `null` is the stored value for `build_only` tasks. The value set there has no effect. |
| `concurrency` | one of `auto` `hard_abort` `soft_abort` `skip` `all` | `"auto"` | What happens when a new trigger event arrives while an evaluation of the same branch is still running, see [concurrency](../concepts/projects-and-tasks.md#concurrency). |
| `created_by` | string | - | User name of the task's creator. |
| `description` | null or string | `null` | Description of the task. |
| `display_name` | string | `name` | Name of the task shown in the UI. |
| `enable_compile_cache` | bool | `false` | Whether Rust builds of this task can start from compiler files of a previous build. Small changes don't trigger a full rebuild. Builds that fail this way rerun without these files. Only Rust builds on Linux workers with a compile cache folder use this option. The output can differ from a build without these files. |
| `exec_enabled` | bool | `false` | Set to `true` to start exec jobs of the task. Exec entry points of a task without it fail with a message. |
| `extra_allowed_uri_prefixes` | list of string | `[ ]` | URL prefixes this task can fetch during evaluation. They add to the URL prefixes that locked flake inputs and the server allow. Prefixes match the same URL or a URL under it at the `/` position. Entries like `github:` allow a whole URL scheme. Nothing changes when `restrict_evaluation_fetches` is `false`. |
| `flake_input_overrides` | attrs of submodule | `{ }` | Overrides applied when fetching flake inputs, with one entry per input name. |
| `flake_input_overrides.<name>.keep_url` | bool | `false` | Pull requests that update flake inputs include this input. The URL is the one declared in `flake.nix`. Normal evaluations use the revision from `flake.lock`. |
| `flake_input_overrides.<name>.url` | null or string | `null` | Flake reference that replaces this input. |
| `git_host_connection` | null or string | `null` | Name of the connection for the Git host of a task. Lookup order is the task's project first, then the team for the project, then the instance. Push triggers, pull request triggers, `report_status` and `open_pr` actions use this name. Team and instance connections get a [repository grant](../concepts/projects-and-tasks.md#repository-grants) for exactly the task repository. The grant and the task disappear at the same time. Gradient won't select or link a connection automatically for declared tasks. Declared values override the UI and API. |
| `id` | null or string | `null` | UUID of the task. Declare a value to rename an existing task by changing its name. Evaluation and triggers carry over. Keep the task in that project. |
| `keep_evaluations` | int | `30` | Finished evaluations stay regardless of result, up to this number. Active evaluations and evaluations of releases always stay and don't count toward this number. Aborted evaluations go first during GC, then the oldest evaluations. The most recent evaluation and the most recent completed evaluation always stay, even above this number. Set this number in the range 1 to `eval.maxKeep`. |
| `kind` | one of `build_only` `build_and_publish_channel` | `"build_only"` | What the task does during evaluation. `build_only` does evaluation and build. `build_and_publish_channel` can also publish commits from `channel_branch` as Nix channels. This kind doesn't depend on `enable_nix_channels` of the project. |
| `multi_node_evaluation` | bool | `false` | Whether more than one eval worker may evaluate one evaluation of this task together. The server can split an evaluation only when past evaluations predict a gain. |
| `name` | string | attribute name | Unique name of the task. |
| `only_evaluate` | bool | `false` | Set to `true` to evaluate the task only. Evaluations end after evaluation. No build. No exec jobs run. |
| `products` | list of submodule | `[ ]` | Products of a task. Products group packages that customers receive together. Releases of a product get one SBOM each. The UI and API treat declared products as read-only. Products that users create in the UI don't change. Products with a published SBOM stay after removal from this list. Users can edit them in the UI. |
| `products.*.attach_to_git_host_release` | bool | `false` | Make Gradient attach the published SBOM as a file to the release on the Git host. |
| `products.*.name` | string | - | Name of the product. Unique within the task. The server treats a changed name as a removed product and a new product. With `delete = true`, the server deletes the old product with its releases and their answers. Products with a published SBOM stay with their releases and users can edit them in the UI. |
| `products.*.next_release_branch` | null or string | `null` | Git branch for the latest build to appear as the next release. Set `null` to disable this and delete the next release. |
| `products.*.packages` | non-empty list of string | - | Attribute paths of the packages in the product, such as `packages.x86_64-linux.app`. |
| `products.*.public_page` | bool | `false` | Whether the customer page of the product is open to everyone without sign-in. |
| `products.*.publish_only_when_complete` | bool | `false` | Whether publishing an SBOM requires an answer to every question about it. |
| `products.*.tag_patterns` | list of string | `[ ]` | Git tag patterns (e.g. `v*`). Builds of matching tags create releases of the product. |
| `project` | string | - | Name of the project that owns this task. |
| `report_status` | bool | `false` | Whether to post commit statuses for evaluation and build to the Git host. Requires `git_host_connection` with `reports_status = true`. |
| `repository` | string | - | Git repository URL of the task. |
| `restrict_evaluation_fetches` | bool | `false` | Evaluate this task with Nix `restrict-eval`. Fetches during evaluation (`builtins.fetchTree`, `fetchurl`, `fetchTarball`, `fetchGit`) can access only the inputs locked in `flake.lock`, the URL prefixes in the server allowlist and `extra_allowed_uri_prefixes`. Set `false` to let the task fetch any URL during evaluation. |
| `retry_failed_builds` | bool | `true` | Whether a new evaluation of this task re-queues its permanently failed builds and their dependents. With `false`, they remain failed until a user retries the build or the evaluation. |
| `sign_outputs` | bool | `true` | Whether to sign the build outputs of this task with the cache key. Turn this off for tasks that build untrusted code, such as pull requests from forks. External Nix clients don't trust unsigned paths and those outputs stay private even in a public cache. Paths that another signing task also built still get a signature. Signing also needs a cache subscription of the project with `sign_outputs` on. |
| `skip_path_rules` | list of submodule | `[ ]` | Fixed rules for files and folders. Each rule applies to the attributes that match its wildcards. A pull request can skip an attribute when `ignore_path_changes` rules cover all changed files. The rule for the deepest path is in effect and for the same path the last matching entry. These rules take precedence over the rules of learned attributes on the Skip Rules page for the same path. Always Build rules in this list also override Ignore rules of learned attributes for deeper paths. |
| `skip_path_rules.*.attributes` | list of string | - | Wildcard patterns for the attributes that the rule can apply to. Specify at least one pattern. The pattern `checks.**` can match all checks. A standalone `**` can match only names with one or two parts. Pull requests can skip attributes that match an `ignore_path_changes` rule even without a match from `auto_learn_wildcards`. |
| `skip_path_rules.*.path` | string | - | File or folder relative to the repository root, without wildcards. The rule also applies to everything under a folder. |
| `skip_path_rules.*.rule` | one of `ignore_path_changes` `always_build_attribute_on_path_change` `decide_from_learned_results` | - | `ignore_path_changes`: changes under the path never cause a build in a pull request. `always_build_attribute_on_path_change`: changes under the path always build the attributes. `decide_from_learned_results`: no fixed rule. Use this entry to cancel the rule of a parent folder or an earlier entry for the same path. |
| `wait_for_workers` | bool | `false` | Whether to wait for workers when an evaluation can require an architecture or system feature that no connected worker can offer for its builds. The server can abort that evaluation and show a warning about what is missing when this field is absent. Exec jobs that no connected worker can run have the same behavior. |
| `triggers` | null or list of submodule | `null` | Triggers for task evaluation are polling, pushes to a Git host, pull requests on Git hosts, comments on pull requests, cron schedules, or POST requests. |
| `triggers.*.active` | bool | `true` | Whether this trigger is active. |
| `triggers.*.config` | submodule | `{ }` | Configuration for a specific trigger type. Keys come from [Trigger Types](#trigger-types). Unknown keys and values of the wrong type, such as a string for `branches`, cause Nix evaluation to fail. |
| `triggers.*.id` | null or string | `null` | The UUID of the trigger, and the `<id>` in `post_request` trigger URL `/api/v1/hooks/trigger/<id>`. The server can generate a UUID with `null`. Without a fixed ID, the URL can change on each trigger recreation by `state apply` after a config change. The server can reject an ID of another task, or an ID for a config with another ID already set. |
| `triggers.*.is_default` | bool | `false` | Whether the trigger is the default trigger of the task. The first trigger is the default when no trigger sets the flag. |
| `triggers.*.secret_file` | null or path | `null` | Path to a file with the trigger secret. The `post_request` type needs this path. Other types reject it. An empty file can make `state apply` fail. |
| `triggers.*.type` | one of `polling` `reporter_push` `reporter_pull_request` `reporter_pull_request_comment` `time` `post_request` `nix_channel_polling` | - | The kind of trigger, which determines the expected `config` and how the trigger fires. |
| `wildcard` | string | `"packages.x86_64-linux.**"` | Comma-separated Nix attribute paths to evaluate from the flake. A `*` segment matches any attribute name, `**` also matches a nested set below it, and `x86_64-*` matches part of a name. A pattern prefixed with `!` excludes matching paths. See [Evaluation Wildcards](wildcards.md). |

## `git_host_connections.<name>`

| Option | Type | Default | Description |
|---|---|---|---|
| `access_token_file` | null or path | `null` | Path to a file with an API token for the git host. Needed to post commit statuses and create pull requests. |
| `account_login` | null or string | `null` | The GitHub user or organization that has the App installed. Required for `git_host_type = "github"`. Only repositories of this account fit this connection. |
| `allowed_repository_hosts` | list of string | `[ ]` | Hostnames that URLs of task repositories can use other than the `base_url` host (for example `ssh.example.com`). GitHub connections accept `ssh.github.com` without this setting. Specify the hostname only. Don't include the scheme, user, port or path. Gradient does not read the port from the repository URL. |
| `auto_add_project` | null or string | `null` | Name of the project for new repositories. Gradient can add tasks to this project for each repository with a `flake.nix` file and no tasks in the installation of the GitHub App. Only `git_host_type = "github"` can enable this. Create the project in `projects` or in the database first. See [Add new repositories automatically](../guides/github.md#add-new-repositories-automatically). |
| `auto_add_task_defaults` | null or submodule | `null` | Settings for new tasks in project `auto_add_project`. Gradient can add one of these tasks for each new repository. The server defaults supply the value for `null`. Those defaults match the defaults of the options below. Changes apply only to tasks that Gradient can add later. Existing tasks keep their values. Only `git_host_type = "github"` can set these options. See [Task Settings for Added Tasks](../guides/github.md#task-settings-for-added-tasks). |
| `auto_add_task_defaults.report_status` | bool | `true` | Whether tasks added for new repositories report commit statuses to GitHub. |
| `auto_add_task_defaults.triggers` | non-empty list of submodule | `[ { type = "reporter_push"; } { type = "reporter_pull_request"; } ]` | Triggers of tasks added for new repositories. The first trigger is the default trigger. The `type` and `config` options are the same as task triggers, except `post_request`, because that trigger type needs a secret. |
| `auto_add_task_defaults.triggers.*.config` | submodule | `{ }` | Type-specific configuration, as for task triggers. Keys come from [Trigger Types](#trigger-types). |
| `auto_add_task_defaults.triggers.*.type` | one of `polling` `reporter_push` `reporter_pull_request` `reporter_pull_request_comment` `time` `nix_channel_polling` | - | Trigger kind, as for task triggers. |
| `auto_add_task_defaults.wildcard` | non-empty list of string | `[ "packages.*.*" "checks.*.*" "devShells.*.*" "nixosConfigurations.*.config.system.build.toplevel" ]` | Nix attribute paths that tasks added for new repositories evaluate. The syntax is the same as the task option `wildcard`. See [Evaluation Wildcards](wildcards.md). |
| `base_url` | null or string | `null` | Base URL for the Git host API (for example, `https://gitea.example.com`). A GitLab connection without `base_url` uses `https://gitlab.com`. |
| `created_by` | string | - | Name of the user who created the connection. |
| `display_name` | null or string | `null` | A human-readable name to display for the connection. |
| `git_host_type` | one of `gitea` `forgejo` `gitlab` `github` | - | Type of Git host |
| `id` | null or string | `null` | The UUID of the connection. The webhook URL `/api/v1/hooks/<id>` can end with this value. The server can generate a UUID with `null`. The server can reject a conflicting value for an existing connection of the same name. |
| `installation_id` | null or int | `null` | The installation ID of the GitHub App. This number shows at the end of the installation URL. The field is required for `git_host_type = "github"` and allowed only with `owner = "instance"`. |
| `name` | string | attribute name | Name of the connection. Unique per owner. |
| `oauth2_sign_in` | bool | `false` | The source of the access token for the connection is OAuth2 sign-in instead of `access_token_file`. Prerequisites are `services.gradient.giteaApp` and a `git_host_type`, `gitea` or `forgejo` instance. Prerequisites also include `base_url` on the instance of the OAuth2 application and `owner = "project/<name>"`. After deployment, project members click **Sign in** on the connection. Deployments keep the token from sign-in. Webhooks go into the repositories of all tasks with this connection at sign-in. See [Declared OAuth2 Connection](../guides/gitea.md#declared-oauth2-connection). |
| `owner` | string | - | `instance`, `team/<name>` or `project/<name>`. Tasks can use instance and team connections only with a [repository grant](../concepts/projects-and-tasks.md#repository-grants). Team connections stay limited to projects of the team. A Gitea or Forgejo connection needs `base_url`. |
| `receives_events` | bool | `true` | Whether the connection can receive webhooks from the Git host with HMAC verification. Triggers for push and pull requests need this. |
| `reports_status` | null or bool | `null` | Whether the connection can post commit statuses to the Git host. Tasks that use `report_status` need this setting. `null` means `true` on `github` and with `oauth2_sign_in = true` and `false` otherwise. |
| `secret_file` | null or path | `null` | Path to the file with the secret for HMAC signatures on incoming webhooks. |

### Rejected Connection Settings

These declarations stop the Nix build during validation. Server-side checks at `state apply` also reject them.

| Declaration | Fix |
|---|---|
| `git_host_type = "github"` without `account_login` | Set `account_login` to the GitHub account of the installation. |
| `git_host_type` `gitea`, `forgejo` or `gitlab` without `secret_file` | Set `secret_file`. A connection for commit status only can set `receives_events = false` instead. |
| `oauth2_sign_in = true` with `access_token_file` | Delete `access_token_file`. |
| `oauth2_sign_in = true` without `owner = "project/<name>"` | Declare the connection on the project of the tasks. |
| `oauth2_sign_in = true` without `git_host_type` `gitea` or `forgejo` | Set `access_token_file` instead. |
| Task with a `repository` on a host other than the `base_url` host of its `git_host_connection` | Choose the connection for the host of the repository, correct `base_url`, or add the repository host to `allowed_repository_hosts`. |

## `caches.<name>`

| Option | Type | Default | Description |
|---|---|---|---|
| `active` | bool | `true` | Cache activity flag. The UI can change this value, and the server restores it on the next start. |
| `created_by` | string | - | Name of the user who created the cache. |
| `description` | null or string | `null` | Cache description. |
| `display_name` | string | `name` | Name shown in the UI for this cache. |
| `id` | null or string | `null` | Cache UUID. Renames that use an existing UUID preserve the cache and stored paths. Renames with a new UUID create a new cache instead. The cache URL and the name of the signing key change with the name. |
| `local_priority` | null or int | `null` | Priority written to `nix-cache-info` for clients inside `http.localIps`. |
| `max_storage_gb` | int | `0` | Storage limit for the cache, in GB. |
| `members` | null or list of submodule | `null` | Users with a role directly on this cache. `null` doesn't change existing memberships. Empty lists remove all of them. Users of `created_by` always keep the Admin role. |
| `members.*.role` | string | - | Role assigned to the user: one of the built-in `Admin`, `Write`, `View`, or a custom role defined on this cache. |
| `members.*.user` | string | - | User name, resolved during state application. |
| `name` | string | attribute name | Unique name of the cache. |
| `owner_team` | null or string | `null` | The team in charge of the cache. Cache admins can add members of that team without an invitation. |
| `priority` | int | `10` | Priority written to `nix-cache-info`. Nix queries caches with lower values first. |
| `projects` | list of string or submodule | `[ ]` | Projects that subscribe to this cache (project names or submodules). Plain names subscribe with `ReadWrite` and signed outputs. The Web UI and API can't change or delete these subscriptions. |
| `projects.*.mode` | one of `ReadWrite` `ReadOnly` `WriteOnly` | `"ReadWrite"` | Three access modes exist for a subscription. `ReadWrite` can pull and push, while `ReadOnly` can pull only. `WriteOnly` can push only. |
| `projects.*.name` | string | - | Name of the subscribed project. |
| `projects.*.sign_outputs` | null or bool | `null` | Use the cache key to sign the outputs that projects push to this cache. External Nix clients don't trust unsigned store paths. Values of `null` take the project mode, with `true` in `ReadWrite` and `WriteOnly` and `false` in `ReadOnly`. Validation rules reject the combination of `ReadOnly` and `true`. |
| `pull_through` | bool | `true` | Whether this cache serves paths from its upstream caches to Nix clients. |
| `public` | bool | `false` | Whether every project can use this cache. |
| `teams` | list of submodule | `[ ]` | Teams with a grant on this cache. Grants declared here but removed from the list get revoked on the next state apply. Grants made through the API remain untouched. |
| `teams.*.role` | string | - | Role given to the team's users: `Admin`, `Write`, `View`, or a custom role defined on this cache. |
| `teams.*.team` | string | - | Team that receives the grant. |
| `roles` | list of submodule | `[ ]` | Custom roles defined on this cache. |
| `roles.*.name` | string | - | Name of the custom role, distinct from the built-in roles. |
| `roles.*.permissions` | list of string | - | Cache permissions granted by the role: `viewCache`, `readStore`, `writeStore`, `manageCacheSettings`, `manageCacheKeys`, `manageUpstreamCaches`, `manageCacheMembers`, `manageCacheRoles`, `manageCacheSubscriptions`, `manageCacheWebhooks`, `manageCacheNotices` or `deleteCache`. |
| `signing_key_file` | string | - | Path to the file with the Nix cache signing key. |
| `upstream_caches` | list of submodule | cache.nixos.org | Upstream caches used as substituters: internal Gradient caches or external Nix binary caches. |
| `upstream_caches.*.active` | boolean | `true` | Whether the upstream cache is in use. Gradient keeps inactive upstream caches but never queries them. The UI can change this value and the server restores it on the next start. |
| `upstream_caches.*.basic_auth_password_file` | null or string | `null` | A file with the password for HTTP basic auth on an external Nix binary cache. Set it together with `basic_auth_user`. systemd loads it as credential `gradient_cache_upstream_<cache>_<index>_password`. `<index>` is the position in `upstream_caches`. Positions start at 0 and include internal entries. |
| `upstream_caches.*.basic_auth_user` | null or string | `null` | Username for HTTP basic authentication with an external Nix binary cache. The username cannot include `:`. The username is valid only on `https://` URLs. |
| `upstream_caches.*.bearer_token_file` | null or string | `null` | A file with a bearer token for an external Nix binary cache, in place of basic auth. Gradient does read the file as a systemd credential `gradient_cache_upstream_<cache>_<index>_bearer_token`. The token is valid only for `https://` URLs. |
| `upstream_caches.*.cache_name` | null or string | `null` | Name of the internal Gradient cache to use. All internal upstream caches need this value. |
| `upstream_caches.*.display_name` | null or string | `null` | Name shown in the UI for the upstream cache. Each external upstream cache needs this value. |
| `upstream_caches.*.http1_only` | boolean | `false` | Whether requests to the external Nix binary cache use HTTP/1.1 only. Enable this for caches that break HTTP/2 transfers. |
| `upstream_caches.*.mode` | one of `ReadWrite` `ReadOnly` `WriteOnly` | `"ReadWrite"` | Access mode for an internal upstream cache. |
| `upstream_caches.*.never_copy_to_cache` | boolean | `false` | Whether paths of the external Nix binary cache stay out of the Gradient cache. Workers download them from the upstream cache on every use. Files of a product release still go into the Gradient cache for the SBOM. Not available together with `basic_auth_user`, `basic_auth_password_file` or `bearer_token_file`. |
| `upstream_caches.*.public_key` | null or string | `null` | Public key of the external Nix binary cache. Required for `external` upstream caches. |
| `upstream_caches.*.type` | one of `internal` `external` | - | Kind of upstream: `internal` for another Gradient cache, `external` for a Nix binary cache URL. |
| `upstream_caches.*.url` | null or string | `null` | URL of an external Nix binary cache. Always set this value on each external upstream cache. |

## `roles.<name>`

| Option | Type | Default | Description |
|---|---|---|---|
| `id` | null or string | `null` | UUID of the role. Use the UUID of an existing role to rename that role, or to take over a role that a user created in the same project. The server can generate a UUID with `null`. Takeovers without this value only log a warning in this release. They fail in the next release. The UUID is in the `GET /api/v1/admin/state` export. |
| `name` | string | attribute name | Role name. Unique within the project and distinct from the built-in roles `Admin`, `Write` and `View`. |
| `permissions` | list of string | - | Permissions granted by the role. Each entry is a camelCase identifier. Shell, console, port forwarding and SSH logins in exec jobs need `openJobTerminal`. Starting an exec job by hand, Run again and Keep VM running need `runExecJob`. Workers with secrets, terminals of jobs with secrets and repository changes of an exec task in a project with secrets need `useSecrets`. |
| `project` | string | - | Project that owns the role. |

## `api_keys.<name>`

| Option | Type | Default | Description |
|---|---|---|---|
| `key_file` | string | - | Path to a file that hold the SHA-256 hash of the API token. The hash use lowercase hex and omit the `GRAD` prefix. |
| `name` | string | attribute name | API key name. Keys for different owners can share the same name. Two keys for the same owner need different names. |
| `owned_by` | string | - | Key owner: username, `project:<name>` or `cache:<name>`. Project keys and cache keys have no user. They can't hold `permissions` or `cache_permissions`. A project key can only specify its project and the caches linked to that project. The key can only hold `readStore` for a linked cache if the project can read the cache. The key can only hold `writeStore` for a linked cache if the project can write to the cache. A cache key can only specify its cache. |
| `cache_permissions` | list of string | `[ ]` | The cache permission for the key in every cache where the key owner is assigned a role is one of `viewCache`, `readStore`, `writeStore`, `manageCacheSettings`, `manageCacheKeys`, `manageUpstreamCaches`, `manageCacheMembers`, `manageCacheRoles`, `manageCacheSubscriptions`, `manageCacheWebhooks`, `manageCacheNotices` or `deleteCache`. The owner's role in each cache can restrict this permission. |
| `caches` | attrs of list of string | `{ }` | Cache permissions of a key for a single cache. Use the cache name as the key. A list can contain identifiers of `cache_permissions`. Give the owner read access to each cache. |
| `permissions` | list of string | `[ ]` | Set the permissions for the key on all projects where the owner is a member. Use camelCase identifiers such as `viewProject`, `triggerEvaluation`, `editTask` and `manageMembers`. Non-empty lists always receive `viewProject` from Gradient. Keys need at least one entry in one of `permissions`, `cache_permissions`, `projects`, or `caches`. Only keys without `projects` and `caches` entries can have server-wide permissions. A key with `createProject` can create projects. A key with `readSuperuser` can use the owner's superuser rights on GET, HEAD and OPTIONS requests. The same key with `writeSuperuser` can use those rights on all other requests. Superuser rights also need `superuser = true` on the owner. A shell, console and port forward for an exec job need `openJobTerminal`. Starting an exec job by hand, Run again and Keep VM running need `runExecJob`. Workers with secrets, terminals of jobs with secrets and repository changes of an exec task in a project with secrets need `useSecrets`. |
| `projects` | attrs of list of string | `{ }` | Permissions for a key on a single project. The project name is the key. The lists take identifiers of `permissions` except the server-wide ones. Gradient can append `viewProject`. Owners need to be members of each project. |

## `teams.<name>`

| Option | Type | Default | Description |
|---|---|---|---|
| `id` | null or string | `null` | UUID of the team. Use the UUID of an existing team to rename that team, or to take over a team that a user created. The server can generate a UUID with `null`. Takeovers without this value only log a warning in this release. They fail in the next release. The UUID is in the `GET /api/v1/admin/state` export. |
| `display_name` | string | attribute name | Name of the team shown in the UI. |
| `members` | list of submodule | `[ ]` | Users belonging to the team. A member declared here but removed from the list leaves the team on the next state apply. Members added through the API, an OIDC group or a SCIM group remain untouched. |
| `members.*.role` | one of `Admin` `Member` | `"Member"` | Role of the member in the team. Admins can manage members, workers, grants and requests. |
| `members.*.user` | string | - | Name of the user, resolved at state apply time. |
| `name` | string | attribute name | Name of the team. A team managed here has its settings locked in the API, while other members and workers can still join through the API. |
| `new_projects.role` | null or one of `Admin` `Write` `View` | `null` | Project role that a team can grant to its users on projects that belong to that team. |
| `new_projects.users` | bool | `false` | Team users receive `new_projects.role` on projects that belong to the team with this option on. UI screens show this as "Default role of members on team projects". |
| `new_projects.workers` | bool | `false` | Turn this on to grant permission to this team's workers on every new project, regardless of project ownership. |
| `oidc_group` | null or string | `null` | OIDC group whose members join the team at sign-in. They leave the team once the group no longer appears in their `groups` claim. A missing claim changes nothing. The `groups` scope must be enabled. |
| `scim_group` | null or string | `null` | SCIM group mapped to the team's members. |

## `workers.<name>`

Each worker registration has the following options.

| Option | Type | Default | Description |
|---|---|---|---|
| `can_manage_workers` | bool | `false` | Proxies that sign in with this registration can add workers with the same access rights. |
| `created_by` | null or string | `null` | Name of the user who created the registration. |
| `display_name` | string | attribute name | Name shown for the worker in the UI. |
| `enable_build` | bool | `true` | Grant of the worker's `build` capability by the server. |
| `enable_eval` | bool | `true` | Grant of the worker's `eval` capability by the server. |
| `enable_exec` | bool | `false` | Grant of the worker's `exec` capability by the server. |
| `enable_network` | bool | `true` | Grant of the worker's `network` capability by the server. |
| `enable_secrets` | bool | `true` | Grant of the worker's `secrets` capability by the server. |
| `enabled` | bool | `true` | Activation state of the worker. UI changes persist only until the next server start. |
| `max_added_workers` | int | `50` | Highest number of workers the proxy can add, from 0 to 1000. |
| `projects` | list of string | `[ ]` | Projects under which the worker registered, one registration per project. An empty list marks a team worker. |
| `team` | null or string | `null` | Owning team. A team worker can build for every project that grants the team's workers. Cannot be combined with `projects`. |
| `token_file` | path | - | File with the worker's authentication token. |
| `url` | null or string | `null` | WebSocket URL where the worker accepts server connections. |
| `worker_id` | string | - | Identity of the worker. |

## Trigger Types

| `type` | Connection | `config` |
|---|---|---|
| `polling` | - | `interval_secs` (minimum 10, default 300) and `branch` (default: the remote HEAD), `include_paths` and `exclude_paths` (default `[ ]`: path patterns that limit triggers to commits that change specific files. See [Path Filters](../concepts/triggers.md#path-filters) for details) |
| `reporter_push` | Task connection with `receives_events` | `branches`, `tags` (glob, `!` excludes, an empty value can match all), `releases_only`, `include_flake_inputs` (default `false`: a push to the repository of a tracked flake input can start an input update, see [Pushes to Flake Inputs](../concepts/triggers.md#pushes-to-flake-inputs)), `include_paths` and `exclude_paths` (default `[ ]`: path patterns that limit triggers to commits that change specific files. See [Path Filters](../concepts/triggers.md#path-filters) for details) |
| `reporter_pull_request` | Task connection with `receives_events` | `branches`, `actions` (default `opened`, `synchronize`, `reopened`), `require_approval` (default `true`: pull requests from non-writers wait for a maintainer's approval), `include_paths` and `exclude_paths` (default `[ ]`: path patterns that limit triggers to commits that change specific files. See [Path Filters](../concepts/triggers.md#path-filters) for details) |
| `reporter_pull_request_comment` | Task connection with `receives_events` | `word` (required: 1 to 64 letters, digits, `-`, `_` or `.`), `branches` (target branches of the pull request, default `[ ]`: all branches). A `/gradient trigger <word>` comment fires the trigger. See [Pull Request Comment](../concepts/triggers.md#pull-request-comment) for details. |
| `time` | - | `cron` is in UTC. Two forms exist. One form is 5 fields for `min hour dom mon dow` (seconds are `0`). The other form is 6 fields for `sec min hour dom mon dow`. An example is `"0 2 * * *"`. `branch` (default: remote HEAD). |
| `post_request` | - | `branch` (default: the remote HEAD), `include_paths` and `exclude_paths` (default `[ ]`: path patterns that limit triggers to commits that change specific files. See [Path Filters](../concepts/triggers.md#path-filters) for details). Send a POST request to `/api/v1/hooks/trigger/<id>` with the trigger secret to fire the trigger. Read the secret from `secret_file`. |
| `nix_channel_polling` | Project with `enable_nix_channels` | `interval_secs` (minimum 10, default 3600) and `branch` (default: remote HEAD). Check all Nix channels of the project. Evaluate the unchanged head of `branch` for a channel with a newer tarball. |

Trigger rules, cron syntax and pull request commands are in [Triggers](../concepts/triggers.md).

`triggers = null` leaves the current triggers in place. New tasks without a `triggers` key start with a polling trigger as the default. An empty list or two default triggers count as invalid configuration.

## Action Types

| `type` | `events` | `config` |
|---|---|---|
| `send_mail` | Required | `recipients`, `subject_template` |
| `send_web_request` | Required | `url`, `token_file` |
| `send_matrix_message` | Required | `homeserver`, `room_id`, `access_token_file` |
| `send_slack_message` | Required | `webhook_url_file` |
| `open_pr` | Empty | `generator`, `granularity`, `verify_gate`, `branch_pattern`, `title_template`, `body_template`, `update_existing`, see [Update Flake Inputs](../guides/flake-updates.md). `generator` is `flake_lock` (default) or `exec_tree` for the `gradient/tree.patch` output of an exec job |
| `start_evaluation` | Required | `task`: a task of the same project, evaluated at the head commit of its default trigger's branch |

Event names live in the [events reference](events.md).
