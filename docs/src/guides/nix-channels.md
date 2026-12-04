<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Build a Repository Without flake.nix

Nix repositories with `default.nix` or `shell.nix` can build on Gradient without a hand-written `flake.nix`. Lookups such as `<nixpkgs>` come from the project's Nix channel. Each evaluation can pin the channel version.

**Requirements:**

- A project with a task, see [First Project](../get-started/first-project.md).
- Workers with the same Gradient version as the server. Older workers do not take evaluations of a project with Nix channels turned on.

## 1. Turn On Nix Channels

=== "UI"

    Open the project's **Settings -> General**. Check **Enable Nix channels** and save. The **Nix channels** tab is next to General.

=== "CLI"

    ```sh
    gradient project select acme
    gradient project edit --enable-nix-channels true
    ```

=== "Declarative"

    ```nix
    services.gradient.state.projects.acme.enable_nix_channels = true;
    ```

The saved channels remain when the setting is off. Repositories without flake.nix fail evaluation again. The trigger for Nix channels can no longer fire.

## 2. Add Channels

A name and a URL make up each channel. The name is the reference name in Nix. The target of the `nixpkgs` channel is `<nixpkgs>` and every path under it, such as `<nixpkgs/lib>`.

=== "UI"

    Open **Settings -> Nix channels -> Add channel**. Enter the name `nixpkgs` and the URL `https://channels.nixos.org/nixos-unstable`.

=== "CLI"

    ```sh
    gradient project channel add nixpkgs https://channels.nixos.org/nixos-unstable
    ```

=== "Declarative"

    ```nix
    services.gradient.state.projects.acme.nix_channels = {
      nixpkgs = "https://channels.nixos.org/nixos-unstable";
    };
    ```

- **Name**: Letters, digits, `_`, `-`. The first character is a letter or `_`. Gradient can reserve the name `self` for itself.
- **URL**: http or https without credentials. Gradient can use a URL with a tarball extension (`.tar.xz`, `.tar.gz`, `.tar.bz2`, `.tar.zst`, `.tgz`, `.zip`) as-is. Other URLs get `/nixexprs.tar.xz` at the end.
- **Private Hosts**: Hosts on a private network need an entry in `outbound.allowedNonPublicNetworkTargets`. See [Configuration](../reference/configuration.md).
- **Credentials**: Gradient does not support channels that need a login.

## 3. Point the Task at legacyPackages

Some commits have no `flake.nix`. Gradient can write `flake.nix` and `flake.lock` for those commits. Each project channel can become a locked tarball input. The task wildcard can then select outputs from the generated flake.

| File | Flake output | Wildcard |
|---|---|---|
| `default.nix` | `legacyPackages.<system>` | `legacyPackages.x86_64-linux.*` |
| `shell.nix` | `devShells.<system>.default` | `devShells.x86_64-linux.default` |

- Files that evaluate to a function get an empty attribute set `{ }` as argument, like `nix-build`. Functions with required arguments can fail with a Nix error.
- A single derivation can become `default`. A list can become an attribute set whose names are the positions `0`, `1`, ...
- All outputs exist in `x86_64-linux`, `aarch64-linux`, `x86_64-darwin`, `aarch64-darwin`. Each output can take its system from `builtins.currentSystem`.
- `<name>` with no project channels can fail with the usual error from a Nix lookup.
- Evaluation is pure and restricted. Three things don't work, namely `builtins.fetchTarball` without a hash, `builtins.currentTime` and environment variables.

=== "UI"

    The wildcard field of **Connect repository** shows the legacyPackages hint for projects with Nix channels.

=== "CLI"

    ```sh
    gradient task create --name classic --display-name Classic --description "" \
      --repository https://git.example.com/acme/classic.git \
      --wildcard 'legacyPackages.x86_64-linux.*'
    ```

=== "Declarative"

    ```nix
    services.gradient.state.tasks.classic = {
      project = "acme";
      repository = "https://git.example.com/acme/classic.git";
      wildcard = "legacyPackages.x86_64-linux.*";
      created_by = "admin";
    };
    ```

## 4. Follow Channel Updates

A trigger for a Nix channel can start an evaluation of an unchanged commit on a newer tarball from the project channel. Builds of unchanged packages come from the cache. See [Nix Channel](../concepts/triggers.md#nix-channel) for the rules.

=== "UI"

    Pick the trigger type **Nix channel** on the task's **Triggers** page. Connect repository offers the same trigger as a checkbox.

=== "CLI"

    ```sh
    gradient task create --name classic --display-name Classic --description "" \
      --repository https://git.example.com/acme/classic.git \
      --wildcard 'legacyPackages.x86_64-linux.*' \
      --trigger polling --trigger nix-channel=3600
    ```

=== "Declarative"

    ```nix
    services.gradient.state.tasks.classic.triggers = [
      { type = "polling"; config.interval_secs = 300; }
      { type = "nix_channel_polling"; config.interval_secs = 3600; }
    ];
    ```

## Pins

- Each evaluation can record the exact tarball for every channel, with the locked URL, NAR hash and last modified time.
- Retries of an evaluation reuse that pin. New evaluations re-resolve every channel.
- Channel servers such as channels.nixos.org answer with redirects and `Link: <...>; rel="immutable"` headers. Gradient can lock that immutable URL, not the channel URL that can change.

## Limits

- Exec jobs check out the real commit without generated files. A job can't use `nix run .#app` in these repositories.
- Pull requests that update `flake.lock` need a real `flake.nix` in the repository.
- `gradient eval` and `gradient build --run` need `flake.nix`. `gradient build` and `gradient download` in a directory without `flake.nix` turn bare attribute names into `legacyPackages.<system>.<name>`.
- Overrides of a flake input with a channel name replace that channel for that task.

## Verify Deployment

A banner **Evaluated through a generated flake.nix** can appear on the evaluation page. The banner can list one row per channel with the lookup name, locked URL, NAR hash and date. Wildcards with no match fail the evaluation and add a hint to `legacyPackages.<system>`.

## Next Steps

- [Publish and Read Nix Channels](publish-read-channels.md)
- [Triggers](../concepts/triggers.md#nix-channel)
- [Evaluation Wildcards](../reference/wildcards.md)
- [Declarative State Reference](../reference/state.md)
