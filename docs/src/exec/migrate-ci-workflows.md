<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Migrate CI Workflows to Exec

Existing Gitea, Forgejo, GitLab and GitHub Actions workflow files as exec jobs. Every step can then move to Gradient at its own pace.

**Requirements:**

- A task with a Git host connection, see [Connect Gitea or Forgejo](../guides/gitea.md), [Connect GitHub](../guides/github.md) or [Connect GitLab](../guides/gitlab.md)
- Exec jobs turned on for the task, see [Turn On Exec Jobs](enable.md)
- An exec worker with `exec.allow.customImages` and `exec.allow.network`, see [Set Up an Exec Worker](worker.md)

## 1. Add the Workflow App

=== "Forgejo"

    ```nix
    # flake.nix
    {
      inputs.gradient.url = "github:wavelens/gradient";

      outputs = { gradient, ... }: {
        apps.x86_64-linux.ci = gradient.lib.mkWorkflowApp {
          runner = "forgejo";
          workflow = ".forgejo/workflows/test.yml";
          repository = "https://git.example.org/team/project"; # (1)!
        };
      };
    }
    ```

    1.  Full https address of the repository. Workflows get the repository name and the address of the Git host from this value.

=== "Gitea"

    ```nix
    # flake.nix
    {
      inputs.gradient.url = "github:wavelens/gradient";

      outputs = { gradient, ... }: {
        apps.x86_64-linux.ci = gradient.lib.mkWorkflowApp {
          runner = "gitea";
          workflow = ".gitea/workflows/test.yml";
          repository = "https://git.example.org/team/project"; # (1)!
        };
      };
    }
    ```

    1.  Full https address of the repository. Workflows get the repository name and the address of the Git host from this value.

=== "GitHub"

    ```nix
    # flake.nix
    {
      inputs.gradient.url = "github:wavelens/gradient";

      outputs = { gradient, ... }: {
        apps.x86_64-linux.ci = gradient.lib.mkWorkflowApp {
          runner = "github";
          workflow = ".github/workflows/test.yml";
          repository = "https://github.com/team/project"; # (1)!
        };
      };
    }
    ```

    1.  Full https address of the repository. Workflows get the repository name and the address of the Git host from this value.

=== "GitLab"

    ```nix
    # flake.nix
    {
      inputs.gradient.url = "github:wavelens/gradient";

      outputs = { gradient, ... }: {
        apps.x86_64-linux.ci = gradient.lib.mkWorkflowApp {
          runner = "gitlab";
          workflow = ".gitlab-ci.yml";
          repository = "https://gitlab.com/team/project"; # (1)!
        };
      };
    }
    ```

    1.  Full https address of the repository. Workflows get the repository name and the address of the Git host from this value.

Each job starts a virtual machine with Docker. The tools in the table start workflow files in containers on that machine.

| `runner` | Tool | Default Container Image |
|---|---|---|
| `forgejo` | `forgejo-runner exec` | `node:22-bookworm` |
| `gitea` | `gitea-runner exec` | `docker.gitea.com/runner-images:ubuntu-latest` |
| `github` | [`act`](https://nektosact.com) | `catthehacker/ubuntu:act-*` for `ubuntu-latest`, `ubuntu-24.04` and `ubuntu-22.04` |
| `gitlab` | [`gitlab-ci-local`](https://github.com/firecow/gitlab-ci-local) | `ruby:3.1` |

- One flake app can start one workflow file. Add one app for each further file.
- Turn the workflow off on the Git host once the app works. Every push starts the workflow two times until then.

## 2. Pass Secrets

```nix
gradient.lib.mkWorkflowApp {
  # ...
  gradient.secrets = [ "deploy-token" ];
};
```

- Secrets stored on the Git host are out of reach for the job. Add each secret to the project once and list the name in the app.
- Workflows read `deploy-token` as `DEPLOY_TOKEN`. GitLab jobs receive the secret as a variable. Other Git hosts receive it as `secrets.DEPLOY_TOKEN`.

See [Pass Secrets](secrets.md) for the secret sources.

## 3. Adapt the Job

```nix
gradient.lib.mkWorkflowApp {
  # ...
  event = "workflow_dispatch";
  gradient = {
    cpus = 8;
    memoryMb = 16384; # (1)!
    args = [ "--job" "test" "--var" "STAGE=beta" ];
  };
};
```

1.  Workflow apps default to `memoryMb = 4096` and `diskMb = 20480`. The disk holds the checkout and every container image.

Fields in `gradient` replace the defaults of the app. Every field of [`meta.gradient`](apps.md#2-ask-for-hardware) works there. `args` are extra arguments for the tool.

| Purpose | Gitea and Forgejo | GitHub | GitLab |
|---|---|---|---|
| Container image | `--image <image>` | `-P <label>=<image>` | `--default-image <image>` |
| Variable | `--var <name>=<value>` | `--var <name>=<value>` | `--variable <name>=<value>` |
| Single job | `--job <job>` | `--job <job>` | `<job>` |

## 4. Check the Differences

Jobs of a workflow app differ from jobs on the Git host.

| Topic | Difference |
|---|---|
| Event | Workflows always start with the `push` event, also for pull requests. The `event` argument can set another one. Filters for branches and paths under `on` have no effect. |
| Branch | The branch is always `gradient-exec`. Conditions on `main` under `if` or `rules` are false. |
| Checkout | Checkout steps copy the checkout of the job. That checkout has one commit, no tags and no LFS files. Steps with another `ref` clone from the Git host instead. |
| Status | A single status check can cover the entire workflow file. |
| Token | Jobs get no `GITHUB_TOKEN` or `CI_JOB_TOKEN`. Add a token of the Git host as a secret. |
| Caches and Artifacts | Caches and artifacts disappear with the virtual machine. Forgejo workflows can't use the artifact actions. |
| GitHub Labels | Labels without a container image fail the job. Windows and macOS labels have none. |
| GitLab Jobs | Manual jobs stay off without `--manual <job>`. `rules` with `changes` always match. Files with `only` or `except` fail and need `rules` instead. |

!!! warning "Deployment Workflows"

    Workflows limited to `main` through `on.push.branches` also start for pull requests. Put the app of a deployment workflow into a task with a push trigger for `main` only. A start by hand with `gradient.dependsOn = null` is also safe.

## 5. Move Steps to Gradient

Move one step at a time and delete the step from the workflow file. Delete the file and the app after the last step.

| Workflow Step | Gradient |
|---|---|
| Build, test or lint | `packages` and `checks` of the flake, built once and cached |
| Deployment or other network access | An exec app with the command as `program`, see [Declare an Exec App](apps.md) |
| Artifact upload | `gradient-upload` in an exec app, see [Report Phases and Upload Outputs](phases-and-outputs.md) |
| `needs` between jobs | `dependsOn` of the exec app, see [Choose the Start](apps.md#start) |
| Triggers under `on` | Task triggers, see [Triggers](../concepts/triggers.md) |

## Verify Deployment

- Start an evaluation of the task. The app appears in the **Exec Jobs** section of the evaluation.
- The job log shows the workflow steps. Failed steps fail both the exec job and the status check on the Git host.
- The message `No job in <file> starts on the push event.` points to a workflow file without `push` under `on`.

## Next Steps

- [Declare an Exec App](apps.md): every `meta.gradient` field
- [Pass Secrets](secrets.md): project secrets and sops files
- [Boot a Custom Image](custom-images.md): another guest system for the app
- [Triggers](../concepts/triggers.md): schedules, pushes and path filters
