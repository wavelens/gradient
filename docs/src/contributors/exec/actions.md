<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Exec Actions

Exec jobs talk back to Gradient in two ways. Programs call the API with a job token. Finished jobs fire task actions, open pull requests and add entry points to their evaluation. The user side is in [Open Pull Requests](../../exec/pull-requests.md) and [Chain Evaluations](../../exec/chain-evaluations.md).

```mermaid
flowchart LR
    program["Program"] -- "job token" --> api["API"]
    job["exec_job.completed"] --> tree["ExecTree PR"]
    job --> start["StartEvaluation"]
    job --> cont["gradient/continue.json"]
    tree --> service["open_from_patch"]
    api --> service
```

## Crate Map

| Crate | Part |
|---|---|
| `gradient-types` | `mint_job_token`, `hash_job_token`, `job_token_expiry`, `ContinueFile`, `ActionConfig::StartEvaluation`, `PatchGeneratorKind::ExecTree` |
| `gradient-web` | `Principal`, `job_scope`, `POST /tasks/{project}/{task}/pull-requests` |
| `gradient-ci` | `pull_requests::open_from_patch`, `execute_exec_tree_pr`, `execute_start_evaluation`, `CheckContextKind::ExecJob` |
| `gradient-graph` | `continuation_ended` and the continuation hooks in `exec.rs` |
| `gradient-scheduler` | Token minting, `assign_continuations` |

## Job Principal

`decode_jwt` can resolve a `GRJ_` token through `tokens::resolve` before the `GRAD` branch. Revoked and expired tokens answer `401`.

| Part | Value |
|---|---|
| Principal | `Principal::Job(JobPrincipal { job, attempt, project, task })` as a request extension |
| User | None. Permission checks read no user row. |
| Starter of new evaluations | The person who started the parent evaluation, copied into `started_by` of new evaluations for the notifications and the lists. |
| Mask | `job_mask()`: `ViewProject` and `TriggerEvaluation` |
| Project pin | `ApiKeyContext.project = Some(job.project)` |

- Job tokens reach the private caches that their project can read and nothing else outside the project.
- `job_scope` can add a `403` with `job tokens only reach their own project and task`. Without the scope check, the project pin alone can answer `404`.
- `authorize` and `authorize_optional` both call `job_scope`. Job tokens on a public route of another project Never fall back to anonymous reads.
- Sessions of job tokens on the gRPC store have only `ViewProject`. Uploads and builds need `TriggerEvaluation` and fail.
- Job evaluations without project credentials (`allows_project_credentials_and_privileged_actions`) reach only the routes for build requests through `job_scope`. Such evaluations also reach `POST /evals/{id}/builds`, `GET /evals/{id}`, `GET /evals/{id}/artefacts` if their own build request started them (`evaluation.parent_exec_job`). That middleware can return `job tokens without project credentials for evaluations reach only build requests and the evaluations that those build requests started` for `403`. Token resolvers read a flag from the evaluation row. Downloads for badges and entrypoints that use `?token=`, Basic auth on cache routes, and the gRPC store reject those tokens through `reject_job_token_without_project_credentials_or_privileged_actions`.

| List | Routes |
|---|---|
| `JOB_READ_ROUTES` | The exact `GET` and `HEAD` routes to read projects, their tasks, evaluations, builds and exec jobs. Project settings and exec job terminals (`/exec/{job}/shell`, `/console`, `/forward`) don't appear here. |
| `JOB_WRITE_ROUTES` | The `/build-requests/*` upload and dispatch routes, `POST /evals/{evaluation}/builds`, `/builds/{build}/log`, `/tasks/{project}/{task}/evaluate`, `/tasks/{project}/{task}/pull-requests` and `PUT /exec/{job}/comment` |

- `project` path parameters match the job's project name or ID only. `task` parameters match its task name or ID only.
- Build requests with a job token get their own job as `evaluation.parent_exec_job`. No job can claim a different parent.

## Pull Requests from a Patch

`open_from_patch` can open or update a pull request from a unified diff. The in-job endpoint and the `ExecTree` generator share the service.

1. Check that the task has a connection to a Git host. No connection: `NoGitHostConnection`.
2. Build the client for the task's connection to the Git host and check the repository grant of the connection (`build_task_git_host_client`).
3. Fetch the start commit and the latest commit of the base branch with the project's SSH key or the project's HTTPS credentials.
4. Apply the patch to the start commit (`apply::patched_files`). Merge the result with the newest base commit (`update_patch_on_latest_base`). Changes to the same lines end with `ConflictsWithBase`.
5. Push the files with `upsert_branch`, as one commit on top of the newest base commit and with the title as message.
6. Call `open_or_update_pr`. Record the pull request on `exec_job_pull_request` for a job caller.

The first step of the in-job endpoint is a check for the active `open_pr` action on the task. No active action on the task -> `NoOpenPullRequestAction`. This check doesn't apply to the `ExecTree` generator, because the generator itself is part of such an action.

| Error | Status | Message |
|---|---|---|
| `NoOpenPullRequestAction` | `409` | `The task has no active open_pr action. Add one to allow pull requests.` |
| `NoGitHostConnection` | `409` | `The task has no connection to a Git host.` |
| `NoCommit` | `409` | `the job's evaluation has no git commit to apply the patch to` |
| `ConflictsWithBase` | `409` | `the patch and newer commits on the base branch change the same lines of: <paths>. Start again from the newest commit.` |
| `DeletesFile` | `422` | `the patch deletes <path>; deleting files is not supported` |
| `DoesNotApply` | `422` | The `git2` reason |
| `Empty` | `422` | `the patch changes nothing` |
| `Forge` | `502` | The Git host answer |

- `upsert_branch` can only add or replace files. Patches deleting a file end with `DeletesFile`, never with a pull request still holding the file.
- Patch bodies hold at most 8 MiB (`MAX_PULL_REQUEST_PATCH_BYTES`).
- The base is `base` from the request, else the default branch of the repository.
- Job callers use the commit of their evaluation as the start commit. User callers pass `commit`. Requests without both end with `400` and `commit is required outside an exec job`.
- Requests without a branch get `default_branch_name`: `gradient/<first 8 hex of the job id>/<first 8 hex of sha256 over the sorted touched paths>`. Equal paths reach the same pull request.

## Pull Request Comment

- `PUT /exec/{job}/comment` can accept only the job token of that job. `save_and_queue_comment` can store text in `exec_job_comment`, one row per job.
- Evaluations of branch `pull/<number>` can also queue `PullRequestCommentDelivery` in the same transaction. The target fields are the task, pull request number and entry point.
- Deliveries read the text at post time. They prefer the latest job with text.
- `exec_app_comment` can hold the comment ID from the Git host and the time of the last request (`last_request_at`). Rejected requests count too.
- Edits within 10 seconds of the last request end with `Outcome::Waiting`. The delivery can wait for the remaining time. This wait is not a failed attempt. Other deliveries to that Git host continue.

## Exec Events in Actions

| Event | Git host status |
|---|---|
| `exec_job.started` | `Running` |
| `exec_job.completed` | `Success` |
| `exec_job.failed` | `Failure` |
| `exec_job.aborted` | `Error` |

- Mail, web request, Matrix and Slack actions subscribe to exec events through `events`, like any event.
- `CheckContextKind::ExecJob` can report one status per exec entry point. The context is `build_check_context(task, entry_point_name)` on the evaluation commit.

### `ExecTree` Generator

- `open_pr_gate_events` can bind `ExecTree` to `exec_job.completed`. `FlakeLock` stays bound to `input_update`.
- `execute_exec_tree_pr` can read the job from the event payload, then the output `gradient/tree.patch`.
- Missing or empty patches end with `204`, without a pull request.
- `title_template` and `body_template` accept `{entry_point}` and `{job}`. Defaults: `update from {entry_point}` and `Opened by Gradient from exec job {job}.`
- `branch_pattern` can hold `{entry_point}`. With `update_existing` off, an open pull request from the same branch stays unchanged and no second one opens.

### `StartEvaluation`

| Field | Value |
|---|---|
| Type | `ActionType::StartEvaluation = 6`, wire name `start_evaluation` |
| Config | `{ "task": "<task id>" }`, a task of the action's project |
| Refusal | `400` with `the task to start belongs to another project` |

- `execute_start_evaluation` can resolve the head commit on the branch of the target task's default trigger and call `trigger_evaluation` with `concurrent = true`.
- The action result is `409` for a paused target task and after 10 consecutive automatic starts. Column `evaluation.prior_auto_start_count` holds the count of consecutive automatic starts.
- New evaluations take `parent_exec_job` from the payload's `job`. The action result is `{"evaluation": "<id>"}`.
- Jobs of that evaluation see the parent in `GRADIENT_PARENT_JOB`.

## Continue Evaluation

Programs can upload `gradient/continue.json` to add entry points to the running evaluation. The format is `{ "attributes": [ "<attr path>", .. ] }`.

| Status | Meaning |
|---|---|
| `Recorded` (0) | Output uploaded, the attempt still open |
| `Queued` (1) | Job completed, eval job pending or active |
| `Done` (2) | Entry points added |
| `Failed` (3) | Eval job failed, the evaluation fails too |

1. The output commit can parse the file with `ContinueFile::parse` and call `continuations::record`.
2. New attempts call `continuations::forget_recorded`. Files from an earlier attempt never reach a later one.
3. `attempt_ended` with `End(Completed)` can set the row `Queued` in the job's transaction. `has_open` can force `check_evaluation_done` to exit early. Evaluations with an open row remain `Building`.
4. `assign_continuations` can dispatch each `Queued` row as an eval job keyed `continue:<job>`.
5. Attributes act as wildcards on the archived `flake_source`, or on repository and commit. The input overrides of the evaluation apply too.
6. Batches of that job reach the graph as `RecordBatch { continuation: Some(job), .. }`.
7. `apply_batch` can accept them while the evaluation is `Building` or `Waiting`. Existing entry points stay single through `ON CONFLICT (evaluation, eval) DO NOTHING`.
8. `ContinuationEnded { Done }` can start the repair pass and exec jobs for new apps. The evaluation check can start once rows finish as `Done`.
9. `ContinuationEnded { Failed { error } }` can add the evaluation message `continue.json: <error>`, then fail the evaluation. `Retry` can keep the row `Queued` until `build.maxAttempts` attempts fail. `WorkerLost` can keep the row `Queued` until 10 attempts end.
10. The scheduler can map completion and failure reports of the eval job to `ContinuationEnded`.

- Files hold at most 65536 bytes and list concrete paths only, without `*` or `?`. Duplicates drop out.
- Aborts of the evaluation fail every open row (`fail_open_of_evaluation`).
