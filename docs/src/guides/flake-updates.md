<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Update Flake Inputs

Pull requests carry `flake.lock` bumps. Successful builds of the updated flake precede them.

**Requirements:**

- See [Connect GitHub](github.md), [Connect Gitea or Forgejo](gitea.md), or [Connect GitLab](gitlab.md) for a connection to a Git host with an access token and **Reports status** on.
- A **New commits** or **Schedule (cron)** trigger, for the update interval

## 1. Track the Inputs

=== "UI"

    On the task, go to **Settings -> Flake Inputs -> New Override**. Fill in the **Input Name** and turn on **Include in update pull requests (URL from flake.nix)**.

=== "Declarative"

    ```nix
    services.gradient.state.tasks.web-app.flake_input_overrides = {
      nixpkgs.keep_url = true;
      "home-manager*".keep_url = true; # (1)!
    };
    ```

    1.  `*` and `?` act as wildcards across input names. A bare `*` tracks every supported input. Wildcards leave inputs alone that `flake.nix` pins to a commit. They skip unsupported inputs and add a warning to the evaluation.

Supported input types: `github`, `gitlab` and `git`, including `git` over SSH with the project's SSH key.

!!! warning
    An override with a **URL** pins that input at the given address. No update round of the task can run while pins exist. No pull request can land while the pin is in place.

## 2. Add the PR Action

=== "UI"

    Open [Actions] -> [New Action] on the task. Choose PR as the type. This action can open a pull request through the connection to the Git host that is configured on the Repository page of the task. The default settings work for most repositories.

=== "Declarative"

    Do the same as [GitHub guide](github.md#4-choose-the-connection-on-the-task) and choose the `github-acme` connection for the task first.

    ```nix
    services.gradient.state.tasks.web-app.actions = [{
      name = "flake-update";
      type = "open_pr";
    }];
    ```

| Field | Default | Effect |
|---|---|---|
| Granularity | `per_run` | With `per_input`, one pull request gets opened per input rather than a single one for all inputs |
| Verify Gate | `build` | With `eval` or `none`, the pull request opens after evaluation of the updated flake, before builds complete |
| Branch Pattern | `gradient/flake-lock-update` | With `per_input`, `{input}` must appear in the pattern |
| Title Template | `flake.lock: update <inputs>` | Accepts the placeholders `{input}`, `{inputs}`, `{count}` |
| Body Template | Old and new revision for each input | Accepts the same placeholders as the title |
| Update existing PR | on | An open pull request from the same branch gets refreshed. When off, that pull request stays unchanged and no second one opens |

## Update Run

- Triggers that fire on a commit without a normal evaluation can start both a normal evaluation and an update evaluation. The trigger can start only an update evaluation on an already evaluated commit.
- A task can have only one active **PR** action for updates to `flake.lock`. The API does not accept a second one.
- Click **Run** to start an update evaluation alongside the normal evaluation.
- A new revision of an input can add or change its own inputs. Those inputs get the same `flake.lock` entries as with `nix flake update <input>`. Old entries remain after a failure, and the evaluation can show a warning.
- Only a Push trigger with `include_flake_inputs` can start update evaluation on a push to the repository of a tracked input. See [Pushes to Flake Inputs](../concepts/triggers.md#pushes-to-flake-inputs).

```mermaid
flowchart LR
    bump[Bump tracked inputs] --> verify[Evaluate and build] --> pr[Open or update the PR]
```

- Force updates from Gradient go through the connection to the Git host of the task. These updates set each branch to the current base branch plus one new commit. Branch protection on the Git host is the only guard for a branch.
- Pull requests target the branch that the trigger followed. Updates end without a pull request when that branch received a different `flake.lock` in the meantime.
- Unchanged `flake.lock` files trigger no pull request.
- A failed build with the default `build` check blocks pull request creation.

## Update in an Exec Job

Updates can run as a script in [exec job](../exec/index.md). Optional checks can run before the pull request. The PR action from Step 2 can open the pull request through a connection to the Git host. Step 1 can stay unused.

```nix
# flake.nix
apps.x86_64-linux.update = {
  type = "app";
  program = "${pkgs.writeShellScript "update" ''
    nix flake update
    gradient build 'nixosConfigurations.*.config.system.build.toplevel' # (1)!
    gradient pr open --title "flake: update inputs" --branch gradient/update-flake flake.lock
  ''}";
  meta.gradient = { network = true; };
};
```

1. A failed build can end the script before the pull request.

A loop can create one pull request per input.

```sh
for input in $(nix flake metadata --json | jq -r '.locks.nodes.root.inputs | keys[]'); do
  nix flake update "$input"
  gradient build && gradient pr open --title "update $input" --branch "gradient/update-$input" flake.lock
  git checkout -- flake.lock
done
```

- Choose the exec job for custom checks or one pull request per input. Use the PR action for a plain lock bump.
- `gradient pr open` and job token: [Open Pull Requests](../exec/pull-requests.md).

## Verify Deployment

- Use the **Run** button on the task to run a second evaluation of the update.
- Pull request bodies carry the old revision and the new revision of each input.

## Next Steps

- [Notify with Actions](actions.md): update failures trigger mail and web requests
- [Open Pull Requests](../exec/pull-requests.md): pull requests from exec jobs
- [Projects and Tasks](../concepts/projects-and-tasks.md): how triggers and actions work together
