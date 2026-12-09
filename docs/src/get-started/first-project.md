<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# First Project

A flake built by Gradient, with the outputs in a binary cache.

**Requirements:**

- A running instance. Setup options: [Quick Start](quick-start.md) or [Standalone](standalone.md)
- A flake inside a Git repository that the server can access

## 1. First User

The first superuser can come only from declarative state. Registration is off by default. Accounts from registration never become superusers.

=== "Declarative"

    ```sh
    install -d -m 700 /var/lib/gradient-secrets
    gradient hash > /var/lib/gradient-secrets/admin-password # (1)!
    ```

    1.  Password prompt twice, then an argon2id hash as output. The [CLI](../reference/cli.md#install) page lists the install steps.

    ```nix
    services.gradient.state.users.admin = {
      email = "admin@example.com";
      password_file = "/var/lib/gradient-secrets/admin-password"; # (1)!
      superuser = true;
    };
    ```

    1.  The file contains the hash, not the password. A plaintext password in it would make the server fail on start.

    Sign in as `admin` with the password. Registration can stay off. Other user options are in [Declarative State](../concepts/declarative-state.md).

=== "Registration"

    Set `services.gradient.registration.enable = true` to allow more users to sign up through `https://gradient.example.com/account/register`. Registration requests fail with `oidc.required` on. Only superusers can create projects by default with local workers enabled. Set `services.gradient.permissions.createProject = "everyone"` to let registered users create projects.

## 2. Create a Cache

Go to **Caches -> Create Cache**. Choose a name and set the visibility.

A cache holds all build outputs of the project. `nix` treats the cache as a substituter and can pull those outputs from it.

## 3. Create a Project

Open **Projects -> Create project** and click **Create empty project** to set up a new project. Then go to **Settings -> Cache Subscriptions -> Add Cache** and select the cache created in step 2.

A project acts as the access boundary. All members, workers and caches live inside one project. Open **Settings -> Workers -> Grant Team** after the subscription. Select team `server` and click **Grant**. Find the local worker under **Settings -> Workers** within about 1 minute.

## 4. Create a Task

A task combines one repository with the flake outputs to build from it.

Paste the Git URL of the flake into **Repository URL**, then click **Build**. The field and the button sit on the project page. Gradient can create a task named after the repository, start the first evaluation, and open the task page. The task can build `packages.x86_64-linux.**,checks.x86_64-linux.*` by default. Use **More options** for the complete **Connect repository** procedure. Fill in the fields below, then click **Continue** to advance the step. Click **Create task** after that.

| Field | Value |
|---|---|
| Repository URL | Git URL of the flake, e.g. `https://github.com/wavelens/gradient` |
| Flake outputs to build | Flake outputs to build, e.g. `packages.x86_64-linux.*`, see [wildcards](../reference/wildcards.md) |

!!! tip "Private Repositories"
    Each project ships with an SSH key, listed under **Settings -> SSH Key**. Add the public key as a deploy key on the Git host to access private repositories.

Gradient can trust the host key of the Git server on the first SSH fetch for a project. Gradient can store that key per project. The server and all workers accept only that key on later fetches. Gradient can stop the fetch with a "host key changed" error when the fetched key and the saved key differ. Open **Settings -> Host Keys for Git** to check the fingerprint. A warning can show the rejected fingerprint and the date of the rejection. Click **Check New Key** to compare the current key with the saved key and the rejected key. Use **Trust** to save the current key. Use **Dismiss** to clear the warning after a short DNS change. The server can send the saved key again in that case. Gradient doesn't read the `known_hosts` file.

## 5. Start an Evaluation

Press **Run** on the task page to start the latest commit. Gradient can scan the flake and identify every derivation that matches the wildcard. All those builds go to workers.

## Verify Deployment

- The evaluation page lists all builds with live logs, sorted by status.
- Completed builds show the status `completed` and store their outputs in the cache.

## Next Steps

- [Evaluation wildcards](../reference/wildcards.md): choose which outputs to build
- [Connect GitHub](../guides/github.md): run evaluations on every push and pull request
- [Share a Cache](../guides/share-a-cache.md): reuse the cache across other machines
- [Add a Remote Worker](../guides/remote-worker.md): attach extra build machines
