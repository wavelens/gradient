<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Open Pull Requests

Pull requests from the changes of an exec job, opened from inside the program or after the job.

**Requirements:**

- An exec app, see [Declare an Exec App](apps.md)
- Git host connection with an access token and **Reports status** on. See [Connect GitHub](../guides/github.md), [Connect Gitea or Forgejo](../guides/gitea.md), or [Connect GitLab](../guides/gitlab.md) for details.

## 1. Call Gradient from the Job { #job-token }

All attempts start with their own job token. The `gradient` CLI in the guest can run without login. Jobs for pull requests from unapproved forks can use only `gradient build`. That job can send a build request and stream the build logs of evaluations that it created. That job can also poll those evaluations.

| Place | Content |
|---|---|
| `/home/gradient/.config/gradient/config.toml` | Server, token, the job's project and task as selections |
| `GRADIENT_API`, `GRADIENT_TOKEN` | The same server and token for scripts |
| `GRADIENT_PROJECT_NAME`, `GRADIENT_TASK_NAME` | Names of the job's project and task |

| Job token scope | Access |
|---|---|
| Reads | Own project, its tasks, evaluations, builds and exec jobs |
| Writes | Build requests, evaluations and pull requests of the own task. The [comment](#pull-request-comment) of the own job |
| Everything else | `403` with `job tokens only reach their own project and task` |
| Evaluation without project credentials | Build request routes. `POST /evals/{id}/builds`, `GET /evals/{id}` and `GET /evals/{id}/artefacts` apply only to evaluations from the job's own build request. All other routes return `403` with `job tokens without project credentials for evaluations reach only build requests and the evaluations that those build requests started`. |

- Job tokens act as their project. The account of the person who started the evaluation has no effect on their rights.
- Job tokens can only read from the gRPC store. The worker uploads the outputs of the job.
- The job token can't start an evaluation or open a pull request after an abort. Programs that finish their current phase can still read.
- Build requests from jobs of unapproved fork pull requests have limits. `POST /build-requests/url` needs a full commit hash in `rev`. Flake input overrides can't use a `path:` URL.
- Tokens end with the attempt. Job pages list each token with its expiry, never its value.
- Logs show the token as `[secret:job-token]`.
- Build requests from jobs have limits. `build.maxUnfinishedBuildRequestsPerExecJob` (10) limits unfinished ones. `build.maxBuildRequestDepth` (3) limits nested ones. Jobs of unapproved forks can start one level.
- Changed trees reach the workers through `gradient build`, see [Build Before Pushing](../guides/build-before-push.md). Job pages link each such evaluation.

## 2. Pick a Way

| Way | Pick for |
|---|---|
| `gradient pr open` in the program | Many pull requests per job, each with chosen paths |
| `exec_tree` PR action | One pull request with every change, without a CLI call |

Both ways need an active `open_pr` action on the task. Tasks without one return `The task has no active open_pr action. Add one to allow pull requests.`. Both ways use the connection to the Git host of the task. Tasks without a connection return `The task has no connection to a Git host.`.

## 3. Open from the Program

```sh
gradient pr open --title "flake: update inputs" --branch gradient/update-flake flake.lock
```

- Listed paths limit the diff. Calls without paths take the whole tree, new untracked files included.
- Equal paths without `--branch` update the same pull request.
- Force updates from Gradient move the branch from `--branch` or `branch_pattern` to the base branch and the new commit. These force updates go through the connection to the Git host of the task.
- Job tokens only write to branches that start with `gradient/`. Pull requests don't write to the base branch or the default branch.
- Changes merge into the latest commit of the base branch. A patch that changes the same lines as a newer commit fails with status 409. Start again from the latest commit in that case.
- Patches deleting a file fail with `the patch deletes <path>; deleting files is not supported`.
- Secret values in the title, text, branch and patch receive masks before the upload.
- Masks cover exact values of at least 8 bytes and their Base64, hex and URL-encoded forms. Shorter values, Base64 with line breaks, escaped values and binary files stay unmasked. Review each pull request before the merge.
- Pull requests can change any file, including workflow files of the Git host such as `.github/workflows`. Require reviews for those files on the Git host.
- All options are in the [CLI reference](../reference/cli.md#pull-requests).

## 4. Open after the Job

=== "UI"

    Go to **Actions -> New Action** in the task. Select **PR** as the type. Set **Generator** to **Exec Tree**. This action can open a pull request through the task's connection to the Git host.

=== "Declarative"

    Do the same as [GitHub guide](../guides/github.md#4-choose-the-connection-on-the-task) and choose the `github-acme` connection for the task first.

    ```nix
    services.gradient.state.tasks.infra.actions = [{
      name = "tree-pr";
      type = "open_pr";
      config = {
        generator = "exec_tree";
        branch_pattern = "gradient/update/{entry_point}"; # (1)!
      };
    }];
    ```

    1.  `branch_pattern`, `title_template` and `body_template` accept `{entry_point}` and `{job}`.

- Completed exec jobs of the task fire the action.
- Jobs without changes in `/work` open nothing.

## 5. Comment on the Pull Request { #pull-request-comment }

A program can write text to the pull request at any time through `gradient pr set-comment`. New texts replace earlier texts in the same comment.

```sh
gradient pr set-comment "Benchmark 3 of 10 finished"
gradient pr set-comment < report.md
```

- The text can be Markdown of up to 40000 bytes. Calls without arguments read text from standard input.
- Exec apps each have one comment per pull request. New pushes edit the same comment.
- The first text is visible right away. Later edits can take up to 10 seconds and only the latest text is visible.
- Jobs outside a pull request keep their text on the job page only.
- Secret values in the text receive masks before the upload.
- Lines that start with a comment command such as `/merge` show as plain text.
- Comments need a connection to the Git host with an access token on the task. They need neither commit statuses nor the `open_pr` action.
- Jobs for pull requests from unapproved forks can't set comments.

## Verify Deployment

- Job tokens and pull requests show on the job page.
- Pull requests appear on the Git host with the branch from `--branch` or the action.

## Next Steps

- [Update Flake Inputs](../guides/flake-updates.md): a flake update as an exec job
- [CLI](../reference/cli.md): `gradient pr open` and `gradient build`
- [Declarative State](../reference/state.md): the `open_pr` action
